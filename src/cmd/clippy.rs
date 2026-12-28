//! `ship clippy`: `ship check` with clippy's lints.
//!
//! As `cargo clippy` does, the toolchain's `clippy-driver` is put in the
//! place of the workspace wrapper (`RUSTC_WORKSPACE_WRAPPER`), so that it
//! compiles the workspace members and plain `rustc` everything else, and
//! the lint arguments after `--` reach it through `CLIPPY_ARGS`, each
//! followed by `__CLIPPY_HACKERY__`. `--no-deps` goes the same way: the
//! driver then lints only the packages the command selects.
//!
//! # What differs from cargo
//!
//! - What clippy builds is kept in a `clippy` directory of the target
//!   directory, apart from what `ship check` builds, so that neither takes
//!   the other's results for its own. Cargo keeps them in the same
//!   directory under different names, and shares the dependencies; here
//!   the dependencies are checked once more for clippy.
//! - `--fix` is not supported yet.
//! - A configured `RUSTC_WORKSPACE_WRAPPER` is replaced by the driver, as
//!   cargo-clippy replaces it.

use super::compile::{self, Lower};
use super::fmt::missing_component;
use super::{Failure, Outcome, Session, select};
use crate::build::{self, Intent};
use crate::cli::ClippyArgs;
use std::ffi::OsString;
use std::process::ExitCode;

/// What separates, and ends, the arguments in `CLIPPY_ARGS`.
const SEPARATOR: &str = "__CLIPPY_HACKERY__";

/// The value of `CLIPPY_ARGS` for these arguments.
fn clippy_args(no_deps: bool, args: &[OsString]) -> OsString {
    let mut value = OsString::new();
    let no_deps = no_deps.then(|| OsString::from("--no-deps"));
    for arg in no_deps.iter().chain(args) {
        value.push(arg);
        value.push(SEPARATOR);
    }
    value
}

/// `ship clippy`.
pub fn clippy(session: &mut Session, args: &ClippyArgs) -> Outcome {
    // Before anything starts a thread: the compilers inherit it, and the
    // driver names it as something its results depend on.
    // SAFETY: `ship` has started no thread yet.
    unsafe { std::env::set_var("CLIPPY_ARGS", clippy_args(args.no_deps, &args.args)) };
    let mut prepared = compile::prepare(session, &args.build, Intent::Check)?;
    let name = format!("clippy-driver{}", std::env::consts::EXE_SUFFIX);
    let driver = prepared.toolchain.rustc.with_file_name(name);
    if !driver.is_file() {
        return Err(Failure::new(missing_component(
            &prepared.toolchain,
            "clippy-driver",
            "clippy",
        )));
    }
    prepared.for_clippy(driver);
    let roots = select::targets(&prepared.packages, &args.build.targets, Intent::Check)?;
    let outcome = compile::build(session, &prepared, &args.build, roots, Lower::Everything)?;
    match outcome.status {
        build::Status::Success => Ok(ExitCode::SUCCESS),
        _ => Err(compile::failed(&outcome)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_for_the_driver() {
        assert_eq!(clippy_args(false, &[]), "");
        assert_eq!(
            clippy_args(false, &["-D".into(), "warnings".into()]),
            "-D__CLIPPY_HACKERY__warnings__CLIPPY_HACKERY__"
        );
        assert_eq!(
            clippy_args(true, &["-Wclippy::all".into()]),
            "--no-deps__CLIPPY_HACKERY__-Wclippy::all__CLIPPY_HACKERY__"
        );
    }
}
