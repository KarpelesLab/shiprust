//! Plans and runs a build: the units to compile, their compiler
//! invocations, build scripts and freshness.
//!
//! This is the part of `ship` that stands where cargo's build engine does:
//! given the packages of an already resolved dependency graph and what to
//! make of them (a [`Request`]), it works out the compiler runs, runs the
//! ones that are not up to date, in order and as many at once as
//! [`crate::sched`] allows, and leaves the results where cargo would.
//! [`build`] is the entry point; [`Plan::new`] alone gives the unit graph
//! without touching anything, for inspection.
//!
//! It does not resolve dependencies, read configuration or parse a command
//! line: the [`Request`] says everything, and a [`Reporter`] is told what
//! happens ([`StderrReporter`] writes it as cargo's lines).
//!
//! # The model
//!
//! A **unit** ([`Unit`]) is one compiler run, or one run of a build
//! script: a target of a package, in a mode (build, check, test), for a
//! side (host or target platform), with a profile and a set of features.
//! The units and what each needs first are the unit graph ([`Plan`]):
//!
//! - a library unit feeds the units of the packages that depend on it;
//!   binaries, examples, tests and benchmarks depend on their package's
//!   library; dev-dependencies are for tests, examples and benchmarks;
//! - an integration test or benchmark depends on the package's binaries,
//!   which it is given as `CARGO_BIN_EXE_<name>`;
//! - a package with a build script has two more units: the script,
//!   compiled for the host with the build-dependencies, and its run, which
//!   every other unit of the package depends on, and which itself depends
//!   on the runs of the scripts of the dependencies that have `links`
//!   (their metadata is its `DEP_*` environment);
//! - procedural macros, build scripts and everything below them are built
//!   for the host, with the host rules of the profile (`build-override`,
//!   no optimization by default, always `panic = "unwind"`);
//! - the units of a test, and everything below them, unwind.
//!
//! Without `--target`, host and target are the same platform, and a
//! package needed on both sides is built once when the two units come out
//! with the same settings, features and dependencies; debug information of
//! a host unit, when no profile sets it, is then kept only if that makes
//! it the same as a unit of the target side (cargo's rule). With
//! `--target` the two sides never share, and only target units get
//! `--target`, the extra flags (`RUSTFLAGS`) and the target's linker.
//!
//! # On disk
//!
//! ```text
//! <target-dir>/
//!   CACHEDIR.TAG  .ship-build-lock  .ship-rustc-info.json
//!   tmp/                             CARGO_TARGET_TMPDIR
//!   <profile-dir>/                   debug, release, or the custom profile's name
//!     build/<package>/<hash>/        one unit
//!       out/                           the compiler's --out-dir, or OUT_DIR
//!       fingerprint/record.json        what it was built from (written last)
//!       fingerprint/invoked.timestamp  when its build started
//!       fingerprint/output             the compiler's messages, to show again
//!       run/stdout  run/stderr         what a build script wrote
//!       incremental/                   the compiler's incremental state
//!     <name>  lib<name>.rlib ...     the requested binaries and libraries
//!     examples/<name>                the requested examples
//!   <triple>/<profile-dir>/          the same, for target units, with --target
//! ```
//!
//! This is the layout of current cargo (`build/<package>/<hash>`), which
//! [`crate::gc`] knows: **everything of a unit is in its directory, and
//! the directory is what can be removed as one**. Removing it, wholly or
//! in part, only costs the rebuild of the unit and of what depends on it:
//! a unit whose record or files are missing is built again, and the record
//! is removed first and written last when a unit is built. Unlike cargo's,
//! a unit's incremental state is in the unit's directory too (cargo keeps
//! one `incremental` directory per profile): it goes away with the unit.
//! The files in the profile directory are hard links (copies where links
//! are not possible) made again by any build that finds them missing.
//!
//! The 16 hexadecimal digits of `<hash>` are [`Unit::hash`]: see [`Plan`]
//! for what goes into it. Libraries and tests carry it in their file names
//! (`libfoo-<hash>.rlib`), executables do not.
//!
//! # Freshness
//!
//! See [`fingerprint`]. `-v` reports why a unit is built again
//! ([`Event::Dirty`]).
//!
//! # Where this differs from cargo, on purpose
//!
//! - `CARGO` is the path of `ship` itself (or [`Request::cargo_exe`]). A
//!   build script or a test that runs `$CARGO` gets `ship`, which is right
//!   as far as `ship` implements the subcommand used; `cargo metadata` is
//!   the usual one.
//! - `-C incremental=` points into the unit's directory.
//! - Cargo 1.101 passes `--json=...,unused-externs-silent` and
//!   `--force-warn=unused_crate_dependencies` to find unused dependencies;
//!   that check is not done.
//! - `lto = true` is passed as `-C lto=fat`, which is the same thing.
//! - `CARGO_TRIM_PATHS_*` (an unstable feature's) are not set for build
//!   scripts.
//! - A build script's `DEP_*` come from the normal dependencies; cargo
//!   adds those of the dev-dependencies when building tests.
//! - No `.d` files beside the copies in the profile directory.
//! - Inputs are compared for equality, not "newer than": see
//!   [`fingerprint`].
//!
//! # Not done yet
//!
//! Each of these is absent rather than half there:
//!
//! - **Pipelining** (starting the dependents of a library when its
//!   `.rmeta` is written, before code generation ends). The command lines
//!   are ready for it: libraries get `--emit=dep-info,metadata,link`,
//!   their dependents `--extern` the `.rmeta`, and the artifact
//!   notification arrives in `State::compile` (`exec.rs`). What is missing
//!   is a way to tell the scheduler that the dependents of a running job
//!   may start, while the job keeps its slot and its token.
//! - **Documentation tests and `rustdoc`**: there is no mode for them. A
//!   later stage needs, per library, the `--extern` and `-L` flags of a
//!   test of that library, which [`Invoker::compile`] produces.
//! - `--message-format=json`, `-Z` flags, `build-std`, artifact
//!   dependencies, per-package targets, the `[env]` configuration table,
//!   runners for cross-compiled tests, `panic = "abort"` tests. A manifest
//!   that asks for something the manifest reader marks as unsupported is
//!   refused ([`Plan::new`]).
//! - Future-incompatibility reports are recorded with a unit's messages
//!   but not summarised at the end of the build.

pub mod exec;
pub mod fingerprint;
pub mod hash;
pub mod input;
pub mod invoke;
pub mod report;
pub mod script;
pub mod unit;

#[cfg(test)]
mod tests;

// Nothing uses the re-exports until the engine is joined; drop this then.
#[allow(unused_imports)]
pub use exec::{Artifact, Outcome, Status, build, query_compiler};
#[allow(unused_imports)]
pub use input::{
    Activation, Dep, DepKind, Intent, Mode, PackageId, PackageInput, PackageKind, Request, Root,
    Selected, Toolchain, Verbosity,
};
#[allow(unused_imports)]
pub use invoke::{Invocation, Invoker};
#[allow(unused_imports)]
pub use report::{Collector, Event, Reporter, StderrReporter};
#[allow(unused_imports)]
pub use unit::{Compiler, Plan, Side, Unit, UnitMode};

use std::fmt;

/// Why a build could not be planned or started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// What is wrong, as a sentence without a final period.
    pub message: String,
}

impl Error {
    /// An error saying `message`.
    pub fn new(message: impl fmt::Display) -> Error {
        Error {
            message: message.to_string(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// The result of planning or starting a build.
pub type Result<T> = std::result::Result<T, Error>;
