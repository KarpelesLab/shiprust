//! Writes a `.crate` file: a tar archive as cargo's (the `tar` crate's GNU
//! headers), compressed with gzip.
//!
//! Every byte of the archive is what cargo writes for the same files, so
//! that two packagings of the same sources can be compared:
//!
//! - GNU headers (`ustar  \0`), the modification time cargo gives every
//!   entry ([`MTIME`]), mode `0644` or `0755`, user and group 0 for the
//!   files of the package and left empty for the generated ones;
//! - a path longer than 100 bytes is written before its entry as a GNU
//!   long name (`././@LongLink`, type `L`);
//! - two blocks of zeros at the end, and nothing after them.
//!
//! The gzip stream has cargo's header (the file name, no time, "best
//! compression", unknown system); the compressed bytes themselves come
//! from [`compcol`] and are not those of cargo's encoder.

use std::io::Write;

/// The modification time of every entry: the one cargo uses (2006-07-24
/// 01:21:28 UTC), so that archives do not depend on when they were made.
pub const MTIME: u64 = 1_153_704_088;

/// One file of the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path inside the package directory, `/`-separated.
    pub path: String,
    /// Whether the file is executable.
    pub executable: bool,
    /// Whether the file is one of the package's, as opposed to one made
    /// for the archive (`Cargo.toml`, `Cargo.lock`,
    /// `.cargo_vcs_info.json`): cargo gives those no owner at all, and
    /// the others the owner 0.
    pub on_disk: bool,
    /// Its contents.
    pub data: Vec<u8>,
}

const BLOCK: usize = 512;

/// Writes `value` in octal into `field`, padded with zeros, ending with a
/// NUL.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
    field[digits] = 0;
}

/// A GNU header for an entry of `size` bytes.
fn header(name: &[u8], mode: u64, size: u64, mtime: u64, flag: u8, owner: bool) -> [u8; BLOCK] {
    let mut block = [0u8; BLOCK];
    block[..name.len()].copy_from_slice(name);
    octal(&mut block[100..108], mode);
    if owner {
        octal(&mut block[108..116], 0);
        octal(&mut block[116..124], 0);
    }
    octal(&mut block[124..136], size);
    octal(&mut block[136..148], mtime);
    block[156] = flag;
    block[257..265].copy_from_slice(b"ustar  \0");
    if owner && flag == b'0' {
        // The device numbers, which the header of a file read from disk
        // has and a header made from nothing has not.
        octal(&mut block[329..337], 0);
        octal(&mut block[337..345], 0);
    }
    // The checksum is computed with its own field as spaces.
    block[148..156].copy_from_slice(b"        ");
    let sum: u64 = block.iter().map(|&b| u64::from(b)).sum();
    octal(&mut block[148..156], sum);
    block
}

fn pad(out: &mut Vec<u8>) {
    let rest = out.len() % BLOCK;
    if rest != 0 {
        out.resize(out.len() + BLOCK - rest, 0);
    }
}

/// The tar archive holding `entries` under the directory `top`
/// (`<name>-<version>`), in the order given.
pub fn tar(top: &str, entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        let path = format!("{top}/{}", entry.path);
        let bytes = path.as_bytes();
        let name = if bytes.len() > 100 {
            // The whole path first, as the data of a long-name entry.
            out.extend_from_slice(&header(
                b"././@LongLink",
                0o644,
                bytes.len() as u64 + 1,
                0,
                b'L',
                true,
            ));
            out.extend_from_slice(bytes);
            out.push(0);
            pad(&mut out);
            // Then what fits of it, cut between two characters.
            let mut cut = 100;
            while !path.is_char_boundary(cut) {
                cut -= 1;
            }
            &bytes[..cut]
        } else {
            bytes
        };
        let mode = if entry.executable { 0o755 } else { 0o644 };
        out.extend_from_slice(&header(
            name,
            mode,
            entry.data.len() as u64,
            MTIME,
            b'0',
            entry.on_disk,
        ));
        out.extend_from_slice(&entry.data);
        pad(&mut out);
    }
    out.resize(out.len() + 2 * BLOCK, 0);
    out
}

/// The CRC-32 of `data` (the one of gzip), which [`compcol`] computes but
/// does not hand out.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// `data` as a gzip stream with cargo's header: `name` as the file name,
/// no modification time, the flag for the best compression, and no
/// operating system.
pub fn gzip(name: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    let failed = |e: std::io::Error| format!("failed to compress {name}: {e}");
    let mut out = vec![0x1f, 0x8b, 8, 0x08, 0, 0, 0, 0, 2, 0xff];
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    let mut config = compcol::deflate::encoder::EncoderConfig::default();
    config.level = 9;
    let encoder = compcol::deflate::encoder::Encoder::with_config(config);
    let mut writer = compcol::io::EncoderWriter::new(out, encoder);
    writer.write_all(data).map_err(failed)?;
    let mut out = writer.finish().map_err(failed)?;
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::tar::{Archive, Kind};
    use std::io::Read;

    #[test]
    fn what_is_written_is_read_back() {
        let long = format!("{}/é{}.txt", "d".repeat(60), "e".repeat(70));
        let entries = vec![
            Entry {
                path: "Cargo.toml".into(),
                executable: false,
                on_disk: false,
                data: b"[package]\n".to_vec(),
            },
            Entry {
                path: long.clone(),
                executable: true,
                on_disk: true,
                data: vec![7; 600],
            },
        ];
        let tar = tar("p-0.1.0", &entries);
        assert_eq!(tar.len() % 512, 0);
        // cargo's header for a file of 10 bytes, field by field.
        assert_eq!(&tar[100..108], b"0000644\0");
        assert_eq!(&tar[108..124], &[0u8; 16]);
        assert_eq!(&tar[124..136], b"00000000012\0");
        assert_eq!(&tar[136..148], b"10461020230\0");
        assert_eq!(MTIME, 0o10461020230);
        assert_eq!(tar[155], 0);
        assert_eq!(tar[156], b'0');
        assert_eq!(&tar[257..265], b"ustar  \0");

        let packed = gzip("p-0.1.0.crate", &tar).unwrap();
        assert_eq!(&packed[..10], &[0x1f, 0x8b, 8, 8, 0, 0, 0, 0, 2, 0xff]);
        assert_eq!(&packed[10..24], b"p-0.1.0.crate\0");
        let mut unpacked = Vec::new();
        compcol::io::DecoderReader::new(packed.as_slice(), compcol::gzip::Decoder::new())
            .read_to_end(&mut unpacked)
            .unwrap();
        assert_eq!(unpacked, tar);

        let mut archive = Archive::new(tar.as_slice());
        let first = archive.next_entry().unwrap().unwrap();
        assert_eq!(
            (first.path.as_str(), first.kind.clone(), first.mode),
            ("p-0.1.0/Cargo.toml", Kind::File, 0o644)
        );
        let second = archive.next_entry().unwrap().unwrap();
        assert_eq!(second.path, format!("p-0.1.0/{long}"));
        assert_eq!((second.mode, second.size), (0o755, 600));
        let mut data = Vec::new();
        archive.read_to_end(&mut data).unwrap();
        assert_eq!(data, vec![7; 600]);
        assert!(archive.next_entry().unwrap().is_none());
    }
}
