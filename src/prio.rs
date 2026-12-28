//! Lowers the CPU and I/O priority of the build.
//!
//! A build should never make the machine it runs on sluggish, so `ship`
//! lowers its own priority just before it becomes cargo. Cargo, rustc, the
//! linker, build scripts and everything else the build starts inherit it.
//!
//! Settings, in the `[ship]` table of a cargo `config.toml` (or as the
//! environment variable given in parentheses):
//!
//! - `nice` (`SHIP_NICE`): the niceness to run at, `0` to `19`. Default
//!   `10`; `false` leaves the CPU priority alone. `ship` only ever raises the
//!   niceness: under `nice -n 15 ship build` the build stays at 15.
//!   On Windows any value starts cargo in the "below normal" priority class
//!   instead.
//! - `ionice` (`SHIP_IONICE`): the I/O scheduling class. Default `"idle"`;
//!   `"best-effort"` or `"best-effort:N"` (`N` from `0` to `7`, default `7`,
//!   the lowest) is the milder choice; `false` or `"none"` leaves the I/O
//!   priority alone. Like `nice` this only ever lowers the priority.
//!   Linux, and macOS (where `"idle"` is the `IOPOL_THROTTLE` disk policy and
//!   `"best-effort"` is `IOPOL_UTILITY`); ignored elsewhere.
//! - `nice-run` (`SHIP_NICE_RUN`): whether `ship run` and `ship bench` are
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
//! # `ship run` and `ship bench`
//!
//! An unprivileged process cannot undo a niceness, so whatever `ship` sets
//! also applies to the program that `cargo run` starts and to the benchmarks
//! of `cargo bench`. A server or a game under development should not run at
//! low priority, and a benchmark should not be measured there, so by default
//! `ship run` and `ship bench` (and the `r` alias) change no priority at all,
//! at the price of an un-niced compilation. `nice-run = true` lowers them
//! like any other command. Tests are a batch job like the build and are
//! always lowered. Aliases defined in the cargo configuration are not
//! resolved: an alias for `run` is lowered.
//!
//! Nothing here can fail a build: a priority that cannot be set is a one-line
//! warning.

use crate::Ctx;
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

/// Lowers the priority of this process, which cargo and everything it starts
/// inherit.
pub fn apply(ctx: &Ctx, cmd: &mut Command) -> Result<(), String> {
    if is_run(ctx.subcommand.as_deref()) && !ctx.cfg.ship_bool("nice-run").unwrap_or(false) {
        return Ok(());
    }
    let nice = setting(ctx.cfg.ship("nice"), "nice", Some(DEFAULT_NICE), parse_nice);
    let ionice = setting(
        ctx.cfg.ship("ionice"),
        "ionice",
        Some(DEFAULT_IONICE),
        parse_ionice,
    );
    if let Some(nice) = nice
        && let Err(e) = set_nice(nice, cmd)
    {
        warn(&format!("cannot set niceness {nice}: {e}"));
    }
    if let Some(ionice) = ionice
        && let Err(e) = set_ionice(ionice)
    {
        warn(&format!("cannot set I/O priority: {e}"));
    }
    Ok(())
}

fn warn(msg: &str) {
    eprintln!("ship: warning: {msg}");
}

/// Whether the subcommand runs the user's program rather than a batch job.
fn is_run(subcommand: Option<&str>) -> bool {
    matches!(subcommand, Some("run" | "r" | "bench"))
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
fn set_nice(nice: i32, _cmd: &mut Command) -> Result<(), String> {
    use oscall::thread::linux;
    // Linux keeps the niceness per thread. This is the only thread, and the
    // one that becomes cargo.
    if linux::nice().is_ok_and(|current| current >= nice) {
        return Ok(());
    }
    linux::set_nice(nice).map_err(|e| e.to_string())
}

/// As on Linux, for the other Unix systems.
#[cfg(all(unix, not(target_os = "linux")))]
fn set_nice(nice: i32, _cmd: &mut Command) -> Result<(), String> {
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

/// Windows has priority classes rather than a niceness, and they are a
/// property of the process being created: cargo is started "below normal",
/// which the processes it starts inherit.
#[cfg(windows)]
fn set_nice(_nice: i32, cmd: &mut Command) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn set_nice(_nice: i32, _cmd: &mut Command) -> Result<(), String> {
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

    #[test]
    fn run_commands() {
        assert!(is_run(Some("run")));
        assert!(is_run(Some("r")));
        assert!(is_run(Some("bench")));
        assert!(!is_run(Some("build")));
        assert!(!is_run(Some("test")));
        assert!(!is_run(None));
    }
}
