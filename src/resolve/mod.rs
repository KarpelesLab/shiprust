//! Chooses the version of every dependency and the features each is built
//! with.
//!
//! Two steps, as in cargo, with a download in between:
//!
//! 1. **Versions** ([`resolve`]; the tests' `resolve_workspace` reads the
//!    lock file itself). From a loaded [`Workspace`], the text of its
//!    `Cargo.lock` if there is one, and the [`Sources`] to ask for
//!    packages, this gives a [`Resolve`]: every package of the graph
//!    (workspace members, path dependencies, registry and git packages) with its
//!    exact version, its checksum and the packages each of its
//!    dependencies resolved to, and the [`Lockfile`] that records it. The
//!    graph covers all features of the members, all platforms, and the
//!    members' dev-dependencies: a lock file does not depend on what is
//!    built.
//! 2. **Sources** ([`load_packages`]). The code of the packages a build
//!    needs ([`Resolve::reachable`]) is downloaded and their manifests are
//!    read, into a [`PackageSet`].
//! 3. **Features** ([`resolve_features`]). For the selected members, the
//!    command-line features and a target platform, this gives an
//!    [`features::Activation`]: every package that is actually built, for the host
//!    or for the target, with its features and its dependencies under the
//!    names its code uses.
//!
//! ```text
//! let registry = Registry::new(&cfg)?;
//! let resolved = resolve_workspace(&ws, &registry, &options, &mut progress)?;
//! resolved.write_lock()?;
//! let members = resolved.default_members();
//! let needed = resolved.reachable(&members, dev, &[target, host]);
//! let mut sources = Sources::with_registry(&registry);
//! let packages = load_packages(&resolved, &needed, &mut sources, &mut progress)?;
//! let request = FeatureRequest { members: &members, cli: &cli, dev, target, host };
//! let build = resolve_features(&resolved, &packages, &request)?;
//! ```
//!
//! # The lock file
//!
//! A version the lock file holds is kept as long as the manifests still
//! allow it; what is new is added (preferring versions the lock file
//! already has), what nothing reaches anymore is dropped. With a lock file
//! that is complete, every dependency is pinned and the registry is not
//! asked anything: the summaries of the pinned versions come from a cache
//! the previous resolution left (see [`source::RegistrySource`]).
//!
//! [`ResolveOptions::locked`] (`--locked`) makes a missing or outdated
//! lock file an error. `--offline` is a property of the registry client
//! ([`crate::registry::Options::offline`]): what its cache lacks is an
//! error naming it. `--frozen` is both.
//!
//! # Versions
//!
//! The rules are cargo's; [`version`] has the details. Within a source,
//! one version per semver-compatible range; the highest version that
//! satisfies every requirement, going back on choices that lead nowhere;
//! yanked versions only when the lock file has them; one package per
//! `links` value; pre-releases only where a requirement names one. With
//! `resolver = "3"`, versions whose `rust-version` the workspace's own
//! `rust-version` (or the toolchain) satisfies are preferred
//! ([`RustVersionPolicy`]).
//!
//! # Git dependencies
//!
//! A dependency on a git repository resolves to a package of one commit of
//! it, which the lock file records (`git+URL?branch=b#commit`); with a lock
//! file that commit is used and the repository is not asked. The
//! `git_source` module has the rules. Git packages are like registry ones
//! for what follows: not members, their manifests in a [`PackageSet`]
//! whose `dir` is the directory of the package in the checkout.
//!
//! # Patches
//!
//! The `[patch]` tables of the root manifest and of the configuration
//! make packages stand in for those of a source; the `patch` module has
//! the rules, which are cargo's. The ones nothing uses are recorded in the
//! lock file and are [`Resolve::warnings`].
//!
//! # Not supported yet
//!
//! Registries with a git index, and `[replace]`: each is a
//! [`ResolveError::Unsupported`] naming the dependency or the manifest key.

mod dir_source;
mod error;
mod features;
mod git_source;
mod patch;
mod source;
mod summary;
mod version;

#[cfg(test)]
mod tests;

pub use error::ResolveError;
pub use features::{
    Activation, ActiveDep, ActivePackage, CliFeatures, Context, FeatureRequest, resolve_features,
    unified_features,
};
pub use source::{Source, Sources};
pub use summary::{Location, RustVersion, Summary};

use crate::cfgexpr::CfgSet;
use crate::lock::{self, LockVersion, Lockfile, PackageId};
use crate::manifest::{self, DepKind, Resolver, Workspace};
use crate::registry::Progress;
#[cfg(test)]
use crate::registry::Registry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use version::{Locks, Pkg, Pool, Solution};

/// The [`TargetCfg::triple`] that stands for every platform at once:
/// every dependency applies to it, whatever `[target]` table it is in
/// (`ship tree --target all`).
pub const ALL_PLATFORMS: &str = "*";

/// A platform: its name and its configuration.
#[derive(Debug, Clone, Copy)]
pub struct TargetCfg<'a> {
    /// The target triple, as `[target.<triple>]` tables name it.
    pub triple: &'a str,
    /// What `rustc --print cfg` says for it.
    pub cfg: &'a CfgSet,
}

/// What to do with versions that need a newer Rust than the workspace
/// declares: cargo's `resolver.incompatible-rust-versions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustVersionPolicy {
    /// Take the highest version regardless.
    Allow,
    /// Prefer the versions whose `rust-version` is satisfied; take another
    /// one only when there is none.
    Fallback,
}

impl RustVersionPolicy {
    /// The value of `resolver.incompatible-rust-versions`
    /// (`CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS`), if it is set.
    pub fn from_config(cfg: &crate::config::Config) -> Option<RustVersionPolicy> {
        let value = std::env::var("CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS")
            .ok()
            .or_else(|| match cfg.get("resolver.incompatible-rust-versions")? {
                toml::Value::String(text) => Some(text.clone()),
                _ => None,
            })?;
        match value.as_str() {
            "allow" => Some(RustVersionPolicy::Allow),
            "fallback" => Some(RustVersionPolicy::Fallback),
            _ => None,
        }
    }
}

/// The source a dependency declared with `source` is looked for in, as
/// lock files name it; none for a path, or for a registry `registries`
/// (the configuration) does not know.
pub fn dependency_source(
    source: &manifest::DepSource,
    registries: &crate::registry::Options,
) -> Option<lock::SourceId> {
    let id = match summary::dep_location(source).0 {
        Location::Remote(id) => id,
        Location::Path(_) => return None,
    };
    match id.url.strip_prefix(summary::NAMED_REGISTRY) {
        Some(name) => match summary::index_location(&registries.registry_index(name)?).0 {
            Location::Remote(id) => Some(id),
            Location::Path(_) => None,
        },
        None => Some(id),
    }
}

/// What a resolution forgets of the previous lock file: `ship update`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Unlock {
    /// Nothing: every locked version is kept while the manifests allow it.
    #[default]
    Nothing,
    /// Everything: each dependency gets the newest version it can.
    Everything,
    /// These packages, as cargo's `update <spec>`: each may move, what
    /// depends on them follows, and their own dependencies stay where they
    /// are unless the new version cannot do with them.
    Packages {
        /// The packages, as the lock file has them.
        ids: Vec<PackageId>,
        /// `--recursive`: everything they depend on may move too.
        recursive: bool,
        /// `--precise`: the version the one registry package of `ids`
        /// must get, or the commit its git repository must be at.
        precise: Option<String>,
    },
}

/// How to resolve.
#[derive(Debug, Clone, Default)]
pub struct ResolveOptions {
    /// What to forget of the lock file.
    pub unlock: Unlock,
    /// Whether to find, for every registry package, the newest version
    /// there is ([`Resolve::latest`]): the registry is asked about each.
    /// Otherwise that is known for the packages the registry was asked
    /// about anyway: the ones the lock file did not pin.
    pub find_latest: bool,
    /// `--locked`: fail if the lock file is missing or would change.
    pub locked: bool,
    /// The policy for versions that need a newer Rust; `None` is the
    /// default of the workspace's resolver version (`Fallback` for 3,
    /// `Allow` before).
    pub rust_version_policy: Option<RustVersionPolicy>,
    /// The version of the toolchain in use, which stands in for the
    /// workspace's `rust-version` when no member declares one.
    pub toolchain: Option<RustVersion>,
}

/// What became of the lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStatus {
    /// The existing lock file is what the resolution gives.
    Unchanged,
    /// There was no lock file.
    Created,
    /// The existing lock file has to be rewritten.
    Updated,
}

/// A dependency edge of the resolved graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDep {
    /// The package depended on: its index in [`Resolve::packages`].
    pub pkg: usize,
    /// The declarations it satisfies: indexes in the dependent's
    /// [`Summary::deps`], sorted.
    pub decls: Vec<usize>,
}

/// A package of the resolved graph.
#[derive(Debug, Clone)]
pub struct ResolvedPackage {
    /// Its name, exact version and source.
    pub id: PackageId,
    /// Its dependencies and features as declared, its checksum, where it
    /// is.
    pub summary: Arc<Summary>,
    /// Its manifest, for a local package (a workspace member or a path
    /// dependency). Other packages have theirs in a [`PackageSet`].
    pub manifest: Option<Arc<manifest::Package>>,
    /// The packages its dependencies resolved to, sorted by package. A
    /// declaration without an edge is an optional dependency no feature
    /// enables, or a dev-dependency of a package that is not a member.
    pub deps: Vec<ResolvedDep>,
    /// The features it has when every member has all of its own: what the
    /// lock file was made for, a superset of what a build enables.
    #[cfg(test)]
    pub features: BTreeSet<String>,
    /// Whether it is a workspace member.
    pub member: bool,
}

/// The resolved dependency graph and its lock file.
#[derive(Debug, Clone)]
pub struct Resolve {
    packages: Vec<ResolvedPackage>,
    by_id: HashMap<PackageId, usize>,
    members: Vec<usize>,
    default_members: Vec<usize>,
    current: Option<usize>,
    is_virtual: bool,
    resolver: Resolver,
    #[cfg(test)]
    lock: Lockfile,
    lock_text: String,
    lock_path: PathBuf,
    lock_status: LockStatus,
    added: Vec<PackageId>,
    removed: Vec<PackageId>,
    latest: HashMap<PackageId, crate::semver::Version>,
    warnings: Vec<String>,
    /// The registries other than crates.io, as messages name them.
    registry_labels: HashMap<lock::SourceId, String>,
}

impl Resolve {
    /// What to warn about, each without the `warning:` it is printed
    /// with: the `[patch]` entries nothing uses.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The newest version of the package `id` its registry has that is
    /// worth telling about, when that is newer than the one in use: the
    /// newest semver-compatible one, else, for a direct dependency of a
    /// member, the newest of all. Known only when the resolution was
    /// asked for it ([`ResolveOptions::find_latest`]), else only for the
    /// packages that are new to the lock file.
    pub fn latest(&self, id: &PackageId) -> Option<&crate::semver::Version> {
        self.latest.get(id)
    }

    /// The package `id` as cargo's status lines name it: `name v1.2.3`,
    /// then for a local package ` (/its/directory)`, for one from a git
    /// repository ` (https://host/repo?tag=v1#01234567)`, for one from a
    /// registry other than crates.io ``(registry `name`)``. `id` may be a
    /// package of the previous lock file.
    pub fn describe(&self, id: &PackageId) -> String {
        if let Some(package) = self.get(id)
            && package.summary.is_local()
        {
            return package.summary.describe();
        }
        let plain = format!("{} v{}", id.name, id.version);
        match &id.source {
            Some(source) if source.is_git() => {
                let text = source.to_string();
                let text = text.strip_prefix("git+").unwrap_or(&text);
                let place = text.split('#').next().unwrap_or(text);
                let commit: String = source
                    .precise
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .take(8)
                    .collect();
                format!("{plain} ({place}#{commit})")
            }
            Some(_) => match self.registry_name(id) {
                Some(label) => format!("{plain} (registry `{label}`)"),
                None => plain,
            },
            None => plain,
        }
    }

    /// The registry of the package `id` as cargo's status lines name it
    /// (the name the configuration gives it, else its index), when it is
    /// from a registry other than crates.io.
    pub fn registry_name(&self, id: &PackageId) -> Option<String> {
        let source = id.source.as_ref()?;
        if source.is_git() || source.url == lock::SourceId::CRATES_IO {
            return None;
        }
        Some(match self.registry_labels.get(source) {
            Some(label) => label.clone(),
            None => source::registry_label(None, source),
        })
    }

    /// Every package, sorted by name, version and source.
    pub fn packages(&self) -> &[ResolvedPackage] {
        &self.packages
    }

    /// The package `id`.
    pub fn get(&self, id: &PackageId) -> Option<&ResolvedPackage> {
        self.index_of(id).map(|index| &self.packages[index])
    }

    /// The index of `id` in [`Resolve::packages`].
    pub fn index_of(&self, id: &PackageId) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// The workspace members, in the order of the workspace.
    pub fn members(&self) -> impl Iterator<Item = &ResolvedPackage> {
        self.members.iter().map(|&index| &self.packages[index])
    }

    /// The indexes of the workspace members, in the order of the workspace.
    pub fn member_indexes(&self) -> impl Iterator<Item = usize> + '_ {
        self.members.iter().copied()
    }

    /// The member named `name`.
    #[cfg(test)]
    pub fn member(&self, name: &str) -> Option<&ResolvedPackage> {
        self.members().find(|package| package.id.name == name)
    }

    /// The members a command is about when none is selected: see
    /// [`Workspace::default_packages`].
    pub fn default_members(&self) -> Vec<PackageId> {
        self.default_members
            .iter()
            .map(|&index| self.packages[index].id.clone())
            .collect()
    }

    /// The index of the member the workspace was loaded from, if it was
    /// loaded from a package.
    pub fn current(&self) -> Option<usize> {
        self.current
    }

    /// Whether the workspace root has no package of its own.
    pub fn is_virtual(&self) -> bool {
        self.is_virtual
    }

    /// The feature resolver version of the workspace.
    pub fn resolver(&self) -> Resolver {
        self.resolver
    }

    /// The lock file of this graph.
    #[cfg(test)]
    pub fn lock(&self) -> &Lockfile {
        &self.lock
    }

    /// The text of the lock file, as cargo writes it: what
    /// [`Resolve::write_lock`] writes, for who wants it elsewhere than at
    /// [`Resolve::lock_path`] (`ship package`, for the archive).
    pub fn lock_text(&self) -> &str {
        &self.lock_text
    }

    /// Where the lock file belongs: `Cargo.lock` at the workspace root.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Whether the lock file on disk is up to date.
    pub fn lock_status(&self) -> LockStatus {
        self.lock_status
    }

    /// The packages the previous lock file did not have, and the ones it
    /// had that are gone. Both empty without a previous lock file.
    pub fn lock_changes(&self) -> (&[PackageId], &[PackageId]) {
        (&self.added, &self.removed)
    }

    /// Writes the lock file unless the one on disk is up to date. Returns
    /// whether it wrote.
    pub fn write_lock(&self) -> std::io::Result<bool> {
        if self.lock_status == LockStatus::Unchanged {
            return Ok(false);
        }
        crate::registry::cache::write_atomic(&self.lock_path, self.lock_text.as_bytes())?;
        Ok(true)
    }

    /// The packages a build of `roots` needs on any of `platforms` (the
    /// target and the host), with the dev-dependencies of the workspace
    /// members when `dev` is set: `roots` and everything they reach
    /// through dependencies that apply to one of the platforms. Optional
    /// dependencies count whatever the features, as for cargo: this is
    /// what to download. Sorted.
    pub fn reachable(
        &self,
        roots: &[PackageId],
        dev: bool,
        platforms: &[TargetCfg<'_>],
    ) -> Vec<PackageId> {
        let mut seen: BTreeSet<usize> = BTreeSet::new();
        let mut todo: Vec<usize> = roots.iter().filter_map(|id| self.index_of(id)).collect();
        while let Some(index) = todo.pop() {
            if !seen.insert(index) {
                continue;
            }
            let package = &self.packages[index];
            for edge in &package.deps {
                let used = edge.decls.iter().any(|&decl| {
                    let dep = &package.summary.deps[decl];
                    (dev || dep.kind != DepKind::Dev)
                        && platforms.iter().any(|p| dep.applies_to(p.triple, p.cfg))
                });
                if used {
                    todo.push(edge.pkg);
                }
            }
        }
        seen.into_iter()
            .map(|index| self.packages[index].id.clone())
            .collect()
    }
}

/// Resolves the workspace against the `Cargo.lock` at its root, with
/// crates.io as the only remote source. See [`resolve`].
#[cfg(test)]
pub fn resolve_workspace(
    ws: &Workspace,
    registry: &Registry,
    options: &ResolveOptions,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Resolve, ResolveError> {
    let lock_path = ws.root_dir.join("Cargo.lock");
    let previous = match std::fs::read_to_string(&lock_path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(ResolveError::Lock {
                path: lock_path,
                message: error.to_string(),
            });
        }
    };
    let mut sources = Sources::with_registry(registry);
    resolve(ws, previous.as_deref(), &mut sources, options, progress)
}

/// Resolves the versions of every dependency of the workspace.
///
/// `previous` is the text of the existing lock file, if there is one: its
/// versions are kept wherever the manifests still allow them. `progress`
/// follows the requests to the sources, one batch at a time.
///
/// Nothing is written: see [`Resolve::write_lock`].
pub fn resolve(
    ws: &Workspace,
    previous: Option<&str>,
    sources: &mut Sources<'_>,
    options: &ResolveOptions,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Resolve, ResolveError> {
    let unsupported = ws.unsupported();
    if !unsupported.is_empty() {
        let list: Vec<String> = unsupported.iter().map(|u| u.to_string()).collect();
        return Err(ResolveError::Unsupported(list.join("\n")));
    }
    let lock_path = ws.root_dir.join("Cargo.lock");
    let previous_lock = match previous {
        Some(text) => Some(Lockfile::parse(text).map_err(|e| ResolveError::Lock {
            path: lock_path.clone(),
            message: e.to_string(),
        })?),
        None => None,
    };

    if let Some(lock) = &previous_lock
        && options.unlock != Unlock::Everything
    {
        sources.keep_spellings(lock);
    }
    let mut member_summaries = Vec::with_capacity(ws.members.len());
    for member in &ws.members {
        member_summaries.push(sources.add_local(member)?);
    }
    let locks = match &previous_lock {
        Some(lock) if options.unlock != Unlock::Everything => {
            previous_locks(ws, sources, lock, &member_summaries, &options.unlock)?
        }
        _ => Locks::default(),
    };

    let policy = options
        .rust_version_policy
        .unwrap_or(if ws.resolver == Resolver::V3 {
            RustVersionPolicy::Fallback
        } else {
            RustVersionPolicy::Allow
        });
    let mut rust_versions = Vec::new();
    if policy == RustVersionPolicy::Fallback {
        rust_versions.extend(member_summaries.iter().filter_map(|s| s.rust_version));
        if rust_versions.is_empty() {
            rust_versions.extend(options.toolchain);
        }
    }

    let kept_lock = previous_lock
        .as_ref()
        .filter(|_| options.unlock != Unlock::Everything);
    if let Some(lock) = kept_lock {
        // A patch nothing uses stays at its commit too.
        for id in &lock.unused_patches {
            if let Some(source) = &id.source {
                sources.pin(source);
            }
        }
    }
    let mut pool = Pool::new(sources, locks, rust_versions);
    let roots: Vec<Pkg> = member_summaries
        .iter()
        .map(|summary| pool.add_local(summary.clone()))
        .collect();
    let patches = patch::register(ws, &mut pool, kept_lock, progress)?;
    let solution = version::solve(&mut pool, &roots, progress)?;
    let unused_patches: Vec<&patch::Patch> = {
        let mut unused: Vec<&patch::Patch> = patches
            .iter()
            .filter(|patch| !solution.packages.contains(&patch.pkg))
            .collect();
        unused.sort_by(|a, b| a.id.cmp(&b.id));
        unused
    };
    // Without `find_latest`, what the registries were asked anyway: the
    // packages that are new to the lock file.
    let latest = pool.latest(&solution.packages, options.find_latest, progress)?;
    let packages = graph(&mut pool, &solution, &roots)?;
    // As cargo reports it: a newer compatible version for any package, a
    // newer incompatible one only for what a member depends on itself.
    let direct: HashSet<&PackageId> = packages
        .iter()
        .filter(|package| package.member)
        .flat_map(|package| package.deps.iter().map(|edge| &packages[edge.pkg].id))
        .collect();
    let latest: HashMap<PackageId, crate::semver::Version> = latest
        .into_iter()
        .filter_map(|(id, (compatible, newest))| {
            let version = compatible.or_else(|| direct.contains(&id).then_some(newest))?;
            Some((id, version))
        })
        .collect();
    check_cycles(&packages)?;
    if let Some(previous) = &previous_lock {
        check_checksums(&packages, previous)?;
    }

    // The lock file.
    let mut lock = match &previous_lock {
        Some(previous) => {
            let mut lock = Lockfile::new(previous.version);
            lock.metadata = previous.metadata.clone();
            lock.header = previous.header.clone();
            lock
        }
        None => {
            let lowest = member_summaries
                .iter()
                .filter_map(|s| s.rust_version)
                .min()
                .map(|v| (v.major, v.minor));
            Lockfile::new(LockVersion::for_rust_version(lowest))
        }
    };
    for package in &packages {
        let mut entry = lock::Package::new(
            package.id.name.clone(),
            package.id.version.clone(),
            package.id.source.clone(),
        );
        entry.checksum = package.summary.checksum.clone();
        entry.dependencies = package
            .deps
            .iter()
            .map(|edge| packages[edge.pkg].id.clone())
            .collect();
        lock.packages.push(entry);
    }
    lock.unused_patches = unused_patches
        .iter()
        .map(|patch| patch.id.clone())
        .collect();
    let warnings = patch::unused_warnings(&unused_patches, &packages);
    let lock_text = lock.encode();
    let lock_status = match (previous, &previous_lock) {
        (Some(text), Some(old)) => {
            // `--locked` is about what the file says, not how it is laid
            // out.
            if lock::same_text(text, &lock_text) || (options.locked && same_lock(old, &lock)) {
                LockStatus::Unchanged
            } else {
                LockStatus::Updated
            }
        }
        _ => LockStatus::Created,
    };
    if options.locked && lock_status != LockStatus::Unchanged {
        return Err(ResolveError::Locked {
            path: lock_path,
            missing: lock_status == LockStatus::Created,
        });
    }
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    if let Some(previous) = &previous_lock {
        let before: HashSet<PackageId> = previous.packages.iter().map(|p| p.id()).collect();
        let after: HashSet<&PackageId> = packages.iter().map(|p| &p.id).collect();
        added.extend(
            packages
                .iter()
                .filter(|p| !before.contains(&p.id))
                .map(|p| p.id.clone()),
        );
        removed.extend(before.iter().filter(|id| !after.contains(id)).cloned());
        removed.sort();
    }

    let selected: Vec<&Summary> = packages
        .iter()
        .filter(|p| !p.summary.is_local())
        .map(|p| &*p.summary)
        .collect();
    pool.sources().remember(&selected);

    let by_id: HashMap<PackageId, usize> = packages
        .iter()
        .enumerate()
        .map(|(index, package)| (package.id.clone(), index))
        .collect();
    let member_index = |member: &manifest::Package| {
        packages
            .iter()
            .position(|p| p.summary.location == Location::Path(member.dir.clone()))
    };
    let registry_labels: HashMap<lock::SourceId, String> = packages
        .iter()
        .filter_map(|package| package.id.source.as_ref())
        .filter(|source| source.is_registry() && source.url != lock::SourceId::CRATES_IO)
        .map(|source| (source.clone(), pool.sources().registry_label(source)))
        .collect();
    Ok(Resolve {
        registry_labels,
        members: ws.members.iter().filter_map(member_index).collect(),
        default_members: ws
            .default_packages()
            .into_iter()
            .filter_map(member_index)
            .collect(),
        current: ws.current.and_then(|i| member_index(&ws.members[i])),
        is_virtual: ws.is_virtual(),
        resolver: ws.resolver,
        packages,
        by_id,
        #[cfg(test)]
        lock,
        lock_text,
        lock_path,
        lock_status,
        added,
        removed,
        latest,
        warnings,
    })
}

/// What the previous lock file pins, the way cargo decides it: every
/// package keeps its version and its dependencies, except that a
/// dependency of a local package that nothing in the lock file can
/// satisfy unpins every package of its source (they stay preferred), so
/// that the new requirement can move them.
fn previous_locks(
    ws: &Workspace,
    sources: &mut Sources<'_>,
    lock: &Lockfile,
    members: &[Arc<Summary>],
    unlock: &Unlock,
) -> Result<Locks, ResolveError> {
    let entries: HashMap<PackageId, &lock::Package> =
        lock.packages.iter().map(|p| (p.id(), p)).collect();
    let mut by_name: HashMap<&str, Vec<&lock::Package>> = HashMap::new();
    for package in &lock.packages {
        by_name.entry(&package.name).or_default().push(package);
    }

    let mut avoid: HashSet<PackageId> = HashSet::new();
    let unpin = |id: PackageId, avoid: &mut HashSet<PackageId>| {
        let mut todo = vec![id];
        while let Some(id) = todo.pop() {
            if let Some(entry) = entries.get(&id)
                && avoid.insert(id)
            {
                todo.extend(entry.dependencies.iter().cloned());
            }
        }
    };
    // What `ship update` moves: not locked, and not preferred either.
    let mut locks = Locks::default();
    if let Unlock::Packages {
        ids,
        recursive,
        precise,
    } = unlock
    {
        for id in ids {
            // The packages of a git repository move together.
            let group: Vec<PackageId> = match &id.source {
                Some(source) if source.is_git() => lock
                    .packages
                    .iter()
                    .filter(|p| {
                        p.source
                            .as_ref()
                            .is_some_and(|other| git_source::same_source(other, source))
                    })
                    .map(|p| p.id())
                    .collect(),
                _ => vec![id.clone()],
            };
            for id in group {
                if *recursive {
                    unpin(id, &mut avoid);
                } else if entries.contains_key(&id) {
                    avoid.insert(id);
                }
            }
        }
        if let (Some(precise), Some(id)) = (precise, ids.first()) {
            match &id.source {
                Some(source) if source.is_git() => {
                    let full = matches!(precise.len(), 40 | 64)
                        && precise.bytes().all(|b| b.is_ascii_hexdigit());
                    let mut pinned = source.without_precise();
                    if full {
                        pinned.precise = Some(precise.to_ascii_lowercase());
                        sources.pin(&pinned);
                    } else {
                        // As cargo: what a `rev` of that text would name.
                        sources.pin_rev(&pinned, precise);
                    }
                }
                Some(_) => {
                    let version = precise.parse().map_err(|_| {
                        ResolveError::Graph(format!(
                            "invalid version format for precise version `{precise}`"
                        ))
                    })?;
                    locks.precise = Some((id.clone(), version));
                }
                None => {}
            }
        }
    }
    let moved = avoid.clone();
    let mut todo: Vec<(Arc<Summary>, bool)> = members.iter().map(|s| (s.clone(), true)).collect();
    let mut visited: HashSet<Location> = HashSet::new();
    while let Some((summary, member)) = todo.pop() {
        if !visited.insert(summary.location.clone()) {
            continue;
        }
        for dep in &summary.deps {
            if !member && (dep.optional || dep.kind == DepKind::Dev) {
                continue;
            }
            if let Location::Path(dir) = &dep.location {
                if let Ok(local) = sources.local(dir) {
                    let member = ws.members.iter().any(|m| m.dir == *dir);
                    todo.push((local.summary, member));
                }
                continue;
            }
            let satisfied = by_name
                .get(dep.package.as_str())
                .is_some_and(|list| list.iter().any(|p| dep.matches(&p.version)));
            if satisfied {
                continue;
            }
            for package in &lock.packages {
                let same = match (&package.source, dep.location.source_id()) {
                    (Some(a), Some(b)) => git_source::same_source(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if same {
                    unpin(package.id(), &mut avoid);
                }
            }
        }
    }

    for package in &lock.packages {
        let id = package.id();
        if moved.contains(&id) {
            continue;
        }
        locks.previous.insert(id.clone(), package.checksum.clone());
        if avoid.contains(&id) {
            continue;
        }
        if let Some(source) = &id.source {
            // A git repository stays at the commit it is locked at.
            sources.pin(source);
            locks
                .by_name
                .entry((source.without_precise(), id.name.clone()))
                .or_default()
                .push(id.clone());
        }
        locks.deps.insert(
            id,
            package
                .dependencies
                .iter()
                .filter(|dep| !avoid.contains(dep))
                .cloned()
                .collect(),
        );
    }
    for list in locks.by_name.values_mut() {
        list.sort();
    }
    Ok(locks)
}

/// The packages of a solution with their edges, sorted.
fn graph(
    pool: &mut Pool<'_, '_>,
    solution: &Solution,
    roots: &[Pkg],
) -> Result<Vec<ResolvedPackage>, ResolveError> {
    let mut order: Vec<Pkg> = solution.packages.clone();
    order.sort_by(|&a, &b| {
        let (a, b) = (pool.summary(a), pool.summary(b));
        a.id.cmp(&b.id).then_with(|| a.location.cmp(&b.location))
    });
    for pair in order.windows(2) {
        let (a, b) = (pool.summary(pair[0]), pool.summary(pair[1]));
        if a.id == b.id {
            return Err(ResolveError::Graph(format!(
                "package collision in the lockfile: packages {} and {} are different, but \
                 only one can be written to lockfile unambiguously",
                a.describe(),
                b.describe()
            )));
        }
    }
    let index: HashMap<Pkg, usize> = order.iter().enumerate().map(|(i, &pkg)| (pkg, i)).collect();
    let mut edges: Vec<BTreeMap<usize, BTreeSet<usize>>> = vec![BTreeMap::new(); order.len()];
    for &(child, parent, decl) in &solution.edges {
        edges[index[&parent]]
            .entry(index[&child])
            .or_default()
            .insert(decl);
    }
    let roots: HashSet<Pkg> = roots.iter().copied().collect();
    let mut packages = Vec::with_capacity(order.len());
    for (&pkg, edges) in order.iter().zip(edges) {
        let summary = pool.summary(pkg).clone();
        let manifest = match &summary.location {
            Location::Path(dir) => pool.sources().local_manifest(dir),
            Location::Remote(_) => None,
        };
        packages.push(ResolvedPackage {
            id: summary.id.clone(),
            manifest,
            deps: edges
                .into_iter()
                .map(|(pkg, decls)| ResolvedDep {
                    pkg,
                    decls: decls.into_iter().collect(),
                })
                .collect(),
            #[cfg(test)]
            features: solution.features.get(&pkg).cloned().unwrap_or_default(),
            member: roots.contains(&pkg),
            summary,
        });
    }
    Ok(packages)
}

/// Refuses a graph where a package depends on itself. Dev-dependencies do
/// not count: a test may use a package that uses the tested one.
fn check_cycles(packages: &[ResolvedPackage]) -> Result<(), ResolveError> {
    let next = |index: usize| {
        let package = &packages[index];
        package.deps.iter().filter_map(move |edge| {
            edge.decls
                .iter()
                .find(|&&decl| package.summary.deps[decl].kind != DepKind::Dev)
                .map(|&decl| (edge.pkg, decl))
        })
    };
    // 0: not seen, 1: on the path, 2: done.
    let mut state = vec![0u8; packages.len()];
    for start in 0..packages.len() {
        if state[start] != 0 {
            continue;
        }
        let mut path: Vec<(usize, Vec<(usize, usize)>)> = vec![(start, next(start).collect())];
        state[start] = 1;
        while let Some((current, pending)) = path.last_mut() {
            let current = *current;
            let Some((dep, _)) = pending.pop() else {
                state[current] = 2;
                path.pop();
                continue;
            };
            match state[dep] {
                0 => {
                    state[dep] = 1;
                    path.push((dep, next(dep).collect()));
                }
                1 => {
                    let from = path.iter().position(|(p, _)| *p == dep).unwrap_or(0);
                    let mut message = format!(
                        "cyclic package dependency: package `{}` depends on itself. Cycle:\n\
                         package `{}`",
                        packages[dep].summary.describe(),
                        packages[dep].summary.describe()
                    );
                    let cycle: Vec<usize> = path[from..].iter().map(|(p, _)| *p).collect();
                    let mut child = dep;
                    for &parent in cycle.iter().rev() {
                        let decl = packages[parent]
                            .deps
                            .iter()
                            .find(|edge| edge.pkg == child)
                            .and_then(|edge| edge.decls.first().copied());
                        if let Some(decl) = decl {
                            message.push_str(&format!(
                                "\n    ... which satisfies {} of package `{}`",
                                packages[parent].summary.deps[decl].display_req(),
                                packages[parent].summary.describe()
                            ));
                        }
                        child = parent;
                    }
                    return Err(ResolveError::Graph(message));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// A package must have the checksum the lock file recorded for it.
fn check_checksums(packages: &[ResolvedPackage], previous: &Lockfile) -> Result<(), ResolveError> {
    for package in packages {
        let Some(old) = previous.package(&package.id) else {
            continue;
        };
        let new = &package.summary.checksum;
        if old.checksum == *new {
            continue;
        }
        let name = package.summary.describe();
        let message = match (&old.checksum, new) {
            (Some(_), Some(_)) => format!(
                "checksum for `{name}` changed between lock files\n\nthis could be indicative \
                 of a few possible errors:\n\n    * the lock file is corrupt\n    * a \
                 replacement source in use (e.g., a mirror) returned a different checksum\n    \
                 * the source itself may be corrupt in one way or another\n\nunable to verify \
                 that `{name}` is the same as when the lockfile was generated"
            ),
            (None, Some(_)) => format!(
                "checksum for `{name}` was not previously calculated, but a checksum could \
                 now be calculated\n\nthis could be indicative of a few possible \
                 situations:\n\n    * the lock file is corrupt\n\nunable to verify that \
                 `{name}` is the same as when the lockfile was generated"
            ),
            _ => format!(
                "checksum for `{name}` could not be calculated, but a checksum is listed in \
                 the existing lock file\n\nunable to verify that `{name}` is the same as when \
                 the lockfile was generated"
            ),
        };
        return Err(ResolveError::Graph(message));
    }
    Ok(())
}

/// Whether two lock files record the same graph.
fn same_lock(a: &Lockfile, b: &Lockfile) -> bool {
    let normal = |lock: &Lockfile| {
        let mut packages: Vec<(PackageId, Option<String>, Vec<PackageId>)> = lock
            .packages
            .iter()
            .map(|p| {
                let mut deps = p.dependencies.clone();
                deps.sort();
                deps.dedup();
                (p.id(), p.checksum.clone(), deps)
            })
            .collect();
        packages.sort();
        let mut unused = lock.unused_patches.clone();
        unused.sort();
        (packages, unused)
    };
    normal(a) == normal(b)
}

// ─── The packages of a build ───────────────────────────────────────────

/// What the feature resolver has to know about a package beyond its
/// summary. A [`PackageSet`] knows it from the manifests.
pub trait PackageInfo {
    /// Whether the package's library is a procedural macro.
    fn is_proc_macro(&self, id: &PackageId) -> bool;
    /// The crate name of the package's library (`-` as `_`), if it has a
    /// library.
    fn lib_name(&self, id: &PackageId) -> Option<String>;
}

/// The manifests of the packages of a build, by package.
#[derive(Debug, Clone, Default)]
pub struct PackageSet {
    packages: BTreeMap<PackageId, Arc<manifest::Package>>,
}

impl PackageSet {
    /// The manifest of `id`: for a registry package, the `Cargo.toml` of
    /// its unpacked crate, whose `dir` is where its code is; for a git
    /// package, the one in the checkout of its commit.
    pub fn get(&self, id: &PackageId) -> Option<&Arc<manifest::Package>> {
        self.packages.get(id)
    }

    /// How many packages there are.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.packages.len()
    }
}

impl PackageInfo for PackageSet {
    fn is_proc_macro(&self, id: &PackageId) -> bool {
        self.get(id).is_some_and(|package| package.is_proc_macro())
    }

    fn lib_name(&self, id: &PackageId) -> Option<String> {
        self.get(id)?.lib().map(|lib| lib.crate_name())
    }
}

/// Makes sure the code of each of `ids` is on disk (downloading what is
/// missing, in one batch, with `progress`) and reads its manifest.
///
/// `ids` are packages of `resolve`, usually [`Resolve::reachable`]. Local
/// packages are already loaded and cost nothing.
pub fn load_packages(
    resolve: &Resolve,
    ids: &[PackageId],
    sources: &mut Sources<'_>,
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<PackageSet, ResolveError> {
    let mut set = PackageSet::default();
    let mut remote: Vec<&ResolvedPackage> = Vec::new();
    for id in ids {
        let Some(package) = resolve.get(id) else {
            return Err(ResolveError::Graph(format!(
                "package `{id}` is not in the dependency graph"
            )));
        };
        match &package.manifest {
            Some(manifest) => {
                set.packages.insert(id.clone(), manifest.clone());
            }
            None => remote.push(package),
        }
    }
    if remote.is_empty() {
        return Ok(set);
    }

    let summaries: Vec<&Summary> = remote.iter().map(|p| &*p.summary).collect();
    let mut dirs = Vec::with_capacity(remote.len());
    let mut failed = Vec::new();
    for result in sources.download(&summaries, progress) {
        match result {
            Ok(dir) => dirs.push(dir),
            Err(ResolveError::Registry(crate::registry::Error::Offline(what))) => failed.push(what),
            Err(ResolveError::Offline(what)) => failed.extend(what),
            Err(error) => return Err(error),
        }
    }
    if !failed.is_empty() {
        failed.sort();
        return Err(ResolveError::Offline(failed));
    }

    // Reading a few hundred manifests is worth a few threads.
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 8);
    let chunk = dirs.len().div_ceil(threads).max(1);
    let loaded: Vec<Result<manifest::Package, manifest::Error>> = std::thread::scope(|scope| {
        let handles: Vec<_> = dirs
            .chunks(chunk)
            .map(|dirs| {
                scope.spawn(move || {
                    dirs.iter()
                        .map(|dir| manifest::Package::load(&dir.join("Cargo.toml")))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    if loaded.len() != remote.len() {
        return Err(ResolveError::Graph(
            "reading the manifests of the downloaded packages failed".into(),
        ));
    }
    for (package, manifest) in remote.iter().zip(loaded) {
        let manifest = manifest.map_err(|error| ResolveError::Manifest {
            context: Some(format!(
                "failed to read the manifest of package `{}`",
                package.summary.describe()
            )),
            error,
        })?;
        // What a published package asks of its dev-dependencies is moot.
        if let Some(unsupported) = manifest
            .unsupported
            .iter()
            .find(|u| !u.key.contains("dev-dependencies"))
        {
            return Err(ResolveError::Unsupported(format!(
                "package `{}`: {unsupported}",
                package.summary.describe()
            )));
        }
        set.packages.insert(package.id.clone(), Arc::new(manifest));
    }
    Ok(set)
}
