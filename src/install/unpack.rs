//! Writes a tar archive under an open directory.
//!
//! Everything is created through a [`toctou::Dir`] handle on the destination
//! with a policy that stays beneath it and follows no symbolic link, so an
//! entry cannot land outside the destination whatever its name is and
//! whatever links earlier entries planted. The names are checked as well
//! (no absolute path, no `..`), to fail with a clear message.

use super::tar::{Archive, Kind};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use toctou::oscall::{ErrorKind, OwnedHandle};
use toctou::{Dir, Resolve, Symlinks};

/// The lookup policy for everything `ship` unpacks or installs: beneath the
/// directory, no symbolic link followed.
pub const STRICT: Resolve = Resolve::new().symlinks(Symlinks::Deny);

/// Opens `path` as a directory to work under, with the [`STRICT`] policy.
pub fn open_dir(path: &std::path::Path) -> Result<Dir, String> {
    Dir::open(path)
        .map(|dir| dir.with_resolve(STRICT))
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// A `std` file for a handle opened through [`toctou`].
pub fn into_file(handle: OwnedHandle) -> File {
    #[cfg(unix)]
    {
        File::from(std::os::fd::OwnedFd::from(handle))
    }
    #[cfg(windows)]
    {
        File::from(std::os::windows::io::OwnedHandle::from(handle))
    }
}

/// Cleans an archive or manifest path: `/`-separated, relative, without
/// `.`, `..` or empty components.
pub fn clean_path(path: &str) -> Result<String, String> {
    let bad = || format!("unsafe path in archive: {path:?}");
    if path.starts_with('/') || path.contains('\0') {
        return Err(bad());
    }
    // Windows would read these as separators, drives or streams.
    if cfg!(windows) && path.contains(['\\', ':']) {
        return Err(bad());
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(bad()),
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(bad());
    }
    Ok(parts.join("/"))
}

/// Checks that the target of a symbolic link at `link` (a clean path) is
/// relative and does not climb out of the archive.
fn check_link_target(link: &str, target: &str) -> Result<(), String> {
    let bad = || format!("unsafe symbolic link in archive: {link:?} -> {target:?}");
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return Err(bad());
    }
    if cfg!(windows) && target.contains(['\\', ':']) {
        return Err(bad());
    }
    let mut depth = link.split('/').count() - 1;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => depth = depth.checked_sub(1).ok_or_else(bad)?,
            _ => depth += 1,
        }
    }
    Ok(())
}

/// Directories known to exist under a [`Dir`], to create each only once.
#[derive(Default)]
pub struct Made(HashSet<String>);

/// Creates the directory `path` (a clean path) under `dir`, and its parents.
pub fn make_dirs(dir: &Dir, path: &str, made: &mut Made) -> Result<(), String> {
    if made.0.contains(path) {
        return Ok(());
    }
    if let Some((parent, _)) = path.rsplit_once('/') {
        make_dirs(dir, parent, made)?;
    }
    match dir.create_dir(path, 0o755) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let meta = dir
                .symlink_metadata(path)
                .map_err(|e| format!("cannot check {path}: {e}"))?;
            if !meta.is_dir() {
                return Err(format!("{path} exists and is not a directory"));
            }
        }
        Err(e) => return Err(format!("cannot create directory {path}: {e}")),
    }
    made.0.insert(path.to_string());
    Ok(())
}

/// Creates the parent directories of `path`.
pub fn make_parents(dir: &Dir, path: &str, made: &mut Made) -> Result<(), String> {
    match path.rsplit_once('/') {
        Some((parent, _)) => make_dirs(dir, parent, made),
        None => Ok(()),
    }
}

/// Creates the file `path` under `dir`, replacing a file (or link) of that
/// name, and fills it from `data`.
pub fn write_file(
    dir: &Dir,
    path: &str,
    executable: bool,
    data: &mut dyn Read,
) -> Result<(), String> {
    let mode = if executable { 0o755 } else { 0o644 };
    let handle = match dir.create_file(path, mode) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            dir.remove_file(path)
                .map_err(|e| format!("cannot replace {path}: {e}"))?;
            dir.create_file(path, mode)
        }
        other => other,
    }
    .map_err(|e| format!("cannot create {path}: {e}"))?;
    let mut file = into_file(handle);
    io::copy(data, &mut file).map_err(|e| format!("cannot write {path}: {e}"))?;
    Ok(())
}

/// Reads the whole file `path` under `dir` as text.
pub fn read_file(dir: &Dir, path: &str) -> Result<String, String> {
    let handle = dir
        .open_file(path)
        .map_err(|e| format!("cannot open {path}: {e}"))?;
    let mut text = String::new();
    into_file(handle)
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read {path}: {e}"))?;
    Ok(text)
}

/// Unpacks the tar archive read from `reader` under `dest`, and returns the
/// clean paths of the entries written, with whether each is a directory, in
/// archive order.
pub fn unpack<R: Read>(reader: R, dest: &Dir) -> Result<(Vec<(String, bool)>, R), String> {
    let mut archive = Archive::new(reader);
    let mut made = Made::default();
    let mut written = Vec::new();
    while let Some(entry) = archive.next_entry()? {
        let path = clean_path(&entry.path)?;
        match &entry.kind {
            Kind::Dir => {
                make_dirs(dest, &path, &mut made)?;
                written.push((path, true));
                continue;
            }
            Kind::File => {
                make_parents(dest, &path, &mut made)?;
                write_file(dest, &path, entry.mode & 0o111 != 0, &mut archive)?;
            }
            Kind::Symlink(target) => {
                check_link_target(&path, target)?;
                make_parents(dest, &path, &mut made)?;
                let link = |()| dest.symlink(target.as_str(), path.as_str());
                match link(()) {
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => dest
                        .remove_file(&path)
                        .map_err(|e| format!("cannot replace {path}: {e}"))
                        .and_then(|()| link(()).map_err(|e| e.to_string())),
                    other => other.map_err(|e| e.to_string()),
                }
                .map_err(|e| format!("cannot create symbolic link {path}: {e}"))?;
            }
            Kind::Hardlink(target) => {
                let target = clean_path(target)?;
                make_parents(dest, &path, &mut made)?;
                if dest.hard_link(&target, dest, &path).is_err() {
                    // No hard links here (or the name is taken): copy.
                    let handle = dest
                        .open_file(&target)
                        .map_err(|e| format!("cannot open {target} to link {path}: {e}"))?;
                    let mut source = into_file(handle);
                    write_file(dest, &path, entry.mode & 0o111 != 0, &mut source)?;
                }
            }
            Kind::Other(flag) => {
                return Err(format!(
                    "unsupported entry in archive: {path} (type {:?})",
                    *flag as char
                ));
            }
        }
        written.push((path, false));
    }
    Ok((written, archive.into_inner()))
}

/// Removes `name` (a clean path) from under `dir`: a file, a link (not
/// followed) or a directory and everything in it. Something that is not
/// there is removed already.
pub fn remove_tree(dir: &Dir, name: &str) -> Result<(), String> {
    let gone = |e: &toctou::Error| e.kind() == ErrorKind::NotFound;
    let fail = |e: toctou::Error| format!("cannot remove {name}: {e}");
    let meta = match dir.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(e) if gone(&e) => return Ok(()),
        Err(e) => return Err(fail(e)),
    };
    if !meta.is_dir() {
        return match dir.remove_file(name) {
            Ok(()) => Ok(()),
            Err(e) if gone(&e) => Ok(()),
            // A link to a directory is a directory to some systems.
            Err(_) => dir.remove_dir(name).map_err(fail),
        };
    }
    let inner = match dir.open_dir(name) {
        Ok(inner) => inner,
        Err(e) if gone(&e) => return Ok(()),
        Err(e) => return Err(fail(e)),
    };
    let mut names = Vec::new();
    let mut listing = inner.list().map_err(fail)?;
    while let Some(entry) = listing
        .next()
        .map_err(|e| format!("cannot remove {name}: {e}"))?
    {
        names.push(String::from_utf8_lossy(entry.name()).into_owned());
    }
    drop(listing);
    for entry in names {
        remove_tree(&inner, &entry).map_err(|e| format!("{e} (in {name})"))?;
    }
    drop(inner);
    match dir.remove_dir(name) {
        Ok(()) => Ok(()),
        Err(e) if gone(&e) => Ok(()),
        Err(e) => Err(fail(e)),
    }
}
