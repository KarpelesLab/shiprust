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
//! happens (the driver's reporter writes it as cargo's lines).
//!
//! # The model
//!
//! A **unit** ([`Unit`]) is one compiler run, one run of `rustdoc`, or one
//! run of a build script: a target of a package, in a mode (build, check,
//! test, doc), for a side (host or target platform), with a profile and a
//! set of features.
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
//! - a documentation unit ([`Mode::Doc`]) needs the metadata of what its
//!   target depends on (check units, shared with `ship check`), the
//!   documentation of those libraries unless [`DocOptions::no_deps`], and
//!   for a binary or an example the package's library, checked and
//!   documented;
//! - the documentation tests of a library ([`Mode::Doctest`]) are a unit
//!   that runs nothing: it depends on the library, built as for any
//!   dependent, and on its dependencies and dev-dependencies, and the
//!   build ends with the `rustdoc --test` to run ([`Artifact::doctest`]);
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
//!   doc/<crate>/                     the documentation (`ship doc`)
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
//!   <triple>/doc/<crate>/            their documentation
//! ```
//!
//! With `build.build-dir` ([`Request::build_dir`]) the `build` directories,
//! `tmp` and `.ship-rustc-info.json` are under that directory instead,
//! with the same shape, a `CACHEDIR.TAG` and a lock of its own (taken
//! after the target directory's); the target directory keeps the files
//! that were asked for and the documentation.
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
//! A documentation unit has its record in its unit directory like any
//! other; its pages are in `doc/<crate>`, which is removed before they
//! are written again. `rustdoc` writes no dep-info on stable: the record
//! of a local package's documentation watches every file of the package,
//! as cargo does.
//!
//! # Machine-readable output
//!
//! With [`Request::json`] the build hands out cargo's JSON messages
//! ([`message`]) as [`Event::Json`], for standard output: one
//! `compiler-artifact` per unit, built or fresh, one
//! `build-script-executed` per build script, one `compiler-message` per
//! diagnostic (shown instead with `json-render-diagnostics`), and
//! `build-finished` last.
//!
//! # Pipelining
//!
//! The compiler writes the metadata of a library (`.rmeta`) before it
//! generates its code, and says so on its standard error (the `artifact`
//! notification of `--json=artifacts`). The metadata is all the compiler
//! of another library reads, so, as in cargo, the libraries that depend on
//! a library are started then, while its code is still being generated:
//!
//! - a library built as an `rlib` (`--emit=dep-info,metadata,link`) is
//!   given to the libraries depending on it as `--extern name=lib.rmeta`,
//!   and their jobs wait for its metadata only (a
//!   [milestone](crate::sched#milestones) of its job);
//! - whatever links gets `--extern name=lib.rlib` and waits for the
//!   compiler to end: binaries, examples, tests, procedural macros, build
//!   scripts, dynamic libraries. It also waits for every library further
//!   down, which the libraries between may not have waited for;
//! - procedural macros and dynamic libraries are needed whole by everyone,
//!   and a check makes metadata and nothing else: their dependents wait
//!   for the compiler to end, as do those of a build script's run.
//!
//! The stamp of a build of a library ([`fingerprint`]) is drawn before its
//! compiler starts and is what the dependents started on its metadata
//! record. The library's own record is written when its compiler has
//! succeeded, with that stamp. If it fails after its metadata was written,
//! the dependents already started are left to finish, as cargo leaves
//! them, and may be recorded as built; but they are recorded as built
//! against a stamp that no record carries, so the next build, which builds
//! the library again under a new stamp, builds them again too.
//!
//! `[ship] pipelining = false` (`SHIP_PIPELINING`) makes every dependent
//! wait for the compiler to end ([`crate::sched::Options::pipelining`]).
//! The command lines are the same either way, and so is what is built.
//!
//! # Where this differs from cargo, on purpose
//!
//! - `CARGO` is the path of `ship` itself (or [`Request::cargo_exe`]). A
//!   build script or a test that runs `$CARGO` gets `ship`, which is right
//!   as far as `ship` implements the subcommand used; `cargo metadata` is
//!   the usual one.
//! - `-C incremental=` points into the unit's directory.
//! - Cargo 1.101 passes `--json=...,unused-externs-silent` and
//!   `--force-warn=unused_crate_dependencies` to every compiler, which
//!   then names the `--extern` crates it did not use
//!   (`{"$message_type":"unused_extern",...}`). Cargo gathers the answers
//!   of all the targets of a package and warns about a dependency none of
//!   them used (``warning: unused dependency `dep` ``, its lint
//!   `cargo::unused_dependencies`, on by default); neither flag is passed
//!   here and nothing is reported.
//! - `lto = true` is passed as `-C lto=fat`, which is the same thing.
//! - `CARGO_TRIM_PATHS_*` (an unstable feature's) are not set for build
//!   scripts.
//! - A build script's `DEP_*` come from the normal dependencies; cargo
//!   adds those of the dev-dependencies when building tests.
//! - No `.d` files beside the copies in the profile directory.
//! - `rustdoc` is not given cargo's nightly-only arguments (`--emit`,
//!   `-Zunstable-options`, scraped examples, `--extern-html-root-url`).
//! - Inputs are compared for equality, not "newer than": see
//!   [`fingerprint`].
//!
//! # Not done yet
//!
//! Each of these is absent rather than half there:
//!
//! - `-Z` flags, `build-std`, artifact dependencies, per-package targets,
//!   the `[env]` configuration table, `panic = "abort"` tests. A manifest
//!   that asks for something the manifest reader marks as unsupported is
//!   refused ([`Plan::new`]).
//! - Future-incompatibility reports are recorded with a unit's messages
//!   but not summarised at the end of the build.

pub mod exec;
pub mod fingerprint;
pub mod hash;
pub mod input;
pub mod invoke;
pub mod message;
pub mod report;
pub mod script;
pub mod unit;

#[cfg(test)]
mod tests;

pub use exec::{Artifact, Hold, LOCK_FILE, Outcome, Status, UnitTiming, build};
pub use input::{
    Activation, Dep, DepKind, DocOptions, DoctestOptions, Intent, JsonOptions, Mode, PackageId,
    PackageInput, PackageKind, Request, Root, Selected, Toolchain, Verbosity,
};
pub use report::{Event, Reporter};
pub use unit::Compiler;
// The rest of the module's vocabulary, which its documentation and its
// tests name; the driver needs none of it.
#[allow(unused_imports)]
pub use {
    exec::query_compiler,
    invoke::{Invocation, Invoker},
    report::Collector,
    unit::{Plan, Side, Unit, UnitMode},
};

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
