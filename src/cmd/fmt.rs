//! `ship fmt`: runs the toolchain's `rustfmt` on the sources of the
//! workspace, as `cargo fmt` does.
//!
//! The files are the root source files of the targets (the library, the
//! binaries, the examples, the tests, the benchmarks and the build
//! script): rustfmt follows the modules from there. They are those of the
//! current package, or of every member when run from the workspace root,
//! or of the members `-p` names. `--all` is every member and, as with
//! cargo-fmt, the packages they depend on by `path`, and those of these,
//! wherever they are; it wins over `-p`. rustfmt is run once per edition,
//! with `--edition`, `--check` when asked, and the arguments after `--`.
//! The exit status is rustfmt's.
//!
//! Nothing is compiled, resolved or downloaded, but rustfmt itself when
//! the toolchain has none and `ship` can add it (see
//! [`crate::toolchain`]).
//!
//! # What differs from cargo-fmt
//!
//! - `-p` takes one package each time (`-p a -p b`); cargo-fmt takes
//!   several after one (`-p a b`).
//! - A package `-p` does not find is an error line; cargo-fmt prints its
//!   usage after the same words.
//! - `--message-format` is not supported yet.

use super::{Failure, Outcome, Session, exit_code_of};
use crate::cli::FmtArgs;
use crate::manifest::{DepSource, Package, Workspace};
use crate::toolchain;
use crate::ui::Verbosity;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

/// The message for a tool the toolchain lacks: the component it comes
/// with and how to get it.
pub fn missing_component(selected: &toolchain::Selected, tool: &str, component: &str) -> String {
    format!(
        "the toolchain `{}` has no `{tool}`: its `{component}` component is not installed\n\
         help: install it with `ship component add {component}` or `rustup component add \
         {component}`",
        selected.name
    )
}

/// The packages outside the workspace that its members depend on by
/// `path`, and those these depend on: what `--all` adds to the members.
fn path_dependencies(ws: &Workspace) -> Result<Vec<Package>, Failure> {
    let mut seen: BTreeSet<PathBuf> = ws.members.iter().map(|m| m.dir.clone()).collect();
    let mut found: Vec<Package> = Vec::new();
    let paths = |package: &Package| -> Vec<PathBuf> {
        let path = |dep: &crate::manifest::Dependency| match &dep.source {
            DepSource::Path(dir) => Some(dir.clone()),
            _ => None,
        };
        package.dependencies.iter().filter_map(path).collect()
    };
    let mut queue: Vec<PathBuf> = ws.members.iter().flat_map(paths).collect();
    while let Some(dir) = queue.pop() {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let package = Package::load(&dir.join("Cargo.toml")).map_err(Failure::new)?;
        queue.extend(paths(&package));
        found.push(package);
    }
    Ok(found)
}

/// The members to format.
fn packages<'a>(ws: &'a Workspace, args: &FmtArgs) -> Result<Vec<&'a Package>, Failure> {
    if !args.packages.is_empty() && !args.all {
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
    // The toolchain's rustfmt, added to it when it has none.
    let rustfmt = toolchain::provide_component(&session.ctx, &selected, "rustfmt", "rustfmt")?;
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
    let outside = match args.all {
        true => path_dependencies(&ws)?,
        false => Vec::new(),
    };
    for package in packages(&ws, args)?.into_iter().chain(&outside) {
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
