//! `ship test`: builds the tests and runs them.
//!
//! The test executables run one after the other, in cargo's order (by
//! package, then the library, the binaries, the integration tests), each
//! from its package's directory, with cargo's environment
//! ([`crate::build::Artifact::env`]), the `TESTNAME` filter and the
//! arguments after `--`. The first one that fails ends the run, unless
//! `--no-fail-fast`. A failure ends with cargo's line saying how to run
//! that executable again, and status 101.
//!
//! `ship bench` is the same with the benchmarks: the targets with `bench =
//! true`, built with the `bench` profile, each run with `--bench` after
//! its other arguments, as cargo runs them.
//!
//! # Documentation tests
//!
//! After the test executables, and when none of them failed (or with
//! `--no-fail-fast`), the documentation tests of each selected library
//! with `doctest = true` are run, as cargo runs them: when no target is
//! named, or alone with `--doc`. The build makes the library as an `rlib`
//! with its dependencies and dev-dependencies ([`build::Mode::Doctest`]),
//! and gives the `rustdoc --test` to run
//! ([`crate::build::Artifact::doctest`]): `ship` runs it from the
//! workspace root, under `Doc-tests <crate>`, with the `TESTNAME` filter
//! and the arguments after `--` each as `--test-args`, and the target's
//! `runner` as `--test-runtool`. A failure is to be run again with
//! `--doc`. `--no-run` builds the tests and leaves the documentation
//! tests alone; with `--doc` it is refused, as by cargo.

use super::compile::{self, Lower};
use super::run::display_path;
use super::select;
use super::{Failure, Outcome, Session};
use crate::build::{self, Artifact, Intent, Mode, Selected};
use crate::cli::TestArgs;
use crate::manifest::TargetKind;
use crate::prio::Priority;
use crate::ui::Verbosity;
use std::ffi::OsString;
use std::process::ExitCode;

/// Where a test executable comes in cargo's order.
fn rank(kind: TargetKind) -> u8 {
    match kind {
        TargetKind::Lib => 0,
        TargetKind::Bin => 1,
        TargetKind::Test => 2,
        TargetKind::Bench => 3,
        TargetKind::Example => 4,
        TargetKind::CustomBuild => 5,
    }
}

/// The options that select `artifact` again: `--lib`, `--test it`, with
/// `-p name` first when the package has to be named.
fn rerun_args(artifact: &Artifact, with_package: bool) -> String {
    let package = if with_package {
        format!("-p {} ", artifact.package.name)
    } else {
        String::new()
    };
    let target = match artifact.kind {
        _ if artifact.doctest.is_some() => "--doc".to_string(),
        TargetKind::Lib => "--lib".to_string(),
        TargetKind::Bin => format!("--bin {}", artifact.target),
        TargetKind::Example => format!("--example {}", artifact.target),
        TargetKind::Bench => format!("--bench {}", artifact.target),
        _ => format!("--test {}", artifact.target),
    };
    format!("{package}{target}")
}

/// `ship test`.
pub fn test(session: &mut Session, args: &TestArgs) -> Outcome {
    run(session, args, Intent::Test)
}

/// `ship bench`.
pub fn bench(session: &mut Session, args: &TestArgs) -> Outcome {
    run(session, args, Intent::Bench)
}

/// Builds the tests (or, for [`Intent::Bench`], the benchmarks) and runs
/// them.
fn run(session: &mut Session, args: &TestArgs, intent: Intent) -> Outcome {
    let bench = intent == Intent::Bench;
    if args.doc {
        if args.no_run {
            return Err(Failure::new("can't skip running doc tests with --no-run"));
        }
        if !args.build.targets.is_default() {
            return Err(Failure::new(
                "can't mix --doc with other target selecting options",
            ));
        }
    }
    let mut prepared = compile::prepare(session, &args.build, intent)?;
    let runner = compile::runner(&session.ctx.cfg, &prepared)?;
    let quiet = session.shell.verbosity() == Verbosity::Quiet;
    let verbose = session.shell.verbosity() >= Verbosity::Verbose;
    let mut test_args: Vec<OsString> = Vec::new();
    test_args.extend(args.name.as_ref().map(OsString::from));
    test_args.extend(args.args.iter().cloned());
    if quiet {
        test_args.push("--quiet".into());
    }

    let mut roots = if args.doc {
        let members = &prepared.packages.members;
        members.iter().map(|m| (m.id.clone(), Vec::new())).collect()
    } else {
        select::targets(&prepared.packages, &args.build.targets, intent)?
    };
    // The documentation tests: with the default targets, or alone.
    let doctests = !bench && !args.no_run && (args.doc || args.build.targets.is_default());
    if doctests {
        for (member, (_, targets)) in prepared.packages.members.iter().zip(&mut roots) {
            if let Some(lib) = member.manifest.lib().filter(|lib| lib.doctestable()) {
                targets.push(Selected::new(
                    TargetKind::Lib,
                    lib.name.clone(),
                    Mode::Doctest,
                ));
            }
        }
        prepared.doctest = build::DoctestOptions {
            color: compile::color_word(session).to_string(),
            runner: runner.clone(),
            test_args: test_args.clone(),
        };
    }
    let outcome = compile::build(session, &prepared, &args.build, roots, Lower::Everything)?;
    if outcome.status != build::Status::Success {
        return Err(compile::failed(&outcome));
    }

    let mut tests: Vec<&Artifact> = outcome
        .artifacts
        .iter()
        .filter(|artifact| artifact.test && artifact.executable.is_some())
        .collect();
    tests.sort_by(|a, b| {
        (&a.package, rank(a.kind), &a.target).cmp(&(&b.package, rank(b.kind), &b.target))
    });

    let cwd = session.ctx.cwd.clone();
    let shell = &mut session.shell;
    if bench {
        test_args.push("--bench".into());
    }
    let priority = Priority::from_config(&session.ctx.cfg);
    let with_package = prepared.packages.needs_package_flag(&prepared.resolved);
    let mut failures: Vec<(String, String)> = Vec::new();

    for artifact in tests {
        let Some(executable) = &artifact.executable else {
            continue;
        };
        // `unittests src/lib.rs (target/debug/deps/foo-0123)`.
        let source = artifact
            .src_path
            .strip_prefix(&artifact.package_dir)
            .unwrap_or(&artifact.src_path);
        let unit = if matches!(artifact.kind, TargetKind::Test | TargetKind::Bench) {
            ""
        } else {
            "unittests "
        };
        let shown = display_path(executable, &cwd);
        let what = format!("{unit}{} ({})", source.display(), shown.display());
        if args.no_run {
            shell.status("Executable", what);
            continue;
        }
        // Through the runner the configuration names for the platform,
        // as cargo: `runner [args] executable [test args]`.
        let (program, mut all_args) = match &runner {
            Some((program, first)) => {
                let mut all: Vec<OsString> = first.iter().map(OsString::from).collect();
                all.push(executable.clone().into());
                (program.clone(), all)
            }
            None => (executable.clone(), Vec::new()),
        };
        all_args.extend(test_args.iter().cloned());
        if verbose {
            let first = match &runner {
                Some(_) => program.as_os_str(),
                None => shown.as_os_str(),
            };
            shell.running(first, &all_args);
        } else {
            shell.status("Running", what);
        }
        shell.finish_progress();

        let mut cmd = std::process::Command::new(&program);
        cmd.args(&all_args).current_dir(&artifact.package_dir);
        for (name, value) in &artifact.env {
            cmd.env(name, value);
        }
        priority.lower_child(&mut cmd);
        let status = cmd.status().map_err(|e| {
            Failure::new(format!(
                "could not execute process `{}` (never executed)\n\nCaused by:\n  {e}",
                program.display()
            ))
        })?;
        if status.success() {
            continue;
        }
        // A test that failed says so itself and exits with 101; anything
        // else (a crash, a signal) is worth its status.
        let cause = (status.code() != Some(101)).then(|| {
            format!(
                "process didn't exit successfully: `{}` ({status})",
                executable.display()
            )
        });
        let what = if bench { "bench" } else { "test" };
        let failure = failed(what, rerun_args(artifact, with_package), cause);
        if !args.no_fail_fast {
            return Err(Failure::new(failure.1));
        }
        shell.error(&failure.1);
        failures.push(failure);
    }

    // The documentation tests, once the tests have passed.
    let mut doc_tests: Vec<&Artifact> = outcome
        .artifacts
        .iter()
        .filter(|artifact| artifact.doctest.is_some())
        .collect();
    doc_tests.sort_by(|a, b| a.package.cmp(&b.package));
    for artifact in doc_tests {
        let Some(invocation) = &artifact.doctest else {
            continue;
        };
        shell.status("Doc-tests", artifact.target.replace('-', "_"));
        if verbose {
            shell.running(invocation.program.as_os_str(), &invocation.args);
        }
        shell.finish_progress();
        let mut cmd = invocation.command();
        priority.lower_child(&mut cmd);
        let status = cmd.status().map_err(|e| {
            Failure::new(format!(
                "could not execute process `{}` (never executed)\n\nCaused by:\n  {e}",
                invocation.program.display()
            ))
        })?;
        if status.success() {
            continue;
        }
        let cause = (status.code() != Some(101)).then(|| {
            format!(
                "process didn't exit successfully: `{}` ({status})",
                invocation.program.display()
            )
        });
        let failure = failed("doctest", rerun_args(artifact, with_package), cause);
        if !args.no_fail_fast {
            return Err(Failure::new(failure.1));
        }
        shell.error(&failure.1);
        failures.push(failure);
    }

    // Without `--no-fail-fast` the first failure ended the command; with
    // it each was said as it came, and all of them are named again.
    if failures.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    let targets = if failures.len() == 1 {
        "target"
    } else {
        "targets"
    };
    let mut message = format!("{} {targets} failed:", failures.len());
    for (rerun, _) in &failures {
        message.push_str(&format!("\n    `{rerun}`"));
    }
    Err(Failure::new(message))
}

/// A target whose tests failed: the arguments that run it again, and the
/// message, as cargo words it (`what` is `test`, `bench` or `doctest`).
fn failed(what: &str, rerun: String, cause: Option<String>) -> (String, String) {
    let mut message = format!("{what} failed, to rerun pass `{rerun}`");
    if let Some(cause) = cause {
        message.push_str(&format!("\n\nCaused by:\n  {cause}"));
    }
    (rerun, message)
}
