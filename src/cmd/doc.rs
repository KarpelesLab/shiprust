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
//! `doc.browser`, else of `BROWSER` (cargo's order), else with the
//! system's way of opening a file: `xdg-open` then `gio open`, `open` on
//! macOS, `cmd /C start ""` on Windows. A program that is missing or
//! fails is a warning, and the `Opening` line has said where the page
//! is: the documentation is made either way.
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

/// A program and the arguments that come before the page.
type Opener = (PathBuf, Vec<std::ffi::OsString>);

/// The program chosen to show the pages, if one is: `doc.browser` (a
/// string or a list of the program and its arguments; `CARGO_DOC_BROWSER`
/// too, as any configuration key), then `BROWSER`.
fn browser(session: &Session) -> Option<Opener> {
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
    configured.or_else(|| {
        let program = std::env::var_os("BROWSER").filter(|value| !value.is_empty())?;
        Some((PathBuf::from(program), Vec::new()))
    })
}

/// What the system opens a file with, the first that exists: `cmd /C
/// start ""` on Windows (the empty title keeps a quoted path from being
/// taken for one), `open` on macOS, elsewhere `xdg-open`, then `gio
/// open`.
fn system_openers() -> Vec<Opener> {
    if cfg!(windows) {
        vec![(
            PathBuf::from("cmd"),
            vec!["/C".into(), "start".into(), "".into()],
        )]
    } else if cfg!(target_os = "macos") {
        vec![(PathBuf::from("open"), Vec::new())]
    } else {
        vec![
            (PathBuf::from("xdg-open"), Vec::new()),
            (PathBuf::from("gio"), vec!["open".into()]),
        ]
    }
}

/// Shows `page`. Not being able to is a warning, never a failure: the
/// pages are written, and the `Opening` line says where.
fn open_page(session: &mut Session, page: &Path) {
    let run = |(program, arguments): &Opener| {
        std::process::Command::new(program)
            .args(arguments)
            .arg(page)
            .stdin(std::process::Stdio::null())
            .status()
    };
    let shown = |(program, arguments): &Opener| {
        let mut words = vec![program.display().to_string()];
        words.extend(arguments.iter().map(|a| a.to_string_lossy().into_owned()));
        words.retain(|word| !word.is_empty());
        words.join(" ")
    };
    if let Some(browser) = browser(session) {
        // The one that was chosen, and no other.
        match run(&browser) {
            Ok(status) if status.success() => {}
            Ok(status) => session.shell.warning(format_args!(
                "couldn't open docs with {}: {status}",
                browser.0.display()
            )),
            Err(e) => session.shell.warning(format_args!(
                "couldn't open docs with {}: {e}",
                browser.0.display()
            )),
        }
        return;
    }
    let openers = system_openers();
    let mut failures = Vec::new();
    for opener in &openers {
        match run(opener) {
            Ok(status) if status.success() => return,
            Ok(status) => failures.push(format!("`{}`: {status}", shown(opener))),
            Err(e) => failures.push(format!("`{}`: {e}", shown(opener))),
        }
    }
    session
        .shell
        .warning(format_args!("couldn't open docs: {}", failures.join("; ")));
    session.shell.help(format_args!(
        "open `{}` yourself, or name a program with `BROWSER` or the `doc.browser` \
         configuration key",
        page.display()
    ));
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
        let page = (*page).clone();
        open_page(session, &page);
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
