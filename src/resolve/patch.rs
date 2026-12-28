//! `[patch]`: packages that stand in for those of a source.
//!
//! The rules are cargo's:
//!
//! - A `[patch.<source>]` table (in the root manifest, or in the cargo
//!   configuration, which wins for a name both have) names a source:
//!   `crates-io`, a registry of the configuration, or the URL of a
//!   registry index or of a git repository. Each entry is a dependency
//!   declaration that must resolve to exactly one package, somewhere else
//!   than in the source it patches.
//! - That package becomes one more version of its name in the patched
//!   source, in place of the same version there if there is one. A
//!   dependency uses it when its requirement accepts the version; it is
//!   preferred to the other versions, as what the lock file had is.
//! - A lock file wins as usual: a dependency locked to another version
//!   keeps it, and the patch is not used until `ship update`. A patch the
//!   lock file has is kept, and the patched source is not asked anything.
//! - A patch nothing uses is written to the lock file as
//!   `[[patch.unused]]`, and warned about.
//!
//! Two versions of a package are patched with two entries, one of them
//! under another key with `package = "name"`.

use super::summary::{Location, Summary, dep_location};
use super::version::{Pkg, Pool};
use super::{ResolveError, ResolvedPackage, git_source};
use crate::lock::{Lockfile, PackageId, SourceId};
use crate::manifest::{Dependency, PatchTable, Workspace};
use crate::registry::Progress;
use std::collections::BTreeSet;
use std::sync::Arc;

/// A package a `[patch]` entry resolved to.
pub(super) struct Patch {
    /// The package.
    pub pkg: Pkg,
    /// Its identity, as the lock file records it.
    pub id: PackageId,
    /// `name vX (where)`, as messages name it.
    pub shown: String,
    /// The URL of the source it patches.
    pub patched: String,
}

/// The form two URLs of one source share, as cargo compares them: without
/// a trailing `/` or `.git`, and in lower case for GitHub, which does not
/// tell cases apart.
pub(super) fn canonical_url(url: &str) -> String {
    let mut url = url.trim_end_matches('/').to_string();
    let lower = url.to_ascii_lowercase();
    let github = ["https://github.com/", "http://github.com/"]
        .iter()
        .any(|prefix| lower.starts_with(prefix));
    if github {
        url = lower;
    }
    if let Some(stripped) = url.strip_suffix(".git") {
        url = stripped.to_string();
    }
    url
}

/// How messages name a package: with its directory, or the repository and
/// the commit it is at.
pub(super) fn shown(summary: &Summary) -> String {
    match (&summary.location, &summary.id.source) {
        (Location::Remote(source), Some(locked)) if source.is_git() => {
            let commit: String = locked
                .precise
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(8)
                .collect();
            format!(
                "{} v{} ({}#{commit})",
                summary.id.name, summary.id.version, source.url
            )
        }
        (Location::Remote(source), _) if source.url != SourceId::CRATES_IO => format!(
            "{} v{} (registry `{}`)",
            summary.id.name, summary.id.version, source.url
        ),
        _ => summary.describe(),
    }
}

/// How cargo names a source in the `perhaps you meant` list.
fn source_name(location: &Location) -> String {
    match location {
        Location::Path(dir) => dir.display().to_string(),
        Location::Remote(source) if source.url == SourceId::CRATES_IO => "crates-io".to_string(),
        Location::Remote(source) => source.url.clone(),
    }
}

/// The patch tables in force: the manifest's, with the configuration's on
/// top.
fn tables(ws: &Workspace, config: &[PatchTable]) -> Vec<PatchTable> {
    let mut out: Vec<PatchTable> = config.to_vec();
    for table in &ws.patches {
        match out.iter_mut().find(|known| known.source == table.source) {
            Some(known) => {
                let extra: Vec<Dependency> = table
                    .deps
                    .iter()
                    .filter(|dep| !known.deps.iter().any(|other| other.name == dep.name))
                    .cloned()
                    .collect();
                known.deps.extend(extra);
            }
            None => out.push(table.clone()),
        }
    }
    out
}

/// Resolves every `[patch]` entry of the workspace and of the
/// configuration to its package and makes the pool offer it.
///
/// `previous` is the lock file whose versions and commits are kept (none
/// when everything may move).
pub(super) fn register(
    ws: &Workspace,
    pool: &mut Pool<'_, '_>,
    previous: Option<&Lockfile>,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Vec<Patch>, ResolveError> {
    let config = pool.sources().config_patches().to_vec();
    let mut patches: Vec<Patch> = Vec::new();
    for table in tables(ws, &config) {
        let Some(patched) = pool.sources().source_url(&table.source) else {
            return Err(ResolveError::Graph(format!(
                "[patch] entry `{}` should be a URL or registry name",
                table.source
            )));
        };
        let canonical = canonical_url(&patched);
        let check = |name: &str| {
            format!(
                "help: check `{name}` patch definition for `{patched}` in `{}`",
                ws.root_manifest.display()
            )
        };
        for dep in &table.deps {
            let name = &dep.package;
            let (location, unsupported) = dep_location(&dep.source);
            let (location, unsupported) = pool.sources().settle(location, unsupported)?;
            if let Some(what) = unsupported {
                return Err(ResolveError::Unsupported(format!(
                    "patch `{name}` for `{patched}`: {what} are not supported yet"
                )));
            }
            let req = match &dep.version_req {
                Some(text) => Some(crate::semver::VersionReq::parse(text).map_err(|e| {
                    ResolveError::Graph(format!(
                        "patch `{name}`: invalid version requirement `{text}`: {e}"
                    ))
                })?),
                None => None,
            };
            let fits = |summary: &Summary| {
                req.as_ref()
                    .is_none_or(|req| req.matches(&summary.id.version))
            };
            let all: Vec<Arc<Summary>> = pool
                .sources()
                .fetch(&[(location.clone(), name.clone())], progress)
                .pop()
                .unwrap_or_else(|| Ok(Vec::new()))?;
            let mut found: Vec<Arc<Summary>> = all.iter().filter(|s| fits(s)).cloned().collect();
            // The version the lock file has for this patch is kept.
            if found.len() > 1
                && let Some(lock) = previous
            {
                let locked = lock
                    .packages
                    .iter()
                    .map(|package| package.id())
                    .chain(lock.unused_patches.iter().cloned())
                    .find(|id| {
                        id.name == *name
                            && match (&id.source, location.source_id()) {
                                (Some(a), Some(b)) => git_source::same_source(a, b),
                                _ => false,
                            }
                            && found.iter().any(|s| s.id.version == id.version)
                    });
                if let Some(id) = locked {
                    found.retain(|s| s.id.version == id.version);
                }
            }
            let summary = match found.len() {
                1 => found.remove(0),
                0 => {
                    let place = match &location {
                        Location::Path(dir) => dir.display().to_string(),
                        Location::Remote(source) => source.url.clone(),
                    };
                    let message = match all.first() {
                        None => format!(
                            "patch location `{place}` does not contain packages matching \
                             `{name}`\n{}",
                            check(name)
                        ),
                        Some(other) => format!(
                            "patch `{name}` version mismatch\nnote: patch location contains \
                             version `{}`, but patch definition requires `{}`\nhelp: check \
                             patch location `{place}`\n{}",
                            other.id.version,
                            req.as_ref().map(|r| r.to_string()).unwrap_or_default(),
                            check(name)
                        ),
                    };
                    return Err(ResolveError::Graph(message));
                }
                _ => {
                    let mut versions: Vec<&crate::semver::Version> =
                        found.iter().map(|s| &s.id.version).collect();
                    versions.sort();
                    let list: Vec<String> = versions.iter().map(|v| v.to_string()).collect();
                    let place = match &location {
                        Location::Remote(source) if source.url == SourceId::CRATES_IO => {
                            "registry `crates-io`".to_string()
                        }
                        other => other.to_string(),
                    };
                    return Err(ResolveError::Graph(format!(
                        "patch for `{name}` in `{place}` resolved to more than one \
                         candidate\nnote: found versions: {}\n{}\nhelp: select only one package \
                         using `version = \"={}\"`",
                        list.join(", "),
                        check(name),
                        list.last().cloned().unwrap_or_default()
                    )));
                }
            };
            if let Location::Remote(source) = &summary.location
                && canonical_url(&source.url) == canonical
            {
                return Err(ResolveError::Graph(format!(
                    "patch for `{name}` points to the same source, but patches must point to \
                     different sources\n{}",
                    check(name)
                )));
            }
            let shown = shown(&summary);
            let id = summary.id.clone();
            let twice = patches.iter().any(|other| {
                canonical_url(&other.patched) == canonical
                    && other.id.name == id.name
                    && other.id.version == id.version
            });
            if twice {
                return Err(ResolveError::Graph(format!(
                    "several `[patch]` entries resolving to same version `{} v{}`\nhelp: check \
                     `{name}` patch definitions for `{patched}` in `{}`",
                    id.name,
                    id.version,
                    ws.root_manifest.display()
                )));
            }
            let pkg = if summary.is_local() {
                pool.add_local(summary)
            } else {
                pool.intern(summary)
            };
            pool.add_patch(canonical.clone(), pkg);
            patches.push(Patch {
                pkg,
                id,
                shown,
                patched: patched.clone(),
            });
        }
    }
    Ok(patches)
}

/// What to warn of the patches nothing uses, as cargo words it: one
/// warning each, pointing at the sources the graph does have the package
/// from when the patched one is not among them.
pub(super) fn unused_warnings(unused: &[&Patch], packages: &[ResolvedPackage]) -> Vec<String> {
    const HELP: &str = "help: Check that the patched package version and available features \
                        are compatible\n      with the dependency requirements. If the patch \
                        has a different version from\n      what is locked in the Cargo.lock \
                        file, run `ship update` to use the new\n      version. This may also \
                        occur with an optional dependency that is not enabled.";
    let mut out = Vec::new();
    for patch in unused {
        let locations: BTreeSet<&Location> = packages
            .iter()
            .filter(|package| package.id.name == patch.id.name)
            .map(|package| &package.summary.location)
            .collect();
        let elsewhere = !locations.is_empty()
            && locations.iter().all(|location| match location {
                Location::Path(_) => true,
                Location::Remote(source) => {
                    canonical_url(&source.url) != canonical_url(&patch.patched)
                }
            });
        let mut message = format!("patch `{}` was not used in the crate graph", patch.shown);
        if elsewhere {
            message.push_str("\n  |\n  = help: perhaps you meant one of the following:");
            for location in locations {
                message.push_str(&format!("\n          \t{}", source_name(location)));
            }
        } else {
            message.push('\n');
            message.push_str(HELP);
        }
        out.push(message);
    }
    out
}
