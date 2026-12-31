//! Cleans `ship`'s own caches: what it downloaded from the registry and
//! from git repositories, under `$CARGO_HOME/ship`.
//!
//! ```text
//! registry/<registry>/crates/<name>-<version>.crate   a download
//! registry/<registry>/index/..., summaries/...        downloads, file by file
//! registry/<registry>/src/<name>-<version>/           unpacked sources
//! git/db/<name>-<hash>/                               a download (a repository)
//! git/checkouts/<name>-<hash>/<commit>/               unpacked sources
//! ```
//!
//! As cargo does with its own caches, unpacked sources go when they were
//! not used for a month (`[ship] gc-cache-src-max-age`) and downloads for
//! three (`gc-cache-max-age`): sources can be unpacked again from the
//! download without the network. `gc-cache-max-size` then removes the
//! least recently used entries, unpacked sources first, until everything
//! is under that size.
//!
//! "Last used" is the newest access or modification time of any file of
//! the entry, its marker (`.ship-ok`, `<commit>.ok`) included. `ship`
//! sets the time of the marker to now when it uses unpacked sources whose
//! marker is more than a day old, so this does not depend on the file
//! system keeping access times (`noatime`).
//!
//! Removing an entry must only ever cost time:
//!
//! - An entry whose lock another `ship` holds (`locks/<crate>.lock`,
//!   `db/<repository>.lock`: it is downloading or unpacking it) is left
//!   alone, and the lock is held while the entry is removed.
//! - The marker that makes unpacked sources usable is removed first, so
//!   that nobody starts to use what is going away.
//! - Nothing used within the last hour is removed, whatever the ages and
//!   the size asked for: a build may be reading it.
//! - Everything is reached from the open cache directory, never through a
//!   symbolic link nor across a mount point. Lock files are kept.

use super::{
    Measure, STRICT, Stats, last_used, list, measure_tree, not_found, remove_tree, timestamp,
    too_important,
};
use oscall::time::Timestamp;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};
use toctou::Dir;

/// Unpacked sources not used for this long are removed.
pub(super) const DEFAULT_SRC_MAX_AGE: Duration = Duration::from_secs(30 * 86400);
/// Downloads not used for this long are removed.
pub(super) const DEFAULT_MAX_AGE: Duration = Duration::from_secs(90 * 86400);
/// Nothing used more recently than this is removed.
const MIN_AGE: Duration = Duration::from_secs(3600);

/// What to remove from the caches.
#[derive(Debug, Clone)]
pub(super) struct Options {
    /// How long unpacked sources are kept unused.
    pub src_max_age: Duration,
    /// How long downloads are kept unused.
    pub max_age: Duration,
    /// Then remove the least recently used until under this.
    pub max_size: Option<u64>,
    /// Remove nothing, only count.
    pub dry_run: bool,
}

/// One thing of the cache that is removed whole.
struct Entry {
    /// The open directory it is in.
    parent: Rc<Dir>,
    /// Its name there: a file or a directory.
    name: Vec<u8>,
    /// Unpacked sources, as opposed to a download.
    unpacked: bool,
    /// The file that makes it usable, to remove first: next to it, or
    /// inside it.
    mark: Option<Mark>,
    /// The lock of whoever makes or changes it.
    lock: Option<PathBuf>,
    size: u64,
    newest: Option<Timestamp>,
    pinned: bool,
    removed: bool,
}

/// Where the marker of an entry is.
enum Mark {
    /// A file of the entry's directory.
    Inside(&'static str),
    /// A file next to the entry.
    Beside(Vec<u8>),
}

/// The caches, opened and listed.
pub(super) struct Cache {
    root: PathBuf,
    opts: Options,
    /// Nothing used since this is removed.
    floor: Timestamp,
    stats: Stats,
    dev: u64,
    entries: Vec<Entry>,
    /// What is neither an entry nor in one (lock files, configuration).
    other: u64,
    errors: u64,
}

fn text(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

impl Cache {
    /// The directory `name` of `dir`, when it is one.
    fn sub(&mut self, dir: &Dir, name: &str) -> Option<Rc<Dir>> {
        match dir.open_dir(name) {
            Ok(dir) => Some(Rc::new(dir)),
            Err(e) => {
                self.errors += u64::from(!not_found(&e));
                None
            }
        }
    }

    fn entries_of(&mut self, dir: &Dir) -> Vec<(Vec<u8>, oscall::fs::Metadata)> {
        list(dir).unwrap_or_else(|e| {
            self.errors += u64::from(!not_found(&e));
            Vec::new()
        })
    }

    fn add(
        &mut self,
        parent: &Rc<Dir>,
        name: &[u8],
        meta: &oscall::fs::Metadata,
        unpacked: bool,
        mark: Option<Mark>,
        lock: Option<PathBuf>,
    ) {
        let mut measure = Measure::default();
        measure_tree(parent, name, meta, self.dev, &mut measure);
        if let Some(Mark::Beside(mark)) = &mark
            && let Ok(meta) = parent.symlink_metadata(&mark[..])
        {
            measure.used(last_used(&meta));
        }
        self.entries.push(Entry {
            parent: parent.clone(),
            name: name.to_vec(),
            unpacked,
            mark,
            lock,
            size: measure.size,
            newest: measure.newest,
            pinned: measure.pinned,
            removed: false,
        });
    }

    /// Every file under `dir` as an entry of its own.
    fn add_files(&mut self, dir: &Rc<Dir>) {
        for (name, meta) in self.entries_of(dir) {
            if !meta.is_dir() {
                self.add(dir, &name, &meta, false, None, None);
            } else if meta.device() == self.dev
                && let Ok(inner) = dir.open_dir(&name[..])
            {
                self.add_files(&Rc::new(inner));
            }
        }
    }

    /// One registry's cache, at `path`.
    fn scan_registry(&mut self, dir: &Dir, path: &Path) {
        let locks = path.join("locks");
        if let Some(crates) = self.sub(dir, "crates") {
            for (name, meta) in self.entries_of(&crates) {
                let name_text = text(&name);
                let stem = name_text.strip_suffix(".crate").unwrap_or(&name_text);
                let lock = locks.join(format!("{stem}.lock"));
                self.add(&crates, &name, &meta, false, None, Some(lock));
            }
        }
        if let Some(src) = self.sub(dir, "src") {
            for (name, meta) in self.entries_of(&src) {
                let lock = locks.join(format!("{}.lock", text(&name)));
                let mark = meta.is_dir().then_some(Mark::Inside(".ship-ok"));
                self.add(&src, &name, &meta, true, mark, Some(lock));
            }
        }
        for files in ["index", "summaries"] {
            if let Some(files) = self.sub(dir, files) {
                self.add_files(&files);
            }
        }
        if let Some(locks) = self.sub(dir, "locks") {
            for (_, meta) in self.entries_of(&locks) {
                self.other += super::disk_size(&meta);
            }
        }
    }

    /// The git cache, at `path`.
    fn scan_git(&mut self, dir: &Dir, path: &Path) {
        let db_path = path.join("db");
        if let Some(db) = self.sub(dir, "db") {
            for (name, meta) in self.entries_of(&db) {
                if meta.is_dir() {
                    let lock = db_path.join(format!("{}.lock", text(&name)));
                    self.add(&db, &name, &meta, false, None, Some(lock));
                } else {
                    self.other += super::disk_size(&meta);
                }
            }
        }
        let Some(checkouts) = self.sub(dir, "checkouts") else {
            return;
        };
        for (repository, meta) in self.entries_of(&checkouts) {
            if !meta.is_dir() || meta.device() != self.dev {
                continue;
            }
            let Ok(inner) = checkouts.open_dir(&repository[..]) else {
                continue;
            };
            let inner = Rc::new(inner);
            let lock = db_path.join(format!("{}.lock", text(&repository)));
            let all = self.entries_of(&inner);
            for (name, meta) in &all {
                if meta.is_dir() {
                    let mut mark = name.clone();
                    mark.extend_from_slice(b".ok");
                    let mark = Some(Mark::Beside(mark));
                    self.add(&inner, name, meta, true, mark, Some(lock.clone()));
                } else if !name.ends_with(b".ok") {
                    // What an interrupted checkout left.
                    self.add(&inner, name, meta, true, None, Some(lock.clone()));
                } else {
                    self.other += super::disk_size(meta);
                }
            }
        }
    }

    /// Removes the entry `index` when it was not used since `cutoff` (and
    /// still is not), and says whether it went.
    fn remove(&mut self, index: usize, cutoff: Timestamp) -> bool {
        let (dev, dry_run, stats) = (self.dev, self.opts.dry_run, &mut self.stats);
        let entry = &mut self.entries[index];
        if entry.removed || entry.pinned || entry.newest.is_some_and(|newest| newest >= cutoff) {
            return false;
        }
        if dry_run {
            entry.removed = true;
            stats.freed += entry.size;
            stats.removed += 1;
            return true;
        }
        // Whoever is making it has its lock: then it is not ours to remove.
        // A lock that is not there is held by nobody.
        let held = match &entry.lock {
            Some(path) if path.is_file() => match File::open(path) {
                Ok(file) => match file.try_lock() {
                    Ok(()) => Some(file),
                    Err(TryLockError::WouldBlock) => return false,
                    Err(TryLockError::Error(_)) => None,
                },
                Err(_) => None,
            },
            _ => None,
        };
        // Looked at again: it may have been used since it was listed.
        let Ok(meta) = entry.parent.symlink_metadata(&entry.name[..]) else {
            entry.removed = true;
            return false;
        };
        let mut now = Measure::default();
        measure_tree(&entry.parent, &entry.name, &meta, dev, &mut now);
        if let Some(Mark::Beside(mark)) = &entry.mark
            && let Ok(meta) = entry.parent.symlink_metadata(&mark[..])
        {
            now.used(last_used(&meta));
        }
        if now.pinned || now.newest.is_some_and(|newest| newest >= cutoff) {
            entry.newest = now.newest;
            return false;
        }
        // The mark first: without it nobody takes the sources for whole.
        let unmarked = match &entry.mark {
            Some(Mark::Beside(mark)) => entry.parent.remove_file(&mark[..]),
            Some(Mark::Inside(mark)) => entry
                .parent
                .open_dir(&entry.name[..])
                .and_then(|dir| dir.remove_file(*mark)),
            None => Ok(()),
        };
        if unmarked.is_err_and(|e| !not_found(&e)) {
            stats.errors += 1;
            return false;
        }
        let gone = remove_tree(&entry.parent, &entry.name, dev);
        drop(held);
        if gone {
            entry.removed = true;
            stats.freed += entry.size;
            stats.removed += 1;
        } else {
            stats.errors += 1;
        }
        gone
    }
}

fn before(age: Duration) -> Timestamp {
    let time = SystemTime::now().checked_sub(age);
    timestamp(time.unwrap_or(SystemTime::UNIX_EPOCH))
}

impl Cache {
    /// Opens and lists the caches under `root` (`$CARGO_HOME/ship`). `None`
    /// when there is nothing there that can be cleaned.
    pub(super) fn open(root: &Path, opts: Options) -> Option<Cache> {
        if !root.is_absolute() || too_important(root) {
            return None;
        }
        let dir = Dir::open(root).ok()?;
        let named = oscall::fs::symlink_metadata(root).ok()?;
        let opened = dir.metadata().ok()?;
        if !(named.is_dir() && named.device() == opened.device() && named.inode() == opened.inode())
        {
            return None;
        }
        let dir = dir.with_resolve(STRICT);
        let mut cache = Cache {
            root: root.to_path_buf(),
            opts,
            floor: before(MIN_AGE),
            stats: Stats::default(),
            dev: opened.device(),
            entries: Vec::new(),
            other: 0,
            errors: 0,
        };
        if let Some(registries) = cache.sub(&dir, "registry") {
            for (name, meta) in cache.entries_of(&registries) {
                if meta.is_dir()
                    && let Ok(registry) = registries.open_dir(&name[..])
                {
                    let path = root.join("registry").join(super::os_name(&name));
                    cache.scan_registry(&registry, &path);
                }
            }
        }
        if let Some(git) = cache.sub(&dir, "git") {
            cache.scan_git(&git, &root.join("git"));
        }
        Some(cache)
    }

    /// Removes what the limits of the options say.
    pub(super) fn clean(&mut self) {
        // By age: each kind with its own.
        let src_cutoff = before(self.opts.src_max_age).min(self.floor);
        let cutoff = before(self.opts.max_age).min(self.floor);
        for index in 0..self.entries.len() {
            let limit = match self.entries[index].unpacked {
                true => src_cutoff,
                false => cutoff,
            };
            self.remove(index, limit);
        }
        // By size: the least recently used first, what can be unpacked again
        // before what must be downloaded again.
        let Some(max) = self.opts.max_size else {
            return;
        };
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        order.sort_by_key(|&index| {
            let entry = &self.entries[index];
            (!entry.unpacked, entry.newest)
        });
        let mut size = self.size();
        for index in order {
            if size <= max {
                break;
            }
            size -= self.remove_unused(index);
        }
    }

    /// The size of what is left.
    pub(super) fn size(&self) -> u64 {
        let kept = self.entries.iter().filter(|entry| !entry.removed);
        self.other + kept.map(|entry| entry.size).sum::<u64>()
    }

    /// What is left and may be removed for size, with when it was last
    /// used: what [`Cache::remove_unused`] takes.
    pub(super) fn candidates(&self) -> impl Iterator<Item = (usize, Option<Timestamp>)> {
        let entries = self.entries.iter().enumerate();
        entries
            .filter(|(_, e)| !e.removed && !e.pinned && e.newest < Some(self.floor))
            .map(|(index, entry)| (index, entry.newest))
    }

    /// Removes the entry `index` unless it was used within the last hour;
    /// the size this frees.
    pub(super) fn remove_unused(&mut self, index: usize) -> u64 {
        match self.remove(index, self.floor) {
            true => self.entries[index].size,
            false => 0,
        }
    }

    /// The directory that was cleaned, and what came of it.
    pub(super) fn finish(mut self) -> (PathBuf, Stats) {
        self.stats.kept = self.size();
        self.stats.errors += self.errors;
        (self.root, self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, FileTimes};

    const DAY: Duration = Duration::from_secs(86400);

    fn clean(root: &Path, opts: &Options) -> Option<Stats> {
        let mut cache = Cache::open(root, opts.clone())?;
        cache.clean();
        Some(cache.finish().1)
    }

    /// A file of the cache last used `days` ago.
    fn file(root: &Path, path: &str, days: u32) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, [0u8; 1000]).unwrap();
        let time = SystemTime::now() - DAY * days;
        let times = FileTimes::new().set_accessed(time).set_modified(time);
        let file = File::options().write(true).open(&path).unwrap();
        file.set_times(times).unwrap();
    }

    #[test]
    fn old_cache_entries_go() {
        let tmp = std::env::temp_dir().join(format!("shiprust-gc-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let root = fs::canonicalize(&tmp).unwrap().join("ship");
        let registry = "registry/crates.io";
        // Downloads: three months. Unpacked sources: one.
        file(&root, &format!("{registry}/crates/old-1.0.0.crate"), 100);
        file(&root, &format!("{registry}/crates/new-1.0.0.crate"), 40);
        file(&root, &format!("{registry}/index/ol/d/old"), 100);
        file(&root, &format!("{registry}/index/ne/w/new"), 0);
        file(&root, &format!("{registry}/locks/old-1.0.0.lock"), 100);
        for (krate, source_age) in [("old-1.0.0", 40), ("new-1.0.0", 2), ("held-1.0.0", 40)] {
            file(&root, &format!("{registry}/src/{krate}/.ship-ok"), 40);
            file(
                &root,
                &format!("{registry}/src/{krate}/src/lib.rs"),
                source_age,
            );
        }
        file(&root, "git/db/gone-0123/HEAD", 100);
        file(&root, "git/db/gone-0123.lock", 100);
        file(&root, "git/db/repo-4567/HEAD", 50);
        for (commit, age) in [("c1", 40), ("c2", 5)] {
            file(
                &root,
                &format!("git/checkouts/repo-4567/{commit}/Cargo.toml"),
                age,
            );
            file(&root, &format!("git/checkouts/repo-4567/{commit}.ok"), 40);
        }
        // Another ship is unpacking this one.
        file(&root, &format!("{registry}/locks/held-1.0.0.lock"), 40);
        let lock = File::open(root.join(registry).join("locks/held-1.0.0.lock")).unwrap();
        lock.lock().unwrap();

        let there = |path: &str| root.join(path).exists();
        let mut opts = Options {
            src_max_age: DEFAULT_SRC_MAX_AGE,
            max_age: DEFAULT_MAX_AGE,
            max_size: None,
            dry_run: true,
        };
        let would = clean(&root, &opts).unwrap();
        assert_eq!((would.removed, would.errors), (6, 0), "{would:?}");
        assert!(there("git/db/gone-0123/HEAD") && would.freed > 0);

        opts.dry_run = false;
        let stats = clean(&root, &opts).unwrap();
        assert_eq!((stats.removed, stats.errors), (5, 0), "{stats:?}");
        for gone in [
            "registry/crates.io/crates/old-1.0.0.crate",
            "registry/crates.io/index/ol/d/old",
            "registry/crates.io/src/old-1.0.0",
            "git/db/gone-0123",
            "git/checkouts/repo-4567/c1",
            "git/checkouts/repo-4567/c1.ok",
        ] {
            assert!(!there(gone), "{gone} is still there");
        }
        for kept in [
            "registry/crates.io/crates/new-1.0.0.crate",
            "registry/crates.io/index/ne/w/new",
            "registry/crates.io/src/new-1.0.0/.ship-ok",
            "registry/crates.io/src/held-1.0.0/.ship-ok",
            "registry/crates.io/locks/old-1.0.0.lock",
            "git/db/gone-0123.lock",
            "git/db/repo-4567/HEAD",
            "git/checkouts/repo-4567/c2/Cargo.toml",
            "git/checkouts/repo-4567/c2.ok",
        ] {
            assert!(there(kept), "{kept} is gone");
        }

        // By size: everything but what was just used, and the locks.
        drop(lock);
        // A process another test is starting may still hold a copy of the
        // lock, from its fork to its exec: wait until it is really free.
        let held = root.join(registry).join("locks/held-1.0.0.lock");
        for _ in 0..500 {
            if File::open(&held).is_ok_and(|file| file.try_lock().is_ok()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        opts.max_size = Some(0);
        let stats = clean(&root, &opts).unwrap();
        assert_eq!(stats.errors, 0, "{stats:?}");
        assert!(!there("registry/crates.io/src/new-1.0.0") && !there("git/db/repo-4567"));
        assert!(!there("registry/crates.io/src/held-1.0.0"));
        assert!(there("registry/crates.io/index/ne/w/new"));
        assert!(there("registry/crates.io/locks/held-1.0.0.lock"));

        assert!(clean(&root.join("nothing"), &opts).is_none());
        let _ = fs::remove_dir_all(&tmp);
    }
}
