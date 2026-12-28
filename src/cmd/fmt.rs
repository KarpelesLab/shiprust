//! `ship fmt`: runs the toolchain's `rustfmt` on the sources of the
//! workspace, as `cargo fmt` does.
//!
//! The files are the root source files of the targets (the library, the
//! binaries, the examples, the tests, the benchmarks and the build
//! script): rustfmt follows the modules from there. They are those of the
//! current package, or of every member when run from the workspace root,
//! with `--all`, or of the members `-p` names. rustfmt is run once per
//! edition, with `--edition`, `--check` when asked, and the arguments
//! after `--`. The exit status is rustfmt's.
//!
//! Nothing is compiled, resolved or downloaded.
//!
//! # What differs from cargo-fmt
//!
//! - `--all` formats the workspace members; cargo-fmt adds the path
//!   dependencies outside the workspace.
//! - `-p` takes one package each time (`-p a -p b`).
//! - `--message-format` is not supported yet.

use super::{Failure, Outcome, Session, exit_code_of};
use crate::cli::FmtArgs;
use crate::manifest::{Package, Workspace};
use crate::toolchain;
use crate::ui::Verbosity;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

/// The toolchain's rustfmt, or why there is none.
fn rustfmt(selected: &toolchain::Selected) -> Result<PathBuf, Failure> {
    let name = format!("rustfmt{}", std::env::consts::EXE_SUFFIX);
    let path = selected.rustc.with_file_name(name);
    if path.is_file() {
        return Ok(path);
    }
    Err(Failure::new(missing_component(
        selected, "rustfmt", "rustfmt",
    )))
}

/// The message for a tool the toolchain lacks: the component it comes
/// with and how to get it.
pub fn missing_component(selected: &toolchain::Selected, tool: &str, component: &str) -> String {
    format!(
        "the toolchain `{}` has no `{tool}`: its `{component}` component is not installed\n\
         help: install it with `rustup component add {component}`; the toolchains ship installs \
         itself have it unless `[ship] toolchain-profile` is `minimal`",
        selected.name
    )
}

/// The packages to format.
fn packages<'a>(ws: &'a Workspace, args: &FmtArgs) -> Result<Vec<&'a Package>, Failure> {
    if !args.packages.is_empty() {
        let mut found = Vec::new();
        for name in &args.packages {
            match ws.members.iter().find(|member| member.name == *name) {
                Some(member) => found.push(member),
                None => {
                    return Err(Failure::new(format!(
                        "package `{name}` is not a member of the workspace"
                    )));
                }
            }
        }
        return Ok(found);
    }
    // From the root, or with `--all`, every member; inside a member, it.
    let at_root = ws.current.is_none() || ws.current == ws.root_package;
    match ws.current {
        Some(current) if !args.all && !at_root => Ok(vec![&ws.members[current]]),
        _ => Ok(ws.members.iter().collect()),
    }
}

/// `ship fmt`.
pub fn fmt(session: &mut Session, args: &FmtArgs) -> Outcome {
    let selected = toolchain::select(&session.ctx)?;
    for warning in &selected.warnings {
        session.shell.warning(warning);
    }
    let rustfmt = rustfmt(&selected)?;
    let run = |cmd: &mut Command| {
        selected.apply_env(cmd);
        cmd.status()
            .map_err(|e| Failure::new(format!("could not run `{}`: {e}", rustfmt.display())))
    };
    if args.version {
        let status = run(Command::new(&rustfmt).arg("--version"))?;
        return Ok(exit_code_of(status));
    }

    let ws =
        Workspace::load(&session.ctx.cwd, args.manifest_path.as_deref()).map_err(Failure::new)?;
    // The files of each edition, once each, in a stable order.
    let mut by_edition: BTreeMap<&'static str, Vec<PathBuf>> = BTreeMap::new();
    for package in packages(&ws, args)? {
        for target in &package.targets {
            let file = package.dir.join(&target.path);
            let files = by_edition.entry(target.edition.as_str()).or_default();
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }

    let verbosity = session.shell.verbosity();
    let mut code = ExitCode::SUCCESS;
    for (edition, mut files) in by_edition {
        files.sort();
        let mut arguments: Vec<OsString> = vec!["--edition".into(), edition.into()];
        if args.check {
            arguments.push("--check".into());
        }
        arguments.extend(args.args.iter().cloned());
        arguments.extend(files.into_iter().map(OsString::from));
        if verbosity >= Verbosity::Verbose {
            session.shell.running(rustfmt.as_os_str(), &arguments);
        }
        let mut cmd = Command::new(&rustfmt);
        cmd.args(&arguments);
        if verbosity == Verbosity::Quiet {
            cmd.stdout(Stdio::null());
        }
        let status = run(&mut cmd)?;
        if !status.success() {
            // rustfmt said why; the status is its own.
            code = exit_code_of(status);
        }
    }
    session.shell.finish_progress();
    if code == ExitCode::SUCCESS {
        Ok(code)
    } else {
        Err(Failure {
            message: None,
            code: 1,
        })
    }
}
