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
//!   Windows has priority classes instead: `1` to `18` is "below normal" and
//!   `19` is "idle", which runs when nothing else wants to.
//! - `ionice` (`SHIP_IONICE`): the I/O scheduling class. Default `"idle"`;
//!   `"best-effort"` or `"best-effort:N"` (`N` from `0` to `7`, default `7`,
//!   the lowest) is the milder choice; `false` or `"none"` leaves the I/O
//!   priority alone. Like `nice` this only ever lowers the priority.
//!   macOS and Windows have no levels: `"idle"` is the `IOPOL_THROTTLE` disk
//!   policy on macOS and the "very low" I/O priority on Windows,
//!   `"best-effort"` is `IOPOL_UTILITY` and "low".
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
//! - on macOS both belong to the process and are inherited: each compiler
//!   lowers itself between the fork and the exec, and `ship` does not;
//! - on Windows the priority class is given to each compiler as it is
//!   started. The I/O priority of a process can only be set by the process
//!   itself, and is inherited: `ship` lowers its own for the time of the
//!   build and then puts back what it was ([`Priority::lower_for_build`]).
//!   Any process may do that there, unlike raising a Unix niceness.
//!
//! `nice-run = true` lowers the program like the build. Tests are a batch
//! job like the build and are always lowered.
//!
//! Nothing here can fail a build: a priority that cannot be set is a one-line
//! warning.

use crate::config::Config;
use oscall::thread::{IoPolicy, IoPolicyScope};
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

/// Whose I/O priority `ship` sets: that of the calling thread on Linux, which
/// has no other, and of the process elsewhere.
const IO_SCOPE: IoPolicyScope = if cfg!(target_os = "linux") {
    IoPolicyScope::Thread
} else {
    IoPolicyScope::Process
};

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

    /// The lowest priority there is, for work nobody waits for.
    pub fn lowest() -> Priority {
        Priority {
            nice: Some(19),
            ionice: Some(IoPrio::Idle),
            ..Priority::default()
        }
    }

    /// Whether `ship run` lowers the program it starts as well:
    /// `[ship] nice-run`.
    pub fn nice_run(cfg: &Config) -> bool {
        cfg.ship_bool("nice-run").unwrap_or(false)
    }

    /// Lowers the priority of whoever calls, and with it what it starts from
    /// then on: on Linux the calling thread, elsewhere the whole process.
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

    /// For the build of `ship run` where the priority belongs to the
    /// process: lowers what cannot be given to the processes of the build
    /// one by one, until the value returned is dropped. That is the I/O
    /// priority on Windows; on macOS the processes lower themselves
    /// ([`Priority::build_child`]) and this does nothing.
    pub fn lower_for_build(&self) -> LoweredForBuild {
        let mut lowered = LoweredForBuild { before: None };
        if cfg!(windows)
            && let Some(ionice) = self.ionice
        {
            match oscall::thread::getiopolicy_np(IO_SCOPE) {
                Ok(before) => {
                    lowered.before = Some(before);
                    if let Err(e) = set_ionice(ionice) {
                        warn(&format!("cannot set I/O priority: {e}"));
                    }
                }
                // What could not be put back is left alone.
                Err(e) => warn(&format!("cannot read the I/O priority: {e}")),
            }
        }
        lowered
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
        // inherit it. macOS has one priority for the whole process, so there
        // the child lowers itself before it becomes the program: `ship`
        // stays as it is for what `ship run` starts.
        #[cfg(target_os = "macos")]
        if self.nice.is_some() || self.ionice.is_some() {
            use std::os::unix::process::CommandExt;
            let Priority { nice, ionice, .. } = *self;
            // SAFETY: the closure runs in the child between fork and exec.
            // The functions of oscall it calls are getpriority, setpriority,
            // getiopolicy_np and setiopolicy_np, system calls that take
            // plain integers, and its error is the errno: nothing is
            // allocated or locked.
            unsafe {
                cmd.pre_exec(move || {
                    // A failure is not worth stopping the build for.
                    if let Some(nice) = nice {
                        let _ = set_nice(nice);
                    }
                    if let Some(ionice) = ionice {
                        let _ = set_ionice(ionice);
                    }
                    Ok(())
                });
            }
        }
    }

    /// Gives a process about to be started this priority, where it can be
    /// given from outside: on Windows, the priority class.
    pub fn lower_child(&self, cmd: &mut Command) {
        #[cfg(windows)]
        if let Some(wanted) = self.nice.and_then(windows_level) {
            use oscall::process::windows::PriorityClass;
            use std::os::windows::process::CommandExt;
            // The flag would raise a child of a `ship` that is lower.
            let level = oscall::process::getpriority(0).map_or(wanted, |own| own.max(wanted));
            let class = if level >= 19 {
                PriorityClass::IDLE
            } else {
                PriorityClass::BELOW_NORMAL
            };
            cmd.creation_flags(class.as_raw());
        }
        #[cfg(not(windows))]
        let _ = cmd;
    }
}

/// The time a build runs lowered: see [`Priority::lower_for_build`].
#[must_use = "the priority is put back when this is dropped"]
pub struct LoweredForBuild {
    /// The I/O priority to put back.
    before: Option<IoPolicy>,
}

impl Drop for LoweredForBuild {
    fn drop(&mut self) {
        if let Some(before) = self.before
            && let Err(e) = oscall::thread::setiopolicy_np(IO_SCOPE, before)
        {
            warn(&format!("cannot restore the I/O priority: {e}"));
        }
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

/// The niceness that stands for a Windows priority class, for a `nice`
/// setting: 10 for "below normal", 19 for "idle" (what oscall reads the two
/// back as), `None` to leave the class alone. Any niceness asked for lowers
/// the class: there is nothing between it and "normal".
#[cfg(any(windows, test))]
fn windows_level(nice: i32) -> Option<i32> {
    match nice {
        ..=0 => None,
        1..=18 => Some(10),
        19.. => Some(19),
    }
}

/// Raises the niceness of the caller to `nice`, unless it is already at least
/// that nice: on Linux that of the calling thread, which what it starts
/// inherits, elsewhere that of the process. Async-signal-safe.
fn set_nice(nice: i32) -> oscall::Result<()> {
    #[cfg(windows)]
    let Some(nice) = windows_level(nice) else {
        return Ok(());
    };
    if oscall::process::getpriority(0).is_ok_and(|current| current >= nice) {
        return Ok(());
    }
    oscall::process::setpriority(0, nice)
}

/// Lowers the I/O priority of the calling thread to `prio`, unless it is that
/// low already.
#[cfg(target_os = "linux")]
fn set_ionice(prio: IoPrio) -> oscall::Result<()> {
    // Not `setiopolicy_np`, which has no levels.
    use oscall::thread::linux::{IoPriorityOf, io_priority, set_io_priority};
    let wanted = linux_ioprio(prio)?;
    if io_priority(IoPriorityOf::CALLING_THREAD)
        .is_ok_and(|current| linux_rank(current) >= linux_rank(wanted))
    {
        return Ok(());
    }
    set_io_priority(IoPriorityOf::CALLING_THREAD, wanted)
}

#[cfg(target_os = "linux")]
fn linux_ioprio(prio: IoPrio) -> oscall::Result<oscall::thread::linux::IoPriority> {
    use oscall::thread::linux::{IoClass, IoPriority};
    match prio {
        IoPrio::Idle => Ok(IoPriority::IDLE),
        IoPrio::BestEffort(level) => IoPriority::new(IoClass::BestEffort, level),
    }
}

/// Orders Linux I/O priorities: a larger rank is a lower priority.
#[cfg(target_os = "linux")]
fn linux_rank(priority: oscall::thread::linux::IoPriority) -> (u8, u8) {
    use oscall::thread::linux::IoClass;
    match priority.class() {
        Some(IoClass::RealTime) => (0, priority.level()),
        Some(IoClass::BestEffort) => (1, priority.level()),
        Some(IoClass::Idle) => (2, 0),
        // No I/O priority set: the kernel derives a best-effort level from
        // the niceness, 4 at niceness 0.
        _ => (1, 4),
    }
}

/// Lowers the I/O priority of this process to `prio`, unless it is that low
/// already. Async-signal-safe.
#[cfg(not(target_os = "linux"))]
fn set_ionice(prio: IoPrio) -> oscall::Result<()> {
    let wanted = match prio {
        IoPrio::Idle => IoPolicy::Throttle,
        IoPrio::BestEffort(_) => IoPolicy::Utility,
    };
    if oscall::thread::getiopolicy_np(IO_SCOPE)
        .is_ok_and(|current| policy_rank(current) >= policy_rank(wanted))
    {
        return Ok(());
    }
    oscall::thread::setiopolicy_np(IO_SCOPE, wanted)
}

/// Orders I/O policies: a larger rank is a lower priority.
#[cfg(any(not(target_os = "linux"), test))]
fn policy_rank(policy: IoPolicy) -> u8 {
    match policy {
        IoPolicy::Throttle => 2,
        IoPolicy::Utility => 1,
        _ => 0,
    }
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

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_io_priorities() {
        use oscall::thread::linux::{IoClass, IoPriority};
        let ours = |prio| linux_ioprio(prio).unwrap();
        assert_eq!(ours(IoPrio::Idle).raw(), 3 << 13);
        assert_eq!(ours(IoPrio::BestEffort(7)).raw(), (2 << 13) | 7);
        let none = linux_rank(IoPriority::NONE);
        let idle = linux_rank(ours(IoPrio::Idle));
        let be7 = linux_rank(ours(IoPrio::BestEffort(7)));
        let be2 = linux_rank(ours(IoPrio::BestEffort(2)));
        let realtime = linux_rank(IoPriority::new(IoClass::RealTime, 7).unwrap());
        assert!(realtime < be2 && be2 < none && none < be7 && be7 < idle);
    }

    #[test]
    fn windows_levels() {
        assert_eq!(windows_level(0), None);
        assert_eq!(windows_level(1), Some(10));
        assert_eq!(windows_level(10), Some(10));
        assert_eq!(windows_level(18), Some(10));
        assert_eq!(windows_level(19), Some(19));
    }

    /// The variable that turns [`priority_helper`] into a program with a
    /// part to play.
    const PART: &str = "SHIP_TEST_PRIORITY";

    /// This test binary as another process, running [`priority_helper`]
    /// alone. A process of its own, since priorities are the process's
    /// outside Linux and the other tests run in this one.
    fn helper(part: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "prio::tests::priority_helper"])
            .args(["--nocapture", "--test-threads=1"])
            .env(PART, part)
            .stdin(std::process::Stdio::null());
        cmd
    }

    /// Niceness, and rank of the I/O policy.
    type Shown = (i32, u8);

    fn own() -> Shown {
        let policy = oscall::thread::getiopolicy_np(IO_SCOPE).unwrap();
        (
            oscall::process::getpriority(0).unwrap(),
            policy_rank(policy),
        )
    }

    /// Runs a helper and reads what it says of itself (`own`), or what its
    /// part has it say under another name.
    fn shown(cmd: &mut Command, names: &[&str]) -> Vec<Shown> {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        let find = |name: &&str| {
            // The test harness prints its own text around ours.
            let (_, rest) = text.split_once(&format!("{name}="))?;
            let (nice, io) = rest.lines().next()?.split_once(' ')?;
            Some((nice.parse().ok()?, io.trim().parse().ok()?))
        };
        names
            .iter()
            .map(|name| find(name).unwrap_or_else(|| panic!("no {name}: {out:?}")))
            .collect()
    }

    /// Not a test of its own: what the processes [`helper`] makes run.
    #[test]
    fn priority_helper() {
        let Ok(part) = std::env::var(PART) else {
            return;
        };
        let say = |name: &str, (nice, io): Shown| println!("\n{name}={nice} {io}");
        let show = |cmd: &mut Command| shown(cmd, &["own"])[0];
        let priority = Priority {
            nice: Some(DEFAULT_NICE),
            ionice: Some(IoPrio::Idle),
            ..Priority::default()
        };
        match part.as_str() {
            "show" => say("own", own()),
            // `ship build` and `ship test`.
            "everything" => {
                priority.lower_self();
                say("own", own());
                let mut compiler = helper("show");
                priority.build_child(&mut compiler);
                say("compiler", show(&mut compiler));
                let mut test = helper("show");
                priority.lower_child(&mut test);
                say("test", show(&mut test));
            }
            // `ship run`, where priorities are the process's.
            "build-only" => {
                let lowered = priority.lower_for_build();
                let mut compiler = helper("show");
                priority.build_child(&mut compiler);
                say("compiler", show(&mut compiler));
                drop(lowered);
                say("own", own());
                say("program", show(&mut helper("show")));
            }
            "lowest" => {
                Priority::lowest().lower_self();
                say("own", own());
            }
            other => panic!("{other}"),
        }
    }

    /// What a build and what it starts run at, as those processes see it.
    #[test]
    fn build_is_lowered() {
        // The tests themselves may run lowered.
        let (nice, io) = own();
        let low = (nice.max(DEFAULT_NICE), 2);
        assert_eq!(
            shown(&mut helper("everything"), &["own", "compiler", "test"]),
            [low; 3]
        );
        assert_eq!(shown(&mut helper("lowest"), &["own"]), [(nice.max(19), 2)]);
        assert_eq!(shown(&mut helper("show"), &["own"]), [(nice, io)]);
    }

    /// The build of `ship run` is lowered and the program is not. (Linux
    /// does this with a thread: `lowering_a_thread_leaves_the_others`.)
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn build_of_a_run_is_lowered() {
        let before = own();
        let low = (before.0.max(DEFAULT_NICE), 2);
        assert_eq!(
            shown(&mut helper("build-only"), &["compiler", "own", "program"]),
            [low, before, before]
        );
    }
}
