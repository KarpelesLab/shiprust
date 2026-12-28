//! `ship run`: builds one binary or example and becomes it.
//!
//! The binary is chosen by cargo's rules: `--bin` or `--example`, else the
//! `default-run` of the package, else the only binary there is. The
//! program gets cargo's environment ([`crate::build::Artifact::env`], and
//! the toolchain's), the arguments after `--`, and the directory, the
//! standard streams and the priority `ship` was started with (see
//! [`crate::prio`]). On Unix `ship` replaces itself with the program, so
//! that signals and the exit status are the program's own; elsewhere it
//! waits for it and exits with its status.

use super::compile::{self, Lower};
use super::select::{self, Packages, Roots};
use super::{Failure, Outcome, Session};
use crate::build::{self, Intent, Mode, Selected};
use crate::cli::RunArgs;
use crate::manifest::TargetKind;
use crate::prio::Priority;
use std::ffi::OsString;
use std::path::Path;

/// The one target `ship run` builds and runs.
fn pick(packages: &Packages, args: &RunArgs) -> Result<Roots, String> {
    let filter = &args.build.targets;
    if !filter.is_default() {
        let roots = select::targets(packages, filter, Intent::Build)?;
        let count: usize = roots.iter().map(|(_, targets)| targets.len()).sum();
        if count > 1 {
            return Err(
                "`ship run` can run at most one executable, but multiple were specified"
                    .to_string(),
            );
        }
        return Ok(roots);
    }
    let default_runs: Vec<&str> = packages
        .members
        .iter()
        .filter_map(|member| member.manifest.default_run.as_deref())
        .collect();
    let mut bins: Vec<(usize, &str)> = Vec::new();
    for (index, member) in packages.members.iter().enumerate() {
        for target in member.manifest.targets_of(TargetKind::Bin) {
            bins.push((index, &target.name));
        }
    }
    let chosen = match (default_runs.as_slice(), bins.as_slice()) {
        ([name], _) => match bins.iter().find(|(_, bin)| bin == name) {
            Some(bin) => *bin,
            None => {
                return Err(format!(
                    "no bin target named `{name}` in default-run packages"
                ));
            }
        },
        (_, []) => return Err("a bin target must be available for `ship run`".to_string()),
        (_, [bin]) => *bin,
        _ => {
            let mut names: Vec<&str> = bins.iter().map(|(_, name)| *name).collect();
            names.sort();
            return Err(format!(
                "`ship run` could not determine which binary to run. Use the `--bin` option \
                 to specify a binary, or the `default-run` manifest key.\n\
                 available binaries: {}",
                names.join(", ")
            ));
        }
    };
    let (index, name) = chosen;
    let selected = Selected {
        kind: TargetKind::Bin,
        name: name.to_string(),
        mode: Mode::Build,
        // As if named: features it requires and lacks are an error.
        explicit: true,
    };
    Ok(vec![(packages.members[index].id.clone(), vec![selected])])
}

/// `path` as cargo shows it: from the current directory when it is below.
pub fn display_path(path: &Path, cwd: &Path) -> std::path::PathBuf {
    path.strip_prefix(cwd).unwrap_or(path).to_path_buf()
}

/// `ship run`.
pub fn run(session: &mut Session, args: &RunArgs) -> Outcome {
    let prepared = compile::prepare(session, &args.build, Intent::Build)?;
    let runner = compile::runner(&session.ctx.cfg, &prepared)?;
    let roots = pick(&prepared.packages, args)?;
    let nice_run = Priority::nice_run(&session.ctx.cfg);
    let lower = if nice_run {
        Lower::Everything
    } else {
        Lower::BuildOnly
    };
    let outcome = compile::build(session, &prepared, &args.build, roots, lower)?;
    if outcome.status != build::Status::Success {
        return Err(compile::failed(&outcome));
    }
    let artifact = outcome
        .artifacts
        .first()
        .ok_or_else(|| Failure::new("the build made nothing to run"))?;
    let Some(executable) = &artifact.executable else {
        return Err(Failure::new(format!(
            "example target `{}` is a library and cannot be executed",
            artifact.target
        )));
    };

    // Through the runner the configuration names for the platform, as
    // cargo: `runner [args] executable [args]`, the executable by its
    // whole path.
    let (program, shown, all_args) = match &runner {
        Some((program, first)) => {
            let mut all: Vec<OsString> = first.iter().map(OsString::from).collect();
            all.push(executable.clone().into());
            all.extend(args.args.iter().map(OsString::from));
            (program.clone(), program.clone(), all)
        }
        None => {
            let shown = display_path(executable, &session.ctx.cwd);
            let all = args.args.iter().map(OsString::from).collect();
            (executable.clone(), shown, all)
        }
    };
    session.shell.running(shown.as_os_str(), &all_args);
    session.shell.finish_progress();
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&all_args);
    for (name, value) in &artifact.env {
        cmd.env(name, value);
    }
    let describe = |e: std::io::Error| {
        Failure::new(format!(
            "could not execute process `{}` (never executed)\n\nCaused by:\n  {e}",
            program.display()
        ))
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // The build is over and its lock released: from here on this
        // process is the program.
        Err(describe(cmd.exec()))
    }
    #[cfg(not(unix))]
    {
        if nice_run {
            Priority::from_config(&session.ctx.cfg).lower_child(&mut cmd);
        }
        let status = cmd.status().map_err(describe)?;
        Ok(super::exit_code_of(status))
    }
}
