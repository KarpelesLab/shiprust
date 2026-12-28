//! The files of the index cache.
//!
//! A cached index file is the file as the server sent it, after a short
//! header that keeps what is needed to ask the server whether it changed:
//!
//! ```text
//! ship-index 1
//! etag: "5d41402abc4b2a76b9719d911017c592"
//! last-modified: Tue, 01 Dec 2026 10:00:00 GMT
//!
//! {"name":"...","vers":"..."}
//! ```
//!
//! A file is always written whole under another name and renamed into
//! place, so a reader (this process or another `ship`) sees the old file or
//! the new one, never a part of one; no lock is needed.

use super::http::Validators;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const MAGIC: &[u8] = b"ship-index 1\n";

/// Reads a cached file: its validators and its body. `None` when there is
/// none, or when it is not a cache file this version wrote (it is then
/// downloaded again).
pub fn read(path: &Path) -> Option<(Validators, Vec<u8>)> {
    let mut data = fs::read(path).ok()?;
    let rest = data.strip_prefix(MAGIC)?;
    let end = rest.windows(2).position(|w| w == b"\n\n")?;
    let mut validators = Validators::default();
    for line in std::str::from_utf8(&rest[..end]).ok()?.lines() {
        match line.split_once(": ")? {
            ("etag", value) => validators.etag = Some(value.to_string()),
            ("last-modified", value) => validators.last_modified = Some(value.to_string()),
            _ => {}
        }
    }
    data.drain(..MAGIC.len() + end + 2);
    Some((validators, data))
}

/// Writes a cached file, replacing the one there in one step.
pub fn write(path: &Path, validators: &Validators, body: &[u8]) -> Result<(), String> {
    let mut data = MAGIC.to_vec();
    // An empty header would end the header early: it has at least one line.
    let pairs = [
        ("etag", validators.etag.as_deref()),
        ("last-modified", validators.last_modified.as_deref()),
    ];
    for (key, value) in pairs {
        if let Some(value) = value
            && !value.contains('\n')
        {
            data.extend_from_slice(format!("{key}: {value}\n").as_bytes());
        }
    }
    if data.len() == MAGIC.len() {
        data.extend_from_slice(b"validators: none\n");
    }
    data.push(b'\n');
    data.extend_from_slice(body);
    write_atomic(path, &data).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Writes `data` to `path` through a temporary file next to it.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(temp_name(path));
    let result = fs::File::create(&tmp)
        .and_then(|mut file| file.write_all(data))
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// A name next to `path` that no other thread or process uses.
pub fn temp_name(path: &Path) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}
