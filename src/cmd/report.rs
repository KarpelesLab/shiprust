//! Shows a build: the build's events, on the shell.

use super::compile::Capture;
use crate::build::{Event, Reporter};
use crate::ui::Shell;

/// Writes the events of a build as cargo's lines and progress bar.
pub struct ShellReporter<'a> {
    shell: &'a mut Shell,
    capture: Option<&'a Capture>,
}

impl<'a> ShellReporter<'a> {
    /// A reporter on `shell`.
    pub fn new(shell: &'a mut Shell) -> ShellReporter<'a> {
        ShellReporter {
            shell,
            capture: None,
        }
    }

    /// Keeps the JSON messages in `capture` instead of printing them, and
    /// leaves what the command will say itself unsaid
    /// ([`Capture`]).
    pub fn capture(mut self, capture: Option<&'a Capture>) -> ShellReporter<'a> {
        self.capture = capture;
        self
    }
}

impl Reporter for ShellReporter<'_> {
    fn report(&mut self, event: Event) {
        let shell = &mut *self.shell;
        if let Some(capture) = self.capture {
            match event {
                Event::Json { line } => {
                    capture
                        .lines
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(line);
                    return;
                }
                Event::Diagnostic { .. }
                | Event::ScriptOutput { .. }
                | Event::Warning { .. }
                | Event::Unused { .. }
                | Event::Error { .. } => return,
                Event::Finished { .. } => {
                    shell.finish_progress();
                    return;
                }
                Event::Compiling { .. } | Event::Documenting { .. } | Event::Fresh { .. }
                    if !capture.announce =>
                {
                    return;
                }
                _ => {}
            }
        }
        match event {
            Event::Blocking => shell.status("Blocking", "waiting for file lock on build directory"),
            Event::Fresh { package } => shell.fresh(package),
            Event::Dirty {
                package,
                unit,
                reason,
            } => shell.verbose_status("Dirty", format_args!("{package} ({unit}): {reason}")),
            Event::Compiling {
                package,
                check: false,
            } => shell.compiling(package),
            Event::Compiling {
                package,
                check: true,
            } => shell.checking(package),
            Event::Documenting { package } => shell.status("Documenting", package),
            Event::Json { line } => {
                // Standard output is the tool's that asked for JSON; the
                // shell's lines are on standard error.
                use std::io::Write;
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
            Event::Running { command } => {
                shell.verbose_status("Running", format_args!("`{command}`"))
            }
            Event::Diagnostic { text } => shell.diagnostics(&text),
            Event::ScriptOutput { package, line } => {
                shell.diagnostics(&format!("[{package}] {line}"))
            }
            Event::Warning { text } => shell.warning(text),
            Event::Unused {
                text,
                summary,
                error,
            } => {
                shell.diagnostics(&text);
                if error {
                    shell.error(summary);
                } else {
                    shell.warning(summary);
                }
            }
            Event::Error { text } => shell.error(text),
            Event::Progress {
                done,
                total,
                active,
            } => {
                let names: Vec<&str> = active.iter().map(String::as_str).collect();
                shell.build_progress(done, total, &names);
            }
            Event::Waiting {
                held,
                available: Some(available),
                ..
            } => shell.waiting_for_memory(held, available),
            // Held for a job token: the compilers running use every
            // processor, which is no news.
            Event::Waiting { .. } => {}
            Event::Resumed => shell.resumed(),
            Event::Interrupted => shell.finish_progress(),
            Event::Finished {
                profile,
                optimized,
                debuginfo,
                elapsed,
            } => {
                shell.finish_progress();
                let mut what = if optimized {
                    "optimized"
                } else {
                    "unoptimized"
                }
                .to_string();
                if debuginfo {
                    what.push_str(" + debuginfo");
                }
                shell.finished(&profile, &what, elapsed);
            }
        }
    }
}
