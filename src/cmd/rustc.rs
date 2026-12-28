//! `ship rustc` and `ship rustdoc`: a build, or the documentation, of one
//! package, with arguments of the command line handed to the compiler or
//! to `rustdoc` of the one target the command is about.
//!
//! As in cargo:
//!
//! - both are about one package: the one of the current directory, or
//!   `-p`;
//! - the arguments reach the last compiler run only, never the
//!   dependencies, and there must then be one target: a package with a
//!   library and a program needs `--lib` or `--bin NAME`;
//! - what is built with extra arguments is kept apart from what `ship
//!   build` makes (the arguments are part of the unit's hash,
//!   [`crate::build::Plan`]), so neither builds the other's again;
//! - `ship rustc --profile check` checks, `--profile test` and `--profile
//!   bench` build the target as a test;
//! - `ship rustc --crate-type` replaces the crate types of a library or
//!   of an example that is a library;
//! - `ship rustdoc` documents the package without its dependencies.
//!
//! # What differs from cargo
//!
//! - `ship rustc --print` is not supported yet (it is unstable in cargo).

use super::compile::{self, Lower, Prepared};
use super::select::{self, Roots, Scope};
use super::{Failure, Outcome, Session, doc};
use crate::build::{self, Intent, Mode};
use crate::cli::{RustcArgs, RustdocArgs};
use crate::manifest::TargetKind;
use std::process::ExitCode;

/// The commands are about one package.
fn one_package(prepared: &Prepared) -> Result<(), Failure> {
    let members = &prepared.packages.members;
    // At the root of a virtual workspace nothing says which, even when
    // the default members are one package: cargo refuses there too.
    if prepared.packages.scope == Scope::Default && prepared.ws.current.is_none() {
        return Err(Failure::new(format!(
            "manifest path `{}` is a virtual manifest, but this command requires running \
             against an actual package in this workspace",
            prepared.ws.root_manifest.display()
        )));
    }
    if members.len() == 1 {
        return Ok(());
    }
    Err(Failure::new(
        "this command is about one package: name it with `-p`",
    ))
}

/// The number of targets in `roots`.
fn count(roots: &Roots) -> usize {
    roots.iter().map(|(_, targets)| targets.len()).sum()
}

/// `ship rustc`.
pub fn rustc(session: &mut Session, args: &RustcArgs) -> Outcome {
    // Three profile names stand for a way to compile, as in cargo.
    let mut build_args = args.build.clone();
    let intent = match build_args.profile.as_deref() {
        Some("check") => {
            build_args.profile = None;
            Intent::Check
        }
        Some("test") => Intent::Test,
        Some("bench") => Intent::Bench,
        _ => Intent::Build,
    };
    let mut prepared = compile::prepare(session, &build_args, intent)?;
    one_package(&prepared)?;
    let roots = select::targets(&prepared.packages, &build_args.targets, intent)?;
    if !args.args.is_empty() && count(&roots) != 1 {
        return Err(Failure::new(
            "extra arguments to `rustc` can only be passed to one target, consider filtering\n\
             the package by passing, e.g., `--lib` or `--bin NAME` to specify a single target",
        ));
    }
    if !args.crate_types.is_empty() {
        let one = match roots.as_slice() {
            [(_, targets)] => match targets.as_slice() {
                [one] => Some(one),
                _ => None,
            },
            _ => None,
        };
        let Some(one) = one else {
            return Err(Failure::new(
                "crate types to rustc can only be passed to one target, consider filtering\n\
                 the package by passing, e.g., `--lib` or `--example` to specify a single target",
            ));
        };
        let manifest = &prepared.packages.members[0].manifest;
        let library = manifest
            .targets
            .iter()
            .find(|target| target.kind == one.kind && target.name == one.name)
            .is_some_and(|target| match target.kind {
                TargetKind::Lib => true,
                TargetKind::Example => target.crate_types.iter().any(|ty| ty != "bin"),
                _ => false,
            });
        if !library || one.mode == Mode::Test {
            return Err(Failure::new(
                "crate types can only be specified for libraries and example libraries.\n\
                 Binaries, tests, and benchmarks are always the `bin` crate type",
            ));
        }
        prepared.crate_types.clone_from(&args.crate_types);
    }
    prepared.extra_args.clone_from(&args.args);
    let outcome = compile::build(session, &prepared, &build_args, roots, Lower::Everything)?;
    match outcome.status {
        build::Status::Success => Ok(ExitCode::SUCCESS),
        _ => Err(compile::failed(&outcome)),
    }
}

/// `ship rustdoc`.
pub fn rustdoc(session: &mut Session, args: &RustdocArgs) -> Outcome {
    let mut prepared = compile::prepare(session, &args.build, Intent::Build)?;
    one_package(&prepared)?;
    prepared.doc = build::DocOptions {
        no_deps: true,
        private_items: false,
    };
    let roots = doc::targets(&prepared.packages, &args.build.targets)?;
    if !args.args.is_empty() && count(&roots) != 1 {
        return Err(Failure::new(
            "extra arguments to `rustdoc` can only be passed to one target, consider filtering\n\
             the package by passing, e.g., `--lib` or `--bin NAME` to specify a single target",
        ));
    }
    prepared.extra_args.clone_from(&args.args);
    doc::document(session, &prepared, &args.build, roots, args.open)
}
