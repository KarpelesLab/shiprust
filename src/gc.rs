//! Removes old build artifacts: `ship gc`, and automatically.
//!
//! Cargo never deletes anything from a target directory, so one that is used
//! every day only ever grows. `ship` removes what has not been used for a
//! while, in the background, and `ship gc` does the same on request.
//!
//! # `ship gc`
//!
//! ```text
//! ship gc [--all | --cache] [--max-age <duration>] [--max-size <size>]
//!         [--target-dir <dir>] [--dry-run] [-q]
//! ```
//!
//! - With no option, cleans the target directory of the current project:
//!   `--target-dir` or `CARGO_TARGET_DIR` if given, else the directory `ship`
//!   made for the project under the target root, else `target` next to the
//!   nearest `Cargo.toml` that has one. Without `--target-dir`, also the
//!   `build.build-dir` of the project when the configuration names one.
//! - `--all` cleans every project directory under the target root instead,
//!   and removes those whose project no longer exists; then the caches of
//!   what `ship` downloaded, as `--cache` does.
//! - `--cache` cleans only those caches (`$CARGO_HOME/ship`: registry
//!   index, crate files and unpacked sources, git repositories and
//!   checkouts): see the `cache` module.
//! - `--max-age <duration>` removes what was not used for that long
//!   (`12h`, `7d`, `2w`; a bare number is days), from everything the
//!   command cleans. Default: `[ship] gc-max-age` for the projects,
//!   `gc-cache-src-max-age` and `gc-cache-max-age` for the caches.
//! - `--max-size <size>` then removes the least recently used artifacts until
//!   the total is under that size (`500M`, `20G`). With `--all` the limit is
//!   for all projects and the caches together. What was used within the last
//!   hour is never removed for size: a build may be using it. Default:
//!   `[ship] gc-max-size` for all projects together, `gc-cache-max-size`
//!   for the caches.
//! - `--dry-run` (`-n`) only reports what would be removed.
//! - `--quiet` (`-q`) prints nothing but errors.
//!
//! # Configuration
//!
//! In the `[ship]` table of a cargo `config.toml`, or as `SHIP_*` environment
//! variables:
//!
//! | key            | default | meaning                                        |
//! |----------------|---------|------------------------------------------------|
//! | `gc`           | `true`  | clean automatically, in the background         |
//! | `gc-interval`  | `"1d"`  | how often the automatic cleanup runs at most   |
//! | `gc-max-age`   | `"7d"`  | remove artifacts not used for this long        |
//! | `gc-max-size`  | unset   | then remove the oldest until under this size   |
//! | `target-root`  | `<tmp>/ship` | where the per-project directories live    |
//! | `gc-cache-src-max-age` | `"30d"` | remove unpacked sources not used for this long |
//! | `gc-cache-max-age` | `"90d"` | remove downloads not used for this long    |
//! | `gc-cache-max-size` | unset | then remove the oldest until under this size |
//!
//! # Automatic cleanup
//!
//! A `ship` command that builds starts a `ship gc --all` in the background when the
//! last one is older than `gc-interval` (the modification time of
//! `.ship-gc-stamp` in the target root); when none is due this costs one
//! `stat`. The helper is detached from the terminal (it outlives the build
//! and Ctrl-C), runs at the lowest CPU and I/O priority, and starts a few
//! seconds late, so that the build that started it has marked what it uses.
//! It only looks at the project directories under the target root (those
//! with a `.ship-project` file): a target directory chosen with
//! `--target-dir`, `CARGO_TARGET_DIR` or left in the source tree is only
//! cleaned by a `ship gc` run by hand. It uses the configuration seen from
//! the directory of the command that started it.
//!
//! # What is removed
//!
//! "Last used" is the newer of a file's access and modification times. (With
//! `relatime`, the Linux default, the access time is at most a day late; on a
//! `noatime` mount artifacts that are read but never rewritten look unused,
//! which costs a rebuild now and then.)
//!
//! Files that only make sense together are removed together, when the most
//! recently used file among them is too old:
//!
//! - one compilation unit: `build/<package>/<hash>` in the current cargo
//!   layout; in the older one everything that carries the unit's hash in
//!   `deps`, `.fingerprint`, `build` and `examples`,
//! - one incremental compilation directory (`incremental/<crate>-<hash>`),
//! - a whole `doc` directory.
//!
//! Anything else is judged file by file, and directories left empty are
//! removed.
//!
//! Removing artifacts must only ever cost build time. Cargo takes a unit for
//! up to date from its fingerprint and from the presence and timestamps of
//! the files it knows the unit produces (the `.rlib`, the `.rmeta`, the
//! executable) and of its dependencies' outputs: when one of those or the
//! fingerprint is missing, the unit is built again, and so is what depends
//! on it. It does *not* look at what a build script wrote in its `OUT_DIR`:
//! with the fingerprint of the script's run still there and the directory
//! gone, the script is not run again and the crate that includes its output
//! no longer compiles. That is why a unit goes as a whole or not at all, the
//! fingerprint (which cargo reads on every build) keeping alive the outputs
//! (which may not be read for months).
//!
//! Lock files and markers (`.cargo-lock`, `CACHEDIR.TAG`, `.rustc_info.json`,
//! `.ship-project`, ...) are kept. A project directory under the target root
//! is removed entirely when its project no longer exists, or when nothing but
//! those files is left and they are old too.
//!
//! The directory being cleaned is held open and everything in it is reached
//! from that handle, one open directory at a time, never through a symbolic
//! link nor across a mount point: what was looked at is what is removed,
//! whatever is renamed or replaced meanwhile. `ship gc` refuses directories
//! that do not look like a cargo target directory (no `.ship-project`,
//! cargo `CACHEDIR.TAG` or `.rustc_info.json`; or a `Cargo.toml`, `src` or
//! `.git` inside), the home directory and what is above it. A target root
//! must pass the checks of [`target`] (a real directory, ours
//! alone), and only its direct children with a `.ship-project` are cleaned.

use crate::config::{Config, parse_duration, parse_size};
use crate::{Ctx, target};
use oscall::ErrorKind;
use oscall::fs::Metadata;
use oscall::time::Timestamp;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime};
use toctou::{Dir, OpenOptions, Resolve, Symlinks};

mod cache;

/// Its modification time is when the last automatic cleanup started.
const STAMP_FILE: &str = ".ship-gc-stamp";
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(7 * 86400);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(86400);
/// What was used more recently than this is never removed to get under a
/// size limit: a running build may depend on it.
const SIZE_PASS_MIN_AGE: Duration = Duration::from_secs(3600);
/// How long the automatic cleanup waits before it looks at anything: by then
/// the build that started it has read, and so marked as used, the
/// fingerprints of what it is going to reuse.
const BACKGROUND_DELAY: Duration = Duration::from_secs(5);
/// First line of the `CACHEDIR.TAG` cargo writes in a target directory.
const CACHEDIR_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// How everything in a directory being cleaned is looked up, from the open
/// directory: beneath it, through no symbolic link and no mount point. What
/// is checked and what is removed are then the same file, whatever is
/// renamed or replaced meanwhile.
const STRICT: Resolve = Resolve::new().symlinks(Symlinks::Deny).same_mount(true);

const HELP: &str = "\
Remove old build artifacts

Usage: ship gc [OPTIONS]

Options:
      --all                Clean every project under the target root, and
                           the caches of what ship downloaded
      --cache              Clean only the caches of what ship downloaded
                           (registry and git)
      --max-age <DURATION> Remove what was not used for this long, such as
                           12h, 7d or 2w [default: `[ship] gc-max-age` or 7d;
                           for the caches `gc-cache-src-max-age` or 30d for
                           unpacked sources, `gc-cache-max-age` or 90d for
                           downloads]
      --max-size <SIZE>    Then remove the least recently used artifacts until
                           under this size, such as 500M or 20G; with --all,
                           one limit for the projects and the caches together
                           [default: `[ship] gc-max-size` for the projects and
                           `gc-cache-max-size` for the caches, or none]
      --target-dir <DIR>   Clean this target directory
  -n, --dry-run            Only report what would be removed
  -q, --quiet              Print nothing but errors
  -h, --help               Print help
";

// ---------------------------------------------------------------------------
// The cleaner
// ---------------------------------------------------------------------------

/// What to remove from a target directory.
#[derive(Debug, Clone)]
pub struct Options {
    /// Remove what was last used before this.
    pub cutoff: SystemTime,
    /// Then remove the least recently used until the total is under this.
    pub max_size: Option<u64>,
    /// ... but nothing that was used after this.
    pub size_cutoff: SystemTime,
    /// Remove nothing, only count.
    pub dry_run: bool,
}

impl Options {
    /// The options for a maximum age and size, as of now.
    pub fn new(max_age: Duration, max_size: Option<u64>) -> Options {
        let now = SystemTime::now();
        let before = |d| now.checked_sub(d).unwrap_or(SystemTime::UNIX_EPOCH);
        Options {
            cutoff: before(max_age),
            max_size,
            size_cutoff: before(SIZE_PASS_MIN_AGE.min(max_age)),
            dry_run: false,
        }
    }
}

/// Why a whole directory was removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gone {
    /// The project it was for no longer exists.
    ProjectMissing(PathBuf),
    /// Nothing but old bookkeeping files was left in it.
    Unused,
}

/// What a cleanup did (or with `dry_run`, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Bytes of disk space released.
    pub freed: u64,
    /// Units and files removed.
    pub removed: u64,
    /// Bytes still there.
    pub kept: u64,
    /// Things that could not be read or removed.
    pub errors: u64,
    /// Set when the directory itself was removed.
    pub gone: Option<Gone>,
}

/// Cleans one target directory. The caller vouches for `dir`: `ship gc`
/// only cleans what passes [`Plan::check`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn clean(dir: &Path, opts: &Options) -> Stats {
    let Ok(mut plan) = Plan::attach(dir) else {
        return Stats {
            errors: 1,
            ..Stats::default()
        };
    };
    plan.scan();
    plan.age_pass(opts);
    let mut plans = [plan];
    size_pass(&mut plans, None, opts);
    let [plan] = plans;
    plan.finish(opts)
}

/// Files and directories that are used, and so removed, together. The paths
/// are relative to the directory being cleaned, with `/` between components.
#[derive(Debug)]
struct Unit {
    paths: Vec<Vec<u8>>,
    size: u64,
    /// When any file in it was last used. `None` when there is nothing in it.
    newest: Option<Timestamp>,
    /// Holds something that cannot be removed (a mount point, an unreadable
    /// directory).
    pinned: bool,
    removed: bool,
}

/// Totals over a file or a directory tree.
#[derive(Debug, Default)]
struct Measure {
    size: u64,
    newest: Option<Timestamp>,
    pinned: bool,
}

impl Measure {
    fn used(&mut self, time: Timestamp) {
        self.newest = newer(self.newest, Some(time));
    }
}

fn newer(a: Option<Timestamp>, b: Option<Timestamp>) -> Option<Timestamp> {
    if b > a { b } else { a }
}

fn timestamp(time: SystemTime) -> Timestamp {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(Timestamp::from_unix)
        .unwrap_or(Timestamp::UNIX_EPOCH)
}

fn not_found(error: &toctou::Error) -> bool {
    error.kind() == ErrorKind::NotFound
}

/// `rel/name`.
fn join(rel: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = Vec::with_capacity(rel.len() + 1 + name.len());
    if !rel.is_empty() {
        path.extend_from_slice(rel);
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// The directory part and the last component of a relative path.
fn split(rel: &[u8]) -> (&[u8], &[u8]) {
    match rel.iter().rposition(|&b| b == b'/') {
        Some(i) => (&rel[..i], &rel[i + 1..]),
        None => (&[], rel),
    }
}

/// A file name as the system lists it, for a `Path`.
fn os_name(name: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(name).to_os_string()
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(name).into_owned().into()
    }
}

/// Runs `f` on the open directory `rel` is in, under `root`, and its name
/// there.
fn with_parent<T>(
    root: &Dir,
    rel: &[u8],
    f: impl FnOnce(&Dir, &[u8]) -> T,
) -> Result<T, toctou::Error> {
    let (parent, name) = split(rel);
    if parent.is_empty() {
        Ok(f(root, name))
    } else {
        Ok(f(&root.open_dir(parent)?, name))
    }
}

/// The entries of an open directory, each described without following a
/// symbolic link. An entry that vanished meanwhile is simply not there.
fn list(dir: &Dir) -> Result<Vec<(Vec<u8>, Metadata)>, toctou::Error> {
    let mut listing = dir.list()?;
    let mut names = Vec::new();
    while let Some(entry) = listing.next()? {
        names.push(entry.name().to_vec());
    }
    Ok(names
        .into_iter()
        .filter_map(|name| {
            let meta = dir.symlink_metadata(&name[..]).ok()?;
            Some((name, meta))
        })
        .collect())
}

/// The content of the small regular file `name` of `dir`.
fn read_small(dir: &Dir, name: &str) -> Option<Vec<u8>> {
    let is_file = toctou::check::is_file();
    let options = OpenOptions::new().read(true).check(&is_file);
    let handle = dir.open_with(name, &options).ok()?;
    let mut content = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = oscall::io::read(&handle, &mut buf).ok()?;
        if n == 0 {
            return Some(content);
        }
        content.extend_from_slice(&buf[..n]);
        if content.len() > 1 << 16 {
            return None;
        }
    }
}

/// The project a ship target directory is for: the content of its
/// [`target::MARKER`], when that is an absolute path. Like
/// [`target::read_marker`], but of the directory that is open, and only a
/// regular file counts.
fn read_project(dir: &Dir) -> Option<PathBuf> {
    let mut bytes = read_small(dir, target::MARKER)?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    #[cfg(unix)]
    let path: PathBuf = {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes).into()
    };
    #[cfg(not(unix))]
    let path: PathBuf = String::from_utf8(bytes).ok()?.into();
    path.is_absolute().then_some(path)
}

/// A target directory, held open, and what was found and done in it.
struct Plan {
    /// Its path, to tell people.
    path: PathBuf,
    /// The open directory it is in, and its name there.
    parent: Dir,
    name: Vec<u8>,
    /// The directory itself: everything is looked up from here.
    dir: Dir,
    /// The project named by `.ship-project`, if there is one.
    project: Option<PathBuf>,
    /// The device and file identifiers of `dir`.
    dev: u64,
    inode: u64,
    /// The modification time of `dir` before anything was removed.
    dir_mtime: Timestamp,
    units: Vec<Unit>,
    /// Old-layout units by profile directory and hash.
    groups: HashMap<(Vec<u8>, String), usize>,
    /// Lock files and markers, which stay.
    kept_size: u64,
    kept_newest: Option<Timestamp>,
    /// Directories found empty, with their modification time.
    empty_dirs: Vec<(Vec<u8>, Timestamp)>,
    /// The size of it all, when the project is gone and so it all goes.
    missing: Option<u64>,
    stats: Stats,
}

impl Plan {
    /// Opens the target directory `path`. What leads to it is trusted.
    fn attach(path: &Path) -> Result<Plan, toctou::Error> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(ErrorKind::InvalidInput.into());
        };
        let parent = Dir::open(parent)?.with_resolve(STRICT);
        Plan::attach_in(&parent, name.as_encoded_bytes(), path.to_path_buf())
    }

    /// Opens the directory `name` of `parent`, which must be one, not a link
    /// to one. `path` is what to call it.
    fn attach_in(parent: &Dir, name: &[u8], path: PathBuf) -> Result<Plan, toctou::Error> {
        let dir = parent.open_dir_with(name, &OpenOptions::new().resolve(STRICT))?;
        let meta = dir.metadata()?;
        Ok(Plan {
            path,
            parent: parent.try_clone()?.with_resolve(STRICT),
            name: name.to_vec(),
            project: read_project(&dir),
            dir,
            dev: meta.device(),
            inode: meta.inode(),
            dir_mtime: meta.modified(),
            units: Vec::new(),
            groups: HashMap::new(),
            kept_size: 0,
            kept_newest: None,
            empty_dirs: Vec::new(),
            missing: None,
            stats: Stats::default(),
        })
    }

    /// Refuses a directory that does not look like a cargo target directory.
    fn check(&self) -> Result<(), String> {
        let refuse = |why: &str| Err(format!("not cleaning {}: {why}", self.path.display()));
        if !self.path.is_absolute() {
            return refuse("not an absolute path");
        }
        if too_important(&self.path) {
            return refuse("it is the home directory or above");
        }
        for name in ["Cargo.toml", ".git", "src"] {
            if self.dir.symlink_metadata(name).is_ok() {
                return refuse("it looks like a source tree");
            }
        }
        let tagged = read_small(&self.dir, "CACHEDIR.TAG")
            .is_some_and(|tag| tag.starts_with(CACHEDIR_SIGNATURE.as_bytes()));
        let rustc_info = self
            .dir
            .symlink_metadata(".rustc_info.json")
            .is_ok_and(|meta| meta.is_file());
        if !(tagged || rustc_info || self.project.is_some()) {
            return refuse("it does not look like a cargo target directory");
        }
        Ok(())
    }

    /// Whether `.ship-project` names a project that is not there anymore.
    fn project_missing(&self) -> bool {
        match &self.project {
            Some(project) => matches!(
                std::fs::symlink_metadata(project),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            ),
            None => false,
        }
    }

    /// Looks at everything in the directory. Nothing is removed yet.
    fn scan(&mut self) {
        if self.project_missing() {
            let mut all = Measure::default();
            measure_dir(&self.dir, self.dir_mtime, self.dev, &mut all);
            self.missing = Some(all.size);
            return;
        }
        match self.dir.try_clone() {
            Ok(dir) => self.scan_dir(&dir, b"", true),
            Err(_) => self.stats.errors += 1,
        }
    }

    fn list(&mut self, dir: &Dir) -> Vec<(Vec<u8>, Metadata)> {
        list(dir).unwrap_or_else(|e| {
            if !not_found(&e) {
                self.stats.errors += 1;
            }
            Vec::new()
        })
    }

    /// Opens the directory `name` of `dir` (not a link to one, nor one on
    /// another filesystem).
    fn open(&mut self, dir: &Dir, name: &[u8], meta: &Metadata) -> Option<Dir> {
        if meta.device() != self.dev {
            return None;
        }
        match dir.open_dir(name) {
            Ok(dir) => Some(dir),
            Err(e) => {
                if !not_found(&e) {
                    self.stats.errors += 1;
                }
                None
            }
        }
    }

    /// Scans a directory that is not part of a unit.
    fn scan_dir(&mut self, dir: &Dir, rel: &[u8], top: bool) {
        let entries = self.list(dir);
        if entries.is_empty() && !top {
            if let Ok(meta) = dir.metadata() {
                self.empty_dirs.push((rel.to_vec(), meta.modified()));
            }
            return;
        }
        // The layout cargo used until the units got a directory each.
        let old_profile = entries
            .iter()
            .any(|(name, meta)| name == b".fingerprint" && meta.is_dir());
        for (name, meta) in entries {
            let path = join(rel, &name);
            if !meta.is_dir() {
                if is_bookkeeping(&name) {
                    self.kept_size += disk_size(&meta);
                    // Reading the marker and the tag here counts as an access
                    // to them: only their modification says something.
                    let read_here = name == target::MARKER.as_bytes() || name == b"CACHEDIR.TAG";
                    let used = if read_here {
                        meta.modified()
                    } else {
                        last_used(&meta)
                    };
                    self.kept_newest = newer(self.kept_newest, Some(used));
                } else {
                    self.add_unit(dir, &name, path, &meta);
                }
                continue;
            }
            if name == b"doc" {
                self.add_unit(dir, &name, path, &meta);
                continue;
            }
            let Some(child) = self.open(dir, &name, &meta) else {
                continue;
            };
            match &name[..] {
                b".fingerprint" | b"build" | b"deps" | b"examples" if old_profile => {
                    self.scan_hashed(&child, rel, &path);
                }
                b"incremental" | b".fingerprint" => self.scan_units(&child, &path),
                b"build" => self.scan_build(&child, &path),
                _ => self.scan_dir(&child, &path, false),
            }
        }
    }

    /// Scans a directory whose every child is a unit.
    fn scan_units(&mut self, dir: &Dir, rel: &[u8]) {
        for (name, meta) in self.list(dir) {
            self.add_unit(dir, &name, join(rel, &name), &meta);
        }
    }

    /// Scans a `build` directory: `<package>-<hash>` units, or `<package>`
    /// directories of `<hash>` units.
    fn scan_build(&mut self, dir: &Dir, rel: &[u8]) {
        for (name, meta) in self.list(dir) {
            let path = join(rel, &name);
            if !meta.is_dir() || unit_hash(&name).is_some() {
                self.add_unit(dir, &name, path, &meta);
                continue;
            }
            let Some(package) = self.open(dir, &name, &meta) else {
                continue;
            };
            let units = self.list(&package);
            if units.is_empty() {
                self.empty_dirs.push((path.clone(), meta.modified()));
            }
            for (name, meta) in units {
                self.add_unit(&package, &name, join(&path, &name), &meta);
            }
        }
    }

    /// Scans `deps`, `.fingerprint`, `build` or `examples` of the old-layout
    /// profile directory `profile`: what carries the same unit hash is one
    /// unit.
    fn scan_hashed(&mut self, dir: &Dir, profile: &[u8], rel: &[u8]) {
        for (name, meta) in self.list(dir) {
            let path = join(rel, &name);
            let Some(hash) = unit_hash(&name) else {
                self.add_unit(dir, &name, path, &meta);
                continue;
            };
            let mut measure = Measure::default();
            measure_tree(dir, &name, &meta, self.dev, &mut measure);
            let key = (profile.to_vec(), hash.to_string());
            let index = *self.groups.entry(key).or_insert_with(|| {
                self.units.push(Unit {
                    paths: Vec::new(),
                    size: 0,
                    newest: None,
                    pinned: false,
                    removed: false,
                });
                self.units.len() - 1
            });
            let unit = &mut self.units[index];
            unit.paths.push(path);
            unit.size += measure.size;
            unit.newest = newer(unit.newest, measure.newest);
            unit.pinned |= measure.pinned;
        }
    }

    fn add_unit(&mut self, dir: &Dir, name: &[u8], path: Vec<u8>, meta: &Metadata) {
        let mut measure = Measure::default();
        measure_tree(dir, name, meta, self.dev, &mut measure);
        self.units.push(Unit {
            paths: vec![path],
            size: measure.size,
            newest: measure.newest,
            pinned: measure.pinned,
            removed: false,
        });
    }

    /// Removes what was not used since the cutoff.
    fn age_pass(&mut self, opts: &Options) {
        if self.missing.is_some() {
            return; // `finish` removes it all.
        }
        let cutoff = timestamp(opts.cutoff);
        for index in 0..self.units.len() {
            if self.units[index].newest < Some(cutoff) {
                self.remove_unit(index, cutoff, opts.dry_run);
            }
        }
        if !opts.dry_run {
            for (path, mtime) in std::mem::take(&mut self.empty_dirs) {
                // A directory that was just made is about to be filled.
                if mtime < cutoff && self.dir.remove_dir(&path[..]).is_ok() {
                    self.prune_parents(&path);
                }
            }
        }
    }

    /// Removes a unit unless it was used after `limit`. Says whether it went.
    fn remove_unit(&mut self, index: usize, limit: Timestamp, dry_run: bool) -> bool {
        if self.units[index].removed || self.units[index].pinned {
            return false;
        }
        // The scan may be minutes old: look again.
        let mut now = Measure::default();
        for path in &self.units[index].paths {
            let measured = with_parent(&self.dir, path, |parent, name| {
                if let Ok(meta) = parent.symlink_metadata(name) {
                    measure_tree(parent, name, &meta, self.dev, &mut now);
                }
            });
            now.pinned |= measured.is_err_and(|e| !not_found(&e));
        }
        if now.pinned || now.newest >= Some(limit) {
            self.units[index].newest = now.newest;
            self.units[index].pinned = now.pinned;
            return false;
        }
        if !dry_run {
            let mut failed = false;
            for path in &self.units[index].paths {
                let removed = with_parent(&self.dir, path, |parent, name| {
                    remove_tree(parent, name, self.dev)
                });
                match removed {
                    Ok(removed) => failed |= !removed,
                    Err(e) => failed |= !not_found(&e),
                }
                self.prune_parents(path);
            }
            if failed {
                self.stats.errors += 1;
                self.units[index].pinned = true;
                return false;
            }
        }
        self.units[index].removed = true;
        self.stats.freed += self.units[index].size;
        self.stats.removed += 1;
        true
    }

    /// Removes the directories above the removed `path` that are now empty,
    /// up to but not including the directory being cleaned.
    fn prune_parents(&self, path: &[u8]) {
        let mut path = path;
        loop {
            let (parent, _) = split(path);
            // Fails when not empty.
            if parent.is_empty() || self.dir.remove_dir(parent).is_err() {
                break;
            }
            path = parent;
        }
    }

    /// The size of what is still there and stays.
    fn size(&self) -> u64 {
        if self.missing.is_some() {
            return 0;
        }
        let units: u64 = self
            .units
            .iter()
            .filter(|u| !u.removed)
            .map(|u| u.size)
            .sum();
        units + self.kept_size
    }

    /// Whether, looking again, the directory holds nothing but bookkeeping
    /// files that were not used since `cutoff`.
    fn still_unused(&self, cutoff: Timestamp) -> bool {
        let Ok(mut fresh) = Plan::attach_in(&self.parent, &self.name, self.path.clone()) else {
            return false;
        };
        fresh.scan();
        fresh.inode == self.inode
            && fresh.missing.is_none()
            && fresh.units.is_empty()
            && fresh.stats.errors == 0
            && fresh.kept_newest < Some(cutoff)
    }

    /// Removes the directory itself when it has no use anymore, and reports.
    fn finish(mut self, opts: &Options) -> Stats {
        let cutoff = timestamp(opts.cutoff);
        let gone = if self.project.is_none() || self.stats.errors > 0 {
            None
        } else if let Some(size) = self.missing {
            // Still missing? A project can come back (a branch, a mount).
            let project = self.project.clone().filter(|_| self.project_missing());
            project.map(|project| (Gone::ProjectMissing(project), size))
        } else if self.units.iter().all(|u| u.removed)
            && self.kept_newest < Some(cutoff)
            && self.dir_mtime < cutoff
            && (opts.dry_run || self.still_unused(cutoff))
        {
            Some((Gone::Unused, self.kept_size))
        } else {
            None
        };
        if let Some((gone, size)) = gone {
            if opts.dry_run || remove_tree(&self.parent, &self.name, self.dev) {
                self.kept_size = 0;
                self.stats.freed += size;
                self.stats.removed += 1;
                self.stats.gone = Some(gone);
            } else {
                self.stats.errors += 1;
            }
        }
        self.stats.kept = match (&self.stats.gone, self.missing) {
            (None, Some(size)) => size,
            _ => self.size(),
        };
        self.stats
    }
}

/// Removes the least recently used units of all `plans` until their total
/// size is under the limit.
///
/// With `caches`, the limit is for them too.
fn size_pass(plans: &mut [Plan], mut caches: Option<&mut cache::Cache>, opts: &Options) {
    let Some(max) = opts.max_size else {
        return;
    };
    let mut total: u64 = plans.iter().map(Plan::size).sum();
    total += caches.as_ref().map_or(0, |caches| caches.size());
    if total <= max {
        return;
    }
    let limit = timestamp(opts.size_cutoff);
    let key = |used: Option<Timestamp>| used.map_or((i64::MIN, 0), |t| (t.secs, t.nanos));
    // The projects in their order, then the caches.
    let in_caches = plans.len();
    let mut order = Vec::new();
    if let Some(caches) = &caches {
        order.extend(
            caches
                .candidates()
                .map(|(i, used)| (key(used), in_caches, i)),
        );
    }
    for (p, plan) in plans.iter().enumerate() {
        for (u, unit) in plan.units.iter().enumerate() {
            if !unit.removed && !unit.pinned && unit.newest < Some(limit) {
                order.push((key(unit.newest), p, u));
            }
        }
    }
    order.sort_unstable();
    for (_, p, u) in order {
        if total <= max {
            break;
        }
        if p == in_caches {
            let freed = caches.as_mut().map_or(0, |caches| caches.remove_unused(u));
            total = total.saturating_sub(freed);
            continue;
        }
        if plans[p].remove_unit(u, limit, opts.dry_run) {
            total = total.saturating_sub(plans[p].units[u].size);
        }
    }
}

/// Adds `name` in the open directory `parent`, a file or a directory and
/// everything in it, to `out`. Symbolic links count as themselves.
fn measure_tree(parent: &Dir, name: &[u8], meta: &Metadata, dev: u64, out: &mut Measure) {
    if !meta.is_dir() {
        out.size += disk_size(meta);
        out.used(last_used(meta));
    } else if meta.device() != dev {
        out.pinned = true;
    } else {
        match parent.open_dir(name) {
            Ok(dir) => measure_dir(&dir, meta.modified(), dev, out),
            Err(e) => out.pinned |= !not_found(&e),
        }
    }
}

/// Adds everything in the open directory `dir`, last modified at `mtime`, to
/// `out`.
fn measure_dir(dir: &Dir, mtime: Timestamp, dev: u64, out: &mut Measure) {
    let entries = match list(dir) {
        Ok(entries) => entries,
        Err(e) => {
            out.pinned |= !not_found(&e);
            return;
        }
    };
    if entries.is_empty() {
        // Reading a directory updates its access time, so directories only
        // count when there is nothing else: by when they were made.
        out.used(mtime);
    }
    for (name, meta) in entries {
        measure_tree(dir, &name, &meta, dev, out);
    }
}

/// Removes `name` from the open directory `parent`: a file, or a directory
/// on the device `dev` and everything in it. Symbolic links are removed, not
/// followed. Says whether it is gone; something already gone is.
fn remove_tree(parent: &Dir, name: &[u8], dev: u64) -> bool {
    let gone = |result: Result<(), toctou::Error>| result.is_ok_and(|()| true);
    let meta = match parent.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(e) => return not_found(&e),
    };
    if !meta.is_dir() {
        return match parent.remove_file(name) {
            Ok(()) => true,
            Err(e) if not_found(&e) => true,
            // A link to a directory is a directory to some systems.
            Err(_) => gone(parent.remove_dir(name)),
        };
    }
    if meta.device() != dev {
        return false;
    }
    // Not a directory anymore, or a link now: the open fails, nothing is
    // followed.
    let dir = match parent.open_dir(name) {
        Ok(dir) => dir,
        Err(e) => return not_found(&e),
    };
    let mut emptied = match list(&dir) {
        Ok(entries) => entries
            .iter()
            .fold(true, |ok, (name, _)| remove_tree(&dir, name, dev) && ok),
        Err(e) => not_found(&e),
    };
    drop(dir);
    emptied &= match parent.remove_dir(name) {
        Ok(()) => true,
        Err(e) => not_found(&e),
    };
    emptied
}

/// When a file was last read or written.
fn last_used(meta: &Metadata) -> Timestamp {
    let (modified, accessed) = (meta.modified(), meta.accessed());
    if accessed > modified {
        accessed
    } else {
        modified
    }
}

/// The disk space a file takes; a file with several hard links (cargo links
/// the final artifacts into the profile directory) is shared between them.
#[cfg(unix)]
fn disk_size(meta: &Metadata) -> u64 {
    use oscall::fs::unix::MetadataExt;
    meta.blocks() * 512 / meta.links().max(1)
}

#[cfg(not(unix))]
fn disk_size(meta: &Metadata) -> u64 {
    meta.len() / meta.links().max(1)
}

/// Lock files and markers of cargo, rustc and ship. Removing a lock file
/// while a build holds it would let a second build in.
fn is_bookkeeping(name: &[u8]) -> bool {
    name == b"CACHEDIR.TAG"
        || [".ship-", ".cargo-", ".rustc", ".rustdoc"]
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()))
}

/// The unit hash in an old-layout artifact name: `-` and 16 hexadecimal
/// digits, at the end or before a `.` (`libfoo-0123456789abcdef.rlib`).
fn unit_hash(name: &[u8]) -> Option<&str> {
    for (i, _) in name.iter().enumerate().filter(|&(_, &b)| b == b'-') {
        let hash = name.get(i + 1..i + 17)?;
        let is_hex = hash
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
        if is_hex && matches!(name.get(i + 17), None | Some(b'.')) {
            return std::str::from_utf8(hash).ok();
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Where to clean
// ---------------------------------------------------------------------------

/// Whether `dir` is `other` or above it.
fn holds(dir: &Path, other: &Path) -> bool {
    other.starts_with(dir)
}

/// Whether `dir` is, or holds, the home directory or the filesystem root.
fn too_important(dir: &Path) -> bool {
    dir.parent().is_none() || std::env::home_dir().is_some_and(|home| holds(dir, &home))
}

/// Opens a target root that passed [`target::check_dir`], making sure that
/// what is open is the directory that was checked, not one a link put there
/// since leads to.
fn open_root(root: &Path) -> Option<Dir> {
    if !root.is_absolute() || too_important(root) {
        return None;
    }
    let dir = Dir::open(root).ok()?;
    let named = oscall::fs::symlink_metadata(root).ok()?;
    let opened = dir.metadata().ok()?;
    let same =
        named.is_dir() && named.device() == opened.device() && named.inode() == opened.inode();
    same.then(|| dir.with_resolve(STRICT))
}

/// The project directories directly in the open target root `root`, at
/// `path`: real directories with a `.ship-project` file.
fn projects(root: &Dir, path: &Path) -> Vec<Plan> {
    let mut plans: Vec<Plan> = list(root)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, meta)| meta.is_dir())
        .filter_map(|(name, _)| Plan::attach_in(root, &name, path.join(os_name(&name))).ok())
        .filter(|plan| plan.project.is_some())
        .collect();
    plans.sort_by(|a, b| a.path.cmp(&b.path));
    plans
}

/// Every project directory under the target roots in use.
fn all_projects(cfg: &Config) -> Vec<Plan> {
    let mut plans = Vec::new();
    for root in target::existing_roots(cfg) {
        if let Some(dir) = open_root(&root) {
            plans.extend(projects(&dir, &root));
        }
    }
    plans
}

/// What `ship gc` cleans in a project: its target directory, and its
/// `build.build-dir` when that is another directory.
fn current_dirs(ctx: &Ctx, explicit: Option<&Path>) -> Result<Vec<Plan>, String> {
    let target = current_project(ctx, explicit);
    let build = match explicit {
        Some(_) => None,
        None => build_dir(ctx),
    };
    let Some(build) = build else {
        return Ok(vec![target?]);
    };
    // Only the build directory may be there: `ship check` leaves nothing
    // in the other.
    let mut plans: Vec<Plan> = target.into_iter().collect();
    if !plans.iter().any(|plan| plan.path == build.path) {
        plans.push(build);
    }
    Ok(plans)
}

/// The `build.build-dir` of the project `ship gc` was run in, when the
/// configuration names one that exists.
fn build_dir(ctx: &Ctx) -> Option<Plan> {
    let ws = crate::manifest::Workspace::load(&ctx.cwd, None).ok()?;
    let dir = crate::cmd::compile::configured_build_dir(&ctx.cfg, &ws.root_dir).ok()??;
    Plan::attach(&std::fs::canonicalize(dir).ok()?).ok()
}

/// The target directory of the project `ship gc` was run in.
fn current_project(ctx: &Ctx, explicit: Option<&Path>) -> Result<Plan, String> {
    let attach = |dir: &Path| {
        let dir = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Plan::attach(&dir).map_err(|e| format!("{}: {e}", dir.display()))
    };
    let env = std::env::var_os("CARGO_TARGET_DIR").filter(|dir| !dir.is_empty());
    if let Some(dir) = explicit.map(PathBuf::from).or(env.map(PathBuf::from)) {
        return attach(&ctx.cwd.join(dir));
    }
    // The directory ship made for this project: the one whose project is the
    // nearest directory at or above the current one.
    let cwd = std::fs::canonicalize(&ctx.cwd).unwrap_or_else(|_| ctx.cwd.clone());
    let depth = |plan: &Plan| plan.project.as_ref().map(|p| p.components().count());
    let best = all_projects(&ctx.cfg)
        .into_iter()
        .filter(|plan| {
            let project = plan.project.as_ref();
            project.is_some_and(|p| holds(p, &ctx.cwd) || holds(p, &cwd))
        })
        .max_by_key(depth);
    if let Some(plan) = best {
        return Ok(plan);
    }
    // Cargo's default: `target` in the workspace root.
    for dir in cwd.ancestors() {
        let target = dir.join("target");
        if dir.join("Cargo.toml").is_file() && target.is_dir() {
            return attach(&target);
        }
    }
    Err("no target directory found for the current directory \
         (use `--target-dir <dir>` or `--all`)"
        .into())
}

// ---------------------------------------------------------------------------
// `ship gc`
// ---------------------------------------------------------------------------

#[derive(Debug, Default, PartialEq)]
struct Args {
    all: bool,
    cache: bool,
    max_age: Option<Duration>,
    max_size: Option<u64>,
    target_dir: Option<PathBuf>,
    dry_run: bool,
    quiet: bool,
    /// Not in the help: how the automatic cleanup runs.
    background: bool,
    help: bool,
}

fn parse_args(args: &[OsString]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        let (name, inline) = match text.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (&*text, None),
        };
        let takes_value = matches!(name, "--max-age" | "--max-size" | "--target-dir");
        if inline.is_some() && !takes_value {
            return Err(format!("unexpected value for `{name}`"));
        }
        let mut value = || match &inline {
            Some(value) => Ok(OsString::from(value)),
            None => args
                .next()
                .cloned()
                .ok_or_else(|| format!("`{name}` needs a value")),
        };
        match name {
            "--all" => out.all = true,
            "--cache" => out.cache = true,
            "--dry-run" | "-n" => out.dry_run = true,
            "--quiet" | "-q" => out.quiet = true,
            "--background" => out.background = true,
            "--help" | "-h" => out.help = true,
            "--max-age" => {
                let value = value()?;
                let age = parse_duration(&value.to_string_lossy())
                    .ok_or_else(|| format!("invalid duration `{}`", value.display()))?;
                out.max_age = Some(age);
            }
            "--max-size" => {
                let value = value()?;
                let size = parse_size(&value.to_string_lossy())
                    .ok_or_else(|| format!("invalid size `{}`", value.display()))?;
                out.max_size = Some(size);
            }
            "--target-dir" => out.target_dir = Some(value()?.into()),
            _ => {
                return Err(format!(
                    "unexpected argument `{text}` (see `ship gc --help`)"
                ));
            }
        }
    }
    if out.all && out.target_dir.is_some() {
        return Err("`--all` and `--target-dir` cannot be used together".into());
    }
    if out.cache && (out.all || out.target_dir.is_some()) {
        return Err("`--cache` cannot be used with `--all` or `--target-dir`".into());
    }
    Ok(out)
}

/// A `[ship]` setting that must parse when it is set.
fn setting<T>(
    cfg: &Config,
    key: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>, String> {
    match cfg.ship_str(key) {
        None => Ok(None),
        Some(text) => match parse(&text) {
            Some(value) => Ok(Some(value)),
            None => Err(format!("invalid value `{text}` for `[ship] {key}`")),
        },
    }
}

/// A byte count for people: `1.4 GiB`.
fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// One line of report for a cleaned directory.
fn describe(dir: &Path, stats: &Stats, dry_run: bool) -> String {
    let (freed, removed) = if dry_run {
        ("would free", "would be removed")
    } else {
        ("freed", "removed")
    };
    let mut line = format!("{}: ", dir.display());
    match &stats.gone {
        Some(Gone::ProjectMissing(project)) => line.push_str(&format!(
            "{removed}, {} no longer exists; {freed} {}",
            project.display(),
            human(stats.freed)
        )),
        Some(Gone::Unused) => line.push_str(&format!(
            "{removed}, nothing in use; {freed} {}",
            human(stats.freed)
        )),
        None => line.push_str(&format!(
            "{freed} {}, {} in use",
            human(stats.freed),
            human(stats.kept)
        )),
    }
    if stats.errors > 0 {
        line.push_str(&format!(" ({} could not be removed)", stats.errors));
    }
    line
}

/// The `ship gc` subcommand.
pub fn main(ctx: &Ctx, args: &[OsString]) -> Result<ExitCode, String> {
    let args = parse_args(args)?;
    if args.help {
        print!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let quiet = args.quiet || args.background;
    let max_age = match args.max_age {
        Some(age) => age,
        None => setting(&ctx.cfg, "gc-max-age", parse_duration)?.unwrap_or(DEFAULT_MAX_AGE),
    };
    let max_size = match args.max_size {
        Some(size) => Some(size),
        None => setting(&ctx.cfg, "gc-max-size", parse_size)?,
    };
    if args.background {
        if !detach() {
            return Ok(ExitCode::FAILURE);
        }
        std::thread::sleep(BACKGROUND_DELAY);
    }
    let mut opts = Options::new(max_age, max_size);
    opts.dry_run = args.dry_run;

    // The caches: alone with `--cache`, after the projects with `--all`.
    let cfg = &ctx.cfg;
    let age = |key: &str| setting(cfg, key, parse_duration);
    let cache_opts = cache::Options {
        src_max_age: match args.max_age {
            Some(age) => age,
            None => age("gc-cache-src-max-age")?.unwrap_or(cache::DEFAULT_SRC_MAX_AGE),
        },
        max_age: match args.max_age {
            Some(age) => age,
            None => age("gc-cache-max-age")?.unwrap_or(cache::DEFAULT_MAX_AGE),
        },
        max_size: match args.max_size {
            // One limit with the projects: see `size_pass`.
            Some(_) if args.all => None,
            Some(size) => Some(size),
            None => setting(cfg, "gc-cache-max-size", parse_size)?,
        },
        dry_run: args.dry_run,
    };
    let cache_root = crate::config::cargo_home().map(|home| home.join("ship"));
    let mut caches = cache_root
        .filter(|_| args.all || args.cache)
        .and_then(|root| cache::Cache::open(&root, cache_opts));
    if let Some(caches) = &mut caches {
        caches.clean();
    }
    let report_caches = |caches: Option<cache::Cache>| {
        if let Some(caches) = caches
            && !quiet
        {
            let (root, stats) = caches.finish();
            println!("{}", describe(&root, &stats, args.dry_run));
        }
    };
    if args.cache {
        report_caches(caches);
        return Ok(ExitCode::SUCCESS);
    }

    let found = if args.all {
        all_projects(&ctx.cfg)
    } else {
        current_dirs(ctx, args.target_dir.as_deref())?
    };
    let mut plans = Vec::new();
    for mut plan in found {
        match plan.check() {
            Ok(()) => {
                plan.scan();
                plan.age_pass(&opts);
                plans.push(plan);
            }
            Err(msg) if args.all => {
                if !quiet {
                    eprintln!("ship: {msg}");
                }
            }
            Err(msg) => return Err(msg),
        }
    }
    let shared = caches.as_mut().filter(|_| args.max_size.is_some());
    let mut in_use = shared.as_ref().map_or(0, |caches| caches.size());
    let is_shared = shared.is_some();
    size_pass(&mut plans, shared, &opts);
    if is_shared {
        in_use = caches.as_ref().map_or(in_use, |caches| caches.size());
    }

    let mut total = Stats::default();
    let count = plans.len();
    for plan in plans {
        let dir = plan.path.clone();
        let stats = plan.finish(&opts);
        if !quiet && (!args.all || stats.removed > 0 || stats.errors > 0) {
            println!("{}", describe(&dir, &stats, opts.dry_run));
        }
        total.freed += stats.freed;
        total.kept += stats.kept;
        total.errors += stats.errors;
    }
    if args.all {
        report_caches(caches);
    }
    if args.all && !quiet {
        let freed = if opts.dry_run { "would free" } else { "freed" };
        println!(
            "{count} project{}: {freed} {}, {} in use",
            if count == 1 { "" } else { "s" },
            human(total.freed),
            human(total.kept)
        );
    }
    if let Some(max) = opts.max_size
        && total.kept + in_use > max
        && !quiet
    {
        println!(
            "still over {}: the rest was used within the last hour",
            human(max)
        );
    }
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// For `ship clean`
// ---------------------------------------------------------------------------

/// What a removal came to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Removed {
    /// The files (and links) removed, or that would be.
    pub files: u64,
    /// Their sizes, added up.
    pub bytes: u64,
    /// What could not be removed.
    pub errors: u64,
}

/// A target directory held open for `ship clean`: one that passed the
/// checks `ship gc` makes of a directory before it removes anything in it,
/// and in which everything is reached from the open directory, through no
/// symbolic link and no mount point.
pub(crate) struct Held(Plan);

impl Held {
    /// Opens the target directory `path`; `None` when there is none. An
    /// error when it is there and does not look like a target directory
    /// (see [`self`]).
    pub(crate) fn open(path: &Path) -> Result<Option<Held>, String> {
        let real = match std::fs::canonicalize(path) {
            Ok(real) => real,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let plan = Plan::attach(&real).map_err(|e| format!("{}: {e}", real.display()))?;
        plan.check()?;
        Ok(Some(Held(plan)))
    }

    /// The directory `ship` made under a target root for the project at
    /// `project` (its workspace root); `None` when it made none.
    pub(crate) fn of_project(cfg: &Config, project: &Path) -> Result<Option<Held>, String> {
        let canonical = std::fs::canonicalize(project);
        let real = canonical.as_deref().unwrap_or(project);
        let found = all_projects(cfg).into_iter().find(|plan| {
            plan.project
                .as_deref()
                .is_some_and(|p| p == project || p == real)
        });
        match found {
            Some(plan) => {
                plan.check()?;
                Ok(Some(Held(plan)))
            }
            None => Ok(None),
        }
    }

    /// The path of the directory, to tell people.
    pub(crate) fn path(&self) -> &Path {
        &self.0.path
    }

    /// The names in the directory `rel` (relative, with `/` between
    /// components; empty for the target directory itself), each with
    /// whether it is a directory. Nothing when `rel` is not a directory.
    pub(crate) fn entries(&self, rel: &[u8]) -> Vec<(Vec<u8>, bool)> {
        let listing = if rel.is_empty() {
            list(&self.0.dir)
        } else {
            self.0.dir.open_dir(rel).and_then(|dir| list(&dir))
        };
        let mut entries: Vec<(Vec<u8>, bool)> = listing
            .unwrap_or_default()
            .into_iter()
            .map(|(name, meta)| (name, meta.is_dir()))
            .collect();
        entries.sort();
        entries
    }

    /// Removes `rel`, a file or a directory and everything in it; with
    /// `dry_run` only counts. `seen` is told the path of everything that
    /// goes, files before the directory they are in.
    pub(crate) fn remove(&self, rel: &[u8], dry_run: bool, seen: &mut dyn FnMut(&Path)) -> Removed {
        let mut out = Removed::default();
        if rel.is_empty() {
            return out;
        }
        let path = self.0.path.join(rel_path(rel));
        let done = with_parent(&self.0.dir, rel, |parent, name| {
            remove_counting(parent, name, self.0.dev, dry_run, &path, seen, &mut out);
        });
        if let Err(e) = done
            && !not_found(&e)
        {
            out.errors += 1;
        }
        out
    }

    /// Removes the directory itself with everything in it. The file named
    /// `last` (a lock that `guard` holds) goes last, once `guard` is
    /// dropped.
    pub(crate) fn remove_all<G>(
        self,
        last: &str,
        guard: G,
        dry_run: bool,
        seen: &mut dyn FnMut(&Path),
    ) -> Removed {
        let mut out = Removed::default();
        let plan = self.0;
        for (name, _) in list(&plan.dir).unwrap_or_default() {
            if name != last.as_bytes() {
                let path = plan.path.join(os_name(&name));
                remove_counting(&plan.dir, &name, plan.dev, dry_run, &path, seen, &mut out);
            }
        }
        drop(guard);
        let path = plan.path.join(last);
        remove_counting(
            &plan.dir,
            last.as_bytes(),
            plan.dev,
            dry_run,
            &path,
            seen,
            &mut out,
        );
        seen(&plan.path);
        if !dry_run {
            // Only the directory that was held: another one put there since
            // is not empty, or not this one.
            let same = plan
                .parent
                .symlink_metadata(&plan.name[..])
                .is_ok_and(|meta| {
                    meta.is_dir() && meta.device() == plan.dev && meta.inode() == plan.inode
                });
            if !same || plan.parent.remove_dir(&plan.name[..]).is_err() {
                out.errors += 1;
            }
        }
        out
    }
}

/// A relative path of `/`-separated components as a path of the platform.
fn rel_path(rel: &[u8]) -> PathBuf {
    rel.split(|&b| b == b'/').map(os_name).collect()
}

/// [`remove_tree`] that counts: removes `name` (at `path`, for `seen`) from
/// the open directory `parent`, or with `dry_run` only looks. A directory
/// on another device than `dev` is left alone and counted as an error.
fn remove_counting(
    parent: &Dir,
    name: &[u8],
    dev: u64,
    dry_run: bool,
    path: &Path,
    seen: &mut dyn FnMut(&Path),
    out: &mut Removed,
) {
    let meta = match parent.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(e) => {
            out.errors += u64::from(!not_found(&e));
            return;
        }
    };
    if !meta.is_dir() {
        let gone = dry_run
            || match parent.remove_file(name) {
                Ok(()) => true,
                Err(e) if not_found(&e) => return,
                // A link to a directory is a directory to some systems.
                Err(_) => parent.remove_dir(name).is_ok(),
            };
        if gone {
            seen(path);
            out.files += 1;
            out.bytes += meta.len();
        } else {
            out.errors += 1;
        }
        return;
    }
    if meta.device() != dev {
        out.errors += 1;
        return;
    }
    // Not a directory anymore, or a link now: the open fails, nothing is
    // followed.
    let dir = match parent.open_dir(name) {
        Ok(dir) => dir,
        Err(e) => {
            out.errors += u64::from(!not_found(&e));
            return;
        }
    };
    match list(&dir) {
        Ok(entries) => {
            for (child, _) in entries {
                let child_path = path.join(os_name(&child));
                remove_counting(&dir, &child, dev, dry_run, &child_path, seen, out);
            }
        }
        Err(e) => out.errors += u64::from(!not_found(&e)),
    }
    drop(dir);
    seen(path);
    if !dry_run
        && let Err(e) = parent.remove_dir(name)
        && !not_found(&e)
    {
        out.errors += 1;
    }
}

// ---------------------------------------------------------------------------
// Automatic cleanup
// ---------------------------------------------------------------------------

/// Whether a cleanup that last started at `stamp` is due again.
fn is_due(stamp: Option<SystemTime>, now: SystemTime, interval: Duration) -> bool {
    match stamp {
        None => true,
        Some(stamp) => match now.duration_since(stamp) {
            Ok(age) => age >= interval,
            // A stamp from the future: wait at most one interval for it.
            Err(e) => e.duration() > interval,
        },
    }
}

/// Starts a background cleanup when one is due. The cleanup only covers
/// the target root, whatever target directory this command uses. Never
/// fails: a build goes on without its cleanup.
pub fn auto(ctx: &Ctx) {
    if ctx.cfg.ship_bool("gc") == Some(false) {
        return;
    }
    let interval = ctx
        .cfg
        .ship_duration("gc-interval")
        .unwrap_or(DEFAULT_INTERVAL);
    let now = SystemTime::now();
    let root = target::root(&ctx.cfg);
    let fallback = target::fallback_root(&root);
    for root in std::iter::once(root).chain(fallback) {
        // The usual case is this one `stat`, and done.
        let stamp = std::fs::symlink_metadata(root.join(STAMP_FILE));
        let last = stamp.and_then(|meta| meta.modified()).ok();
        if !is_due(last, now, interval) {
            return;
        }
        // No root, or not one to trust: nothing to clean there.
        if target::check_dir(&root).is_err() {
            continue;
        }
        let Some(dir) = open_root(&root) else {
            continue;
        };
        // Stamp first: the ships started while the helper runs find it done.
        // Without a stamp, no helper (a read-only root cannot be cleaned).
        if touch(&dir) {
            // Best effort: a build never fails because of the cleanup.
            let _ = spawn_helper(ctx);
        }
        return;
    }
}

/// Creates the stamp file of the open target root, or sets its modification
/// time to now. Only a regular file in the root itself will do.
fn touch(root: &Dir) -> bool {
    let is_file = toctou::check::is_file();
    let options = OpenOptions::new().write(true).create(true).check(&is_file);
    let Ok(stamp) = root.open_with(STAMP_FILE, &options) else {
        return false;
    };
    let now = oscall::fs::FileTimes::new().modified(timestamp(SystemTime::now()));
    oscall::fs::set_handle_times(&stamp, now).is_ok()
}

/// Runs `ship gc --all --background`, which detaches itself (see
/// [`detach`]).
fn spawn_helper(ctx: &Ctx) -> std::io::Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["gc", "--all", "--background"])
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | IDLE_PRIORITY_CLASS);
    }
    let child = cmd.spawn()?;
    // On unix what was started forks and exits at once, leaving the helper
    // nobody's child: wait for that, or it is a zombie for as long as this
    // process runs (and of the program `ship run` becomes).
    #[cfg(unix)]
    {
        let mut child = child;
        child.wait()?;
    }
    #[cfg(not(unix))]
    drop(child);
    Ok(())
}

/// Makes this process a background helper: on unix, a process of its own
/// session (no terminal, no Ctrl-C) that its parent does not wait for; and
/// one that only uses the CPU and the disk when nothing else wants them.
/// Returns false when that cannot be done.
fn detach() -> bool {
    #[cfg(unix)]
    {
        use oscall::process::unix::{Fork, create_session, fork};
        // SAFETY: ship has started no thread, and the child goes on to run
        // ordinary code of this program, as the parent would have.
        match unsafe { fork() } {
            Ok(Fork::Parent(_)) => std::process::exit(0),
            Ok(Fork::Child) => {
                let _ = create_session();
            }
            Err(_) => return false,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = oscall::thread::linux::set_nice(19);
        // MISSING IN OSCALL: an I/O priority call. This is
        // ioprio_set(IOPRIO_WHO_PROCESS, self, IOPRIO_CLASS_IDLE) through
        // oscall's raw layer.
        const IOPRIO_WHO_PROCESS: usize = 1;
        const IOPRIO_CLASS_IDLE: usize = 3;
        const IOPRIO_CLASS_SHIFT: usize = 13;
        // SAFETY: the call takes integers only and changes nothing but the
        // I/O priority of this process.
        let _ = unsafe {
            oscall::raw::linux::syscall!(
                IOPRIO_SET,
                IOPRIO_WHO_PROCESS,
                0usize,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT
            )
        };
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // MISSING IN OSCALL: a process priority call outside Linux
        // (`oscall::thread::linux::set_nice` is Linux only), so this one is
        // libc's setpriority(PRIO_PROCESS, self, 19).
        // SAFETY: the call takes integers only.
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS as _, 0, 19);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, FileTimes};
    use std::sync::atomic::{AtomicU32, Ordering};

    const DAY: Duration = Duration::from_secs(86400);

    /// A directory of its own under the system temporary directory, removed
    /// when dropped.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Tmp {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "shiprust-gc-test-{}-{}-{name}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Tmp(fs::canonicalize(dir).unwrap())
        }

        /// A fake target directory in it.
        fn target(&self) -> PathBuf {
            let dir = self.0.join("target");
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("CACHEDIR.TAG"), CACHEDIR_SIGNATURE).unwrap();
            dir
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn days_ago(days: u64) -> SystemTime {
        SystemTime::now() - DAY * days as u32
    }

    /// Makes a 1000 byte file last used `age` days ago.
    fn file(path: &Path, age: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, [0u8; 1000]).unwrap();
        set_age(path, age);
    }

    fn set_age(path: &Path, age: u64) {
        let time = days_ago(age);
        let times = FileTimes::new().set_accessed(time).set_modified(time);
        let f = File::options().write(true).open(path).unwrap();
        f.set_times(times).unwrap();
    }

    /// Sets the times of a directory (not possible everywhere).
    #[cfg(unix)]
    fn set_dir_age(path: &Path, age: u64) {
        let time = days_ago(age);
        let times = FileTimes::new().set_accessed(time).set_modified(time);
        File::open(path).unwrap().set_times(times).unwrap();
    }

    fn mark(dir: &Path, project: &Path) {
        let mut bytes = project.as_os_str().as_encoded_bytes().to_vec();
        bytes.push(b'\n');
        fs::write(dir.join(target::MARKER), bytes).unwrap();
    }

    fn week() -> Options {
        Options::new(7 * DAY, None)
    }

    fn check(dir: &Path) -> Result<(), String> {
        Plan::attach(dir).map_err(|e| e.to_string())?.check()
    }

    #[test]
    fn new_layout_units_go_as_a_whole() {
        let tmp = Tmp::new("new");
        let t = tmp.target();
        let build = t.join("debug/build");
        // Used: one file of it is recent.
        file(&build.join("a/1111111111111111/fingerprint/lib-a"), 1);
        file(&build.join("a/1111111111111111/out/liba.rlib"), 30);
        // Not used.
        file(&build.join("a/2222222222222222/fingerprint/lib-a"), 30);
        file(&build.join("a/2222222222222222/out/liba.rlib"), 30);
        file(&build.join("b/3333333333333333/out/b"), 30);
        file(&t.join("debug/incremental/a-xyz/s-1/dep-graph.bin"), 30);
        file(&t.join("debug/incremental/a-xyz/s-1.lock"), 2);
        file(&t.join("debug/incremental/b-xyz/s-1/dep-graph.bin"), 30);
        // Loose files are on their own.
        file(&t.join("debug/b"), 30);
        file(&t.join("debug/b.d"), 1);
        file(&t.join("debug/.cargo-lock"), 30);
        file(&t.join("release/examples/old"), 30);

        let stats = clean(&t, &week());
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.removed, 5);
        assert_eq!(stats.gone, None);
        assert!(build.join("a/1111111111111111/out/liba.rlib").exists());
        assert!(!build.join("a/2222222222222222").exists());
        assert!(!build.join("b").exists(), "empty directories are removed");
        assert!(t.join("debug/incremental/a-xyz/s-1/dep-graph.bin").exists());
        assert!(!t.join("debug/incremental/b-xyz").exists());
        assert!(!t.join("debug/b").exists());
        assert!(t.join("debug/b.d").exists());
        assert!(t.join("debug/.cargo-lock").exists());
        assert!(!t.join("release").exists());
        assert!(t.join("CACHEDIR.TAG").exists());
        // A second run finds nothing more.
        let again = clean(&t, &week());
        assert_eq!((again.removed, again.freed), (0, 0));
        assert_eq!(again.kept, stats.kept);
    }

    #[test]
    fn old_layout_units_are_grouped_by_hash() {
        let tmp = Tmp::new("old");
        let t = tmp.target();
        let d = t.join("debug");
        let (used, unused) = ("0123456789abcdef", "fedcba9876543210");
        // Only the fingerprint of the used unit was read lately.
        file(&d.join(format!(".fingerprint/a-{used}/lib-a")), 1);
        file(&d.join(format!("deps/liba-{used}.rlib")), 30);
        file(&d.join(format!("deps/liba-{used}.rmeta")), 30);
        file(&d.join(format!("deps/a-{used}.d")), 30);
        file(&d.join(format!("build/a-{used}/out/gen.rs")), 30);
        file(&d.join(format!(".fingerprint/a-{unused}/lib-a")), 30);
        file(&d.join(format!("deps/liba-{unused}.rlib")), 30);
        file(&d.join(format!("deps/a-{unused}.d")), 30);
        file(&d.join(format!("build/a-{unused}/out/gen.rs")), 30);
        file(&d.join(format!("examples/ex-{unused}")), 30);
        // No hash: on its own.
        file(&d.join("deps/stray.o"), 30);
        file(&d.join("deps/recent.o"), 1);

        let stats = clean(&t, &week());
        assert_eq!(stats.errors, 0);
        assert_eq!(stats.removed, 2, "one unit and one stray file");
        for kept in [
            format!(".fingerprint/a-{used}/lib-a"),
            format!("deps/liba-{used}.rlib"),
            format!("deps/liba-{used}.rmeta"),
            format!("deps/a-{used}.d"),
            format!("build/a-{used}/out/gen.rs"),
            "deps/recent.o".to_string(),
        ] {
            assert!(d.join(&kept).exists(), "{kept} should be kept");
        }
        for gone in [
            format!(".fingerprint/a-{unused}"),
            format!("deps/liba-{unused}.rlib"),
            format!("deps/a-{unused}.d"),
            format!("build/a-{unused}"),
            "examples".to_string(),
            "deps/stray.o".to_string(),
        ] {
            assert!(!d.join(&gone).exists(), "{gone} should be gone");
        }
    }

    #[test]
    fn doc_is_one_unit() {
        let tmp = Tmp::new("doc");
        let t = tmp.target();
        file(&t.join("doc/a/index.html"), 30);
        file(&t.join("doc/static.files/main.js"), 1);
        file(&t.join("x86_64-unknown-linux-gnu/doc/a/index.html"), 30);
        clean(&t, &week());
        assert!(t.join("doc/a/index.html").exists());
        assert!(!t.join("x86_64-unknown-linux-gnu").exists());
    }

    #[test]
    fn dry_run_removes_nothing() {
        let tmp = Tmp::new("dry");
        let t = tmp.target();
        file(&t.join("debug/build/a/1111111111111111/out/a"), 30);
        file(&t.join("debug/old"), 30);
        file(&t.join("debug/new"), 1);
        let mut opts = week();
        opts.dry_run = true;
        let dry = clean(&t, &opts);
        assert_eq!(dry.removed, 2);
        assert!(dry.freed > 0);
        assert!(t.join("debug/build/a/1111111111111111/out/a").exists());
        assert!(t.join("debug/old").exists());
        let real = clean(&t, &week());
        assert_eq!(real, dry);
        assert!(!t.join("debug/old").exists());
    }

    #[test]
    fn size_pass_removes_the_oldest_first() {
        let tmp = Tmp::new("size");
        let t = tmp.target();
        // Used just now: stays whatever the limit.
        file(&t.join("debug/build/x/1111111111111111/out/x"), 0);
        let before = clean(&t, &week()).kept;
        for (name, age) in [("a", 5), ("b", 3), ("c", 4), ("d", 2)] {
            file(&t.join("debug").join(name), age);
        }
        let total = clean(&t, &week()).kept;
        // What one of the four files takes, however the platform counts it
        // (allocated blocks on unix, length on Windows).
        let one = (total - before) / 4;
        assert!(one > 0);

        // Room for all but two.
        let stats = clean(&t, &Options::new(7 * DAY, Some(total - one - 1)));
        assert_eq!(stats.removed, 2);
        assert!(!t.join("debug/a").exists());
        assert!(!t.join("debug/c").exists());
        assert!(t.join("debug/b").exists());
        assert!(t.join("debug/d").exists());

        let stats = clean(&t, &Options::new(7 * DAY, Some(0)));
        assert_eq!(stats.removed, 2);
        assert!(t.join("debug/build/x/1111111111111111/out/x").exists());
        assert!(stats.kept > 0);
    }

    #[test]
    fn size_limit_is_shared_between_projects() {
        let tmp = Tmp::new("shared");
        let mut plans = Vec::new();
        for (name, age) in [("p1", 5), ("p2", 3)] {
            let dir = tmp.0.join(name);
            fs::create_dir(&dir).unwrap();
            file(&dir.join("debug/artifact"), age);
            let mut plan = Plan::attach(&dir).unwrap();
            plan.scan();
            plans.push(plan);
        }
        let total: u64 = plans.iter().map(Plan::size).sum();
        let opts = Options::new(7 * DAY, Some(total - 1));
        size_pass(&mut plans, None, &opts);
        assert!(!tmp.0.join("p1/debug").exists());
        assert!(tmp.0.join("p2/debug/artifact").exists());
    }

    #[test]
    fn size_limit_is_shared_with_the_caches() {
        let tmp = Tmp::new("shared-caches");
        let project = tmp.0.join("p");
        file(&project.join("debug/old"), 5);
        file(&project.join("debug/new"), 1);
        let root = tmp.0.join("ship");
        let crates = root.join("registry/crates.io/crates");
        file(&crates.join("old-1.0.0.crate"), 6);
        file(&crates.join("new-1.0.0.crate"), 2);
        let limits = cache::Options {
            src_max_age: 30 * DAY,
            max_age: 90 * DAY,
            max_size: None,
            dry_run: false,
        };
        let mut caches = cache::Cache::open(&root, limits).unwrap();
        caches.clean();
        let mut plan = Plan::attach(&project).unwrap();
        plan.scan();
        let mut plans = vec![plan];
        // Two of the four must go: the oldest of each.
        let total = plans[0].size() + caches.size();
        let opts = Options::new(7 * DAY, Some(total / 2));
        size_pass(&mut plans, Some(&mut caches), &opts);
        assert!(!crates.join("old-1.0.0.crate").exists());
        assert!(!project.join("debug/old").exists());
        assert!(crates.join("new-1.0.0.crate").exists());
        assert!(project.join("debug/new").exists());
        let (_, stats) = caches.finish();
        assert_eq!((stats.removed, stats.errors), (1, 0));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let tmp = Tmp::new("symlink");
        let t = tmp.target();
        let outside = tmp.0.join("outside");
        file(&outside.join("precious"), 30);
        file(&t.join("debug/incremental/a-1/s/x.o"), 30);
        file(&t.join("debug/build/a/1111111111111111/out/a"), 30);
        use std::os::unix::fs::symlink as link;
        link(&outside, t.join("debug/incremental/a-1/link")).unwrap();
        link(&outside, t.join("debug/build/a/1111111111111111/link")).unwrap();
        link(&outside, t.join("debug/build/link")).unwrap();
        link(&outside, t.join("debug/dirlink")).unwrap();
        link(outside.join("precious"), t.join("debug/filelink")).unwrap();
        link(&outside, t.join("incremental")).unwrap();
        link("../../outside", t.join("debug/relative")).unwrap();

        let stats = clean(&t, &Options::new(Duration::ZERO, None));
        assert_eq!(stats.errors, 0);
        assert!(outside.join("precious").exists());
        assert!(!t.join("debug").exists(), "the links themselves go");
        assert!(!t.join("incremental").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_a_target_dir() {
        let tmp = Tmp::new("linked");
        let t = tmp.target();
        file(&t.join("debug/old"), 30);
        let link = tmp.0.join("link");
        std::os::unix::fs::symlink(&t, &link).unwrap();
        assert!(Plan::attach(&link).is_err());
        assert_eq!(clean(&link, &week()).errors, 1);
        assert!(t.join("debug/old").exists());
    }

    #[cfg(unix)]
    #[test]
    fn unused_project_dir_is_removed() {
        let tmp = Tmp::new("unused");
        let project = tmp.0.join("project");
        fs::create_dir(&project).unwrap();
        let dir = tmp.0.join("root/project-dir");
        file(&dir.join("debug/build/a/1111111111111111/out/a"), 30);
        file(&dir.join("debug/.cargo-lock"), 30);
        file(&dir.join(".rustc_info.json"), 30);
        mark(&dir, &project);

        // The project file is recent: the directory was just made.
        set_dir_age(&dir, 30);
        let stats = clean(&dir, &week());
        assert_eq!(stats.gone, None);
        assert!(dir.join(target::MARKER).exists());
        assert!(dir.join("debug/.cargo-lock").exists());
        assert!(!dir.join("debug/build").exists());

        // All old, but the directory itself changed lately.
        set_age(&dir.join(target::MARKER), 30);
        fs::create_dir(dir.join("release")).unwrap();
        fs::remove_dir(dir.join("release")).unwrap();
        let stats = clean(&dir, &week());
        assert_eq!(stats.gone, None);

        set_dir_age(&dir, 30);
        let stats = clean(&dir, &week());
        assert_eq!(stats.gone, Some(Gone::Unused));
        assert_eq!(stats.kept, 0);
        assert!(!dir.exists());
        assert!(project.exists());
    }

    #[test]
    fn project_dir_of_a_missing_project_is_removed() {
        let tmp = Tmp::new("missing");
        let project = tmp.0.join("project");
        let dir = tmp.0.join("root/project-dir");
        file(&dir.join("debug/recent"), 0);
        mark(&dir, &project);

        // Not while the project is there.
        fs::create_dir(&project).unwrap();
        assert_eq!(clean(&dir, &week()).gone, None);
        assert!(dir.join("debug/recent").exists());

        fs::remove_dir(&project).unwrap();
        let mut opts = week();
        opts.dry_run = true;
        let dry = clean(&dir, &opts);
        assert_eq!(dry.gone, Some(Gone::ProjectMissing(project.clone())));
        assert!(dir.join("debug/recent").exists());

        let stats = clean(&dir, &week());
        assert_eq!(stats, dry);
        assert!(stats.freed > 0);
        assert_eq!(stats.kept, 0);
        assert!(!dir.exists());
        assert!(tmp.0.join("root").exists());
    }

    #[test]
    fn a_relative_project_file_is_not_trusted() {
        let tmp = Tmp::new("relative");
        let dir = tmp.0.join("dir");
        file(&dir.join("debug/recent"), 0);
        fs::write(dir.join(target::MARKER), "no/such/project\n").unwrap();
        assert_eq!(Plan::attach(&dir).unwrap().project, None);
        assert_eq!(clean(&dir, &week()).gone, None);
        assert!(dir.join("debug/recent").exists());
        assert!(check(&dir).is_err());
    }

    #[test]
    fn refuses_what_is_not_a_target_dir() {
        let tmp = Tmp::new("refuse");
        let plain = tmp.0.join("plain");
        fs::create_dir(&plain).unwrap();
        assert!(check(&plain).is_err());
        assert!(check(&tmp.0.join("missing")).is_err());
        assert!(check(Path::new("relative")).is_err());

        let t = tmp.target();
        assert_eq!(check(&t), Ok(()));
        fs::write(t.join("Cargo.toml"), "").unwrap();
        assert!(check(&t).is_err());
        fs::remove_file(t.join("Cargo.toml")).unwrap();
        fs::write(t.join("CACHEDIR.TAG"), "something else").unwrap();
        assert!(check(&t).is_err());
        fs::write(t.join(".rustc_info.json"), "{}").unwrap();
        assert_eq!(check(&t), Ok(()));

        // A project directory needs nothing else.
        let dir = tmp.0.join("project-dir");
        fs::create_dir(&dir).unwrap();
        mark(&dir, &tmp.0);
        assert_eq!(check(&dir), Ok(()));
    }

    #[test]
    fn important_directories() {
        let home = Path::new("/home/me");
        assert!(holds(Path::new("/"), home));
        assert!(holds(Path::new("/home"), home));
        assert!(holds(home, home));
        assert!(!holds(Path::new("/home/me/project/target"), home));
        assert!(!holds(Path::new("/home/meme"), home));
        assert!(!holds(Path::new("/tmp/ship"), home));
        let top = std::env::temp_dir();
        assert!(too_important(top.ancestors().last().unwrap()));
    }

    #[test]
    fn roots_and_their_projects() {
        let tmp = Tmp::new("root");
        assert!(open_root(&tmp.0.join("missing")).is_none());
        assert!(open_root(Path::new("relative")).is_none());
        let root = tmp.0.join("root");
        fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            let link = tmp.0.join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert!(open_root(&link).is_none());
        }

        // Only real directories with a project file are project directories.
        fs::create_dir(root.join("no-project-file")).unwrap();
        fs::write(root.join("a-file"), "").unwrap();
        let project = root.join("project");
        fs::create_dir(&project).unwrap();
        mark(&project, &tmp.0);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&project, root.join("link")).unwrap();
        let dir = open_root(&root).unwrap();
        let found = projects(&dir, &root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, project);
        assert_eq!(found[0].project.as_deref(), Some(&*tmp.0));
    }

    #[test]
    fn unit_hashes() {
        let hash = |name: &'static str| unit_hash(name.as_bytes());
        assert_eq!(
            hash("libfoo-0123456789abcdef.rlib"),
            Some("0123456789abcdef")
        );
        assert_eq!(hash("foo-bar-0123456789abcdef"), Some("0123456789abcdef"));
        assert_eq!(
            hash("foo-0123456789abcdef.long-type-1.txt"),
            Some("0123456789abcdef")
        );
        assert_eq!(hash("foo"), None);
        assert_eq!(hash("0123456789abcdef"), None);
        assert_eq!(hash("foo-0123456789abcde"), None);
        assert_eq!(hash("foo-0123456789abcdef0"), None);
        assert_eq!(hash("foo-0123456789ABCDEF"), None);
        assert_eq!(hash("a-322jkg8n8df0w"), None);
    }

    #[test]
    fn bookkeeping_names() {
        for name in [
            ".ship-project",
            ".ship-gc-stamp",
            ".cargo-lock",
            ".cargo-build-lock",
            ".rustc_info.json",
            ".rustdoc_fingerprint.json",
            "CACHEDIR.TAG",
        ] {
            assert!(is_bookkeeping(name.as_bytes()), "{name}");
        }
        assert!(!is_bookkeeping(b"b.d"));
        assert!(!is_bookkeeping(b".fingerprint"));
    }

    #[test]
    fn relative_paths() {
        assert_eq!(join(b"", b"a"), b"a");
        assert_eq!(join(b"a/b", b"c"), b"a/b/c");
        assert_eq!(split(b"a/b/c"), (&b"a/b"[..], &b"c"[..]));
        assert_eq!(split(b"c"), (&b""[..], &b"c"[..]));
    }

    #[test]
    fn arguments() {
        let os = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(parse_args(&[]), Ok(Args::default()));
        assert_eq!(
            parse_args(&os(&[
                "--all",
                "-q",
                "--max-age",
                "12h",
                "--max-size=2G",
                "-n"
            ])),
            Ok(Args {
                all: true,
                quiet: true,
                dry_run: true,
                max_age: Some(Duration::from_secs(43200)),
                max_size: Some(2 << 30),
                ..Args::default()
            })
        );
        assert_eq!(
            parse_args(&os(&["--target-dir", "x"])).unwrap().target_dir,
            Some(PathBuf::from("x"))
        );
        assert!(parse_args(&os(&["-h"])).unwrap().help);
        assert!(parse_args(&os(&["--background"])).unwrap().background);
        assert!(parse_args(&os(&["--max-age"])).is_err());
        assert!(parse_args(&os(&["--max-age", "soon"])).is_err());
        assert!(parse_args(&os(&["--max-size", "big"])).is_err());
        assert!(parse_args(&os(&["--all=yes"])).is_err());
        assert!(parse_args(&os(&["--all", "--target-dir", "x"])).is_err());
        assert!(parse_args(&os(&["extra"])).is_err());
    }

    #[test]
    fn sizes_for_people() {
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1024), "1.0 KiB");
        assert_eq!(human(1536 << 20), "1.5 GiB");
        assert_eq!(human(1024 * 1024 - 1), "1.0 MiB");
        assert_eq!(human(3 << 40), "3.0 TiB");
        assert_eq!(human(3000 << 40), "3000.0 TiB");
    }

    #[test]
    fn due() {
        let now = SystemTime::now();
        assert!(is_due(None, now, DAY));
        assert!(is_due(Some(now - 2 * DAY), now, DAY));
        assert!(!is_due(Some(now - DAY / 2), now, DAY));
        assert!(!is_due(Some(now + DAY / 2), now, DAY));
        assert!(is_due(Some(now + 2 * DAY), now, DAY));
    }

    #[test]
    fn touching_the_stamp() {
        let tmp = Tmp::new("stamp");
        let root = open_root(&tmp.0).unwrap();
        let stamp = tmp.0.join(STAMP_FILE);
        assert!(touch(&root));
        set_age(&stamp, 3);
        let old = fs::metadata(&stamp).unwrap().modified().unwrap();
        assert!(is_due(Some(old), SystemTime::now(), DAY));
        assert!(touch(&root));
        let new = fs::metadata(&stamp).unwrap().modified().unwrap();
        assert!(!is_due(Some(new), SystemTime::now(), DAY));

        // Something else by that name is not written through.
        fs::remove_file(&stamp).unwrap();
        fs::create_dir(&stamp).unwrap();
        assert!(!touch(&root));
        #[cfg(unix)]
        {
            fs::remove_dir(&stamp).unwrap();
            let elsewhere = tmp.0.join("elsewhere");
            fs::write(&elsewhere, "").unwrap();
            set_age(&elsewhere, 3);
            std::os::unix::fs::symlink(&elsewhere, &stamp).unwrap();
            assert!(!touch(&root));
            let untouched = fs::metadata(&elsewhere).unwrap().modified().unwrap();
            assert!(is_due(Some(untouched), SystemTime::now(), DAY));
        }
    }
}
