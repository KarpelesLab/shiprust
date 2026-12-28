//! Turns a `.crate` file into a source directory.
//!
//! A `.crate` file is a gzip-compressed tar archive holding one directory,
//! `<name>-<version>`. It is unpacked with the tools of [`crate::install`]:
//! everything is created through a [`toctou::Dir`] handle that stays beneath
//! the destination and follows no symbolic link. On top of that, an entry
//! outside `<name>-<version>/` and any kind of link are refused: crates.io
//! does not accept them, so a tarball with one is not what it claims to be.

use crate::install::tar::{Archive, Kind};
use crate::install::unpack::{self, Made};
use purecrypto::hash::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;
use toctou::Dir;

/// The file that says a source directory was unpacked whole. cargo's is
/// `.cargo-ok`, with the same content.
pub const MARKER: &str = ".ship-ok";

/// The most a crate may unpack to, unless it is larger than a twentieth of
/// that compressed (cargo's limits).
const MAX_UNPACKED: u64 = 512 << 20;
const MAX_RATIO: u64 = 20;

/// The SHA-256 of a file, in hexadecimal.
pub fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(crate::install::download::hex(hasher.finalize().as_ref()))
}

/// Unpacks the `.crate` file at `tarball` under `dest`, which must be an
/// empty directory. Every entry must be inside the directory `top`
/// (`<name>-<version>`), which is created even when the archive is empty
/// and receives the [`MARKER`] file last.
pub fn unpack_crate(tarball: &Path, top: &str, dest: &Dir) -> Result<(), String> {
    let file = File::open(tarball).map_err(|e| format!("cannot open the crate file: {e}"))?;
    let compressed = file.metadata().map_or(0, |m| m.len());
    let limit = MAX_UNPACKED.max(compressed.saturating_mul(MAX_RATIO));
    let stream = BufReader::with_capacity(
        256 * 1024,
        compcol::io::DecoderReader::new(
            BufReader::with_capacity(64 * 1024, file),
            compcol::gzip::Decoder::new(),
        ),
    );

    let mut archive = Archive::new(stream);
    let mut made = Made::default();
    unpack::make_dirs(dest, top, &mut made)?;
    let inside = format!("{top}/");
    let mut total: u64 = 0;
    while let Some(entry) = archive.next_entry()? {
        let path = unpack::clean_path(&entry.path)?;
        if path != top && !path.starts_with(&inside) {
            return Err(format!(
                "the crate file has an entry outside {top}/: {:?}",
                entry.path
            ));
        }
        match entry.kind {
            Kind::Dir => unpack::make_dirs(dest, &path, &mut made)?,
            Kind::File => {
                // The marker is ours to write (cargo skips its own too).
                let name = &path[inside.len().min(path.len())..];
                if path == top || name == MARKER || name == ".cargo-ok" {
                    continue;
                }
                total = total.saturating_add(entry.size);
                if total > limit {
                    return Err(format!(
                        "the crate file unpacks to more than {} MiB",
                        limit >> 20
                    ));
                }
                unpack::make_parents(dest, &path, &mut made)?;
                unpack::write_file(dest, &path, entry.mode & 0o111 != 0, &mut archive)?;
            }
            Kind::Symlink(_) | Kind::Hardlink(_) => {
                return Err(format!("the crate file has a link: {:?}", entry.path));
            }
            Kind::Other(flag) => {
                return Err(format!(
                    "the crate file has an unsupported entry: {:?} (type {:?})",
                    entry.path, flag as char
                ));
            }
        }
    }
    // To the end of the stream, so that gzip checks all of it.
    let mut rest = archive.into_inner();
    io::copy(&mut rest, &mut io::sink()).map_err(|e| format!("corrupt crate file: {e}"))?;
    unpack::write_file(
        dest,
        &format!("{inside}{MARKER}"),
        false,
        &mut &b"{\"v\":1}\n"[..],
    )
}
