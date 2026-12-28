//! Whether a unit is up to date: what is recorded when it is built and how
//! that is compared with the present.
//!
//! Each unit has a record, `fingerprint/record.json` in its directory,
//! written once everything else of the unit is in place and removed before
//! the unit is built again. A unit is fresh when:
//!
//! 1. the record is there and readable;
//! 2. the *invocation* is the one recorded: a hash of the command line,
//!    the directory, the environment the build sets and the compiler's
//!    version (see [`invocation_hash`] for what is left out);
//! 3. every unit it depends on is fresh, and still is the build it was
//!    made against: each build of a unit draws a new *stamp*, and the
//!    record lists the stamps of the dependencies;
//! 4. its files are there: the compiler's outputs, or for the run of a
//!    build script the same names in `OUT_DIR` as when it ran;
//! 5. its inputs are as recorded:
//!    - a compiler run: the files of its dep-info (size and modification
//!      time) and the variables of its `env-dep` lines. Not for registry
//!      packages, whose sources do not change;
//!    - a build script run: the `rerun-if-changed` paths (a directory
//!      counts with everything below it), the `rerun-if-env-changed`
//!      variables, or, when the script named neither, every file of the
//!      package (local packages only).
//!
//! An input is compared for equality with what was recorded, so a file
//! that went back in time (a checkout of an older commit) counts as
//! changed, where cargo only looks for newer files. A file changed while
//! the unit was being built is recorded as such and makes the unit dirty
//! the next time. As in cargo, a `rerun-if-changed` path that does not
//! exist runs the script every time.

use super::hash::StableHasher;
use super::invoke::Invocation;
use crate::json::{self, Value};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The format of the record; another number is another format, and the
/// unit is built again.
const VERSION: u64 = 1;

/// A recorded state that never matches: the file changed during the build.
const STALE: &str = "stale";
/// The recorded state of a path that was not there.
const MISSING: &str = "missing";

/// What is kept of a build of a unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Record {
    /// The hash of the process that built it: [`invocation_hash`].
    pub invocation: String,
    /// The token of this build of the unit; dependents record it.
    pub stamp: String,
    /// The units it was built against: a name for messages, and the stamp
    /// they had.
    pub deps: Vec<(String, String)>,
    /// The input files with their state ([`path_state`]).
    pub files: Vec<(PathBuf, String)>,
    /// The environment variables it read, with the value they had.
    pub env: Vec<(String, Option<String>)>,
    /// For the run of a build script that named no input: the state of the
    /// package's directory.
    pub package: Option<String>,
    /// For the run of a build script: the hash of the names in `OUT_DIR`.
    pub out_dir: Option<String>,
}

/// Why a unit is built again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dirty {
    /// It was never built, or its record was removed.
    NoRecord,
    /// Its record cannot be read.
    BadRecord,
    /// The command line, the environment or the compiler changed.
    Invocation,
    /// A unit it depends on is built again in this build, or was since.
    Dependency(String),
    /// A file it produced is gone.
    MissingOutput(PathBuf),
    /// An input file changed.
    FileChanged(PathBuf),
    /// An input file is not there.
    FileMissing(PathBuf),
    /// An environment variable it reads changed.
    EnvChanged {
        /// The variable.
        name: String,
        /// The value recorded.
        was: Option<String>,
        /// The value now.
        now: Option<String>,
    },
    /// A file of the package changed, for a build script that watches the
    /// whole package.
    PackageChanged,
    /// The stored output of the build script cannot be used.
    BadOutput(String),
}

impl fmt::Display for Dirty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = |v: &Option<String>| match v {
            Some(v) => format!("`{v}`"),
            None => "unset".to_string(),
        };
        match self {
            Dirty::NoRecord => f.write_str("it was not built before"),
            Dirty::BadRecord => f.write_str("its fingerprint cannot be read"),
            Dirty::Invocation => {
                f.write_str("the command line, the environment or the compiler changed")
            }
            Dirty::Dependency(name) => write!(f, "the dependency `{name}` was rebuilt"),
            Dirty::MissingOutput(path) => {
                write!(f, "the output `{}` is missing", path.display())
            }
            Dirty::FileChanged(path) => write!(f, "the file `{}` has changed", path.display()),
            Dirty::FileMissing(path) => write!(f, "the file `{}` is missing", path.display()),
            Dirty::EnvChanged { name, was, now } => write!(
                f,
                "the environment variable `{name}` changed from {} to {}",
                value(was),
                value(now)
            ),
            Dirty::PackageChanged => f.write_str("a file of the package has changed"),
            Dirty::BadOutput(why) => write!(f, "the build script's stored output: {why}"),
        }
    }
}

/// The hash that tells whether a unit would be built by the same process
/// as last time.
///
/// It covers the program, the directory, the arguments and the variables
/// the invocation sets, and `compiler` (the `-vV` output). Left out, since
/// they do not change what is produced: the arguments choosing the format
/// of diagnostics (`--error-format`, `--json`), and the variables `CARGO`,
/// `NUM_JOBS` and the dynamic library search path, which follow where
/// `ship` is installed, `-j` and the user's environment, and
/// `CARGO_PRIMARY_PACKAGE`, which follows the packages the command line
/// selects (as in cargo, selecting others does not build a unit again), and
/// `RUSTC_WORKSPACE_WRAPPER`, which build scripts are told: the units a
/// workspace wrapper compiles carry it in their own hash, and the others,
/// build scripts of dependencies among them, are the same with and without
/// it (so `ship clippy` and `ship build` share them).
pub fn invocation_hash(invocation: &Invocation, compiler: &str) -> String {
    const UNHASHED_ENV: [&str; 7] = [
        "CARGO",
        "CARGO_PRIMARY_PACKAGE",
        "RUSTC_WORKSPACE_WRAPPER",
        "NUM_JOBS",
        "PATH",
        "LD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
    ];
    let mut h = StableHasher::new();
    h.str("ship-invocation-1")
        .str(compiler)
        .path(&invocation.program)
        .path(&invocation.cwd);
    for arg in &invocation.args {
        let text = arg.to_string_lossy();
        if text.starts_with("--error-format=") || text.starts_with("--json=") {
            continue;
        }
        h.os(arg);
    }
    h.str("env");
    for (name, value) in &invocation.env {
        if !UNHASHED_ENV.contains(&name.as_str()) {
            h.str(name).os(value);
        }
    }
    h.finish()
}

/// A new stamp for a build of the unit `unit_hash`.
pub fn new_stamp(unit_hash: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    StableHasher::new()
        .str(unit_hash)
        .str(&nanos.to_string())
        .u64(u64::from(std::process::id()))
        .u64(NEXT.fetch_add(1, Ordering::Relaxed))
        .finish()
}

fn mtime_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// The modification time of `path` in nanoseconds, 0 when unknown.
pub fn mtime_of(path: &Path) -> u128 {
    fs::metadata(path).map_or(0, |meta| mtime_nanos(&meta))
}

/// The newest modification time and the number of entries below `dir`,
/// itself included. Symbolic links are counted, not followed. `skip` says
/// which entries (given their directory's depth below `dir`, their name
/// and path) to leave out.
fn tree_state(
    dir: &Path,
    depth: usize,
    skip: &dyn Fn(usize, &str, &Path) -> bool,
    newest: &mut u128,
    count: &mut u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(std::result::Result::ok) {
        let path = entry.path();
        let name = entry.file_name();
        if skip(depth, &name.to_string_lossy(), &path) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        *count += 1;
        *newest = (*newest).max(mtime_nanos(&meta));
        if meta.is_dir() {
            tree_state(&path, depth + 1, skip, newest, count);
        }
    }
}

/// The state of an input path, as recorded and compared: the size and
/// modification time of a file; for a directory the number of entries
/// below it and the newest modification time among them; `missing`.
///
/// `built_at` is the modification time of the stamp file written before
/// the unit was built: what is newer changed during the build, may or may
/// not have been seen, and gets a state that matches nothing. `None` when
/// only comparing.
pub fn path_state(path: &Path, built_at: Option<u128>) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return MISSING.to_string();
    };
    let (kind, mtime, size) = if meta.is_dir() {
        let mut newest = mtime_nanos(&meta);
        let mut count = 0;
        tree_state(path, 0, &|_, _, _| false, &mut newest, &mut count);
        ('d', newest, count)
    } else {
        ('f', mtime_nanos(&meta), meta.len())
    };
    if built_at.is_some_and(|at| mtime > at) {
        return STALE.to_string();
    }
    format!("{kind}:{mtime}:{size}")
}

/// The state of a package's directory, for a build script that names no
/// input: every file of the package counts. Left out: hidden entries, a
/// `target` directory at the top, and directories holding another
/// `Cargo.toml` (other packages).
pub fn package_state(dir: &Path, built_at: Option<u128>) -> String {
    let skip = |depth: usize, name: &str, path: &Path| {
        name.starts_with('.')
            || (depth == 0 && name == "target")
            || path.join("Cargo.toml").is_file()
    };
    let mut newest = 0;
    let mut count = 0;
    tree_state(dir, 0, &skip, &mut newest, &mut count);
    if built_at.is_some_and(|at| newest > at) {
        return STALE.to_string();
    }
    format!("d:{newest}:{count}")
}

/// The hash of the names of everything below `dir`, to tell whether what a
/// build script wrote is all still there. `None` when there is no such
/// directory.
pub fn listing_hash(dir: &Path) -> Option<String> {
    fn walk(dir: &Path, prefix: &str, names: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.filter_map(std::result::Result::ok) {
            let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                walk(&entry.path(), &name, names);
            }
            names.push(name);
        }
    }
    if !dir.is_dir() {
        return None;
    }
    let mut names = Vec::new();
    walk(dir, "", &mut names);
    names.sort();
    Some(StableHasher::new().strs(&names).finish())
}

/// How [`Record::check`] sees the world; the build gives the real one,
/// tests their own.
pub trait Probe {
    /// The state of an input path: [`path_state`] without `built_at`.
    fn path(&self, path: &Path) -> String;
    /// The value of an environment variable.
    fn env(&self, name: &str) -> Option<String>;
    /// The state of the package's directory: [`package_state`].
    fn package(&self) -> String;
}

/// The files and the environment of this process.
pub struct SystemProbe<'a> {
    /// The package's directory.
    pub package_dir: &'a Path,
}

impl Probe for SystemProbe<'_> {
    fn path(&self, path: &Path) -> String {
        path_state(path, None)
    }

    fn env(&self, name: &str) -> Option<String> {
        std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
    }

    fn package(&self) -> String {
        package_state(self.package_dir, None)
    }
}

impl Record {
    /// Compares the record with the present: the invocation, the stamps of
    /// the dependencies (`deps`, in the order they were recorded), then the
    /// inputs when `watch_inputs` (not for registry packages). `None` when
    /// nothing changed.
    ///
    /// The unit's own output files are the caller's to look at.
    pub fn check(
        &self,
        invocation: &str,
        deps: &[(String, String)],
        watch_inputs: bool,
        probe: &dyn Probe,
    ) -> Option<Dirty> {
        if self.invocation != invocation {
            return Some(Dirty::Invocation);
        }
        if self.deps.len() != deps.len() {
            return Some(Dirty::Invocation);
        }
        for ((_, was), (name, now)) in self.deps.iter().zip(deps) {
            if was != now {
                return Some(Dirty::Dependency(name.clone()));
            }
        }
        if !watch_inputs {
            return None;
        }
        for (path, recorded) in &self.files {
            if recorded == MISSING {
                return Some(Dirty::FileMissing(path.clone()));
            }
            let now = probe.path(path);
            if now == MISSING {
                return Some(Dirty::FileMissing(path.clone()));
            }
            if *recorded != now {
                return Some(Dirty::FileChanged(path.clone()));
            }
        }
        for (name, was) in &self.env {
            let now = probe.env(name);
            if *was != now {
                return Some(Dirty::EnvChanged {
                    name: name.clone(),
                    was: was.clone(),
                    now,
                });
            }
        }
        if let Some(recorded) = &self.package
            && *recorded != probe.package()
        {
            return Some(Dirty::PackageChanged);
        }
        None
    }

    /// The record as JSON.
    pub fn encode(&self) -> String {
        let string = |text: &str| {
            let mut out = String::new();
            json::write_string(&mut out, text);
            out
        };
        let optional = |value: &Option<String>| match value {
            Some(value) => string(value),
            None => "null".to_string(),
        };
        let list = |items: Vec<String>| format!("[{}]", items.join(","));
        let pairs = |items: Vec<(String, String)>| {
            list(
                items
                    .into_iter()
                    .map(|(a, b)| format!("[{a},{b}]"))
                    .collect(),
            )
        };
        let deps = self
            .deps
            .iter()
            .map(|(name, stamp)| (string(name), string(stamp)))
            .collect();
        let files = self
            .files
            .iter()
            .map(|(path, state)| (string(&path.to_string_lossy()), string(state)))
            .collect();
        let env = self
            .env
            .iter()
            .map(|(name, value)| (string(name), optional(value)))
            .collect();
        format!(
            "{{\"version\":{VERSION},\"invocation\":{},\"stamp\":{},\"deps\":{},\"files\":{},\
             \"env\":{},\"package\":{},\"out_dir\":{}}}\n",
            string(&self.invocation),
            string(&self.stamp),
            pairs(deps),
            pairs(files),
            pairs(env),
            optional(&self.package),
            optional(&self.out_dir),
        )
    }

    /// Reads a record; `None` when it is not one this version wrote.
    pub fn decode(text: &str) -> Option<Record> {
        let value = json::parse(text).ok()?;
        if value.get("version")?.as_u64()? != VERSION {
            return None;
        }
        let optional = |value: &Value| -> Option<Option<String>> {
            if value.is_null() {
                Some(None)
            } else {
                Some(Some(value.as_str()?.to_string()))
            }
        };
        let pairs = |name: &str| -> Option<Vec<(String, &Value)>> {
            value
                .get(name)?
                .as_array()?
                .iter()
                .map(|pair| {
                    let pair = pair.as_array()?;
                    Some((pair.first()?.as_str()?.to_string(), pair.get(1)?))
                })
                .collect()
        };
        let text_pairs = |name: &str| -> Option<Vec<(String, String)>> {
            pairs(name)?
                .into_iter()
                .map(|(a, b)| Some((a, b.as_str()?.to_string())))
                .collect()
        };
        Some(Record {
            invocation: value.str("invocation")?.to_string(),
            stamp: value.str("stamp")?.to_string(),
            deps: text_pairs("deps")?,
            files: text_pairs("files")?
                .into_iter()
                .map(|(path, state)| (PathBuf::from(path), state))
                .collect(),
            env: pairs("env")?
                .into_iter()
                .map(|(name, value)| Some((name, optional(value)?)))
                .collect::<Option<_>>()?,
            package: optional(value.get("package")?)?,
            out_dir: optional(value.get("out_dir")?)?,
        })
    }

    /// Reads the record of a unit: `Err` says why there is none to use.
    pub fn load(file: &Path) -> std::result::Result<Record, Dirty> {
        let text = fs::read_to_string(file).map_err(|_| Dirty::NoRecord)?;
        Record::decode(&text).ok_or(Dirty::BadRecord)
    }

    /// Writes the record, so that it is either whole or not there.
    pub fn store(&self, file: &Path) -> std::io::Result<()> {
        let tmp = file.with_extension("tmp");
        fs::write(&tmp, self.encode())?;
        fs::rename(&tmp, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Fake {
        paths: HashMap<PathBuf, String>,
        env: HashMap<String, String>,
        package: String,
    }

    impl Probe for Fake {
        fn path(&self, path: &Path) -> String {
            self.paths
                .get(path)
                .cloned()
                .unwrap_or_else(|| MISSING.to_string())
        }
        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
        fn package(&self) -> String {
            self.package.clone()
        }
    }

    fn record() -> Record {
        Record {
            invocation: "abc".to_string(),
            stamp: "s1".to_string(),
            deps: vec![("util".to_string(), "u1".to_string())],
            files: vec![(PathBuf::from("/p/src/lib.rs"), "f:10:20".to_string())],
            env: vec![
                ("SET".to_string(), Some("a \"b\"\n".to_string())),
                ("UNSET".to_string(), None),
            ],
            package: None,
            out_dir: Some("0123".to_string()),
        }
    }

    fn world() -> Fake {
        Fake {
            paths: HashMap::from([(PathBuf::from("/p/src/lib.rs"), "f:10:20".to_string())]),
            env: HashMap::from([("SET".to_string(), "a \"b\"\n".to_string())]),
            package: "d:5:3".to_string(),
        }
    }

    fn deps(stamp: &str) -> Vec<(String, String)> {
        vec![("util".to_string(), stamp.to_string())]
    }

    #[test]
    fn round_trip() {
        let mut rec = record();
        assert_eq!(Record::decode(&rec.encode()), Some(rec.clone()));
        rec.package = Some("d:1:2".to_string());
        rec.out_dir = None;
        assert_eq!(Record::decode(&rec.encode()), Some(rec.clone()));
        assert_eq!(Record::decode(""), None);
        assert_eq!(Record::decode("{}"), None);
        let other = rec.encode().replace("\"version\":1", "\"version\":2");
        assert_eq!(Record::decode(&other), None);
        let cut = &rec.encode()[..40];
        assert_eq!(Record::decode(cut), None);
    }

    #[test]
    fn decisions() {
        let rec = record();
        assert_eq!(rec.check("abc", &deps("u1"), true, &world()), None);
        assert_eq!(
            rec.check("abd", &deps("u1"), true, &world()),
            Some(Dirty::Invocation)
        );
        assert_eq!(
            rec.check("abc", &deps("u2"), true, &world()),
            Some(Dirty::Dependency("util".to_string()))
        );
        assert_eq!(
            rec.check("abc", &[], true, &world()),
            Some(Dirty::Invocation)
        );

        let mut changed = world();
        changed
            .paths
            .insert(PathBuf::from("/p/src/lib.rs"), "f:11:20".to_string());
        assert_eq!(
            rec.check("abc", &deps("u1"), true, &changed),
            Some(Dirty::FileChanged(PathBuf::from("/p/src/lib.rs")))
        );
        // Older is changed too.
        changed
            .paths
            .insert(PathBuf::from("/p/src/lib.rs"), "f:9:20".to_string());
        assert!(rec.check("abc", &deps("u1"), true, &changed).is_some());
        // Registry packages are not watched.
        assert_eq!(rec.check("abc", &deps("u1"), false, &changed), None);
        changed.paths.clear();
        assert_eq!(
            rec.check("abc", &deps("u1"), true, &changed),
            Some(Dirty::FileMissing(PathBuf::from("/p/src/lib.rs")))
        );

        let mut env = world();
        env.env.insert("UNSET".to_string(), "now".to_string());
        assert_eq!(
            rec.check("abc", &deps("u1"), true, &env),
            Some(Dirty::EnvChanged {
                name: "UNSET".to_string(),
                was: None,
                now: Some("now".to_string()),
            })
        );
        let mut env = world();
        env.env.remove("SET");
        assert!(matches!(
            rec.check("abc", &deps("u1"), true, &env),
            Some(Dirty::EnvChanged { .. })
        ));

        // A file that changed while the unit was built, and a
        // `rerun-if-changed` path that is not there, never match.
        let mut stale = record();
        stale.files[0].1 = STALE.to_string();
        assert_eq!(
            stale.check("abc", &deps("u1"), true, &world()),
            Some(Dirty::FileChanged(PathBuf::from("/p/src/lib.rs")))
        );
        let mut missing = record();
        missing.files[0].1 = MISSING.to_string();
        assert_eq!(
            missing.check("abc", &deps("u1"), true, &world()),
            Some(Dirty::FileMissing(PathBuf::from("/p/src/lib.rs")))
        );

        let mut whole = record();
        whole.package = Some("d:5:3".to_string());
        assert_eq!(whole.check("abc", &deps("u1"), true, &world()), None);
        whole.package = Some("d:4:3".to_string());
        assert_eq!(
            whole.check("abc", &deps("u1"), true, &world()),
            Some(Dirty::PackageChanged)
        );
    }

    #[test]
    fn invocation_hash_ignores_what_does_not_matter() {
        let base = Invocation {
            program: PathBuf::from("rustc"),
            args: vec!["--crate-name".into(), "a".into(), "--json=x".into()],
            env: vec![
                ("CARGO_PKG_NAME".to_string(), "a".into()),
                ("CARGO".to_string(), "/bin/ship".into()),
                ("NUM_JOBS".to_string(), "8".into()),
                ("LD_LIBRARY_PATH".to_string(), "/lib".into()),
            ],
            env_remove: Vec::new(),
            cwd: PathBuf::from("/ws"),
        };
        let hash = invocation_hash(&base, "rustc 1.0");
        assert_eq!(hash.len(), 16);
        let mut same = base.clone();
        same.args[2] = "--json=y".into();
        same.env[1].1 = "/elsewhere/ship".into();
        same.env[2].1 = "2".into();
        same.env[3].1 = "/other".into();
        same.env.push((
            "RUSTC_WORKSPACE_WRAPPER".to_string(),
            "clippy-driver".into(),
        ));
        assert_eq!(invocation_hash(&same, "rustc 1.0"), hash);
        assert_ne!(invocation_hash(&base, "rustc 1.1"), hash);
        let mut arg = base.clone();
        arg.args.push("-O".into());
        assert_ne!(invocation_hash(&arg, "rustc 1.0"), hash);
        let mut env = base.clone();
        env.env[0].1 = "b".into();
        assert_ne!(invocation_hash(&env, "rustc 1.0"), hash);
        let mut cwd = base.clone();
        cwd.cwd = PathBuf::from("/ws2");
        assert_ne!(invocation_hash(&cwd, "rustc 1.0"), hash);
        assert_ne!(new_stamp("a"), new_stamp("a"));
    }

    #[test]
    fn states_of_real_files() {
        let tmp = crate::rustc::testutil::TempDir::new("fingerprint");
        let dir = tmp.path();
        let file = dir.join("a.txt");
        assert_eq!(path_state(&file, None), MISSING);
        fs::write(&file, "one").unwrap();
        let state = path_state(&file, None);
        assert!(state.starts_with("f:") && state.ends_with(":3"), "{state}");
        assert_eq!(path_state(&file, None), state);
        fs::write(&file, "three").unwrap();
        assert_ne!(path_state(&file, None), state);
        // Built before the file was written: the file changed "during".
        assert_eq!(path_state(&file, Some(0)), STALE);
        assert_ne!(path_state(&file, Some(u128::MAX)), STALE);

        let before = path_state(dir, None);
        assert!(before.starts_with("d:"), "{before}");
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("b.txt"), "x").unwrap();
        assert_ne!(path_state(dir, None), before);

        // The package scan leaves out hidden entries, `target` and nested
        // packages.
        let scan = package_state(dir, None);
        fs::create_dir(dir.join("target")).unwrap();
        fs::write(dir.join("target").join("x"), "x").unwrap();
        fs::write(dir.join(".hidden"), "x").unwrap();
        fs::create_dir(dir.join("nested")).unwrap();
        fs::write(dir.join("nested").join("Cargo.toml"), "").unwrap();
        assert_eq!(package_state(dir, None), scan);
        fs::write(dir.join("sub").join("c.txt"), "x").unwrap();
        assert_ne!(package_state(dir, None), scan);

        let listing = listing_hash(dir).unwrap();
        fs::remove_file(dir.join("sub").join("c.txt")).unwrap();
        assert_ne!(listing_hash(dir).unwrap(), listing);
        assert_eq!(listing_hash(&dir.join("nope")), None);
    }
}
