//! `ship doc`: writes the documentation of packages with `rustdoc`.
//!
//! The targets are cargo's: with no target option, the library and the
//! binaries of each selected package that have `doc = true`, less a binary
//! named as the library (their pages would be the same directory);
//! `--lib`, `--bin`, `--bins`, `--example` and `--examples` name them
//! otherwise. Each is one `rustdoc` run ([`crate::build::Mode::Doc`]),
//! scheduled with the rest of the build, which needs the metadata of the
//! target's dependencies (they are checked, as by `ship check`, and shared
//! with it) and, unless `--no-deps`, comes after the documentation of the
//! libraries it depends on. A second `ship doc` finds everything fresh.
//!
//! The pages go to `<target-dir>/doc`, or `<target-dir>/<triple>/doc` with
//! `--target`: where `ship clean --doc` looks. `RUSTDOCFLAGS`,
//! `CARGO_ENCODED_RUSTDOCFLAGS`, `target.<triple>.rustdocflags` and
//! `build.rustdocflags` are passed on, the first that is set.
//!
//! `--open` shows the first documented crate with the program of
//! `doc.browser` or `BROWSER`, else with the system's way of opening a
//! file (`xdg-open`, `open`, `start`).
//!
//! # What differs from cargo
//!
//! - Cargo's nightly-only arguments (`--emit`, `-Zunstable-options`,
//!   scraped examples, `--extern-html-root-url`) are not passed.
//! - What a documentation run read is not known (`rustdoc` writes no
//!   dep-info on stable): as in cargo, any change to a file of a local
//!   package documents it again.

use super::compile::{self, Lower};
use super::select::{self, Roots};
use super::{Failure, Outcome, Session};
use crate::build::{self, Intent, Mode, Selected};
use crate::cli::{BuildArgs, DocArgs, Targets};
use crate::manifest::TargetKind;
use crate::ui::Verbosity;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The targets `ship doc` documents, given its target options.
pub(super) fn targets(packages: &select::Packages, filter: &Targets) -> Result<Roots, String> {
    if !filter.is_default() {
        // What `ship build` would build of them, documented instead.
        let mut roots = select::targets(packages, filter, Intent::Build)?;
        for selected in roots.iter_mut().flat_map(|(_, targets)| targets) {
            selected.mode = Mode::Doc;
        }
        return Ok(roots);
    }
    Ok(packages
        .members
        .iter()
        .map(|member| {
            let manifest = &member.manifest;
            let lib = manifest.lib().map(|lib| lib.crate_name());
            let documented = manifest.targets.iter().filter(|target| {
                target.doc
                    && match target.kind {
                        TargetKind::Lib => true,
                        TargetKind::Bin => lib.as_ref() != Some(&target.crate_name()),
                        _ => false,
                    }
            });
            let selected = documented
                .map(|target| Selected::new(target.kind, target.name.clone(), Mode::Doc))
                .collect();
            (member.id.clone(), selected)
        })
        .collect())
}

/// The program that shows `page`, and its arguments: `doc.browser`, then
/// `BROWSER`, then what the system opens files with.
fn opener(session: &Session, page: &Path) -> (PathBuf, Vec<std::ffi::OsString>) {
    let configured = match session.ctx.cfg.get("doc.browser") {
        Some(toml::Value::String(program)) => Some((PathBuf::from(program), Vec::new())),
        Some(toml::Value::Array(words)) => {
            let mut words = words.iter().filter_map(|word| word.as_str());
            words
                .next()
                .map(|program| (PathBuf::from(program), words.map(Into::into).collect()))
        }
        _ => None,
    };
    let browser = configured.or_else(|| {
        let program = std::env::var_os("BROWSER").filter(|value| !value.is_empty())?;
        Some((PathBuf::from(program), Vec::new()))
    });
    let (program, mut args): (PathBuf, Vec<std::ffi::OsString>) = match browser {
        Some(browser) => browser,
        None if cfg!(windows) => (
            PathBuf::from("cmd"),
            vec!["/C".into(), "start".into(), "".into()],
        ),
        None if cfg!(target_os = "macos") => (PathBuf::from("open"), Vec::new()),
        None => (PathBuf::from("xdg-open"), Vec::new()),
    };
    args.push(page.into());
    (program, args)
}

/// `ship doc`.
pub fn doc(session: &mut Session, args: &DocArgs) -> Outcome {
    let mut prepared = compile::prepare(session, &args.build, Intent::Build)?;
    prepared.doc = build::DocOptions {
        no_deps: args.no_deps,
        private_items: args.private_items,
    };
    let roots = targets(&prepared.packages, &args.build.targets)?;
    document(session, &prepared, &args.build, roots, args.open)
}

/// Documents `roots` and says where the pages are, or opens them.
pub(super) fn document(
    session: &mut Session,
    prepared: &compile::Prepared,
    args: &BuildArgs,
    roots: Roots,
    open: bool,
) -> Outcome {
    let outcome = compile::build(session, prepared, args, roots, Lower::Everything)?;
    if outcome.status != build::Status::Success {
        return Err(compile::failed(&outcome));
    }
    // The pages, in the order of their names.
    let mut pages: Vec<&PathBuf> = Vec::new();
    for artifact in outcome.artifacts.iter().filter(|artifact| artifact.doc) {
        for file in &artifact.files {
            if !pages.contains(&file) {
                pages.push(file);
            }
        }
    }
    pages.sort();
    if open {
        let Some(page) = pages.first() else {
            return Err(Failure::new("no crates with documentation"));
        };
        session.shell.status("Opening", page.display());
        let (program, arguments) = opener(session, page);
        let mut command = std::process::Command::new(&program);
        command.args(&arguments).stdin(std::process::Stdio::null());
        match command.status() {
            Ok(status) if status.success() => {}
            Ok(status) => session.shell.warning(format_args!(
                "couldn't open docs with {}: {status}",
                program.display()
            )),
            Err(e) => session.shell.warning(format_args!(
                "couldn't open docs with {}: {e}",
                program.display()
            )),
        }
        return Ok(ExitCode::SUCCESS);
    }
    // As cargo: every page with `-v`, the first and a count otherwise.
    let verbose = session.shell.verbosity() >= Verbosity::Verbose;
    match pages.as_slice() {
        [] => {}
        [first, rest @ ..] if !verbose && !rest.is_empty() => {
            let others = match rest.len() {
                1 => "1 other file".to_string(),
                count => format!("{count} other files"),
            };
            session.shell.status(
                "Generated",
                format_args!("{} and {others}", first.display()),
            );
        }
        all => {
            for page in all {
                session.shell.status("Generated", page.display());
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
