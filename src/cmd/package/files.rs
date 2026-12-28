//! Which files of a package directory go into its `.crate` file.
//!
//! cargo's rules:
//!
//! - In a git repository that tracks the package's `Cargo.toml`, the files
//!   are the tracked ones plus the untracked ones git does not ignore.
//!   Elsewhere the directory is walked, and what starts with a `.` is
//!   left out.
//! - The `target` directory of the package and the directories of other
//!   packages (those with a `Cargo.toml`) are never included.
//! - `package.include`, when there is one, names what is kept; otherwise
//!   `package.exclude` names what is dropped. Both are gitignore patterns.
//!   `Cargo.toml` and `Cargo.lock` are kept whatever they say.
//!
//! The repository is read with [`puregit`]: its index for the tracked
//! files, its status for the modified ones.
//!
//! # What differs from cargo
//!
//! - The ignore rules are those of `.git/info/exclude` and of the
//!   `.gitignore` files of the repository. The user-wide excludes file
//!   (`core.excludesFile`, `~/.config/git/ignore`) is not read: a file
//!   only that one ignores is packaged when it is untracked.
//! - A git submodule inside the package is listed as a plain directory.

use puregit::ignore::Ignore;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A file to package, as found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Its path in the package, `/`-separated.
    pub rel: String,
    /// Where it is.
    pub path: PathBuf,
}

/// What git knows about a package directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vcs {
    /// The commit `HEAD` is at, when there is one.
    pub sha1: Option<String>,
    /// The package directory relative to the root of the repository, with
    /// `/`, empty for the root itself.
    pub path_in_vcs: String,
    /// The root of the working tree.
    pub work_tree: PathBuf,
    /// The files of the working tree that are not what `HEAD` has,
    /// relative to the root of the repository; untracked ones are not
    /// here (see [`Vcs::tracked`]).
    changed: BTreeSet<String>,
    /// The tracked files, relative to the root of the repository.
    tracked: BTreeSet<String>,
}

impl Vcs {
    /// Whether the file `rel` of the package (see [`Listed::rel`]) is not
    /// as the last commit has it: modified, staged, or not tracked at all.
    pub fn is_dirty(&self, rel: &str) -> bool {
        let path = self.in_repo(rel);
        self.changed.contains(&path) || !self.tracked.contains(&path)
    }

    /// Whether the file at `path`, from the root of the repository, is not
    /// as the last commit has it.
    pub fn is_dirty_in_repo(&self, path: &str) -> bool {
        self.changed.contains(path) || !self.tracked.contains(path)
    }

    /// The path of a file of the package from the root of the repository.
    fn in_repo(&self, rel: &str) -> String {
        if self.path_in_vcs.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{rel}", self.path_in_vcs)
        }
    }
}

/// The patterns of `include` or `exclude`, as a gitignore set.
fn patterns(list: &[String]) -> Ignore {
    let mut set = Ignore::new();
    set.add_bytes(list.join("\n").as_bytes());
    set
}

/// What `package.include` and `package.exclude` say of the file `rel`.
struct Filter {
    include: Option<Ignore>,
    exclude: Ignore,
}

impl Filter {
    fn new(include: &[String], exclude: &[String]) -> Filter {
        Filter {
            include: (!include.is_empty()).then(|| patterns(include)),
            exclude: patterns(exclude),
        }
    }

    fn keeps(&self, rel: &str) -> bool {
        if rel == "Cargo.toml" || rel == "Cargo.lock" {
            return true;
        }
        match &self.include {
            Some(include) => include.is_ignored(rel.as_bytes()),
            None => !self.exclude.is_ignored(rel.as_bytes()),
        }
    }

    /// Whether the directory `rel` is walked into.
    fn enters(&self, rel: &str) -> bool {
        // An include list names files, not the directories on the way.
        self.include.is_some() || !self.exclude.is_ignored(rel.as_bytes())
    }
}

/// `path` relative to `base`, `/`-separated; `None` when it is not inside
/// or not UTF-8 (cargo refuses to package such a file too).
fn relative(path: &Path, base: &Path) -> Option<String> {
    let rest = path.strip_prefix(base).ok()?;
    let parts: Option<Vec<&str>> = rest.iter().map(|part| part.to_str()).collect();
    Some(parts?.join("/"))
}

/// The order of the entries of a `.crate` file: by path, one component
/// after the other (`a/x` before `a-b/x`).
pub fn by_components(a: &str, b: &str) -> std::cmp::Ordering {
    a.split('/').cmp(b.split('/'))
}

/// The entries of `dir`, sorted by name; a directory is told from a file
/// through symbolic links, as cargo follows them.
fn entries(dir: &Path) -> Result<Vec<(String, PathBuf, bool)>, String> {
    let failed = |e: std::io::Error| format!("failed to read `{}`: {e}", dir.display());
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            return Err(format!(
                "cannot package a non-unicode file name: `{}`",
                path.display()
            ));
        };
        // A link that leads nowhere is neither: cargo fails on it later;
        // here it is left out.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        found.push((name, path, meta.is_dir()));
    }
    found.sort();
    Ok(found)
}

/// Walks the package at `root` without git: no dot files, no `target` at
/// the root, no other package.
fn walk(
    root: &Path,
    dir: &Path,
    prefix: &str,
    hidden: bool,
    filter: &Filter,
    out: &mut Vec<Listed>,
) -> Result<(), String> {
    for (name, path, is_dir) in entries(dir)? {
        if !hidden && name.starts_with('.') {
            continue;
        }
        let rel = format!("{prefix}{name}");
        if is_dir {
            if (dir == root && name == "target")
                || path.join("Cargo.toml").exists()
                || !filter.enters(&rel)
            {
                continue;
            }
            walk(root, &path, &format!("{rel}/"), hidden, filter, out)?;
        } else if filter.keeps(&rel) {
            out.push(Listed { rel, path });
        }
    }
    Ok(())
}

/// The ignore rules of a repository as one set: `.git/info/exclude`, then
/// each `.gitignore` on the way down, its patterns made relative to the
/// root, so that the deeper file has the last word.
struct Ignores {
    set: Ignore,
}

impl Ignores {
    fn new(git_dir: &Path) -> Ignores {
        let mut set = Ignore::new();
        if let Ok(data) = std::fs::read(git_dir.join("info").join("exclude")) {
            set.add_bytes(&data);
        }
        Ignores { set }
    }

    /// Adds the `.gitignore` of the directory `dir`, which is `prefix`
    /// (empty, or ending with `/`) from the root of the repository.
    fn enter(&mut self, dir: &Path, prefix: &str) {
        let Ok(data) = std::fs::read(dir.join(".gitignore")) else {
            return;
        };
        if prefix.is_empty() {
            self.set.add_bytes(&data);
            return;
        }
        let text = String::from_utf8_lossy(&data);
        let mut rewritten = String::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            let trimmed = line.trim_end();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (negated, pattern) = match line.strip_prefix('!') {
                Some(rest) => ("!", rest),
                None => ("", line),
            };
            // A pattern with a `/` other than at its end is anchored to
            // the directory of its file; any other matches at any depth.
            let body = pattern.trim_end().trim_end_matches('/');
            let anchored = body.contains('/');
            let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
            if anchored {
                rewritten.push_str(&format!("{negated}/{prefix}{pattern}\n"));
            } else {
                rewritten.push_str(&format!("{negated}/{prefix}**/{pattern}\n"));
            }
        }
        self.set.add_bytes(rewritten.as_bytes());
    }

    fn ignores(&self, path: &str) -> bool {
        self.set.is_ignored(path.as_bytes())
    }
}

/// The repository whose working tree holds `dir`, if it tracks the
/// `Cargo.toml` there or at least does not ignore it.
struct Repo {
    repo: puregit::Repository,
    work_tree: PathBuf,
    /// `dir` from the root, `/`-separated, empty for the root.
    prefix: String,
    /// The paths of the index, with whether each is a submodule.
    tracked: BTreeMap<String, bool>,
}

fn open_repo(dir: &Path) -> Option<Repo> {
    let repo = puregit::Repository::open(dir).ok()?;
    let work_tree = std::fs::canonicalize(repo.work_tree()?).ok()?;
    let prefix = relative(dir, &work_tree)?;
    let index = repo.index().ok()?;
    let tracked = index
        .entries
        .iter()
        .filter_map(|entry| {
            let path = String::from_utf8(entry.path.clone()).ok()?;
            Some((path, entry.mode == 0o160000))
        })
        .collect();
    Some(Repo {
        repo,
        work_tree,
        prefix,
        tracked,
    })
}

impl Repo {
    fn in_repo(&self, rel: &str) -> String {
        if self.prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{rel}", self.prefix)
        }
    }

    /// The rules that apply inside the package directory: those of every
    /// directory from the root of the repository down to it.
    fn ignores(&self) -> Ignores {
        let mut ignores = Ignores::new(self.repo.git_dir());
        let mut dir = self.work_tree.clone();
        let mut prefix = String::new();
        ignores.enter(&dir, &prefix);
        for part in self.prefix.split('/').filter(|part| !part.is_empty()) {
            dir.push(part);
            prefix.push_str(part);
            prefix.push('/');
            ignores.enter(&dir, &prefix);
        }
        ignores
    }

    /// The files of the package directory `dir` that are tracked, or
    /// untracked and not ignored.
    fn list(&self, dir: &Path, filter: &Filter) -> Result<Vec<Listed>, String> {
        let mut out = Vec::new();
        let mut ignores = self.ignores();
        self.walk(dir, dir, "", &mut ignores, filter, &mut out)?;
        Ok(out)
    }

    fn walk(
        &self,
        root: &Path,
        dir: &Path,
        prefix: &str,
        ignores: &mut Ignores,
        filter: &Filter,
        out: &mut Vec<Listed>,
    ) -> Result<(), String> {
        for (name, path, is_dir) in entries(dir)? {
            let rel = format!("{prefix}{name}");
            let in_repo = self.in_repo(&rel);
            if is_dir {
                if name == ".git"
                    || (dir == root && name == "target")
                    || path.join("Cargo.toml").exists()
                {
                    continue;
                }
                if self.tracked.get(&in_repo) == Some(&true) {
                    // A submodule: everything in it.
                    if filter.enters(&rel) {
                        walk(root, &path, &format!("{rel}/"), true, filter, out)?;
                    }
                    continue;
                }
                // An ignored directory is walked too: it may hold what
                // was added to the index by force, and the rules are asked
                // about files only (a pattern for a directory matches the
                // files under it).
                let below = format!("{in_repo}/");
                let saved = ignores.set.clone();
                ignores.enter(&path, &below);
                self.walk(root, &path, &format!("{rel}/"), ignores, filter, out)?;
                ignores.set = saved;
            } else if (self.tracked.contains_key(&in_repo) || !ignores.ignores(&in_repo))
                && filter.keeps(&rel)
            {
                out.push(Listed { rel, path });
            }
        }
        Ok(())
    }
}

/// The files of the package in `dir` (absolute), which is a checkout of a
/// commit without its repository: every file is one git tracks, the
/// hidden ones included, and nothing is ignored. Sorted as an archive has
/// them.
pub fn list_checkout(
    dir: &Path,
    include: &[String],
    exclude: &[String],
) -> Result<Vec<Listed>, String> {
    let filter = Filter::new(include, exclude);
    let mut files = Vec::new();
    walk(dir, dir, "", true, &filter, &mut files)?;
    files.sort_by(|a, b| by_components(&a.rel, &b.rel));
    Ok(files)
}

/// The files of the package in `dir` (absolute) that cargo would package,
/// sorted as the archive has them, and what git knows of the directory.
pub fn list(
    dir: &Path,
    include: &[String],
    exclude: &[String],
) -> Result<(Vec<Listed>, Option<Vcs>), String> {
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| format!("failed to read `{}`: {e}", dir.display()))?;
    let filter = Filter::new(include, exclude);
    let repo = open_repo(&dir);
    let manifest_tracked = repo
        .as_ref()
        .is_some_and(|repo| repo.tracked.contains_key(&repo.in_repo("Cargo.toml")));
    let mut files = Vec::new();
    match &repo {
        Some(repo) if manifest_tracked => files = repo.list(&dir, &filter)?,
        _ => walk(&dir, &dir, "", false, &filter, &mut files)?,
    }
    files.sort_by(|a, b| by_components(&a.rel, &b.rel));

    let vcs = match repo {
        Some(repo) if manifest_tracked || !repo.ignores().ignores(&repo.in_repo("Cargo.toml")) => {
            let status = puregit::status::status(&repo.repo)
                .map_err(|e| format!("failed to read the git status: {e}"))?;
            let changed = status
                .staged
                .iter()
                .chain(&status.unstaged)
                .filter_map(|(path, _)| String::from_utf8(path.clone()).ok())
                .collect();
            Some(Vcs {
                sha1: repo.repo.head_id().ok().map(|id| id.to_hex()),
                path_in_vcs: repo.prefix.clone(),
                work_tree: repo.work_tree.clone(),
                changed,
                tracked: repo.tracked.keys().cloned().collect(),
            })
        }
        _ => None,
    };
    Ok((files, vcs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_order_is_by_component() {
        let mut paths = vec!["a-b/x", "a/x", "Cargo.toml", ".gitignore", "a/link"];
        paths.sort_by(|a, b| by_components(a, b));
        assert_eq!(
            paths,
            [".gitignore", "Cargo.toml", "a/link", "a/x", "a-b/x"]
        );
    }

    #[test]
    fn include_and_exclude_are_gitignore_patterns() {
        let s = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let filter = Filter::new(&[], &s(&["junk/*", "*.bak", "/top.txt"]));
        assert!(filter.keeps("src/lib.rs"));
        assert!(!filter.keeps("junk/a.txt"));
        assert!(!filter.keeps("deep/x.bak"));
        assert!(!filter.keeps("top.txt"));
        assert!(filter.keeps("sub/top.txt"));
        assert!(filter.keeps("Cargo.toml"));
        let filter = Filter::new(&s(&["src/**", "README.md"]), &s(&["src/*"]));
        assert!(filter.keeps("src/a/b.rs"));
        assert!(filter.keeps("README.md"));
        assert!(!filter.keeps("build.rs"));
        assert!(filter.keeps("Cargo.lock"));
        assert!(filter.enters("src"));
    }

    #[test]
    fn nested_gitignore_files_are_scoped_to_their_directory() {
        let dir = std::env::temp_dir().join(format!("ship-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/keep")).unwrap();
        std::fs::write(dir.join(".gitignore"), "*.log\n/only-top\ndir/\n").unwrap();
        std::fs::write(
            dir.join("sub/.gitignore"),
            "/ign/\nlocal.txt\n!keep.log\na/b\n",
        )
        .unwrap();
        let mut ignores = Ignores { set: Ignore::new() };
        ignores.enter(&dir, "");
        ignores.enter(&dir.join("sub"), "sub/");
        std::fs::remove_dir_all(&dir).unwrap();
        for (path, ignored) in [
            ("x.log", true),
            ("sub/x.log", true),
            ("sub/keep.log", false),
            ("only-top", true),
            ("sub/only-top", false),
            ("dir/f", true),
            ("dir", false),
            ("sub/dir/f", true),
            ("sub/ign/f", true),
            ("ign/f", false),
            ("sub/deep/ign/f", false),
            ("sub/local.txt", true),
            ("sub/deep/local.txt", true),
            ("local.txt", false),
            ("sub/a/b", true),
            ("sub/x/a/b", false),
            ("src/lib.rs", false),
        ] {
            assert_eq!(ignores.ignores(path), ignored, "{path}");
        }
    }
}
