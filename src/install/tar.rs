//! A small streaming tar reader: enough for Rust's distribution tarballs.
//!
//! Understands ustar headers (with the `prefix` field), GNU long names and
//! long link names (`L`/`K`), pax extended headers (`x`: `path`, `linkpath`,
//! `size`; global `g` headers are skipped), regular files, directories,
//! symbolic links and hard links. It only parses: where an entry may be
//! written is decided by [`super::unpack`].

use std::io::{self, Read};

const BLOCK: usize = 512;
/// The most a long name or pax header may take.
const MAX_EXTENSION: u64 = 1 << 20;

/// What an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symbolic link to this target.
    Symlink(String),
    /// Another name for this entry of the same archive.
    Hardlink(String),
    /// Anything else (device, FIFO, ...), with its type flag.
    Other(u8),
}

/// One entry of the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path as stored, `/`-separated.
    pub path: String,
    pub kind: Kind,
    /// The Unix permission bits.
    pub mode: u32,
    /// The length of the data that follows (regular files only).
    pub size: u64,
}

/// A tar archive read from `R`. After [`Archive::next_entry`] returns a
/// regular file, its data is read through the archive's [`Read`]
/// implementation; whatever is left unread is skipped by the next call.
pub struct Archive<R: Read> {
    reader: R,
    /// Data bytes of the current entry not read yet.
    remaining: u64,
    /// Padding after the data of the current entry.
    padding: u64,
    done: bool,
}

impl<R: Read> Archive<R> {
    pub fn new(reader: R) -> Archive<R> {
        Archive {
            reader,
            remaining: 0,
            padding: 0,
            done: false,
        }
    }

    /// The reader, to drain what follows the archive.
    pub fn into_inner(self) -> R {
        self.reader
    }

    /// The next entry, or `None` at the end of the archive.
    pub fn next_entry(&mut self) -> Result<Option<Entry>, String> {
        let mut long_name: Option<String> = None;
        let mut long_link: Option<String> = None;
        let mut pax_size: Option<u64> = None;
        loop {
            if self.done {
                return Ok(None);
            }
            self.skip(self.remaining + self.padding)?;
            self.remaining = 0;
            self.padding = 0;

            let mut block = [0u8; BLOCK];
            if !self.read_block(&mut block)? || block.iter().all(|&b| b == 0) {
                // A clean end of input, or the first of the two zero blocks.
                self.done = true;
                return Ok(None);
            }
            verify_checksum(&block)?;

            let flag = block[156];
            let size = number(&block[124..136])?;
            match flag {
                b'L' | b'K' | b'x' | b'g' => {
                    if size > MAX_EXTENSION {
                        return Err("tar: extension header too large".into());
                    }
                    let mut data = vec![0u8; size as usize];
                    self.reader.read_exact(&mut data).map_err(read_error)?;
                    self.skip(pad(size))?;
                    match flag {
                        b'L' => long_name = Some(text(trim_nul(&data))?),
                        b'K' => long_link = Some(text(trim_nul(&data))?),
                        b'x' => {
                            for (key, value) in pax_records(&data)? {
                                match key {
                                    "path" => long_name = Some(value.to_string()),
                                    "linkpath" => long_link = Some(value.to_string()),
                                    "size" => {
                                        pax_size =
                                            Some(value.parse().map_err(|_| "tar: bad pax size")?)
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                _ => {}
            }

            let path = match long_name.take() {
                Some(name) => name,
                None => {
                    let name = text(trim_nul(&block[0..100]))?;
                    // The prefix field exists in POSIX ustar only; old GNU
                    // headers ("ustar  \0") use those bytes otherwise.
                    let prefix = if &block[257..263] == b"ustar\0" {
                        text(trim_nul(&block[345..500]))?
                    } else {
                        String::new()
                    };
                    if prefix.is_empty() {
                        name
                    } else {
                        format!("{prefix}/{name}")
                    }
                }
            };
            let link = match long_link.take() {
                Some(link) => link,
                None => text(trim_nul(&block[157..257]))?,
            };
            let size = pax_size.take().unwrap_or(size);
            let mode = number(&block[100..108]).unwrap_or(0) as u32 & 0o7777;
            let kind = match flag {
                b'0' | 0 | b'7' if path.ends_with('/') => Kind::Dir,
                b'0' | 0 | b'7' => Kind::File,
                b'5' => Kind::Dir,
                b'2' => Kind::Symlink(link),
                b'1' => Kind::Hardlink(link),
                other => Kind::Other(other),
            };
            // Only regular files carry data; for the other kinds a size, if
            // any, is skipped like data would be.
            self.remaining = if matches!(flag, b'1' | b'2' | b'5') {
                0
            } else {
                size
            };
            self.padding = pad(self.remaining);
            let size = if kind == Kind::File { size } else { 0 };
            return Ok(Some(Entry {
                path,
                kind,
                mode,
                size,
            }));
        }
    }

    /// Reads one header block. `false` at a clean end of input.
    fn read_block(&mut self, block: &mut [u8; BLOCK]) -> Result<bool, String> {
        let mut filled = 0;
        while filled < BLOCK {
            match self.reader.read(&mut block[filled..]) {
                Ok(0) if filled == 0 => return Ok(false),
                Ok(0) => return Err("tar: truncated archive".into()),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(read_error(e)),
            }
        }
        Ok(true)
    }

    fn skip(&mut self, count: u64) -> Result<(), String> {
        if count == 0 {
            return Ok(());
        }
        let copied =
            io::copy(&mut (&mut self.reader).take(count), &mut io::sink()).map_err(read_error)?;
        if copied != count {
            return Err("tar: truncated archive".into());
        }
        Ok(())
    }
}

/// The data of the current entry.
impl<R: Read> Read for Archive<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf
            .len()
            .min(self.remaining.min(usize::MAX as u64) as usize);
        let n = self.reader.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "tar: truncated archive",
            ));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

fn read_error(e: io::Error) -> String {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        "tar: truncated archive".into()
    } else {
        format!("tar: {e}")
    }
}

/// Padding after `size` bytes of data, up to the next block.
fn pad(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

fn trim_nul(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

fn text(bytes: &[u8]) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| "tar: name is not UTF-8".to_string())
}

/// A numeric header field: octal digits, or GNU base-256 when the first
/// byte has its high bit set.
fn number(field: &[u8]) -> Result<u64, String> {
    if field[0] & 0x80 != 0 {
        let mut value: u64 = (field[0] & 0x7f) as u64;
        for &b in &field[1..] {
            if value >> 56 != 0 {
                return Err("tar: number too large".into());
            }
            value = (value << 8) | b as u64;
        }
        return Ok(value);
    }
    let mut value: u64 = 0;
    for &b in field {
        match b {
            b'0'..=b'7' => {
                value = value
                    .checked_mul(8)
                    .ok_or("tar: number too large")?
                    .wrapping_add((b - b'0') as u64)
            }
            b' ' | 0 => {
                if value != 0 {
                    break;
                }
            }
            _ => return Err("tar: bad number in header".into()),
        }
    }
    Ok(value)
}

fn verify_checksum(block: &[u8; BLOCK]) -> Result<(), String> {
    let stored = number(&block[148..156])?;
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                b' ' as u64
            } else {
                b as u64
            }
        })
        .sum();
    if sum == stored {
        Ok(())
    } else {
        Err("tar: bad header checksum".into())
    }
}

/// The `key=value` records of a pax extended header (`<len> key=value\n`,
/// `len` counting the whole record).
fn pax_records(data: &[u8]) -> Result<Vec<(&str, &str)>, String> {
    const BAD: &str = "tar: bad pax header";
    let mut records = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ').ok_or(BAD)?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(BAD)?;
        if len <= space + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return Err(BAD.into());
        }
        let record = std::str::from_utf8(&rest[space + 1..len - 1]).map_err(|_| BAD)?;
        let (key, value) = record.split_once('=').ok_or(BAD)?;
        records.push((key, value));
        rest = &rest[len..];
    }
    Ok(records)
}
