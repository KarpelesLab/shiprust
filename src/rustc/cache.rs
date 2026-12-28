//! A cache of what the compiler answered, kept between builds.
//!
//! Asking the compiler who it is and what a target looks like costs two
//! process launches, 50 to 100 ms together, on every build. The answers only
//! change when the compiler does, so they are kept in a JSON file in the
//! build directory.
//!
//! The file is valid for one compiler: its path, modification time and size,
//! plus whatever else the caller says selects the compiler (see
//! [`Cache::load`]). Within it, each answer is keyed by the full command
//! line, which carries the target and the flags. A missing, corrupt or stale
//! file is simply an empty cache.

use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::{Captured, Error, resolve_program, run};
use crate::json::{self, Value};

/// The format of the file; another number is another format.
const FORMAT: u64 = 1;

/// Answers kept at most; the oldest go first.
const MAX_ENTRIES: usize = 32;

/// The stored answers for one compiler.
#[derive(Debug)]
pub struct Cache {
    /// Where to save, if anywhere.
    file: Option<PathBuf>,
    /// The program the answers come from, as given to [`Cache::load`].
    program: PathBuf,
    /// What identifies the compiler; `None` when it could not be identified,
    /// which turns the cache off.
    identity: Option<Value>,
    entries: Vec<Entry>,
    dirty: bool,
    hits: usize,
    misses: usize,
}

#[derive(Debug)]
struct Entry {
    key: String,
    stdout: String,
    stderr: String,
}

impl Cache {
    /// A cache that remembers nothing and is never saved.
    pub fn disabled() -> Cache {
        Cache {
            file: None,
            program: PathBuf::new(),
            identity: None,
            entries: Vec::new(),
            dirty: false,
            hits: 0,
            misses: 0,
        }
    }

    /// Loads the cache stored in `file` for the compiler `rustc`.
    ///
    /// `rustc` is looked up on `PATH` when it is a bare name. `selectors` are
    /// further strings the answers depend on. The path, time and size of the
    /// file do not tell compilers apart when `rustc` is a rustup proxy: give
    /// the real compiler, or list here what the proxy chooses by (the
    /// toolchain name). The `RUSTUP_TOOLCHAIN` environment variable is
    /// always taken into account.
    ///
    /// Never fails: a file that is missing, unreadable, corrupt, of another
    /// format or about another compiler gives an empty cache, which
    /// [`Cache::save`] then overwrites.
    pub fn load(file: &Path, rustc: &Path, selectors: &[String]) -> Cache {
        let identity = identity(rustc, selectors);
        let mut cache = Cache {
            file: Some(file.to_path_buf()),
            program: rustc.to_path_buf(),
            identity,
            entries: Vec::new(),
            dirty: false,
            hits: 0,
            misses: 0,
        };
        if cache.identity.is_some()
            && let Ok(text) = std::fs::read_to_string(file)
            && let Ok(doc) = json::parse(&text)
            && let Some(entries) = cache.read(&doc)
        {
            cache.entries = entries;
        }
        cache
    }

    /// The entries of `doc`, if it is a cache for this compiler.
    fn read(&self, doc: &Value) -> Option<Vec<Entry>> {
        if doc.get("format")?.as_u64()? != FORMAT || doc.get("rustc") != self.identity.as_ref() {
            return None;
        }
        doc.get("entries")?
            .as_array()?
            .iter()
            .take(MAX_ENTRIES)
            .map(|entry| {
                Some(Entry {
                    key: entry.str("key")?.to_string(),
                    stdout: entry.str("stdout")?.to_string(),
                    stderr: entry.str("stderr")?.to_string(),
                })
            })
            .collect()
    }

    /// What `program args` prints, from the cache when it is there.
    ///
    /// `program` must be the compiler the cache was loaded for; any other
    /// program is run without the cache. `also` is added to the key: what
    /// the answer depends on besides the arguments. Failures are not kept.
    pub(crate) fn run(
        &mut self,
        program: &Path,
        args: &[String],
        also: &str,
    ) -> Result<Captured, Error> {
        if self.identity.is_none() || program != self.program {
            return run(program, args);
        }
        let mut key = args.join("\u{1f}");
        if !also.is_empty() {
            key.push('\u{1e}');
            key.push_str(also);
        }
        if let Some(entry) = self.entries.iter().find(|e| e.key == key) {
            self.hits += 1;
            return Ok(Captured {
                stdout: entry.stdout.clone(),
                stderr: entry.stderr.clone(),
            });
        }
        self.misses += 1;
        let out = run(program, args)?;
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(Entry {
            key,
            stdout: out.stdout.clone(),
            stderr: out.stderr.clone(),
        });
        self.dirty = true;
        Ok(out)
    }

    /// How many answers came from the cache since it was loaded.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn hits(&self) -> usize {
        self.hits
    }

    /// How many times the compiler had to be run since the cache was loaded.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn misses(&self) -> usize {
        self.misses
    }

    /// Writes the cache back if it gained an answer. The file replaces the
    /// old one in one step, so a concurrent reader never sees half of it.
    pub fn save(&mut self) -> io::Result<()> {
        let (Some(file), Some(identity), true) = (&self.file, &self.identity, self.dirty) else {
            return Ok(());
        };
        let entries = self
            .entries
            .iter()
            .map(|e| {
                Value::Object(vec![
                    ("key".into(), Value::String(e.key.clone())),
                    ("stdout".into(), Value::String(e.stdout.clone())),
                    ("stderr".into(), Value::String(e.stderr.clone())),
                ])
            })
            .collect();
        let doc = Value::Object(vec![
            ("format".into(), Value::Number(FORMAT as f64)),
            ("rustc".into(), identity.clone()),
            ("entries".into(), Value::Array(entries)),
        ]);
        if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = file.clone().into_os_string();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let written = std::fs::write(&tmp, format!("{doc}\n")).and_then(|()| {
            // Windows refuses to rename over an existing file on some
            // filesystems; the old content is worthless anyway.
            std::fs::rename(&tmp, file).or_else(|_| {
                let _ = std::fs::remove_file(file);
                std::fs::rename(&tmp, file)
            })
        });
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written?;
        self.dirty = false;
        Ok(())
    }
}

/// What tells one compiler from another: its file's path, time and size, and
/// the caller's selectors. Numbers are written as strings to keep every
/// digit.
fn identity(rustc: &Path, selectors: &[String]) -> Option<Value> {
    let path = resolve_program(rustc)?;
    let (mtime, size) = stamp(&path)?;
    let mut selectors: Vec<Value> = selectors.iter().cloned().map(Value::String).collect();
    if let Some(toolchain) = std::env::var_os("RUSTUP_TOOLCHAIN") {
        selectors.push(Value::String(format!(
            "RUSTUP_TOOLCHAIN={}",
            toolchain.to_string_lossy()
        )));
    }
    Some(Value::Object(vec![
        (
            "path".into(),
            Value::String(path.to_string_lossy().into_owned()),
        ),
        ("mtime".into(), Value::String(mtime)),
        ("size".into(), Value::String(size.to_string())),
        ("selectors".into(), Value::Array(selectors)),
    ]))
}

/// The modification time (nanoseconds since 1970, as text) and size of a
/// file.
pub(crate) fn stamp(path: &Path) -> Option<(String, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let mtime = match mtime.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().to_string(),
        Err(e) => format!("-{}", e.duration().as_nanos()),
    };
    Some((mtime, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{self, TempDir};
    use super::super::version::Version;
    use super::*;

    #[test]
    fn stores_and_reuses_answers() {
        let dir = TempDir::new("cache");
        let file = dir.path().join("sub dir").join("rustc-info.json");
        let rustc = testutil::rustc();

        let mut cache = Cache::load(&file, &rustc, &[]);
        let first = Version::query(&rustc, &mut cache).unwrap();
        let again = Version::query(&rustc, &mut cache).unwrap();
        assert_eq!(first, again);
        assert_eq!((cache.hits(), cache.misses()), (1, 1));
        cache.save().unwrap();
        assert!(file.is_file());
        // Nothing new: nothing to write.
        std::fs::remove_file(&file).unwrap();
        cache.save().unwrap();
        assert!(!file.exists());
        cache.dirty = true;
        cache.save().unwrap();

        let mut cache = Cache::load(&file, &rustc, &[]);
        let stored = Version::query(&rustc, &mut cache).unwrap();
        assert_eq!(stored, first);
        assert_eq!((cache.hits(), cache.misses()), (1, 0));
        // No temporary file is left behind.
        let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["rustc-info.json"]);

        // Another selector is another compiler.
        let mut other = Cache::load(&file, &rustc, &["nightly".to_string()]);
        Version::query(&rustc, &mut other).unwrap();
        assert_eq!((other.hits(), other.misses()), (0, 1));

        // Another program is not served from this cache, nor stored in it.
        let mut cache = Cache::load(&file, &rustc, &[]);
        if Version::query(Path::new("rustdoc"), &mut cache).is_ok() {
            assert_eq!((cache.hits(), cache.misses()), (0, 0));
        }
    }

    #[test]
    fn corrupt_and_stale_files_are_empty_caches() {
        let dir = TempDir::new("cache-bad");
        let file = dir.path().join("rustc-info.json");
        let rustc = testutil::rustc();
        let good = {
            let mut cache = Cache::load(&file, &rustc, &[]);
            Version::query(&rustc, &mut cache).unwrap();
            cache.save().unwrap();
            std::fs::read_to_string(&file).unwrap()
        };
        let stale = {
            let doc = json::parse(&good).unwrap();
            let size = doc.get("rustc").unwrap().str("size").unwrap();
            good.replace(
                &format!("\"size\":\"{size}\""),
                &format!("\"size\":\"{size}0\""),
            )
        };
        assert_ne!(stale, good);
        let cases = [
            String::new(),
            "{".to_string(),
            "[1,2]".to_string(),
            good[..good.len() / 2].to_string(),
            good.replace("\"format\":1", "\"format\":2"),
            good.replace("\"stdout\":\"", "\"stdout\":7,\"x\":\""),
            stale,
        ];
        for bad in cases {
            std::fs::write(&file, &bad).unwrap();
            let mut cache = Cache::load(&file, &rustc, &[]);
            Version::query(&rustc, &mut cache).unwrap();
            assert_eq!((cache.hits(), cache.misses()), (0, 1), "{bad}");
            cache.save().unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), good);
        }
    }

    #[test]
    fn unknown_compiler_turns_the_cache_off() {
        let dir = TempDir::new("cache-none");
        let file = dir.path().join("rustc-info.json");
        let missing = dir.path().join("no-such-rustc");
        let mut cache = Cache::load(&file, &missing, &[]);
        assert!(Version::query(&missing, &mut cache).is_err());
        cache.save().unwrap();
        assert!(!file.exists());
        let mut off = Cache::disabled();
        Version::query(&testutil::rustc(), &mut off).unwrap();
        assert_eq!((off.hits(), off.misses()), (0, 0));
        off.save().unwrap();
    }

    #[test]
    fn oldest_answers_are_dropped() {
        let dir = TempDir::new("cache-cap");
        let rustc = testutil::rustc();
        let mut cache = Cache::load(&dir.path().join("c.json"), &rustc, &[]);
        let args = ["-vV".to_string()];
        for i in 0..MAX_ENTRIES + 3 {
            cache.run(&rustc, &args, &i.to_string()).unwrap();
        }
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert_eq!(cache.misses(), MAX_ENTRIES + 3);
        cache.run(&rustc, &args, "3").unwrap();
        assert_eq!(cache.hits(), 1);
        cache.run(&rustc, &args, "0").unwrap();
        assert_eq!(cache.hits(), 1);
    }
}
