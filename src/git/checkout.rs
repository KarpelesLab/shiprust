//! Writes the tree of a commit under an open directory.
//!
//! The tree comes from a repository nobody vouches for. Everything is
//! created through a [`toctou::Dir`] handle on the checkout with the policy
//! of [`crate::install::unpack`]: beneath the directory, no symbolic link
//! followed. So whatever the names are, and whatever links earlier entries
//! planted, no entry lands outside the checkout. The names are checked as
//! well, to fail with a clear message.

use crate::install::unpack::{self, Made};
use puregit::Repository;
use puregit::object::tree::is_safe_path_component;
use puregit::object::{FileMode, Object};
use puregit::oid::ObjectId;
use toctou::Dir;

/// How deep the directories of a tree may nest.
const MAX_DEPTH: usize = 256;

/// A submodule of a tree: where it goes and the commit it is at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Gitlink {
    /// The directory of the submodule, `/`-separated, from the top of the
    /// checkout.
    pub(super) path: String,
    pub(super) commit: ObjectId,
}

/// Writes the tree `tree` of `db` under `dest`, in the directory `prefix`
/// (a clean path, or empty for `dest` itself). Returns the submodules of the
/// tree, whose directories are created empty.
///
/// Symbolic links are created as such on Unix, with the target the tree
/// gives, whatever it is: nothing here ever writes through one. Elsewhere a
/// link is written as a file holding its target, as git does when it cannot
/// make links (`core.symlinks = false`).
pub(super) fn write_tree(
    db: &Repository,
    tree: &ObjectId,
    dest: &Dir,
    prefix: &str,
    made: &mut Made,
) -> Result<Vec<Gitlink>, String> {
    let mut gitlinks = Vec::new();
    write_level(db, tree, dest, prefix, made, &mut gitlinks, 0)?;
    Ok(gitlinks)
}

fn write_level(
    db: &Repository,
    tree: &ObjectId,
    dest: &Dir,
    prefix: &str,
    made: &mut Made,
    gitlinks: &mut Vec<Gitlink>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("the tree nests too deep at {prefix}"));
    }
    let tree = match db.read_object(tree) {
        Ok(Object::Tree(tree)) => tree,
        Ok(_) => return Err(format!("object {tree} is not a tree")),
        Err(e) => return Err(format!("cannot read tree {tree}: {e}")),
    };
    for entry in &tree.entries {
        let name = std::str::from_utf8(&entry.name)
            .ok()
            .filter(|_| is_safe_path_component(&entry.name))
            .ok_or_else(|| {
                format!(
                    "unsafe file name in the repository: {:?} in {prefix:?}",
                    String::from_utf8_lossy(&entry.name)
                )
            })?;
        let path = match prefix {
            "" => name.to_string(),
            prefix => format!("{prefix}/{name}"),
        };
        match entry.mode {
            FileMode::Tree => {
                unpack::make_dirs(dest, &path, made)?;
                write_level(db, &entry.id, dest, &path, made, gitlinks, depth + 1)?;
            }
            FileMode::Regular | FileMode::Executable => {
                let data = blob(db, &entry.id, &path)?;
                let executable = entry.mode == FileMode::Executable;
                unpack::write_file(dest, &path, executable, &mut data.as_slice())?;
            }
            FileMode::Symlink => {
                let target = blob(db, &entry.id, &path)?;
                write_link(dest, &path, &target)?;
            }
            FileMode::Gitlink => {
                unpack::make_dirs(dest, &path, made)?;
                gitlinks.push(Gitlink {
                    path,
                    commit: entry.id,
                });
            }
        }
    }
    Ok(())
}

fn blob(db: &Repository, id: &ObjectId, path: &str) -> Result<Vec<u8>, String> {
    match db.read_object(id) {
        Ok(Object::Blob(data)) => Ok(data),
        Ok(_) => Err(format!("{path}: object {id} is not a file")),
        Err(e) => Err(format!("{path}: cannot read object {id}: {e}")),
    }
}

/// Creates the symbolic link `path` to `target`.
fn write_link(dest: &Dir, path: &str, target: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        let bad = || format!("{path}: the target of the symbolic link is not usable");
        let target = std::str::from_utf8(target).map_err(|_| bad())?;
        if target.is_empty() || target.contains('\0') {
            return Err(bad());
        }
        let link = || dest.symlink(target, path);
        match link() {
            // A second entry of that name in a malformed tree.
            Err(e) if e.kind() == toctou::oscall::ErrorKind::AlreadyExists => dest
                .remove_file(path)
                .and_then(|()| link())
                .map_err(|e| format!("cannot replace {path}: {e}")),
            other => other.map_err(|e| format!("cannot create symbolic link {path}: {e}")),
        }
    }
    #[cfg(not(unix))]
    {
        let mut target = target;
        unpack::write_file(dest, path, false, &mut target)
    }
}

/// What `.gitmodules` says of one submodule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Module {
    /// Its directory in the tree.
    pub(super) path: String,
    /// Its repository, possibly relative to the one holding it.
    pub(super) url: String,
    /// `update = none`: not to be checked out.
    pub(super) skip: bool,
}

/// Reads a `.gitmodules` file: `[submodule "name"]` sections with `path`,
/// `url` and `update`. Sections without both a path and a URL are left out.
pub(super) fn parse_gitmodules(text: &str) -> Vec<Module> {
    let mut modules = Vec::new();
    let mut current: Option<(Option<String>, Option<String>, bool)> = None;
    let mut finish = |section: Option<(Option<String>, Option<String>, bool)>| {
        if let Some((Some(path), Some(url), skip)) = section {
            modules.push(Module { path, url, skip });
        }
    };
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            finish(current.take());
            let header = line.trim_start_matches('[').trim_start();
            if header.to_ascii_lowercase().starts_with("submodule") {
                current = Some((None, None, false));
            }
            continue;
        }
        let (Some(section), Some((key, value))) = (current.as_mut(), line.split_once('=')) else {
            continue;
        };
        // A value may be quoted, and end with a comment.
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or(""),
            None => value.split(['#', ';']).next().unwrap_or("").trim_end(),
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "path" => section.0 = Some(value.trim_end_matches('/').to_string()),
            "url" => section.1 = Some(value.to_string()),
            "update" => section.2 = value == "none",
            _ => {}
        }
    }
    finish(current);
    modules
}

/// The URL of a submodule: `url` itself, or, when it starts with `./` or
/// `../`, relative to the URL `parent` of the repository holding it.
pub(super) fn submodule_url(parent: &str, url: &str) -> String {
    if !url.starts_with("./") && !url.starts_with("../") {
        return url.to_string();
    }
    let mut base = parent.trim_end_matches('/').to_string();
    // Where the path of the parent starts: after `scheme://host`.
    let floor = match base.find("://") {
        Some(scheme) => base[scheme + 3..]
            .find('/')
            .map_or(base.len(), |i| scheme + 3 + i),
        None => 0,
    };
    let mut rest = url;
    loop {
        if let Some(after) = rest.strip_prefix("./") {
            rest = after;
        } else if let Some(after) = rest.strip_prefix("../") {
            rest = after;
            if let Some(slash) = base.rfind('/')
                && slash >= floor
            {
                base.truncate(slash);
            }
        } else {
            break;
        }
    }
    format!("{base}/{rest}")
}
