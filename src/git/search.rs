//! Finds the packages of a checked-out repository.
//!
//! A git dependency names a package, not a directory: cargo looks through
//! the whole repository for a `Cargo.toml` whose `package.name` is the
//! dependency's. So does [`packages`]:
//!
//! - The walk starts at the top of the checkout and visits directories in
//!   name order, a directory before what is under it, so the result does not
//!   depend on the filesystem.
//! - Below the top, directories whose name starts with `.` are skipped, and
//!   so is a `target` directory next to a `Cargo.toml` (build output).
//! - Symbolic links are not followed: a repository cannot make the walk
//!   leave its checkout or loop.
//! - A `Cargo.toml` that is unreadable, is not TOML or has no `package.name`
//!   (a virtual workspace root) is passed over; whether a manifest belongs
//!   to a workspace does not matter, a nested unrelated workspace is
//!   searched like the rest.
//! - The walk stops with an error past [`MAX_DIRS`] directories or
//!   [`MAX_DEPTH`] levels rather than read a repository without end.
//!
//! Unlike cargo, the `path` dependencies of the packages found are not
//! followed to places the walk does not reach (hidden directories).

use std::path::{Path, PathBuf};

/// The most directories a search visits.
pub const MAX_DIRS: usize = 50_000;
/// How deep below the checkout a search goes.
pub const MAX_DEPTH: usize = 32;
/// The most a `Cargo.toml` may weigh to be read.
const MAX_MANIFEST: u64 = 4 << 20;

/// A package found in a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// `package.name`.
    pub name: String,
    /// The `Cargo.toml` of the package, to give to
    /// [`Package::load`](crate::manifest::Package::load).
    pub manifest_path: PathBuf,
}

/// Every package under `checkout`, in the order of the walk (see the module
/// documentation). A name may come more than once: [`find_package`] and
/// cargo take the first.
pub fn packages(checkout: &Path) -> Result<Vec<Found>, String> {
    let mut found = Vec::new();
    let mut visited = 0;
    walk(checkout, 0, &mut visited, &mut found)
        .map_err(|e| format!("cannot search {} for packages: {e}", checkout.display()))?;
    Ok(found)
}

/// The `Cargo.toml` of the package `name` under `checkout`: the first in
/// the order of the walk when several packages have that name.
#[cfg(test)]
pub fn find_package(checkout: &Path, name: &str) -> Result<PathBuf, String> {
    let all = packages(checkout)?;
    if let Some(found) = all.iter().find(|found| found.name == name) {
        return Ok(found.manifest_path.clone());
    }
    let mut names: Vec<&str> = all.iter().map(|found| found.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let have = match names.len() {
        0 => "it has no package".to_string(),
        _ => format!("its packages are: {}", names.join(", ")),
    };
    Err(format!(
        "no package named `{name}` in {}: {have}",
        checkout.display()
    ))
}

fn walk(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    found: &mut Vec<Found>,
) -> Result<(), String> {
    *visited += 1;
    if *visited > MAX_DIRS {
        return Err(format!("more than {MAX_DIRS} directories"));
    }
    if depth > MAX_DEPTH {
        return Err(format!(
            "{} is more than {MAX_DEPTH} levels deep",
            dir.display()
        ));
    }
    let manifest_path = dir.join("Cargo.toml");
    let has_manifest = is_plain_file(&manifest_path);
    if has_manifest && let Some(name) = package_name(&manifest_path) {
        found.push(Found {
            name,
            manifest_path,
        });
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut subdirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        // Not following links: the type is the entry's own.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let hidden = name.as_encoded_bytes().starts_with(b".");
        if hidden || (has_manifest && name == "target") {
            continue;
        }
        subdirs.push(name);
    }
    subdirs.sort();
    for name in subdirs {
        walk(&dir.join(name), depth + 1, visited, found)?;
    }
    Ok(())
}

/// Whether `path` is a file of a size worth reading.
fn is_plain_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_MANIFEST)
}

/// The `package.name` of a manifest, if it has one.
fn package_name(manifest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(manifest).ok()?;
    let table: toml::Table = text.parse().ok()?;
    let name = table.get("package")?.get("name")?.as_str()?;
    Some(name.to_string())
}
