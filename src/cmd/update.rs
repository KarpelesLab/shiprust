//! `ship update`: resolves again without the versions `Cargo.lock` holds.
//!
//! - No argument: every dependency gets the newest version the manifests
//!   allow.
//! - `ship update <spec>...`: only those packages move; what they depend
//!   on stays where it is unless the new version cannot do with it
//!   (`--recursive` lets all of it move).
//! - `--precise <version>` sets the one registry package named to that
//!   version; for a git dependency, `--precise <rev>` sets the commit of
//!   its repository: a commit id, whole or its start, a tag or a branch.
//! - `--workspace`: only brings the entries of the workspace's own
//!   packages up to date.
//! - `--dry-run` writes nothing; `--locked` fails if the lock file would
//!   change; `--offline` works from what was downloaded before.
//!
//! The output is cargo's: `Updating crates.io index`, `Locking N packages
//! to highest compatible versions`, one line per package that changes
//! (`Updating`, `Downgrading`, `Adding`, `Removing`), with `-v` an
//! `Unchanged` line for each one behind the newest version there is, and
//! the note counting those otherwise.
//!
//! # What differs from cargo
//!
//! - `--precise` takes one package at a time.
//! - `--breaking` (unstable in cargo) is not supported.
//! - `--workspace` asks the registry for the newest versions, to count
//!   what is behind; cargo counts from its copy of the index.
//! - The `(available: ...)` remarks name the newest version; cargo also
//!   says there when that version needs a newer Rust.

use super::spec::{self, Candidate};
use super::{Failure, Outcome, Session};
use crate::cli::UpdateArgs;
use crate::lock::{Lockfile, PackageId};
use crate::manifest::Workspace;
use crate::registry::{self, Registry};
use crate::resolve::{
    self, LockStatus, Resolve, ResolveOptions, RustVersion, RustVersionPolicy, Unlock,
};
use crate::ui::{Shell, Verbosity};
use crate::{rustc, toolchain};
use std::process::ExitCode;

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    /// `Updating`, `Adding`, ...
    verb: &'static str,
    /// What follows it.
    text: String,
    /// The name it sorts by, then the version.
    key: (String, crate::semver::Version),
}

/// The first eight characters of the commit a git package is locked to.
fn commit(id: &PackageId) -> String {
    let precise = id.source.as_ref().and_then(|s| s.precise.as_deref());
    precise.unwrap_or_default().chars().take(8).collect()
}

/// A package as cargo shows it: `name v1.2.3`, and for one from a git
/// repository ` (https://host/repo?tag=v1#01234567)`.
pub fn shown(id: &PackageId) -> String {
    match &id.source {
        Some(source) if source.is_git() => {
            let text = source.to_string();
            let text = text.strip_prefix("git+").unwrap_or(&text);
            let place = text.split('#').next().unwrap_or(text);
            format!("{} v{} ({place}#{})", id.name, id.version, commit(id))
        }
        _ => format!("{} v{}", id.name, id.version),
    }
}

/// ` (available: v1.2.3)` for a package behind the newest version.
fn available(resolved: &Resolve, id: &PackageId) -> String {
    match resolved.latest(id) {
        Some(version) => format!(" (available: v{version})"),
        None => String::new(),
    }
}

/// The lines for the packages that came (`added`) and left (`removed`):
/// one that left and one of the same name and source that came are one
/// that moved. Members are not said; a local package that is not one (a
/// path dependency, a patch) is, with its directory.
fn changes(
    resolved: &Resolve,
    added: &[&PackageId],
    removed: &[&PackageId],
    precise: bool,
) -> Vec<Line> {
    let available = |id: &PackageId| available(resolved, id);
    let shown = |id: &PackageId| resolved.describe(id);
    let remote = |id: &&&PackageId| id.source.is_some();
    let local = |id: &&PackageId| {
        resolved
            .get(id)
            .is_some_and(|package| !package.member && package.summary.is_local())
    };
    let mut removed: Vec<&PackageId> = removed.iter().filter(remote).copied().collect();
    let mut added: Vec<&PackageId> = added
        .iter()
        .filter(|id| remote(id) || local(id))
        .copied()
        .collect();
    removed.sort();
    added.sort();
    let mut lines = Vec::new();
    // A package that left and one of the same name and source that came:
    // one that moved.
    let mut alone = Vec::new();
    for new in added {
        let same = |old: &&PackageId| {
            old.name == new.name
                && old.source.as_ref().map(|s| s.without_precise())
                    == new.source.as_ref().map(|s| s.without_precise())
        };
        match removed.iter().position(same) {
            Some(index) => {
                let old = removed.remove(index);
                let git = new.source.as_ref().is_some_and(|s| s.is_git());
                let verb = if new.version < old.version {
                    "Downgrading"
                } else {
                    "Updating"
                };
                let text = if git {
                    // A git package goes from a commit to another.
                    format!("{} -> #{}", shown(old), commit(new))
                } else {
                    format!(
                        "{} -> v{}{}",
                        shown(old),
                        new.version,
                        // Where `--precise` put it is where it was wanted.
                        if precise {
                            String::new()
                        } else {
                            available(new)
                        }
                    )
                };
                lines.push(Line {
                    verb,
                    text,
                    key: (new.name.clone(), old.version.clone()),
                });
            }
            None => alone.push(new),
        }
    }
    for id in alone {
        lines.push(Line {
            verb: "Adding",
            text: format!("{}{}", shown(id), available(id)),
            key: (id.name.clone(), id.version.clone()),
        });
    }
    for id in removed {
        lines.push(Line {
            verb: "Removing",
            text: shown(id),
            key: (id.name.clone(), id.version.clone()),
        });
    }
    lines.sort_by(|a, b| a.key.cmp(&b.key));
    lines
}

/// The lines saying what became of the packages of `before` in
/// `resolved`, sorted as cargo has them, and how many packages that did
/// not change are behind the newest version.
fn report(
    before: &[PackageId],
    resolved: &Resolve,
    verbose: bool,
    precise: bool,
) -> (Vec<Line>, usize) {
    let after: Vec<&PackageId> = resolved.packages().iter().map(|p| &p.id).collect();
    let available = |id: &PackageId| available(resolved, id);
    let removed: Vec<&PackageId> = before.iter().filter(|id| !after.contains(id)).collect();
    let added: Vec<&PackageId> = after
        .iter()
        .copied()
        .filter(|id| !before.contains(id))
        .collect();
    let mut lines = changes(resolved, &added, &removed, precise);
    let mut behind = 0;
    for id in after.iter().filter(|id| before.contains(id)) {
        if resolved.latest(id).is_some() {
            behind += 1;
            if verbose {
                lines.push(Line {
                    verb: "Unchanged",
                    text: format!("{} v{}{}", id.name, id.version, available(id)),
                    key: (id.name.clone(), id.version.clone()),
                });
            }
        }
    }
    lines.sort_by(|a, b| a.key.cmp(&b.key));
    (lines, behind)
}

/// The version of the compiler in use, if one can be found: what stands
/// in for the workspace's `rust-version`.
pub(super) fn rustc_version(session: &Session) -> Option<RustVersion> {
    let selected = toolchain::select(&session.ctx).ok()?;
    let mut cache = rustc::cache::Cache::disabled();
    let version = rustc::version::Version::query(&selected.rustc, &mut cache).ok()?;
    Some(RustVersion {
        major: version.major,
        minor: version.minor,
        patch: version.patch,
    })
}

/// Says "Locking N packages to highest compatible versions".
pub fn locking(shell: &mut Shell, count: usize) {
    shell.status(
        "Locking",
        format_args!(
            "{} to highest compatible version{}",
            crate::ui::plural(count, "package"),
            if count == 1 { "" } else { "s" }
        ),
    );
}

/// Says what a command that brings the lock file up to date on its way
/// (a build, `ship tree`, `ship add`) changed in it, as cargo does:
///
/// - a new lock file (or `anew`, for `ship generate-lockfile`): how many
///   packages were locked, the workspace's own aside, and each of those
///   behind the newest version;
/// - a lock file that changes: the packages that came (`Adding`) or moved
///   (`Updating`, `Downgrading`). What left is not said.
pub fn report_sync(shell: &mut Shell, resolved: &Resolve, anew: bool) {
    if anew || resolved.lock_status() == LockStatus::Created {
        let others = || resolved.packages().iter().filter(|p| !p.member);
        let count = others().count();
        if count > 0 {
            locking(shell, count);
        }
        for package in others() {
            if resolved.latest(&package.id).is_some() {
                let behind = available(resolved, &package.id);
                shell.status(
                    "Adding",
                    format_args!("{}{behind}", resolved.describe(&package.id)),
                );
            }
        }
    } else if resolved.lock_status() == LockStatus::Updated {
        let (added, removed) = resolved.lock_changes();
        let added: Vec<&PackageId> = added.iter().collect();
        let removed: Vec<&PackageId> = removed.iter().collect();
        let lines: Vec<Line> = changes(resolved, &added, &removed, false)
            .into_iter()
            .filter(|line| line.verb != "Removing")
            .collect();
        if !lines.is_empty() {
            locking(shell, lines.len());
        }
        for line in &lines {
            shell.status(line.verb, &line.text);
        }
    }
}

/// `ship update`.
pub fn update(session: &mut Session, args: &UpdateArgs) -> Outcome {
    let ws =
        Workspace::load(&session.ctx.cwd, args.manifest_path.as_deref()).map_err(Failure::new)?;
    for warning in ws.warnings() {
        session.shell.warning(warning);
    }
    let lock_path = ws.root_dir.join("Cargo.lock");
    let previous = match std::fs::read_to_string(&lock_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Failure::new(format!(
                "failed to read {}: {e}",
                lock_path.display()
            )));
        }
    };
    let before: Vec<PackageId> = match &previous {
        Some(text) => Lockfile::parse(text)
            .map_err(|e| Failure::new(format!("failed to parse {}: {e}", lock_path.display())))?
            .packages
            .iter()
            .map(|package| package.id())
            .collect(),
        None => Vec::new(),
    };

    if args.precise.is_some() && args.specs.len() != 1 {
        return Err(Failure::new(if args.specs.is_empty() {
            "`--precise` needs the package to set: `ship update <SPEC> --precise <PRECISE>`"
        } else {
            "`--precise` with more than one package is not supported yet"
        }));
    }
    let unlock = if !args.specs.is_empty() {
        let candidates: Vec<Candidate<'_>> = before
            .iter()
            .map(|id| Candidate {
                id,
                dir: ws
                    .members
                    .iter()
                    .find(|m| id.source.is_none() && m.name == id.name)
                    .map(|m| m.dir.as_path()),
            })
            .collect();
        let mut ids = Vec::new();
        for text in &args.specs {
            ids.push(spec::find(text, &candidates)?.clone());
        }
        Unlock::Packages {
            ids,
            recursive: args.recursive,
            precise: args.precise.clone(),
        }
    } else if args.workspace {
        Unlock::Nothing
    } else {
        Unlock::Everything
    };

    let cfg = &session.ctx.cfg;
    let mut options = registry::Options::from_config(cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let registry = Registry::with_options(options);
    let resolve_options = ResolveOptions {
        unlock,
        find_latest: true,
        // Checked below, once what would change was said.
        locked: false,
        rust_version_policy: if args.ignore_rust_version {
            Some(RustVersionPolicy::Allow)
        } else {
            RustVersionPolicy::from_config(cfg)
        },
        toolchain: rustc_version(session),
    };
    let shell = &mut session.shell;
    let shared = std::cell::RefCell::new(&mut *shell);
    let mut sources = super::compile::sources(&registry, &shared);
    let resolved = resolve::resolve(
        &ws,
        previous.as_deref(),
        &mut sources,
        &resolve_options,
        &mut |_| {},
    )
    .map_err(Failure::new)?;
    drop(sources);
    for warning in resolved.warnings() {
        shell.warning(warning);
    }

    let verbose = shell.verbosity() >= Verbosity::Verbose;
    let (lines, behind) = report(&before, &resolved, verbose, args.precise.is_some());
    if args.precise.is_none() {
        let changed = lines
            .iter()
            .filter(|line| matches!(line.verb, "Updating" | "Adding" | "Downgrading"))
            .count();
        locking(shell, changed);
    }
    for line in &lines {
        shell.status(line.verb, &line.text);
    }
    if behind > 0 {
        if verbose {
            shell.note("to see how you depend on a package, run `ship tree --invert <dep>@<ver>`");
        } else {
            shell.note(format_args!(
                "pass `--verbose` to see {behind} unchanged dependencies behind latest"
            ));
        }
    }
    if args.dry_run {
        shell.warning("not updating lockfile due to dry run");
        return Ok(ExitCode::SUCCESS);
    }
    if resolved.lock_status() != LockStatus::Unchanged && session.global.is_locked() {
        return Err(Failure::new(format!(
            "cannot update the lock file {} because --locked was passed to prevent this\n\
             help: to generate the lock file without accessing the network, remove the --locked \
             flag and use --offline instead.",
            lock_path.display()
        )));
    }
    resolved.write_lock().map_err(|e| {
        Failure::new(format!(
            "failed to write {}: {e}",
            resolved.lock_path().display()
        ))
    })?;
    Ok(ExitCode::SUCCESS)
}
