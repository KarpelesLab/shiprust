//! `ship`: a replacement for `cargo`, with improvements.
//!
//! `ship` builds Rust projects itself: it reads the manifests, resolves the
//! dependencies, downloads them and runs the compiler. No cargo is needed,
//! looked for or run. What a command line asks for is carried out by
//! [`cmd`], from these parts:
//!
//! - [`cli`]: the command line, compatible with cargo's.
//! - [`config`]: the cargo configuration files and the `[ship]` table.
//! - [`ui`]: status lines, diagnostics and the progress bar.
//! - [`toolchain`]: picks the compiler, including `ship +toolchain ...`;
//!   [`install`] downloads a toolchain that is asked for and missing.
//! - [`manifest`]: `Cargo.toml`, workspaces, targets and profiles.
//! - [`registry`], [`resolve`], [`lock`], [`semver`], [`cfgexpr`]: crates.io,
//!   the versions and features of every dependency, `Cargo.lock`.
//! - [`rustc`]: what the compiler says about itself and its diagnostics.
//! - [`build`]: the units of a build, their compiler runs, build scripts
//!   and freshness.
//! - [`sched`], [`mem`]: runs the jobs of a build, as many at once as the
//!   processors and the available memory allow.
//! - [`target`]: a per-project target directory outside the source tree.
//! - [`gc`]: removes old build artifacts (`ship gc`, and automatically).
//! - [`prio`]: lowers the CPU and I/O priority of the build.

mod build;
mod cfgexpr;
mod cli;
mod cmd;
mod config;
mod gc;
// `git`, `registry` and `resolve` are kept whole: each is a part with an
// API of its own, of which the driver uses what a build needs and the
// tests of the part the rest.
#[allow(dead_code)]
mod git;
mod install;
mod json;
mod lock;
mod manifest;
mod mem;
mod prio;
#[allow(dead_code)]
mod registry;
#[allow(dead_code)]
mod resolve;
mod rustc;
mod sched;
mod semver;
mod target;
mod toolchain;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

/// Where and how this invocation of `ship` runs.
pub struct Ctx {
    /// The merged cargo configuration, including the `[ship]` table and
    /// the `--config` arguments.
    pub cfg: config::Config,
    /// The directory `ship` works from: where it was started, or the one
    /// of `-C`.
    pub cwd: PathBuf,
    /// The `+toolchain` given as the first argument, without the `+`.
    pub toolchain: Option<String>,
}

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    cmd::main(&args)
}
