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
//!   processes a build starts, `0` to `1000`. Default `500`; `false` leaves
//!   it alone. When the machine does run out of memory this makes the
//!   kernel kill a compiler, which only has to be started again, before a
//!   browser or a desktop session. It is only ever raised. See
//!   [`OomScore`].
//!
//!   It is given to the compilers and the build scripts, each as it is
//!   started, and to what they start in turn (a linker, a C compiler). It
//!   is not given to `ship` itself, nor to the program `ship run` becomes
//!   or to the tests `ship test` runs: those are the user's programs, and
//!   an unprivileged process cannot lower the value again.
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
//! Nothing here can fail a build.

use crate::config::Config;
use toml::Value;

/// The memory counted per job when `[ship] mem-per-job` is not set: 1.5 GiB.
pub const DEFAULT_MEM_PER_JOB: u64 = 3 << 29;

/// Sizes smaller than this are taken for a mistake (`mem-per-job = 2`).
const MIN_MEM_PER_JOB: u64 = 1 << 20;

/// The `oom_score_adj` used when `[ship] oom-score-adj` is not set.
#[cfg(any(target_os = "linux", test))]
const DEFAULT_OOM_SCORE_ADJ: i64 = 500;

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

/// Does nothing, and is only kept for the callers it has.
///
/// It used to raise the `oom_score_adj` of `ship` itself, which everything
/// `ship` starts inherited: the program of `ship run` and the tests of
/// `ship test` as well, for good. The value is now given to the processes
/// of the build alone, as each is started: see [`OomScore`], which
/// [`crate::prio::Priority::from_config`] reads and
/// [`crate::prio::Priority::build_child`] applies. A caller that builds
/// through [`crate::build`] has nothing to do.
pub fn raise_oom_score_adj(cfg: &Config) {
    let _ = cfg;
}

/// The Linux `oom_score_adj` to give the processes a build starts: what
/// `[ship] oom-score-adj` asks for. Nothing on other systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OomScore {
    /// The value to raise to; `None` leaves the processes alone.
    adj: Option<u16>,
}

impl OomScore {
    /// What the configuration asks for: `[ship] oom-score-adj`, 500 when
    /// it is not set. A value that makes no sense is a warning (once per
    /// run of `ship`), and the default is used. On systems other than
    /// Linux the setting is not looked at.
    pub fn from_config(cfg: &Config) -> OomScore {
        #[cfg(target_os = "linux")]
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            static WARNED: AtomicBool = AtomicBool::new(false);
            let adj = parse_oom_score_adj(cfg.ship("oom-score-adj")).unwrap_or_else(|shown| {
                if !WARNED.swap(true, Ordering::Relaxed) {
                    warn(&format!("ignoring invalid [ship] oom-score-adj = {shown}"));
                }
                Some(DEFAULT_OOM_SCORE_ADJ)
            });
            OomScore {
                adj: adj.and_then(|adj| u16::try_from(adj).ok()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            OomScore::default()
        }
    }

    /// Makes the process `cmd` starts raise its own `oom_score_adj` to
    /// this value before it becomes the program, unless it is that high
    /// already: the process and what it starts are the first to go when
    /// memory runs out, and the process that starts it is left as it was.
    /// Raising the value needs no privilege; if it cannot be done the
    /// process starts all the same.
    pub fn apply_to_child(&self, cmd: &mut std::process::Command) {
        #[cfg(target_os = "linux")]
        if let Some(adj) = self.adj {
            linux::raise_in_child(cmd, adj);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (self.adj, cmd);
    }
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
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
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

    /// Has the process `cmd` starts raise its `oom_score_adj` to `adj`,
    /// between the fork and the exec.
    pub fn raise_in_child(cmd: &mut std::process::Command, adj: u16) {
        use std::os::unix::process::CommandExt;
        // The text is made here: the child must not allocate.
        let mut text = [0u8; 5];
        let mut len = 0;
        for digit in adj.to_string().bytes().take(text.len()) {
            text[len] = digit;
            len += 1;
        }
        // SAFETY: the closure runs in the forked child, where only
        // async-signal-safe things may be done: it makes four system
        // calls on a file it opens itself, with buffers on its stack, and
        // neither allocates nor takes a lock.
        unsafe {
            cmd.pre_exec(move || {
                raise_own(&text[..len]);
                Ok(())
            });
        }
    }

    /// Raises the `oom_score_adj` of the calling process to the number
    /// written in `text`, unless it is that high already. Async-signal-
    /// safe; what fails is left at that.
    fn raise_own(text: &[u8]) {
        use oscall::raw::linux::syscall;
        const FILE: &[u8] = b"/proc/self/oom_score_adj\0";
        const AT_FDCWD: usize = -100isize as usize;
        const O_RDWR: usize = 0o2;
        const O_CLOEXEC: usize = 0o2000000;
        let number = |digits: &[u8]| -> Option<i64> {
            let (negative, digits) = match digits.split_first() {
                Some((b'-', rest)) => (true, rest),
                _ => (false, digits),
            };
            let mut value: i64 = 0;
            let mut any = false;
            for &byte in digits {
                if !byte.is_ascii_digit() {
                    break;
                }
                value = value * 10 + i64::from(byte - b'0');
                any = true;
            }
            any.then_some(if negative { -value } else { value })
        };
        // SAFETY: openat is given a NUL-terminated path; read and write
        // get buffers of this frame with their lengths; the descriptor is
        // the one just opened and is closed before returning.
        unsafe {
            let Ok(fd) = syscall!(OPENAT, AT_FDCWD, FILE.as_ptr() as usize, O_RDWR | O_CLOEXEC)
            else {
                return;
            };
            let mut current = [0u8; 16];
            let read = syscall!(READ, fd, current.as_mut_ptr() as usize, current.len());
            let current = read.ok().and_then(|n| number(&current[..n.min(16)]));
            // Only ever raised: a value that is as high already, or that
            // cannot be read, is left alone.
            if matches!((current, number(text)), (Some(now), Some(wanted)) if now < wanted) {
                let _ = syscall!(WRITE, fd, text.as_ptr() as usize, text.len());
            }
            let _ = syscall!(CLOSE, fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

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

    #[test]
    fn oom_score_setting() {
        if std::env::var_os("SHIP_OOM_SCORE_ADJ").is_some() {
            return;
        }
        let score = |text| OomScore::from_config(&Config::from_toml(text).unwrap());
        let off = OomScore::default();
        assert_eq!(off.adj, None);
        assert_eq!(score("[ship]\noom-score-adj = false\n"), off);
        if cfg!(target_os = "linux") {
            assert_eq!(score("").adj, Some(500));
            assert_eq!(score("[ship]\noom-score-adj = 300\n").adj, Some(300));
            assert_eq!(score("[ship]\noom-score-adj = 'x'\n").adj, Some(500));
        } else {
            assert_eq!(score("[ship]\noom-score-adj = 300\n"), off);
        }
    }

    /// The value is raised in the process started and nowhere else: not in
    /// this one, which is where `ship run` and `ship test` start the
    /// user's programs from.
    #[cfg(target_os = "linux")]
    #[test]
    fn oom_score_is_raised_in_the_child_only() {
        use std::process::Command;
        const FILE: &str = "/proc/self/oom_score_adj";
        let own = || -> i64 {
            std::fs::read_to_string(FILE)
                .unwrap()
                .trim()
                .parse()
                .unwrap()
        };
        let child = |score: OomScore| -> i64 {
            let mut cmd = Command::new("cat");
            cmd.arg(FILE);
            score.apply_to_child(&mut cmd);
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
        };
        let before = own();
        // Nothing asked: inherited as it is.
        assert_eq!(child(OomScore::default()), before);
        // Never lowered.
        if before > 0 {
            let lower = u16::try_from(before - 1).unwrap();
            assert_eq!(child(OomScore { adj: Some(lower) }), before);
        }
        // Raised, in the child.
        if before < 1000 {
            let higher = u16::try_from((before + 1).max(500)).unwrap();
            assert_eq!(child(OomScore { adj: Some(higher) }), i64::from(higher));
            assert_eq!(child(OomScore { adj: Some(1000) }), 1000);
        }
        // What the driver still calls changes nothing here.
        raise_oom_score_adj(&Config::from_toml("[ship]\noom-score-adj = 1000\n").unwrap());
        assert_eq!(own(), before);
        assert_eq!(child(OomScore::default()), before);
    }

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
