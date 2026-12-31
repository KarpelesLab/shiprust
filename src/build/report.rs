//! What a build tells whoever shows it.
//!
//! The build calls a [`Reporter`] on the thread that called
//! [`build`](super::build), one [`Event`] at a time and in order: a
//! diagnostic is one event, so two units' diagnostics never mix. The user
//! interface implements the trait for its status lines and progress bar
//! (`cmd::report`); [`format_event`] is the plain version of an event, a
//! line worded as cargo's.

use std::time::Duration;

/// Something that happened in a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The build waits for another build to release the target directory.
    Blocking,
    /// Every unit of a package is up to date (`-v`):
    /// `Fresh foo v1.0.0 (/dir)`.
    Fresh {
        /// The package: `foo v1.0.0 (/dir)`.
        package: String,
    },
    /// A unit of a package is built again and why (`-v`):
    /// `Dirty foo v1.0.0 (/dir): the file ... has changed`.
    Dirty {
        /// The package.
        package: String,
        /// The unit: `lib`, `bin "foo"`, `build script`.
        unit: String,
        /// The reason.
        reason: String,
    },
    /// The first unit of a package starts: `Compiling foo v1.0.0 (/dir)`,
    /// or `Checking` when it is only type-checked.
    Compiling {
        /// The package.
        package: String,
        /// Whether the unit only type-checks.
        check: bool,
    },
    /// The documentation of a package starts being written:
    /// `Documenting foo v1.0.0 (/dir)`.
    Documenting {
        /// The package.
        package: String,
    },
    /// A line of `--message-format json` ([`super::message`]), for
    /// standard output, without its newline.
    Json {
        /// The line.
        line: String,
    },
    /// A process is started (`-v`): ``Running `rustc --crate-name ...` ``.
    Running {
        /// The command line; with `-vv`, the variables set come first.
        command: String,
    },
    /// A diagnostic of the compiler, or another line of its stderr: the
    /// text to write as it is, newline included.
    Diagnostic {
        /// The text.
        text: String,
    },
    /// A line a build script wrote, as it runs (`-vv`).
    ScriptOutput {
        /// The package: `foo 1.0.0`.
        package: String,
        /// The line.
        line: String,
    },
    /// A warning of the build itself, to follow `warning: `: the count of
    /// a unit's warnings, a build script's `cargo::warning`.
    Warning {
        /// The text.
        text: String,
    },
    /// The dependencies of a package that nothing uses ([`super::unused`]).
    Unused {
        /// The diagnostics, to write as they are.
        text: String,
        /// The line that ends them, to follow `warning: ` or `error: `.
        summary: String,
        /// Whether the package's `[lints]` make this an error, which fails
        /// the build.
        error: bool,
    },
    /// An error, to follow `error: `: a unit that failed.
    Error {
        /// The text.
        text: String,
    },
    /// A unit is done, one way or the other, or was skipped.
    Progress {
        /// Units and file copies that are over.
        done: usize,
        /// All of them.
        total: usize,
        /// The units running now, as the progress bar names them: `foo`,
        /// `foo(build)`, `foo(test)`.
        active: Vec<String>,
    },
    /// Jobs are held back, for memory or by the jobserver.
    Waiting {
        /// How many.
        held: usize,
        /// Why, as a sentence fragment: `not enough memory`.
        why: String,
        /// For memory: the bytes available when last read.
        available: Option<u64>,
    },
    /// Nothing is held back any more.
    Resumed,
    /// The build was interrupted.
    Interrupted,
    /// The build succeeded:
    /// ``Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.23s``.
    Finished {
        /// The profile's name.
        profile: String,
        /// Whether it optimizes.
        optimized: bool,
        /// Whether it has debug information.
        debuginfo: bool,
        /// How long the build took.
        elapsed: Duration,
    },
}

/// Receives the events of a build.
pub trait Reporter {
    /// Takes one event.
    fn report(&mut self, event: Event);
}

/// How cargo words a duration: `1.23s`, `2m 05s`.
#[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}.{:02}s", secs, elapsed.subsec_millis() / 10)
    }
}

/// The line of an event, as cargo words it; `None` for the events that are
/// not a line (progress, holds).
#[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
pub fn format_event(event: &Event) -> Option<String> {
    let status = |verb: &str, rest: &str| format!("{verb:>12} {rest}\n");
    Some(match event {
        Event::Blocking => status("Blocking", "waiting for file lock on build directory"),
        Event::Fresh { package } => status("Fresh", package),
        Event::Dirty {
            package,
            unit,
            reason,
        } => status("Dirty", &format!("{package} ({unit}): {reason}")),
        Event::Compiling { package, check } => {
            status(if *check { "Checking" } else { "Compiling" }, package)
        }
        Event::Documenting { package } => status("Documenting", package),
        Event::Json { line } => format!("{line}\n"),
        Event::Running { command } => status("Running", &format!("`{command}`")),
        Event::Diagnostic { text } => text.clone(),
        Event::ScriptOutput { package, line } => format!("[{package}] {line}\n"),
        Event::Warning { text } => format!("warning: {text}\n"),
        Event::Unused {
            text,
            summary,
            error,
        } => {
            let label = if *error { "error" } else { "warning" };
            format!("{text}{label}: {summary}\n")
        }
        Event::Error { text } => format!("error: {text}\n"),
        Event::Finished {
            profile,
            optimized,
            debuginfo,
            elapsed,
        } => {
            let mut what = if *optimized {
                "optimized"
            } else {
                "unoptimized"
            }
            .to_string();
            if *debuginfo {
                what.push_str(" + debuginfo");
            }
            status(
                "Finished",
                &format!(
                    "`{profile}` profile [{what}] target(s) in {}",
                    format_elapsed(*elapsed)
                ),
            )
        }
        Event::Progress { .. } | Event::Waiting { .. } | Event::Resumed | Event::Interrupted => {
            return None;
        }
    })
}

/// Keeps the events, for tests and for callers that show them later.
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
pub struct Collector {
    /// The events, in order.
    pub events: Vec<Event>,
}

impl Reporter for Collector {
    fn report(&mut self, event: Event) {
        self.events.push(event);
    }
}

impl Collector {
    /// Every line the events stand for ([`format_event`]).
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn text(&self) -> String {
        self.events.iter().filter_map(format_event).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wording() {
        let line = |event| format_event(&event).unwrap();
        assert_eq!(
            line(Event::Compiling {
                package: "foo v1.0.0 (/p)".into(),
                check: false
            }),
            "   Compiling foo v1.0.0 (/p)\n"
        );
        assert_eq!(
            line(Event::Compiling {
                package: "foo v1.0.0".into(),
                check: true
            }),
            "    Checking foo v1.0.0\n"
        );
        assert_eq!(
            line(Event::Finished {
                profile: "dev".into(),
                optimized: false,
                debuginfo: true,
                elapsed: Duration::from_millis(1234),
            }),
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.23s\n"
        );
        assert_eq!(
            line(Event::Finished {
                profile: "release".into(),
                optimized: true,
                debuginfo: false,
                elapsed: Duration::from_secs(125),
            }),
            "    Finished `release` profile [optimized] target(s) in 2m 05s\n"
        );
        assert_eq!(
            line(Event::Warning {
                text: "`foo` (lib) generated 1 warning".into()
            }),
            "warning: `foo` (lib) generated 1 warning\n"
        );
        assert_eq!(
            line(Event::Running {
                command: "rustc -vV".into()
            }),
            "     Running `rustc -vV`\n"
        );
        assert_eq!(format_event(&Event::Resumed), None);
    }
}
