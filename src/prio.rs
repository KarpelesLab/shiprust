//! Lowers the CPU and I/O priority of the build.
//!
//! A build should never make the machine it runs on sluggish, so `ship`
//! lowers its own priority before it starts the first compiler. The
//! compilers, the linker, build scripts and the tests `ship test` runs
//! inherit it.
//!
//! Settings, in the `[ship]` table of a cargo `config.toml` (or as the
//! environment variable given in parentheses):
//!
//! - `nice` (`SHIP_NICE`): the niceness to run at, `0` to `19`. Default
//!   `10`; `false` leaves the CPU priority alone. `ship` only ever raises the
//!   niceness: under `nice -n 15 ship build` the build stays at 15.
//!   On Windows any value starts the processes of the build in the "below
//!   normal" priority class instead.
//! - `ionice` (`SHIP_IONICE`): the I/O scheduling class. Default `"idle"`;
//!   `"best-effort"` or `"best-effort:N"` (`N` from `0` to `7`, default `7`,
//!   the lowest) is the milder choice; `false` or `"none"` leaves the I/O
//!   priority alone. Like `nice` this only ever lowers the priority.
//!   Linux, and macOS (where `"idle"` is the `IOPOL_THROTTLE` disk policy and
//!   `"best-effort"` is `IOPOL_UTILITY`); ignored elsewhere.
//! - `nice-run` (`SHIP_NICE_RUN`): whether the program `ship run` starts is
//!   lowered too. Default `false`, see below.
//!
//! # Why `idle`
//!
//! The Linux I/O priority is only honoured by the BFQ and mq-deadline
//! schedulers (with `none` or kyber, usual for NVMe, it changes nothing).
//! mq-deadline looks at the class alone, so `best-effort:7` is the same as
//! no setting at all there, and `idle` is the only value that works with
//! both. Neither scheduler starves the idle class: BFQ serves it at least
//! every 200 ms and mq-deadline ages its requests (`prio_aging_expire`, 10 s
//! by default), so a build under heavy foreign I/O gets slow, not stuck.
//!
//! # `ship run`
//!
//! An unprivileged process cannot undo a niceness, and `ship run` becomes
//! the program it built. A server or a game under development should not run
//! at low priority, so by default the program runs at the priority `ship`
//! was started with, and only the build before it is lowered, where that can
//! be done:
//!
//! - on Linux, niceness and I/O priority belong to a thread and are
//!   inherited from the thread that starts a process: the build runs on a
//!   thread of its own, which lowers itself, and the program is started
//!   from the main thread, which did not;
//! - on Windows the priority class is given to each compiler as it is
//!   started;
//! - elsewhere (macOS, the BSDs) the priority belongs to the process, and
//!   the build of `ship run` is not lowered.
//!
//! `nice-run = true` lowers the program like the build. Tests are a batch
//! job like the build and are always lowered.
//!
//! Nothing here can fail a build: a priority that cannot be set is a one-line
//! warning.

use crate::config::Config;
use std::process::Command;
use toml::Value;

/// The niceness used when `[ship] nice` is not set.
const DEFAULT_NICE: i32 = 10;

/// An I/O priority to give the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IoPrio {
    /// Served when nobody else wants the disk.
    Idle,
    /// The normal class, at a level from 0 (highest) to 7 (lowest).
    BestEffort(u8),
}

/// The I/O priority used when `[ship] ionice` is not set.
const DEFAULT_IONICE: IoPrio = IoPrio::Idle;

/// The priority to give a build: what `[ship] nice` and `[ship] ionice`
/// ask for, and for the processes of the build themselves, which are the
/// ones to go first when memory runs out, `[ship] oom-score-adj`
/// ([`crate::mem::OomScore`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Priority {
    nice: Option<i32>,
    ionice: Option<IoPrio>,
    oom: crate::mem::OomScore,
}

impl Priority {
    /// The priority the configuration asks for. A value that makes no
    /// sense is a warning, and the default is used.
    pub fn from_config(cfg: &Config) -> Priority {
        Priority {
            nice: setting(cfg.ship("nice"), "nice", Some(DEFAULT_NICE), parse_nice),
            ionice: setting(
                cfg.ship("ionice"),
                "ionice",
                Some(DEFAULT_IONICE),
                parse_ionice,
            ),
            oom: crate::mem::OomScore::from_config(cfg),
        }
    }

    /// No change of priority.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn unchanged() -> Priority {
        Priority::default()
    }

    /// Whether `ship run` lowers the program it starts as well:
    /// `[ship] nice-run`.
    pub fn nice_run(cfg: &Config) -> bool {
        cfg.ship_bool("nice-run").unwrap_or(false)
    }

    /// Lowers the priority of whoever calls: on Linux the calling thread,
    /// and with it the threads and processes it starts from then on; on
    /// the other Unix systems the whole process. Nothing on Windows, where
    /// each process is started with its priority
    /// ([`Priority::lower_child`]).
    pub fn lower_self(&self) {
        if let Some(nice) = self.nice
            && let Err(e) = set_nice(nice)
        {
            warn(&format!("cannot set niceness {nice}: {e}"));
        }
        if let Some(ionice) = self.ionice
            && let Err(e) = set_ionice(ionice)
        {
            warn(&format!("cannot set I/O priority: {e}"));
        }
    }

    /// Prepares a process of the build itself, a compiler or a build
    /// script: [`Priority::lower_child`], and on Linux the process raises
    /// its `oom_score_adj` before it becomes the program
    /// ([`crate::mem::OomScore::apply_to_child`]). Not for the programs
    /// of the user (`ship run`, the tests of `ship test`), which keep the
    /// score `ship` was started with: `lower_child` is the one for those.
    pub fn build_child(&self, cmd: &mut Command) {
        self.lower_child(cmd);
        self.oom.apply_to_child(cmd);
        // Linux lowers the thread that starts the build's processes, which
        // inherit it. The other Unix systems keep one niceness for the whole
        // process, so there the child lowers itself before it becomes the
        // program: `ship` stays as it is for what `ship run` starts.
        #[cfg(all(unix, not(target_os = "linux")))]
        if let Some(nice) = self.nice {
            use std::os::unix::process::CommandExt;
            // SAFETY: the closure runs in the child between fork and exec
            // and makes only system calls that take plain integers
            // (getpriority, setpriority): nothing is allocated or locked.
            unsafe {
                cmd.pre_exec(move || {
                    // LIBC: oscall 0.1.13 has getpriority/setpriority on
                    // Linux only. A failure is not worth stopping the
                    // build for.
                    if libc::getpriority(libc::PRIO_PROCESS, 0) < nice {
                        libc::setpriority(libc::PRIO_PROCESS, 0, nice);
                    }
                    Ok(())
                });
            }
        }
    }

    /// Gives a process about to be started this priority, where it is not
    /// inherited from `ship`: on Windows, the "below normal" class.
    pub fn lower_child(&self, cmd: &mut Command) {
        #[cfg(windows)]
        if self.nice.is_some() {
            use std::os::windows::process::CommandExt;
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
            cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
        }
        #[cfg(not(windows))]
        let _ = cmd;
    }
}

fn warn(msg: &str) {
    eprintln!("ship: warning: {msg}");
}

/// Parses a setting, falling back to `default` (with a warning) when the
/// value makes no sense.
fn setting<T: Copy>(
    value: Option<Value>,
    key: &str,
    default: Option<T>,
    parse: fn(&Value) -> Result<Option<T>, ()>,
) -> Option<T> {
    let Some(value) = value else {
        return default;
    };
    parse(&value).unwrap_or_else(|()| {
        let shown = match &value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        warn(&format!("ignoring invalid [ship] {key} = {shown}"));
        default
    })
}

/// The meaning of a word used in place of a value: `Some(false)` to disable
/// the feature, `Some(true)` for its default.
fn switch(word: &str) -> Option<bool> {
    match word.trim().to_ascii_lowercase().as_str() {
        "false" | "no" | "off" | "none" => Some(false),
        "true" | "yes" | "on" | "" => Some(true),
        _ => None,
    }
}

/// `[ship] nice`: `Ok(None)` when disabled.
fn parse_nice(value: &Value) -> Result<Option<i32>, ()> {
    let level = match value {
        Value::Boolean(false) => return Ok(None),
        Value::Boolean(true) => return Ok(Some(DEFAULT_NICE)),
        Value::Integer(i) => *i,
        Value::String(s) => match switch(s) {
            Some(false) => return Ok(None),
            Some(true) => return Ok(Some(DEFAULT_NICE)),
            None => s.trim().parse().map_err(|_| ())?,
        },
        _ => return Err(()),
    };
    if (0..=19).contains(&level) {
        Ok(Some(level as i32))
    } else {
        Err(())
    }
}

/// `[ship] ionice`: `Ok(None)` when disabled.
fn parse_ionice(value: &Value) -> Result<Option<IoPrio>, ()> {
    let text = match value {
        Value::Boolean(false) => return Ok(None),
        Value::Boolean(true) => return Ok(Some(DEFAULT_IONICE)),
        Value::String(s) => s.trim().to_ascii_lowercase(),
        _ => return Err(()),
    };
    match switch(&text) {
        Some(false) => return Ok(None),
        Some(true) => return Ok(Some(DEFAULT_IONICE)),
        None => {}
    }
    let (class, level) = match text.split_once(':') {
        Some((class, level)) => (class.trim(), Some(level.trim())),
        None => (text.as_str(), None),
    };
    match (class, level) {
        ("idle", None) => Ok(Some(IoPrio::Idle)),
        ("best-effort" | "besteffort" | "be", None) => Ok(Some(IoPrio::BestEffort(7))),
        ("best-effort" | "besteffort" | "be", Some(level)) => match level.parse::<u8>() {
            Ok(level) if level <= 7 => Ok(Some(IoPrio::BestEffort(level))),
            _ => Err(()),
        },
        _ => Err(()),
    }
}

/// Raises the niceness of this process to `nice`, unless it is already at
/// least that nice.
#[cfg(target_os = "linux")]
fn set_nice(nice: i32) -> Result<(), String> {
    use oscall::thread::linux;
    // Linux keeps the niceness per thread; what this thread starts inherits
    // it.
    if linux::nice().is_ok_and(|current| current >= nice) {
        return Ok(());
    }
    linux::set_nice(nice).map_err(|e| e.to_string())
}

/// As on Linux, for the other Unix systems.
#[cfg(all(unix, not(target_os = "linux")))]
fn set_nice(nice: i32) -> Result<(), String> {
    // LIBC: oscall 0.1.13 has getpriority/setpriority on Linux only
    // (`oscall::thread::linux::{nice, set_nice}`).
    // SAFETY: plain system calls on this process, no pointers involved.
    unsafe {
        // -1 is both a legitimate niceness and the error value; taking it for
        // a niceness is harmless, since setpriority below then reports the
        // error, if there was one.
        let current = libc::getpriority(libc::PRIO_PROCESS, 0);
        if current >= nice {
            return Ok(());
        }
        if libc::setpriority(libc::PRIO_PROCESS, 0, nice) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
    Ok(())
}

/// Windows has priority classes rather than a niceness, and they are given
/// to a process when it is created: see [`Priority::lower_child`].
#[cfg(not(unix))]
fn set_nice(_nice: i32) -> Result<(), String> {
    Ok(())
}

/// The value of a Linux I/O priority: the class in the top 3 bits of 16.
#[cfg(any(target_os = "linux", test))]
fn ioprio_value(prio: IoPrio) -> u16 {
    const CLASS_SHIFT: u16 = 13;
    const CLASS_BEST_EFFORT: u16 = 2;
    const CLASS_IDLE: u16 = 3;
    match prio {
        IoPrio::Idle => CLASS_IDLE << CLASS_SHIFT,
        IoPrio::BestEffort(level) => (CLASS_BEST_EFFORT << CLASS_SHIFT) | u16::from(level),
    }
}

/// Orders Linux I/O priority values: a larger rank is a lower priority.
#[cfg(any(target_os = "linux", test))]
fn ioprio_rank(value: u16) -> (u8, u8) {
    let level = (value & 7) as u8;
    match value >> 13 {
        // Realtime.
        1 => (0, level),
        2 => (1, level),
        3 => (2, 0),
        // No I/O priority set: the kernel derives a best-effort level from
        // the niceness, 4 at niceness 0.
        _ => (1, 4),
    }
}

#[cfg(target_os = "linux")]
fn set_ionice(prio: IoPrio) -> Result<(), String> {
    use oscall::raw::linux::syscall;
    const IOPRIO_WHO_PROCESS: usize = 1;
    let wanted = ioprio_value(prio);
    // SAFETY: ioprio_get and ioprio_set on this process (pid 0) take plain
    // integers and touch no memory.
    unsafe {
        if let Ok(current) = syscall!(IOPRIO_GET, IOPRIO_WHO_PROCESS, 0usize)
            && ioprio_rank(current as u16) >= ioprio_rank(wanted)
        {
            return Ok(());
        }
        syscall!(IOPRIO_SET, IOPRIO_WHO_PROCESS, 0usize, usize::from(wanted))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
fn set_ionice(prio: IoPrio) -> Result<(), String> {
    use oscall::raw::apple::cvt;
    use std::ffi::c_int;
    // From <sys/resource.h>; oscall has no wrapper for these.
    const IOPOL_TYPE_DISK: c_int = 0;
    const IOPOL_SCOPE_PROCESS: c_int = 0;
    const IOPOL_THROTTLE: c_int = 3;
    const IOPOL_UTILITY: c_int = 4;
    unsafe extern "C" {
        fn getiopolicy_np(iotype: c_int, scope: c_int) -> c_int;
        fn setiopolicy_np(iotype: c_int, scope: c_int, policy: c_int) -> c_int;
    }
    let wanted = match prio {
        IoPrio::Idle => IOPOL_THROTTLE,
        IoPrio::BestEffort(_) => IOPOL_UTILITY,
    };
    // SAFETY: both functions take plain integers and touch no memory.
    unsafe {
        let current = getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS);
        // Throttled is the lowest there is; never raise from it.
        if current == IOPOL_THROTTLE || current == wanted {
            return Ok(());
        }
        cvt(setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, wanted))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// No inheritable I/O priority to set here. (On Windows the equivalent is the
/// background mode, `SetPriorityClass(PROCESS_MODE_BACKGROUND_BEGIN)`, which
/// a process can only enter itself and which also shrinks its working set.)
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn set_ionice(_prio: IoPrio) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::String(text.into())
    }

    #[test]
    fn nice_values() {
        assert_eq!(parse_nice(&Value::Integer(5)), Ok(Some(5)));
        assert_eq!(parse_nice(&Value::Integer(0)), Ok(Some(0)));
        assert_eq!(parse_nice(&s("19")), Ok(Some(19)));
        assert_eq!(parse_nice(&Value::Boolean(false)), Ok(None));
        assert_eq!(parse_nice(&s("false")), Ok(None));
        assert_eq!(parse_nice(&s("off")), Ok(None));
        assert_eq!(parse_nice(&Value::Boolean(true)), Ok(Some(DEFAULT_NICE)));
        assert_eq!(parse_nice(&Value::Integer(20)), Err(()));
        assert_eq!(parse_nice(&Value::Integer(-5)), Err(()));
        assert_eq!(parse_nice(&s("low")), Err(()));
    }

    #[test]
    fn ionice_values() {
        assert_eq!(parse_ionice(&s("idle")), Ok(Some(IoPrio::Idle)));
        assert_eq!(parse_ionice(&s("Idle ")), Ok(Some(IoPrio::Idle)));
        assert_eq!(
            parse_ionice(&s("best-effort")),
            Ok(Some(IoPrio::BestEffort(7)))
        );
        assert_eq!(
            parse_ionice(&s("best-effort:3")),
            Ok(Some(IoPrio::BestEffort(3)))
        );
        assert_eq!(parse_ionice(&s("be:0")), Ok(Some(IoPrio::BestEffort(0))));
        assert_eq!(parse_ionice(&s("none")), Ok(None));
        assert_eq!(parse_ionice(&s("false")), Ok(None));
        assert_eq!(parse_ionice(&Value::Boolean(false)), Ok(None));
        assert_eq!(
            parse_ionice(&Value::Boolean(true)),
            Ok(Some(DEFAULT_IONICE))
        );
        assert_eq!(parse_ionice(&s("best-effort:8")), Err(()));
        assert_eq!(parse_ionice(&s("idle:3")), Err(()));
        assert_eq!(parse_ionice(&s("realtime")), Err(()));
        assert_eq!(parse_ionice(&Value::Integer(3)), Err(()));
    }

    #[test]
    fn settings_fall_back() {
        assert_eq!(setting(None, "nice", Some(10), parse_nice), Some(10));
        assert_eq!(
            setting(Some(Value::Integer(3)), "nice", Some(10), parse_nice),
            Some(3)
        );
        assert_eq!(
            setting(Some(Value::Boolean(false)), "nice", Some(10), parse_nice),
            None
        );
        assert_eq!(
            setting(Some(s("x")), "nice", Some(10), parse_nice),
            Some(10)
        );
    }

    /// What `ship run` relies on: a thread that lowers itself leaves the
    /// other threads alone, and what it starts inherits its priority.
    #[cfg(target_os = "linux")]
    #[test]
    fn lowering_a_thread_leaves_the_others() {
        use oscall::thread::linux;
        let before = linux::nice().unwrap();
        if before >= 19 {
            // Nothing lower to go to (the tests themselves run niced).
            return;
        }
        let wanted = before + 1;
        let priority = Priority {
            nice: Some(wanted),
            ..Priority::default()
        };
        let (inside, child) = std::thread::spawn(move || {
            priority.lower_self();
            let out = Command::new("nice").output().unwrap();
            let child = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (linux::nice().unwrap(), child)
        })
        .join()
        .unwrap();
        assert_eq!(inside, wanted);
        assert_eq!(child, wanted.to_string());
        assert_eq!(linux::nice().unwrap(), before);
        let out = Command::new("nice").output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            before.to_string()
        );
    }

    #[test]
    fn ioprio_encoding() {
        assert_eq!(ioprio_value(IoPrio::Idle), 3 << 13);
        assert_eq!(ioprio_value(IoPrio::BestEffort(7)), (2 << 13) | 7);
        let none = ioprio_rank(0);
        let idle = ioprio_rank(ioprio_value(IoPrio::Idle));
        let be7 = ioprio_rank(ioprio_value(IoPrio::BestEffort(7)));
        let be2 = ioprio_rank(ioprio_value(IoPrio::BestEffort(2)));
        let realtime = ioprio_rank((1 << 13) | 7);
        assert!(realtime < be2 && be2 < none && none < be7 && be7 < idle);
    }
}
