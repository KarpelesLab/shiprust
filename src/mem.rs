//! Memory: how much is available, and what a build job is assumed to need.
//!
//! Cargo starts one compiler per logical CPU whatever the memory situation.
//! On a machine with many cores and little free memory that pushes the build,
//! and everything else on the machine, into swap. `ship` starts the compilers
//! itself and does not start another one while memory is short: that is the
//! memory gate of [`crate::sched`], which gets from here the two things it
//! needs, the memory available right now ([`Memory`], [`available`]) and the
//! memory to count for a job ([`mem_per_job`]).
//!
//! Settings, in the `[ship]` table of a cargo `config.toml` (or as the
//! environment variable given in parentheses):
//!
//! - `mem-per-job` (`SHIP_MEM_PER_JOB`): the memory to count for each build
//!   job, as a size such as `"2G"` or `"1500M"`. Default `"1.5G"`; `false` or
//!   `0` disables every memory-based limit.
//!
//!   Most rustc processes need a few hundred megabytes, but the heavy crates
//!   of a dependency tree and the final link commonly peak at 1 to 3 GiB;
//!   1.5 GiB per job leaves room for one such peak among several ordinary
//!   jobs without halving the parallelism of a typical laptop.
//!
//! - `oom-score-adj` (`SHIP_OOM_SCORE_ADJ`): the Linux `oom_score_adj` of the
//!   build, `0` to `1000`. Default `500`; `false` leaves it alone. When the
//!   machine does run out of memory this makes the kernel kill a compiler,
//!   which only has to be started again, before a browser or a desktop
//!   session. It is only ever raised, and like the niceness it is inherited
//!   by what `ship run` and `ship test` start. See [`raise_oom_score_adj`].
//!
//! # Available memory
//!
//! On Linux it is `MemAvailable` from `/proc/meminfo`, which counts free and
//! reclaimable RAM and never swap, further bounded by the memory limits
//! (`memory.max`, `memory.high`) of the cgroup v2 hierarchy the build runs
//! in, so that a container is sized by its own limit. On macOS it is the
//! free, inactive and purgeable pages. Other systems do not tell
//! ([`available`] is `None`) and have no memory-based limit.
//!
//! # While cargo still runs the build
//!
//! [`apply`] is what remains for the path where `ship` runs the real cargo:
//! there the build gets `available memory / mem-per-job` jobs, at least 1,
//! through `CARGO_BUILD_JOBS`, once, when it starts. The limit only ever
//! lowers the job count below the number of CPUs, and stands down when the
//! count was chosen already: `-j`/`--jobs`, `CARGO_BUILD_JOBS` or
//! `build.jobs` in the cargo configuration. When it applies, `ship` says so
//! in one line on stderr (not with `-q`).
//!
//! Nothing here can fail a build.

use crate::Ctx;
use crate::config::Config;
use std::process::Command;
use toml::Value;

/// The memory counted per job when `[ship] mem-per-job` is not set: 1.5 GiB.
pub const DEFAULT_MEM_PER_JOB: u64 = 3 << 29;

/// Sizes smaller than this are taken for a mistake (`mem-per-job = 2`).
const MIN_MEM_PER_JOB: u64 = 1 << 20;

/// The `oom_score_adj` used when `[ship] oom-score-adj` is not set.
#[cfg(any(target_os = "linux", test))]
const DEFAULT_OOM_SCORE_ADJ: i64 = 500;

/// Cargo commands that never compile anything, for which there is nothing to
/// do here.
const NOT_BUILDING: &[&str] = &[
    "add",
    "clean",
    "config",
    "fetch",
    "generate-lockfile",
    "help",
    "info",
    "init",
    "locate-project",
    "login",
    "logout",
    "metadata",
    "new",
    "owner",
    "pkgid",
    "remove",
    "report",
    "rm",
    "search",
    "tree",
    "uninstall",
    "update",
    "vendor",
    "version",
    "yank",
];

/// For the cargo commands that compile: limits the parallelism of the cargo
/// about to be run to what the available memory allows, once, and raises the
/// `oom_score_adj` of the build.
pub fn apply(ctx: &Ctx, cmd: &mut Command) -> Result<(), String> {
    let Some(subcommand) = ctx.subcommand.as_deref() else {
        return Ok(());
    };
    if NOT_BUILDING.contains(&subcommand) {
        return Ok(());
    }
    limit_jobs(ctx, cmd);
    raise_oom_score_adj(&ctx.cfg);
    Ok(())
}

/// The memory to count for each build job, in bytes, from `[ship]
/// mem-per-job`: `None` when memory-based limits are disabled. A value that
/// makes no sense is reported in a warning and the default is used.
pub fn mem_per_job(cfg: &Config) -> Option<u64> {
    parse_mem_per_job(cfg.ship("mem-per-job")).unwrap_or_else(|shown| {
        warn(&format!(
            "ignoring invalid [ship] mem-per-job = {shown} (expected a size such as \"2G\")"
        ));
        Some(DEFAULT_MEM_PER_JOB)
    })
}

/// Raises the Linux `oom_score_adj` of this process, which every process it
/// starts inherits, to `[ship] oom-score-adj` (default 500), unless it is
/// that high already or the setting is `false`. Raising it needs no
/// privilege; failing to is a warning. Does nothing on other systems.
pub fn raise_oom_score_adj(cfg: &Config) {
    #[cfg(target_os = "linux")]
    match parse_oom_score_adj(cfg.ship("oom-score-adj")) {
        Ok(Some(adj)) => linux::raise_oom_score_adj(adj),
        Ok(None) => {}
        Err(shown) => {
            warn(&format!("ignoring invalid [ship] oom-score-adj = {shown}"));
            linux::raise_oom_score_adj(DEFAULT_OOM_SCORE_ADJ);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cfg;
}

/// Where the available memory is read from: the system, or a function given
/// in its place (the tests of the scheduler have no other way to be short of
/// memory).
pub struct Memory(Box<dyn FnMut() -> Option<u64> + Send>);

impl Memory {
    /// The memory of this machine: see [`available`].
    pub fn system() -> Memory {
        Memory(Box::new(available))
    }

    /// A source that answers what `source` returns, in bytes.
    pub fn from_fn(source: impl FnMut() -> Option<u64> + Send + 'static) -> Memory {
        Memory(Box::new(source))
    }

    /// The memory available now, in bytes; `None` when it cannot be told.
    pub fn available(&mut self) -> Option<u64> {
        (self.0)()
    }
}

impl std::fmt::Debug for Memory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Memory")
    }
}

fn warn(msg: &str) {
    eprintln!("ship: warning: {msg}");
}

/// Renders a setting for a warning.
fn show(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Whether a setting's text turns the feature off.
fn is_off(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "false" | "no" | "off" | "none"
    )
}

/// `[ship] mem-per-job` in bytes: `Ok(None)` when the job limit is disabled,
/// `Err` with the offending text when the value makes no sense.
fn parse_mem_per_job(value: Option<Value>) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(Some(DEFAULT_MEM_PER_JOB));
    };
    let bytes = match &value {
        Value::Boolean(false) => return Ok(None),
        Value::Boolean(true) => return Ok(Some(DEFAULT_MEM_PER_JOB)),
        Value::Integer(i) => u64::try_from(*i).ok(),
        Value::String(s) if is_off(s) => return Ok(None),
        Value::String(s) => crate::config::parse_size(s),
        _ => None,
    };
    match bytes {
        Some(0) => Ok(None),
        Some(bytes) if bytes >= MIN_MEM_PER_JOB => Ok(Some(bytes)),
        _ => Err(show(&value)),
    }
}

/// `[ship] oom-score-adj`: `Ok(None)` when disabled, `Err` with the offending
/// text when the value makes no sense.
#[cfg(any(target_os = "linux", test))]
fn parse_oom_score_adj(value: Option<Value>) -> Result<Option<i64>, String> {
    let Some(value) = value else {
        return Ok(Some(DEFAULT_OOM_SCORE_ADJ));
    };
    let adj = match &value {
        Value::Boolean(false) => return Ok(None),
        Value::Boolean(true) => return Ok(Some(DEFAULT_OOM_SCORE_ADJ)),
        Value::Integer(i) => Some(*i),
        Value::String(s) if is_off(s) => return Ok(None),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    match adj {
        Some(adj) if (0..=1000).contains(&adj) => Ok(Some(adj)),
        _ => Err(show(&value)),
    }
}

/// Whether the user already chose the number of jobs, in one of the places
/// cargo reads it from.
fn jobs_chosen(ctx: &Ctx) -> bool {
    ctx.option("-j").is_some()
        || ctx.option("--jobs").is_some()
        // `-j8`
        || ctx.subcommand_args().iter().any(|a| {
            a.to_str()
                .and_then(|a| a.strip_prefix("-j"))
                .is_some_and(|n| !n.is_empty())
        })
        || std::env::var_os("CARGO_BUILD_JOBS").is_some()
        || ctx.cfg.get("build.jobs").is_some()
}

/// Whether cargo was asked to be quiet.
fn quiet(ctx: &Ctx) -> bool {
    ctx.subcommand_args().iter().any(|a| {
        a == "--quiet"
            || a.to_str().is_some_and(|a| {
                // A group of short flags, such as `-q` or `-rq`.
                a.starts_with('-')
                    && !a.starts_with("--")
                    && !a.starts_with("-j")
                    && a.contains('q')
            })
    })
}

/// The number of jobs `available` bytes of memory allow at `per_job` bytes
/// each, if that is fewer than the `cpus` jobs cargo would run.
fn job_limit(available: u64, per_job: u64, cpus: usize) -> Option<usize> {
    let jobs = usize::try_from(available / per_job.max(1))
        .unwrap_or(usize::MAX)
        .max(1);
    (jobs < cpus).then_some(jobs)
}

fn limit_jobs(ctx: &Ctx, cmd: &mut Command) {
    let Some(per_job) = mem_per_job(&ctx.cfg) else {
        return;
    };
    if jobs_chosen(ctx) {
        return;
    }
    let Some(available) = available() else {
        return;
    };
    let Ok(cpus) = std::thread::available_parallelism() else {
        return;
    };
    if let Some(jobs) = job_limit(available, per_job, cpus.get()) {
        cmd.env("CARGO_BUILD_JOBS", jobs.to_string());
        // Worth a line only when it costs real parallelism: on a machine
        // with many cores, losing a few of them to memory is the normal case.
        if !quiet(ctx) && jobs * 2 <= cpus.get() {
            eprintln!(
                "ship: {:.1} GiB of memory available, limiting build to {jobs} job{}",
                available as f64 / (1u64 << 30) as f64,
                if jobs == 1 { "" } else { "s" },
            );
        }
    }
}

/// The memory, in bytes, that can be used now without pushing anything into
/// swap, where that can be told: see the [module documentation](self). On
/// Linux this reads `/proc/meminfo` and the few files of the memory limits of
/// the cgroup this process is in, some tens of microseconds.
#[cfg(target_os = "linux")]
pub fn available() -> Option<u64> {
    linux::available_memory()
}

/// The memory, in bytes, that can be used now without pushing anything into
/// swap: the free, inactive and purgeable pages.
#[cfg(target_os = "macos")]
pub fn available() -> Option<u64> {
    // LIBC: oscall 0.1.13 has nothing for the host's memory statistics
    // (host_statistics64 with HOST_VM_INFO64, mach_host_self), only
    // `oscall::mem::page_size`.
    // SAFETY: host_statistics64 fills `stats`, a plain struct of counters,
    // and is told its size in `count`.
    unsafe {
        let mut stats: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        #[allow(deprecated)]
        let host = libc::mach_host_self();
        let ret = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stats).cast(),
            &mut count,
        );
        if ret != 0 {
            return None;
        }
        let pages = u64::from(stats.free_count)
            + u64::from(stats.inactive_count)
            + u64::from(stats.purgeable_count);
        Some(pages * oscall::mem::page_size() as u64)
    }
}

/// Not known here. (On Windows it would be `ullAvailPhys` from
/// `GlobalMemoryStatusEx`.)
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn available() -> Option<u64> {
    None
}

/// Parsers for the Linux files this module reads, as pure functions.
#[cfg(any(target_os = "linux", test))]
mod parse {
    /// A field of `/proc/meminfo`, such as `MemAvailable`, in bytes.
    pub fn meminfo(text: &str, field: &str) -> Option<u64> {
        let rest = text
            .lines()
            .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))?;
        let mut words = rest.split_whitespace();
        let number: u64 = words.next()?.parse().ok()?;
        match words.next() {
            Some("kB") => number.checked_mul(1024),
            None => Some(number),
            Some(_) => None,
        }
    }

    /// The path of the cgroup v2 a process is in, from its
    /// `/proc/<pid>/cgroup`: the `0::/path` line.
    pub fn cgroup_path(text: &str) -> Option<&str> {
        let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
        // Seen from outside the cgroup namespace of the cgroup's root.
        let path = path.strip_suffix(" (deleted)").unwrap_or(path);
        path.starts_with('/').then_some(path)
    }

    /// A cgroup limit file such as `memory.max`: `Some(None)` for `max`.
    pub fn limit(text: &str) -> Option<Option<u64>> {
        match text.trim() {
            "max" => Some(None),
            number => number.parse().ok().map(Some),
        }
    }

    /// A field of a flat keyed cgroup file such as `memory.stat`.
    pub fn keyed(text: &str, key: &str) -> Option<u64> {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(' ')?;
            (k == key).then(|| v.trim().parse().ok())?
        })
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::parse;
    use std::fs;
    use std::path::{Path, PathBuf};

    const CGROUP_ROOT: &str = "/sys/fs/cgroup";

    fn read(path: impl AsRef<Path>) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    /// The directory of a cgroup under the cgroup v2 mount at `root`.
    fn cgroup_dir(root: &Path, path: &str) -> PathBuf {
        root.join(path.trim_start_matches('/'))
    }

    fn own_cgroup() -> Option<String> {
        parse::cgroup_path(&read("/proc/self/cgroup")?).map(str::to_string)
    }

    pub fn available_memory() -> Option<u64> {
        let available = parse::meminfo(&read("/proc/meminfo")?, "MemAvailable")?;
        let headroom = own_cgroup().and_then(|path| cgroup_headroom(Path::new(CGROUP_ROOT), &path));
        Some(headroom.map_or(available, |h| h.min(available)))
    }

    /// What is left under the tightest memory limit of the cgroup at `path`
    /// and its ancestors; `None` when none of them has a limit.
    pub fn cgroup_headroom(root: &Path, path: &str) -> Option<u64> {
        let top = cgroup_dir(root, "");
        let mut headroom: Option<u64> = None;
        for dir in cgroup_dir(root, path).ancestors() {
            if !dir.starts_with(&top) {
                break;
            }
            let limit = ["memory.max", "memory.high"]
                .iter()
                .filter_map(|file| parse::limit(&read(dir.join(file))?)?)
                .min();
            if let Some(limit) = limit
                && let Some(current) = read(dir.join("memory.current"))
                && let Ok(current) = current.trim().parse::<u64>()
            {
                // File cache that was not used lately is given back as soon
                // as the memory is wanted; it does not count as used.
                let cache = read(dir.join("memory.stat"))
                    .and_then(|stat| parse::keyed(&stat, "inactive_file"))
                    .unwrap_or(0);
                let left = limit.saturating_sub(current.saturating_sub(cache));
                headroom = Some(headroom.map_or(left, |h| h.min(left)));
            }
            if dir == top {
                break;
            }
        }
        headroom
    }

    /// Raises the `oom_score_adj` of this process, which is inherited, to
    /// `adj`. Raising it needs no privilege.
    pub fn raise_oom_score_adj(adj: i64) {
        const FILE: &str = "/proc/self/oom_score_adj";
        let current = read(FILE).and_then(|t| t.trim().parse::<i64>().ok());
        if current.is_some_and(|current| current >= adj) {
            return;
        }
        if let Err(e) = fs::write(FILE, adj.to_string()) {
            super::warn(&format!("cannot set oom_score_adj to {adj}: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::ffi::OsString;

    const MEMINFO: &str = "\
MemTotal:       16303428 kB
MemFree:          812340 kB
MemAvailable:    5452595 kB
Buffers:          104384 kB
SwapCached:        56828 kB
SwapTotal:       8388604 kB
SwapFree:        2403376 kB
HugePages_Total:       0
";

    #[test]
    fn meminfo() {
        assert_eq!(
            parse::meminfo(MEMINFO, "MemAvailable"),
            Some(5452595 * 1024)
        );
        assert_eq!(parse::meminfo(MEMINFO, "SwapTotal"), Some(8388604 * 1024));
        assert_eq!(parse::meminfo(MEMINFO, "HugePages_Total"), Some(0));
        // Not a prefix match.
        assert_eq!(parse::meminfo(MEMINFO, "Swap"), None);
        assert_eq!(parse::meminfo(MEMINFO, "Missing"), None);
        assert_eq!(
            parse::meminfo("MemAvailable: lots kB\n", "MemAvailable"),
            None
        );
        assert_eq!(parse::meminfo("", "MemAvailable"), None);
    }

    #[test]
    fn cgroup_paths() {
        assert_eq!(parse::cgroup_path("0::/3\n"), Some("/3"));
        assert_eq!(parse::cgroup_path("0::/\n"), Some("/"));
        assert_eq!(
            parse::cgroup_path(
                "1:name=systemd:/x\n0::/user.slice/user-1000.slice/session-2.scope\n"
            ),
            Some("/user.slice/user-1000.slice/session-2.scope")
        );
        assert_eq!(parse::cgroup_path("0::/gone (deleted)\n"), Some("/gone"));
        // cgroup v1 only.
        assert_eq!(parse::cgroup_path("5:memory:/x\n1:cpu:/x\n"), None);
        assert_eq!(parse::cgroup_path(""), None);
    }

    #[test]
    fn cgroup_files() {
        assert_eq!(parse::limit("max\n"), Some(None));
        assert_eq!(parse::limit("1073741824\n"), Some(Some(1 << 30)));
        assert_eq!(parse::limit("0\n"), Some(Some(0)));
        assert_eq!(parse::limit("\n"), None);
        let stat = "anon 1000\nfile 5000\ninactive_file 3000\nactive_file 2000\n";
        assert_eq!(parse::keyed(stat, "inactive_file"), Some(3000));
        assert_eq!(parse::keyed(stat, "file"), Some(5000));
        assert_eq!(parse::keyed(stat, "shmem"), None);
    }

    #[test]
    fn job_limits() {
        const G: u64 = 1 << 30;
        // 5.2 GiB at 2 GiB a job.
        assert_eq!(job_limit(52 * G / 10, 2 * G, 16), Some(2));
        assert_eq!(job_limit(8 * G, DEFAULT_MEM_PER_JOB, 16), Some(5));
        // Never fewer than one job.
        assert_eq!(job_limit(G / 2, 2 * G, 16), Some(1));
        assert_eq!(job_limit(0, 2 * G, 16), Some(1));
        // Never more than cargo would run, and nothing to say then.
        assert_eq!(job_limit(64 * G, 2 * G, 16), None);
        assert_eq!(job_limit(32 * G, 2 * G, 16), None);
        assert_eq!(job_limit(G, 2 * G, 1), None);
    }

    fn s(text: &str) -> Option<Value> {
        Some(Value::String(text.into()))
    }

    #[test]
    fn mem_per_job_values() {
        assert_eq!(parse_mem_per_job(None), Ok(Some(DEFAULT_MEM_PER_JOB)));
        assert_eq!(parse_mem_per_job(s("2G")), Ok(Some(2 << 30)));
        assert_eq!(parse_mem_per_job(s("1500M")), Ok(Some(1500 << 20)));
        assert_eq!(parse_mem_per_job(s("false")), Ok(None));
        assert_eq!(parse_mem_per_job(s("0")), Ok(None));
        assert_eq!(parse_mem_per_job(Some(Value::Boolean(false))), Ok(None));
        assert_eq!(parse_mem_per_job(Some(Value::Integer(0))), Ok(None));
        assert_eq!(
            parse_mem_per_job(Some(Value::Integer(1 << 31))),
            Ok(Some(1 << 31))
        );
        // Surely meant as gigabytes; not guessed at.
        assert_eq!(parse_mem_per_job(Some(Value::Integer(2))), Err("2".into()));
        assert_eq!(parse_mem_per_job(s("lots")), Err("lots".into()));
    }

    #[test]
    fn oom_score_adj() {
        assert_eq!(parse_oom_score_adj(None), Ok(Some(DEFAULT_OOM_SCORE_ADJ)));
        assert_eq!(
            parse_oom_score_adj(Some(Value::Integer(300))),
            Ok(Some(300))
        );
        assert_eq!(parse_oom_score_adj(s("1000")), Ok(Some(1000)));
        assert_eq!(parse_oom_score_adj(Some(Value::Boolean(false))), Ok(None));
        assert_eq!(parse_oom_score_adj(s("off")), Ok(None));
        assert_eq!(
            parse_oom_score_adj(Some(Value::Integer(-100))),
            Err("-100".into())
        );
        assert_eq!(parse_oom_score_adj(s("1001")), Err("1001".into()));
    }

    fn ctx(args: &[&str], config: &str) -> Ctx {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        Ctx {
            cfg: Config::from_toml(config).unwrap(),
            cwd: Default::default(),
            toolchain: None,
            subcommand: args.first().and_then(|a| a.to_str()).map(str::to_string),
            args,
        }
    }

    #[test]
    fn chosen_jobs() {
        // CARGO_BUILD_JOBS in the environment of the tests would hide what
        // is being tested.
        if std::env::var_os("CARGO_BUILD_JOBS").is_some() {
            return;
        }
        assert!(!jobs_chosen(&ctx(&["build", "--release"], "")));
        assert!(jobs_chosen(&ctx(&["build", "-j", "4"], "")));
        assert!(jobs_chosen(&ctx(&["build", "-j4"], "")));
        assert!(jobs_chosen(&ctx(&["build", "--jobs=4"], "")));
        assert!(jobs_chosen(&ctx(&["build"], "[build]\njobs = 8\n")));
        // An argument of the program, not of cargo.
        assert!(!jobs_chosen(&ctx(&["run", "--", "-j", "4"], "")));
    }

    #[test]
    fn quiet_flag() {
        assert!(quiet(&ctx(&["build", "-q"], "")));
        assert!(quiet(&ctx(&["build", "--quiet"], "")));
        assert!(quiet(&ctx(&["build", "-rq"], "")));
        assert!(!quiet(&ctx(&["build", "--release"], "")));
        assert!(!quiet(&ctx(&["build", "--frozen"], "")));
        assert!(!quiet(&ctx(&["run", "--", "-q"], "")));
    }

    /// A stand-in for a cgroup v2 mount, of plain files.
    #[cfg(target_os = "linux")]
    struct FakeCgroups(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl FakeCgroups {
        fn new(name: &str) -> FakeCgroups {
            let dir = std::env::temp_dir().join(format!("ship-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            FakeCgroups(dir)
        }

        fn file(&self, path: &str, text: &str) {
            let file = self.0.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for FakeCgroups {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom() {
        let fs = FakeCgroups::new("headroom");
        // No limit anywhere.
        fs.file("a/b/memory.max", "max\n");
        fs.file("a/b/memory.high", "max\n");
        fs.file("a/b/memory.current", "5000\n");
        fs.file("a/memory.max", "max\n");
        assert_eq!(linux::cgroup_headroom(&fs.0, "/a/b"), None);
        assert_eq!(linux::cgroup_headroom(&fs.0, "/"), None);
        assert_eq!(linux::cgroup_headroom(&fs.0, "/missing"), None);
        // A limit on an ancestor; unused file cache is not counted as used.
        fs.file("a/memory.max", "10000\n");
        fs.file("a/memory.current", "7000\n");
        fs.file("a/memory.stat", "anon 2000\ninactive_file 3000\n");
        assert_eq!(linux::cgroup_headroom(&fs.0, "/a/b"), Some(6000));
        // The tightest limit wins, and `memory.high` is one.
        fs.file("a/b/memory.high", "5500\n");
        assert_eq!(linux::cgroup_headroom(&fs.0, "/a/b"), Some(500));
        fs.file("a/b/memory.current", "9000\n");
        assert_eq!(linux::cgroup_headroom(&fs.0, "/a/b"), Some(0));
    }

    #[test]
    fn injected_source() {
        let mut values = vec![None, Some(7), Some(3)];
        let mut memory = Memory::from_fn(move || values.pop().flatten());
        assert_eq!(memory.available(), Some(3));
        assert_eq!(memory.available(), Some(7));
        assert_eq!(memory.available(), None);
        // The real one answers on the systems it knows, and plausibly.
        let real = Memory::system().available();
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(real.is_some_and(|bytes| bytes > 0));
        } else {
            assert_eq!(real, None);
        }
    }

    #[test]
    fn mem_per_job_setting() {
        if std::env::var_os("SHIP_MEM_PER_JOB").is_some() {
            return;
        }
        let cfg = |text| Config::from_toml(text).unwrap();
        assert_eq!(mem_per_job(&cfg("")), Some(DEFAULT_MEM_PER_JOB));
        assert_eq!(
            mem_per_job(&cfg("[ship]\nmem-per-job = '2G'\n")),
            Some(2 << 30)
        );
        assert_eq!(mem_per_job(&cfg("[ship]\nmem-per-job = false\n")), None);
        assert_eq!(mem_per_job(&cfg("[ship]\nmem-per-job = 0\n")), None);
    }
}
