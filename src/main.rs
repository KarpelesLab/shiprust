//! `ship`: a replacement for `cargo`, with improvements.
//!
//! `ship` runs the real `cargo` with better defaults. Each improvement lives
//! in its own module and adjusts the cargo command (or this process, which
//! cargo then inherits from) before `ship` replaces itself with cargo:
//!
//! - [`toolchain`]: picks the cargo to run, including `ship +toolchain ...`.
//! - [`install`]: downloads a toolchain that `+toolchain` asks for and is missing.
//! - [`target`]: a per-project target directory outside the source tree.
//! - [`mem`]: sizes the build to the available memory and keeps it out of swap.
//! - [`gc`]: removes old build artifacts (`ship gc`, and automatically).
//! - [`prio`]: lowers the CPU and I/O priority of the build.

// The build engine is being written; drop this once the pieces are joined.
#![allow(dead_code)]

mod build;
mod cfgexpr;
mod cli;
mod config;
mod gc;
mod git;
mod install;
mod json;
mod lock;
mod manifest;
mod mem;
mod prio;
mod registry;
mod resolve;
mod rustc;
mod sched;
mod semver;
mod target;
mod toolchain;
mod ui;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

/// Everything known about this invocation of `ship`.
pub struct Ctx {
    /// The merged cargo configuration, including the `[ship]` table.
    pub cfg: config::Config,
    /// The directory `ship` was started in.
    pub cwd: PathBuf,
    /// The `+toolchain` given as the first argument, without the `+`.
    pub toolchain: Option<String>,
    /// The arguments to hand to cargo (everything but the `+toolchain`).
    pub args: Vec<OsString>,
    /// The cargo subcommand (`build`, `test`, ...), if one was found.
    pub subcommand: Option<String>,
}

impl Ctx {
    /// The arguments after the subcommand, up to a `--` separator.
    pub fn subcommand_args(&self) -> &[OsString] {
        let Some(sub) = &self.subcommand else {
            return &[];
        };
        let start = self
            .args
            .iter()
            .position(|a| a.to_str() == Some(sub))
            .map_or(self.args.len(), |i| i + 1);
        let rest = &self.args[start..];
        let end = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
        &rest[..end]
    }

    /// The value of a cargo option among [`Ctx::subcommand_args`], given as
    /// `--name value` or `--name=value`.
    pub fn option(&self, name: &str) -> Option<OsString> {
        let args = self.subcommand_args();
        let prefix = format!("{name}=");
        for (i, arg) in args.iter().enumerate() {
            if arg == name {
                return args.get(i + 1).cloned();
            }
            if let Some(value) = arg.to_str().and_then(|a| a.strip_prefix(&prefix)) {
                return Some(value.into());
            }
        }
        None
    }
}

/// Global cargo options that take a separate value, to skip when looking for
/// the subcommand.
const VALUE_OPTIONS: &[&str] = &["--config", "--color", "-Z", "-C", "--explain"];

/// Finds the cargo subcommand: the first argument that is neither an option
/// nor the value of one.
fn find_subcommand(args: &[OsString]) -> Option<String> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg.to_str()?;
        if VALUE_OPTIONS.contains(&arg) {
            args.next();
        } else if !arg.starts_with('-') {
            return Some(arg.to_string());
        }
    }
    None
}

fn run() -> Result<ExitCode, String> {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let toolchain = match args.first().and_then(|a| a.to_str()) {
        Some(first) if first.starts_with('+') => {
            let name = first[1..].to_string();
            args.remove(0);
            Some(name)
        }
        _ => None,
    };
    let cwd = std::env::current_dir().map_err(|e| format!("cannot find current directory: {e}"))?;
    let ctx = Ctx {
        cfg: config::Config::load(&cwd),
        cwd,
        toolchain,
        subcommand: find_subcommand(&args),
        args,
    };

    if ctx.subcommand.as_deref() == Some("gc") {
        return gc::main(&ctx);
    }
    if matches!(
        ctx.args.first().and_then(|a| a.to_str()),
        Some("-V" | "--version")
    ) {
        println!("ship {}", env!("CARGO_PKG_VERSION"));
    }

    let mut cmd = toolchain::command(&ctx)?;
    cmd.args(&ctx.args);
    target::apply(&ctx, &mut cmd)?;
    mem::apply(&ctx, &mut cmd)?;
    gc::apply(&ctx, &mut cmd)?;
    // Last: it changes this process, and the steps above may start helpers
    // that should not all inherit it.
    prio::apply(&ctx, &mut cmd)?;
    exec(cmd)
}

/// Replaces this process with `cmd` (on platforms without `exec`: runs it and
/// exits with its status).
fn exec(mut cmd: Command) -> Result<ExitCode, String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(format!("cannot run {name}: {err}"))
    }
    #[cfg(not(unix))]
    {
        let status = cmd
            .status()
            .map_err(|e| format!("cannot run {name}: {e}"))?;
        Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("ship: {msg}");
            ExitCode::from(101)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn subcommand() {
        assert_eq!(
            find_subcommand(&os(&["build", "-r"])).as_deref(),
            Some("build")
        );
        assert_eq!(
            find_subcommand(&os(&["--config", "a=1", "-q", "test"])).as_deref(),
            Some("test")
        );
        assert_eq!(find_subcommand(&os(&["--version"])), None);
    }

    #[test]
    fn options() {
        let args = os(&[
            "build",
            "--target-dir",
            "x",
            "-j=4",
            "--",
            "--target-dir",
            "y",
        ]);
        let ctx = Ctx {
            cfg: config::Config::default(),
            cwd: PathBuf::new(),
            toolchain: None,
            subcommand: find_subcommand(&args),
            args,
        };
        assert_eq!(ctx.subcommand_args().len(), 3);
        assert_eq!(ctx.option("--target-dir"), Some("x".into()));
        assert_eq!(ctx.option("-j"), Some("4".into()));
        assert_eq!(ctx.option("--jobs"), None);
    }
}
