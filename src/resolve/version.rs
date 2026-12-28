//! The version resolver: picks one version for every dependency.
//!
//! This is cargo's algorithm. Packages are activated depth first, starting
//! with the workspace members; of the dependencies waiting to be resolved,
//! the one with the fewest candidates goes first; candidates are tried from
//! the most preferred (in the previous lock file, compatible with the
//! workspace's Rust version, highest) down. At most one version of a
//! package is active per semver-compatible range and per `links` value.
//!
//! Features take part, as in cargo: a dependency is asked for with the
//! features its dependents enable, an optional dependency is resolved only
//! if a feature enables it (a weak `dep?/feature` counts), and a candidate
//! that lacks a requested feature is not a candidate. Workspace members are
//! resolved with all their features and their dev-dependencies, on every
//! platform.
//!
//! When no candidate of a dependency can be activated, the search goes back
//! to the latest choice that could make a difference (the conflict names
//! the active packages that rule the candidates out; any choice made after
//! all of them were active is skipped), and from there on one choice at a
//! time. The first dead end is what the error describes if there is no
//! solution at all.
//!
//! Candidates come from a [`Pool`], which asks the [`Sources`] lazily: a
//! search that meets a package nobody listed yet leaves that dependency
//! out, finishes, and is run again once all the packages missed that way
//! were fetched in one batch. A dependency the previous lock file pins
//! needs only the pinned version, which the source may know without a
//! request.

use super::ResolveError;
use super::source::Sources;
use super::summary::{Dep, Location, RustVersion, Summary};
use crate::lock::{PackageId, SourceId};
use crate::manifest::{DepKind, FeatureValue};
use crate::registry::Progress;
use crate::semver::{Compat, Version};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// A summary known to the [`Pool`].
pub(super) type Pkg = u32;
/// A `(location, name)` known to the [`Pool`].
type Lid = u32;

/// What the previous lock file pins.
#[derive(Default)]
pub(super) struct Locks {
    /// The dependencies of each package that keeps its lock.
    pub deps: HashMap<PackageId, Vec<PackageId>>,
    /// The packages that keep their lock, by source (without a locked
    /// commit) and name, lowest version first.
    pub by_name: HashMap<(SourceId, String), Vec<PackageId>>,
    /// Every package of the previous lock file with its checksum: these
    /// are preferred over other versions, and may be yanked.
    pub previous: HashMap<PackageId, Option<String>>,
    /// `ship update --precise`: the locked package to move, and the
    /// version to move it to.
    pub precise: Option<(PackageId, Version)>,
}

impl Locks {
    /// The version the lock pins the dependency `dep` of `parent` to.
    fn locked(&self, parent: &Summary, dep: &Dep) -> Option<&PackageId> {
        let source = dep.location.source_id()?;
        let matches = |id: &&PackageId| {
            let same = |s: &SourceId| super::git_source::same_source(s, source);
            id.name == dep.package
                && id.source.as_ref().is_some_and(same)
                && dep.matches(&id.version)
        };
        // What this very package was locked with, else any locked package
        // that fits: a dependency that is new to its package still uses a
        // version the graph already has.
        self.deps
            .get(&parent.id)
            .and_then(|deps| deps.iter().find(matches))
            .or_else(|| {
                self.by_name
                    .get(&(source.clone(), dep.package.clone()))
                    .and_then(|ids| ids.iter().find(matches))
            })
    }
}

/// What the candidates of a dependency depend on: where it looks, the
/// requirement and the version the lock file has for it.
type CandidateKey = (Lid, Option<String>, Option<Version>);

/// What the dependencies of a package depend on: the package, the features
/// asked of it and whether its dev-dependencies count.
type BuiltKey = (Pkg, Option<Rc<BTreeSet<String>>>, bool);

/// Every summary a resolution has seen, and the candidates of each
/// dependency.
pub(super) struct Pool<'s, 'a> {
    sources: &'s mut Sources<'a>,
    locks: Locks,
    /// The Rust versions candidates should support; empty when that is not
    /// taken into account.
    rust_versions: Vec<RustVersion>,
    summaries: Vec<Arc<Summary>>,
    /// The activation key of each summary.
    keys: Vec<(Lid, Compat)>,
    lids: HashMap<(Location, String), Lid>,
    lid_names: Vec<(Location, String)>,
    /// Every version of a `(location, name)`, once fetched.
    listings: Vec<Option<Rc<Vec<Pkg>>>>,
    by_version: HashMap<(Lid, Version), Pkg>,
    /// The locked versions the sources' caches were asked for.
    cache_tried: HashSet<PackageId>,
    /// The candidates of a requirement: by listing, requirement text
    /// (`None` for "any version") and locked version.
    candidates: HashMap<CandidateKey, Rc<Vec<Pkg>>>,
    /// What a search needed and nobody fetched yet, with who asked.
    missing: BTreeMap<(Location, String), String>,
    /// The `[patch]` packages, by the canonical URL of the source they
    /// stand in for.
    patches: HashMap<String, Vec<Pkg>>,
}

impl<'s, 'a> Pool<'s, 'a> {
    pub fn new(
        sources: &'s mut Sources<'a>,
        locks: Locks,
        rust_versions: Vec<RustVersion>,
    ) -> Pool<'s, 'a> {
        Pool {
            sources,
            locks,
            rust_versions,
            summaries: Vec::new(),
            keys: Vec::new(),
            lids: HashMap::new(),
            lid_names: Vec::new(),
            listings: Vec::new(),
            by_version: HashMap::new(),
            cache_tried: HashSet::new(),
            candidates: HashMap::new(),
            missing: BTreeMap::new(),
            patches: HashMap::new(),
        }
    }

    /// Has `pkg` stand in for the packages of its name in the source
    /// whose canonical URL is `url`: a `[patch]` entry.
    pub fn add_patch(&mut self, url: String, pkg: Pkg) {
        self.patches.entry(url).or_default().push(pkg);
    }

    /// The patches that can satisfy `dep`.
    fn patches_for(&self, dep: &Dep) -> Vec<Pkg> {
        if self.patches.is_empty() {
            return Vec::new();
        }
        let Location::Remote(source) = &dep.location else {
            return Vec::new();
        };
        let Some(list) = self.patches.get(&super::patch::canonical_url(&source.url)) else {
            return Vec::new();
        };
        list.iter()
            .copied()
            .filter(|&pkg| {
                let summary = &self.summaries[pkg as usize];
                summary.id.name == dep.package && dep.matches(&summary.id.version)
            })
            .collect()
    }

    pub fn summary(&self, pkg: Pkg) -> &Arc<Summary> {
        &self.summaries[pkg as usize]
    }

    pub fn sources(&mut self) -> &mut Sources<'a> {
        self.sources
    }

    fn lid(&mut self, location: &Location, name: &str) -> Lid {
        if let Some(&lid) = self.lids.get(&(location.clone(), name.to_string())) {
            return lid;
        }
        let lid = self.lid_names.len() as Lid;
        self.lids.insert((location.clone(), name.to_string()), lid);
        self.lid_names.push((location.clone(), name.to_string()));
        self.listings.push(None);
        lid
    }

    /// Makes `summary` known; the same version is only kept once.
    pub fn intern(&mut self, summary: Arc<Summary>) -> Pkg {
        let lid = self.lid(&summary.location, &summary.id.name);
        if let Some(&pkg) = self.by_version.get(&(lid, summary.id.version.clone())) {
            return pkg;
        }
        let pkg = self.summaries.len() as Pkg;
        self.by_version
            .insert((lid, summary.id.version.clone()), pkg);
        self.keys.push((lid, summary.id.version.compat()));
        self.summaries.push(summary);
        pkg
    }

    /// Makes a local package known, as the only package of its directory.
    pub fn add_local(&mut self, summary: Arc<Summary>) -> Pkg {
        let lid = self.lid(&summary.location, &summary.id.name);
        let pkg = self.intern(summary);
        self.listings[lid as usize] = Some(Rc::new(vec![pkg]));
        pkg
    }

    /// The locked version `id`, if it is known or a source's cache has it.
    fn find_locked(&mut self, lid: Lid, id: &PackageId) -> Option<Pkg> {
        if let Some(&pkg) = self.by_version.get(&(lid, id.version.clone())) {
            return Some(pkg);
        }
        if self.listings[lid as usize].is_some() || !self.cache_tried.insert(id.clone()) {
            return None;
        }
        let checksum = self.locks.previous.get(id).cloned().flatten();
        let summary = self.sources.cached(id, checksum.as_deref())?;
        Some(self.intern(Arc::new(summary)))
    }

    /// How many of the wanted Rust versions `summary` supports.
    fn msrv_score(&self, summary: &Summary) -> usize {
        match &summary.rust_version {
            None => self.rust_versions.len(),
            Some(msrv) => self
                .rust_versions
                .iter()
                .filter(|wanted| msrv.is_compatible_with(wanted))
                .count(),
        }
    }

    /// The candidates of the dependency `index` of `parent`, best first.
    /// `None` when the package was not fetched yet: it is noted as missing.
    fn candidates(&mut self, parent: Pkg, index: usize) -> Option<Rc<Vec<Pkg>>> {
        let parent = self.summaries[parent as usize].clone();
        let dep = &parent.deps[index];
        let lid = self.lid(&dep.location, &dep.package);
        let locked = self.locks.locked(&parent, dep).cloned();
        let key = (
            lid,
            dep.req.as_ref().map(|_| dep.req_text.clone()),
            locked.as_ref().map(|id| id.version.clone()),
        );
        if let Some(known) = self.candidates.get(&key) {
            return Some(known.clone());
        }
        // As in cargo: a patch of the version the lock file has stands in
        // for it, a patch the lock file has is kept, and neither asks the
        // patched source anything.
        let patched = self.patches_for(dep);
        let kept = match &locked {
            Some(id) => patched
                .iter()
                .copied()
                .find(|&pkg| self.summaries[pkg as usize].id.version == id.version),
            None => patched.first().copied().filter(|&pkg| {
                self.locks
                    .deps
                    .contains_key(&self.summaries[pkg as usize].id)
            }),
        };
        if let Some(pkg) = kept {
            let list = Rc::new(vec![pkg]);
            self.candidates.insert(key, list.clone());
            return Some(list);
        }
        if let Some(id) = &locked
            && let Some(pkg) = self.find_locked(lid, id)
        {
            let list = Rc::new(vec![pkg]);
            self.candidates.insert(key, list.clone());
            return Some(list);
        }
        let Some(listing) = self.listings[lid as usize].clone() else {
            self.missing
                .entry((dep.location.clone(), dep.package.clone()))
                .or_insert_with(|| {
                    format!(
                        "failed to get `{}` as a dependency of package `{}`",
                        dep.package,
                        parent.describe()
                    )
                });
            return None;
        };
        // What asked for the package `--precise` moves now gets that
        // version or nothing.
        let precise = self.locks.precise.as_ref().and_then(|(old, version)| {
            let same = match (&old.source, dep.location.source_id()) {
                (Some(a), Some(b)) => super::git_source::same_source(a, b),
                _ => false,
            };
            (locked.is_none() && same && old.name == dep.package && dep.matches(&old.version))
                .then(|| version.clone())
        });
        let mut list: Vec<Pkg> = listing
            .iter()
            .copied()
            .filter(|&pkg| {
                let summary = &self.summaries[pkg as usize];
                let fits = match &locked {
                    Some(id) => summary.id.version == id.version,
                    None => dep.matches(&summary.id.version),
                };
                // A patch hides the version it has in the patched source.
                let hidden = patched
                    .iter()
                    .any(|&patch| self.summaries[patch as usize].id.version == summary.id.version);
                fits && !hidden
                    && (!summary.yanked || self.locks.previous.contains_key(&summary.id))
            })
            .filter(|&pkg| match &precise {
                Some(version) => self.summaries[pkg as usize].id.version == *version,
                None => true,
            })
            .collect();
        if locked.is_none() {
            list.extend(patched.iter().copied());
        }
        let prefer_msrv = !self.rust_versions.is_empty();
        list.sort_by(|&a, &b| {
            // What the lock file had and what a patch brings come first.
            let preferred = |pkg: Pkg| {
                patched.contains(&pkg)
                    || self
                        .locks
                        .previous
                        .contains_key(&self.summaries[pkg as usize].id)
            };
            let order = preferred(b).cmp(&preferred(a));
            let (a, b) = (&self.summaries[a as usize], &self.summaries[b as usize]);
            order
                .then_with(|| {
                    if prefer_msrv {
                        self.msrv_score(b).cmp(&self.msrv_score(a))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| b.id.version.cmp(&a.id.version))
        });
        let list = Rc::new(list);
        self.candidates.insert(key, list.clone());
        Some(list)
    }

    /// Has every version of the remote packages among `packages` listed,
    /// asking the sources for those that are not, and gives for each the
    /// newest version that is not yanked when it is newer than the one in
    /// use (a pre-release only for a package that is at one): first the
    /// newest that is semver-compatible with the one in use, then the
    /// newest of all. With `ask`, the registry is asked about the packages
    /// it was not asked about yet; without, those are left out.
    pub fn latest(
        &mut self,
        packages: &[Pkg],
        ask: bool,
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Result<HashMap<PackageId, (Option<Version>, Version)>, ResolveError> {
        let mut wanted: Vec<(Pkg, Lid)> = Vec::new();
        for &pkg in packages {
            let summary = self.summaries[pkg as usize].clone();
            let registry = summary
                .location
                .source_id()
                .is_some_and(|source| source.is_registry());
            if !registry {
                continue;
            }
            let lid = self.lid(&summary.location, &summary.id.name);
            if ask && self.listings[lid as usize].is_none() {
                self.missing
                    .entry((summary.location.clone(), summary.id.name.clone()))
                    .or_insert_with(|| format!("failed to list `{}`", summary.id.name));
            }
            wanted.push((pkg, lid));
        }
        if !self.missing.is_empty() {
            // Offline, what was never listed is simply not known.
            match self.fetch_missing(progress) {
                Ok(()) | Err(ResolveError::Offline(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let mut latest = HashMap::new();
        for (pkg, lid) in wanted {
            let current = &self.summaries[pkg as usize].id;
            let Some(listing) = &self.listings[lid as usize] else {
                continue;
            };
            let newer: Vec<&Version> = listing
                .iter()
                .map(|&other| &self.summaries[other as usize])
                .filter(|s| !s.yanked)
                .filter(|s| current.version.is_prerelease() || !s.id.version.is_prerelease())
                .map(|s| &s.id.version)
                .filter(|version| **version > current.version)
                .collect();
            if let Some(&newest) = newer.iter().max() {
                let compatible = newer
                    .iter()
                    .filter(|version| version.compat() == current.version.compat())
                    .max();
                latest.insert(
                    current.clone(),
                    (compatible.map(|v| (*v).clone()), newest.clone()),
                );
            }
        }
        Ok(latest)
    }

    /// Fetches, in one batch, what the last search missed.
    fn fetch_missing(
        &mut self,
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Result<(), ResolveError> {
        let missing = std::mem::take(&mut self.missing);
        let wanted: Vec<(Location, String)> = missing.keys().cloned().collect();
        let answers = self.sources.fetch(&wanted, progress);
        let mut offline = Vec::new();
        for (((location, name), context), answer) in missing.into_iter().zip(answers) {
            let summaries = match answer {
                Ok(summaries) => summaries,
                Err(ResolveError::Offline(what)) => {
                    offline.extend(what);
                    continue;
                }
                Err(ResolveError::Manifest {
                    context: None,
                    error,
                }) => {
                    return Err(ResolveError::Manifest {
                        context: Some(context),
                        error,
                    });
                }
                Err(ResolveError::Git {
                    context: None,
                    url,
                    message,
                }) => {
                    return Err(ResolveError::Git {
                        context: Some((context, name)),
                        url,
                        message,
                    });
                }
                Err(error) => return Err(error),
            };
            let lid = self.lid(&location, &name);
            let listing: Vec<Pkg> = summaries.into_iter().map(|s| self.intern(s)).collect();
            self.listings[lid as usize] = Some(Rc::new(listing));
        }
        if !offline.is_empty() {
            offline.sort();
            offline.dedup();
            return Err(ResolveError::Offline(offline));
        }
        Ok(())
    }
}

/// The versions a search settled on.
pub(super) struct Solution {
    /// The active packages, in the order they were activated.
    pub packages: Vec<Pkg>,
    /// `(package, dependent, index of the dependency in the dependent)`.
    pub edges: Vec<(Pkg, Pkg, usize)>,
    /// The features each package was resolved with.
    #[cfg(test)]
    pub features: HashMap<Pkg, BTreeSet<String>>,
}

/// Resolves `roots` (the workspace members), fetching what is missing and
/// starting over until a search had everything it needed.
pub(super) fn solve(
    pool: &mut Pool<'_, '_>,
    roots: &[Pkg],
    progress: &mut dyn FnMut(Progress<'_>),
) -> Result<Solution, ResolveError> {
    loop {
        let mut search = Search::new(pool);
        let result = search.run(roots);
        let state = search.state;
        if pool.missing.is_empty() {
            result?;
            let mut packages: Vec<(u32, Pkg)> = state
                .activations
                .values()
                .map(|&(pkg, age)| (age, pkg))
                .collect();
            packages.sort_unstable();
            return Ok(Solution {
                packages: packages.into_iter().map(|(_, pkg)| pkg).collect(),
                edges: state.edges,
                #[cfg(test)]
                features: state.features,
            });
        }
        pool.fetch_missing(progress)?;
    }
}

/// How a package is asked for.
#[derive(Clone)]
enum Opts {
    /// A workspace member: every feature, and its dev-dependencies.
    All,
    /// A dependency: the features its dependent enables.
    Dep {
        features: Rc<BTreeSet<String>>,
        default: bool,
    },
}

/// A dependency waiting to be resolved.
#[derive(Clone)]
struct DepInfo {
    /// Its index in the dependencies of its package.
    index: usize,
    candidates: Rc<Vec<Pkg>>,
    /// The features to ask of it.
    features: Rc<BTreeSet<String>>,
}

/// The dependencies a package has when asked for in one way.
struct Built {
    /// The features of the package that this enables.
    features: BTreeSet<String>,
    /// Its dependencies, the ones with the fewest candidates first.
    deps: Rc<Vec<DepInfo>>,
}

/// Why a package cannot be asked for in some way.
#[derive(Clone)]
enum BuildError {
    /// It does not have this feature.
    MissingFeature(String),
    /// Nothing can be done about this one.
    Fatal(ResolveError),
}

/// Why a candidate cannot be activated.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reason {
    /// Another version of the same semver-compatible range is active.
    Semver,
    /// Another active package has the same `links`.
    Links(String),
    /// The candidate lacks a feature its dependent asks for.
    MissingFeature(String),
    /// As above, and the feature is the name of a required dependency.
    RequiredDepAsFeature(String),
    /// As above, and the feature is the name of an optional dependency
    /// that has no implicit feature.
    NonImplicitDepAsFeature(String),
}

/// The active packages that rule out the candidates of a dependency.
type Conflicts = BTreeMap<Pkg, Reason>;

/// The dependencies of an activated package that are still to resolve.
#[derive(Clone)]
struct Frame {
    parent: Pkg,
    deps: Rc<Vec<DepInfo>>,
    next: usize,
    /// When the frame was made, in activations: from then on its
    /// dependencies have to be resolved.
    age: u32,
    /// The order frames were added in.
    time: u32,
}

/// What a step back has to undo.
enum Undo {
    Activation((Lid, Compat)),
    Link(String),
    Feature(Pkg, String),
}

#[derive(Default)]
struct State {
    /// Counts activations: the age of what they add.
    age: u32,
    time: u32,
    activations: HashMap<(Lid, Compat), (Pkg, u32)>,
    links: HashMap<String, Pkg>,
    features: HashMap<Pkg, BTreeSet<String>>,
    edges: Vec<(Pkg, Pkg, usize)>,
    log: Vec<Undo>,
    remaining: Vec<Frame>,
}

/// Walks the candidates of a dependency, skipping those an active package
/// rules out, and knows whether one more is left after the one it returns.
#[derive(Clone, Default)]
struct Cursor {
    next: usize,
    ahead: Option<Pkg>,
}

/// A choice that can be made differently.
struct Backtrack {
    log: usize,
    edges: usize,
    age: u32,
    time: u32,
    remaining: Vec<Frame>,
    parent: Pkg,
    frame_age: u32,
    info: DepInfo,
    cursor: Cursor,
    conflicts: Conflicts,
}

struct Search<'p, 's, 'a> {
    pool: &'p mut Pool<'s, 'a>,
    state: State,
    built: HashMap<BuiltKey, Result<Rc<Built>, BuildError>>,
}

impl<'p, 's, 'a> Search<'p, 's, 'a> {
    fn new(pool: &'p mut Pool<'s, 'a>) -> Search<'p, 's, 'a> {
        Search {
            pool,
            state: State::default(),
            built: HashMap::new(),
        }
    }

    fn run(&mut self, roots: &[Pkg]) -> Result<(), ResolveError> {
        for &root in roots {
            match self.activate(None, root, &Opts::All) {
                Ok(Some(frame)) => self.push(frame),
                Ok(None) => {}
                Err(BuildError::Fatal(error)) => return Err(error),
                Err(BuildError::MissingFeature(feature)) => {
                    return Err(ResolveError::Conflict(format!(
                        "package `{}` does not have the feature `{feature}`",
                        self.pool.summary(root).describe()
                    )));
                }
            }
        }

        let mut stack: Vec<Backtrack> = Vec::new();
        let mut first_failure: Option<ResolveError> = None;
        while let Some((mut parent, mut frame_age, mut info)) = self.pop_most_constrained() {
            let mut cursor = Cursor::default();
            let mut conflicts = Conflicts::new();
            let mut backtracked = false;
            loop {
                let next = self.next_candidate(&mut cursor, &info.candidates, &mut conflicts);
                let (candidate, has_another) = match next {
                    Some(found) => found,
                    None => {
                        if first_failure.is_none() {
                            first_failure = Some(self.conflict_error(parent, &info, &conflicts));
                        }
                        let age = if backtracked {
                            None
                        } else {
                            self.conflict_age(frame_age, &conflicts)
                        };
                        match self.find_candidate(&mut stack, age) {
                            Some((candidate, has_another, frame)) => {
                                self.state.remaining = frame.remaining;
                                self.state.time = frame.time;
                                parent = frame.parent;
                                frame_age = frame.frame_age;
                                info = frame.info;
                                cursor = frame.cursor;
                                conflicts = frame.conflicts;
                                backtracked = true;
                                (candidate, has_another)
                            }
                            None => {
                                return Err(first_failure
                                    .take()
                                    .unwrap_or_else(|| ResolveError::Conflict(String::new())));
                            }
                        }
                    }
                };

                let snapshot = has_another.then(|| Backtrack {
                    log: self.state.log.len(),
                    edges: self.state.edges.len(),
                    age: self.state.age,
                    time: self.state.time,
                    remaining: self.state.remaining.clone(),
                    parent,
                    frame_age,
                    info: info.clone(),
                    cursor: cursor.clone(),
                    conflicts: conflicts.clone(),
                });
                let default = self.pool.summary(parent).deps[info.index].default_features;
                let opts = Opts::Dep {
                    features: info.features.clone(),
                    default,
                };
                match self.activate(Some((parent, info.index)), candidate, &opts) {
                    Ok(frame) => {
                        if let Some(frame) = frame {
                            self.push(frame);
                        }
                        stack.extend(snapshot);
                        break;
                    }
                    Err(BuildError::Fatal(error)) => return Err(error),
                    Err(BuildError::MissingFeature(feature)) => {
                        // The dependent is what asks for the feature.
                        let reason = self.missing_feature_reason(candidate, feature);
                        conflicts.insert(parent, reason);
                    }
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, mut frame: Frame) {
        frame.time = self.state.time;
        self.state.time += 1;
        self.state.remaining.push(frame);
    }

    /// The next dependency to resolve: of the first dependency of every
    /// frame, the one with the fewest candidates; the oldest frame wins a
    /// tie.
    fn pop_most_constrained(&mut self) -> Option<(Pkg, u32, DepInfo)> {
        self.state.remaining.retain(|f| f.next < f.deps.len());
        let frame = self
            .state
            .remaining
            .iter_mut()
            .min_by_key(|f| (f.deps[f.next].candidates.len(), f.time))?;
        let info = frame.deps[frame.next].clone();
        frame.next += 1;
        Some((frame.parent, frame.age, info))
    }

    /// The next candidate that no active package rules out, and whether
    /// there is another after it. What rules a candidate out goes to
    /// `conflicts`.
    fn next_candidate(
        &self,
        cursor: &mut Cursor,
        candidates: &[Pkg],
        conflicts: &mut Conflicts,
    ) -> Option<(Pkg, bool)> {
        while cursor.next < candidates.len() {
            let candidate = candidates[cursor.next];
            cursor.next += 1;
            if let Some(links) = &self.pool.summary(candidate).links
                && let Some(&active) = self.state.links.get(links)
                && active != candidate
            {
                conflicts
                    .entry(active)
                    .or_insert_with(|| Reason::Links(links.clone()));
                continue;
            }
            if let Some(&(active, _)) = self
                .state
                .activations
                .get(&self.pool.keys[candidate as usize])
                && active != candidate
            {
                conflicts.entry(active).or_insert(Reason::Semver);
                continue;
            }
            if let Some(previous) = cursor.ahead.replace(candidate) {
                return Some((previous, true));
            }
        }
        cursor.ahead.take().map(|last| (last, false))
    }

    /// When `pkg` was activated, if it is active.
    fn active_since(&self, pkg: Pkg) -> Option<u32> {
        match self.state.activations.get(&self.pool.keys[pkg as usize]) {
            Some(&(active, age)) if active == pkg => Some(age),
            _ => None,
        }
    }

    /// Since when a dependency (of a frame made at `frame_age`) cannot be
    /// resolved: from the moment the frame and all of `conflicts` were
    /// there. `None` if the conflict does not hold as it stands.
    fn conflict_age(&self, frame_age: u32, conflicts: &Conflicts) -> Option<u32> {
        let mut age = frame_age;
        for &pkg in conflicts.keys() {
            age = age.max(self.active_since(pkg)?);
        }
        Some(age)
    }

    /// Goes back to the latest choice that has another candidate, skipping
    /// those made at `age` or later: the dead end would be met again.
    /// The state is left as it was when that choice was made.
    fn find_candidate(
        &mut self,
        stack: &mut Vec<Backtrack>,
        age: Option<u32>,
    ) -> Option<(Pkg, bool, Backtrack)> {
        while let Some(mut frame) = stack.pop() {
            self.undo_to(&frame);
            let next = self.next_candidate(
                &mut frame.cursor,
                &frame.info.candidates.clone(),
                &mut frame.conflicts,
            );
            let Some((candidate, has_another)) = next else {
                continue;
            };
            if let Some(age) = age
                && frame.age >= age
            {
                continue;
            }
            return Some((candidate, has_another, frame));
        }
        None
    }

    fn undo_to(&mut self, frame: &Backtrack) {
        while self.state.log.len() > frame.log {
            match self.state.log.pop() {
                Some(Undo::Activation(key)) => {
                    self.state.activations.remove(&key);
                }
                Some(Undo::Link(links)) => {
                    self.state.links.remove(&links);
                }
                Some(Undo::Feature(pkg, feature)) => {
                    if let Some(set) = self.state.features.get_mut(&pkg) {
                        set.remove(&feature);
                    }
                }
                None => break,
            }
        }
        self.state.edges.truncate(frame.edges);
        self.state.age = frame.age;
    }

    /// Activates `candidate` for the dependency `parent` has on it (none
    /// for a workspace member). Returns the dependencies this adds to the
    /// work, if any. On an error nothing has changed.
    fn activate(
        &mut self,
        parent: Option<(Pkg, usize)>,
        candidate: Pkg,
        opts: &Opts,
    ) -> Result<Option<Frame>, BuildError> {
        self.state.age += 1;
        let age = self.state.age;
        let key = self.pool.keys[candidate as usize];
        let active = self.state.activations.contains_key(&key);

        if active && let Opts::Dep { features, default } = opts {
            // Nothing to do when it already has what is asked for.
            let summary = self.pool.summary(candidate);
            let has_default = summary.features.contains_key("default");
            let enough = match self.state.features.get(&candidate) {
                Some(enabled) => {
                    features.is_subset(enabled)
                        && (!*default || enabled.contains("default") || !has_default)
                }
                None => features.is_empty() && (!*default || !has_default),
            };
            if enough {
                if let Some((parent, index)) = parent {
                    self.state.edges.push((candidate, parent, index));
                }
                return Ok(None);
            }
        }

        let built = self.build(candidate, opts)?;

        if let Some((parent, index)) = parent {
            self.state.edges.push((candidate, parent, index));
        }
        if !active {
            if let Some(links) = self.pool.summary(candidate).links.clone() {
                if let Some(&other) = self.state.links.get(&links)
                    && other != candidate
                {
                    return Err(BuildError::Fatal(ResolveError::Conflict(format!(
                        "Attempting to resolve a dependency with more than one crate with \
                         links={links}.\nThis will not build as is: `{}` and `{}` both link to \
                         it.",
                        self.pool.summary(other).describe(),
                        self.pool.summary(candidate).describe()
                    ))));
                }
                self.state.links.insert(links.clone(), candidate);
                self.state.log.push(Undo::Link(links));
            }
            self.state.activations.insert(key, (candidate, age));
            self.state.log.push(Undo::Activation(key));
        }
        if !built.features.is_empty() {
            let enabled = self.state.features.entry(candidate).or_default();
            for feature in &built.features {
                if enabled.insert(feature.clone()) {
                    self.state
                        .log
                        .push(Undo::Feature(candidate, feature.clone()));
                }
            }
        }
        Ok(Some(Frame {
            parent: candidate,
            deps: built.deps.clone(),
            next: 0,
            age,
            time: 0,
        }))
    }

    /// The features and dependencies `pkg` has when asked for with `opts`.
    fn build(&mut self, pkg: Pkg, opts: &Opts) -> Result<Rc<Built>, BuildError> {
        let key = match opts {
            Opts::All => (pkg, None, true),
            Opts::Dep { features, default } => (pkg, Some(features.clone()), *default),
        };
        if let Some(known) = self.built.get(&key) {
            return known.clone();
        }
        let result = self.build_uncached(pkg, opts).map(Rc::new);
        // A package that was not fetched yet is left out of the result:
        // the search is run again, so nothing of it is kept anyway.
        self.built.insert(key, result.clone());
        result
    }

    fn build_uncached(&mut self, pkg: Pkg, opts: &Opts) -> Result<Built, BuildError> {
        let summary = self.pool.summary(pkg).clone();
        let mut reqs = Requirements::new(&summary);
        let (dev, default) = match opts {
            Opts::All => {
                for feature in summary.features.keys() {
                    reqs.require_feature(feature)?;
                }
                (true, true)
            }
            Opts::Dep { features, default } => {
                for feature in features.iter() {
                    reqs.require_feature(feature)?;
                }
                (false, *default)
            }
        };
        if default && summary.features.contains_key("default") {
            reqs.require_feature("default")?;
        }

        let mut deps = Vec::new();
        for (index, dep) in summary.deps.iter().enumerate() {
            if dep.kind == DepKind::Dev && !dev {
                continue;
            }
            let enabled = reqs.deps.get(dep.name.as_str());
            if dep.optional && enabled.is_none() {
                continue;
            }
            if let Some(what) = &dep.unsupported {
                if let Some(error) = what.strip_prefix(super::summary::DEP_ERROR) {
                    return Err(BuildError::Fatal(ResolveError::Graph(format!(
                        "dependency `{}` of package `{}`: {error}",
                        dep.name,
                        summary.describe()
                    ))));
                }
                return Err(BuildError::Fatal(ResolveError::Unsupported(format!(
                    "dependency `{}` of package `{}`: {what} are not supported yet",
                    dep.name,
                    summary.describe()
                ))));
            }
            let mut features: BTreeSet<String> = match enabled {
                Some(set) => set.iter().map(|f| f.to_string()).collect(),
                None => BTreeSet::new(),
            };
            features.extend(dep.features.iter().cloned());
            let Some(candidates) = self.pool.candidates(pkg, index) else {
                continue;
            };
            deps.push(DepInfo {
                index,
                candidates,
                features: Rc::new(features),
            });
        }
        deps.sort_by_key(|info| info.candidates.len());
        Ok(Built {
            features: reqs.features.iter().map(|f| f.to_string()).collect(),
            deps: Rc::new(deps),
        })
    }

    /// How to tell that `candidate` lacks `feature`.
    fn missing_feature_reason(&self, candidate: Pkg, feature: String) -> Reason {
        let summary = self.pool.summary(candidate);
        let mut named = summary.deps.iter().filter(|d| d.name == feature).peekable();
        if named.peek().is_none() {
            Reason::MissingFeature(feature)
        } else if named.any(|d| d.optional) {
            Reason::NonImplicitDepAsFeature(feature)
        } else {
            Reason::RequiredDepAsFeature(feature)
        }
    }

    // ─── Saying what went wrong ─────────────────────────────────────────

    /// `package X`, and the chain of dependencies that leads to it from a
    /// workspace member.
    fn describe_path(&self, pkg: Pkg) -> String {
        let mut out = format!("package `{}`", self.pool.summary(pkg).describe());
        let mut seen = HashSet::from([pkg]);
        let mut current = pkg;
        while let Some(&(_, parent, index)) = self
            .state
            .edges
            .iter()
            .find(|&&(child, _, _)| child == current)
        {
            let dep = &self.pool.summary(parent).deps[index];
            out.push_str(&format!(
                "\n    ... which satisfies {} of package `{}`",
                dep.display_req(),
                self.pool.summary(parent).describe()
            ));
            if !seen.insert(parent) {
                break;
            }
            current = parent;
        }
        out
    }

    /// The error for a dependency none of whose candidates can be
    /// activated, in the state the search is in.
    fn conflict_error(&self, parent: Pkg, info: &DepInfo, conflicts: &Conflicts) -> ResolveError {
        let parent_summary = self.pool.summary(parent).clone();
        let dep = &parent_summary.deps[info.index];
        let locked = match self.pool.locks.locked(&parent_summary, dep) {
            Some(id) => format!(" (locked to {})", id.version),
            None => String::new(),
        };
        let versions = |list: &[Pkg], most: usize| {
            let mut text = list
                .iter()
                .take(most)
                .map(|&pkg| self.pool.summary(pkg).id.version.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            if list.len() > most {
                text.push_str(", ...");
            }
            text
        };

        if info.candidates.is_empty() {
            let lid = self
                .pool
                .lids
                .get(&(dep.location.clone(), dep.package.clone()));
            let mut all: Vec<Pkg> = lid
                .and_then(|&lid| self.pool.listings[lid as usize].clone())
                .map(|listing| listing.to_vec())
                .unwrap_or_default();
            all.sort_by(|&a, &b| {
                self.pool
                    .summary(b)
                    .id
                    .version
                    .cmp(&self.pool.summary(a).id.version)
            });
            if all.is_empty() {
                return ResolveError::Conflict(format!(
                    "no matching package named `{}` found\nlocation searched: {}\nrequired by {}",
                    dep.package,
                    dep.location,
                    self.describe_path(parent)
                ));
            }
            let mut message = format!(
                "failed to select a version for the requirement `{} = \"{}\"`{locked}\n",
                dep.package,
                dep.req_display()
            );
            let yanked: Vec<Pkg> = all
                .iter()
                .copied()
                .filter(|&pkg| {
                    let summary = self.pool.summary(pkg);
                    summary.yanked && dep.matches(&summary.id.version)
                })
                .collect();
            if yanked.is_empty() {
                message.push_str(&format!(
                    "candidate versions found which didn't match: {}\n",
                    versions(&all, 3)
                ));
            } else {
                message.push_str(&format!(
                    "the versions that match are yanked: {}\n",
                    versions(&yanked, 3)
                ));
            }
            message.push_str(&format!(
                "location searched: {}\nrequired by {}",
                dep.location,
                self.describe_path(parent)
            ));
            return ResolveError::Conflict(message);
        }

        let mut message = format!(
            "failed to select a version for `{}`.\n    ... required by {}\nversions that meet \
             the requirements `{}`{locked} are: {}",
            dep.package,
            self.describe_path(parent),
            dep.req_display(),
            versions(&info.candidates, 20)
        );
        for (&pkg, reason) in conflicts {
            if let Reason::Links(links) = reason {
                message.push_str(&format!(
                    "\n\npackage `{}` links to the native library `{links}`, but it conflicts \
                     with a previous package which links to `{links}` as well:\n{}\nOnly one \
                     package in the dependency graph may specify the same links value. This \
                     helps ensure that only one copy of a native library is linked in the \
                     final binary. Try to adjust your dependencies so that only one package \
                     uses the `links = \"{links}\"` value. For more information, see \
                     https://doc.rust-lang.org/cargo/reference/resolver.html#links.",
                    dep.package,
                    self.describe_path(pkg)
                ));
            }
        }
        for reason in conflicts.values() {
            let (feature, note) = match reason {
                Reason::MissingFeature(feature) => (feature, ""),
                Reason::RequiredDepAsFeature(feature) => (
                    feature,
                    "\nhelp: a dependency with that name exists but it is required dependency \
                     and only optional dependencies can be used as features.",
                ),
                Reason::NonImplicitDepAsFeature(feature) => (
                    feature,
                    "\nhelp: an optional dependency with that name exists, but the `features` \
                     table includes it with the \"dep:\" syntax so it does not have an \
                     implicit feature with that name",
                ),
                Reason::Semver | Reason::Links(_) => continue,
            };
            message.push_str(&format!(
                "\n\npackage `{}` depends on `{}` with feature `{feature}` but `{}` does not \
                 have that feature.{note}",
                parent_summary.id.name, dep.package, dep.package
            ));
            if let Some(&newest) = info.candidates.first() {
                let available: Vec<&str> = self
                    .pool
                    .summary(newest)
                    .features
                    .keys()
                    .map(String::as_str)
                    .collect();
                message.push_str(&format!(
                    "\nhelp: available features: {}\n",
                    available.join(", ")
                ));
            }
        }
        let semver: Vec<Pkg> = conflicts
            .iter()
            .filter(|(_, reason)| **reason == Reason::Semver)
            .map(|(&pkg, _)| pkg)
            .collect();
        if !semver.is_empty() {
            message
                .push_str("\n\nall possible versions conflict with previously selected packages.");
            for pkg in semver {
                message.push_str(&format!(
                    "\n\n  previously selected {}",
                    self.describe_path(pkg)
                ));
            }
        }
        message.push_str(&format!(
            "\n\nfailed to select a version for `{}` which could resolve this conflict",
            dep.package
        ));
        ResolveError::Conflict(message)
    }
}

/// What asking for some features of a package enables: features of its
/// own, and dependencies with features of theirs.
struct Requirements<'a> {
    summary: &'a Summary,
    /// The dependencies that are enabled, by name, each with the features
    /// to ask of it.
    deps: BTreeMap<&'a str, BTreeSet<&'a str>>,
    features: BTreeSet<&'a str>,
}

impl<'a> Requirements<'a> {
    fn new(summary: &'a Summary) -> Requirements<'a> {
        Requirements {
            summary,
            deps: BTreeMap::new(),
            features: BTreeSet::new(),
        }
    }

    fn require_feature(&mut self, feature: &str) -> Result<(), BuildError> {
        let Some((name, values)) = self.summary.features.get_key_value(feature) else {
            return Err(BuildError::MissingFeature(feature.to_string()));
        };
        if !self.features.insert(name.as_str()) {
            return Ok(());
        }
        for value in values {
            match value {
                FeatureValue::Feature(other) => {
                    if other == name {
                        return Err(BuildError::Fatal(ResolveError::Conflict(format!(
                            "cyclic feature dependency: feature `{name}` depends on itself"
                        ))));
                    }
                    self.require_feature(other)?;
                }
                FeatureValue::Dep { dep_name } => {
                    self.deps.entry(dep_name.as_str()).or_default();
                }
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    weak,
                } => {
                    // A weak feature enables its dependency here all the
                    // same: the lock file must hold it. Only the feature
                    // resolver tells the two apart.
                    if !*weak
                        && self.summary.features.contains_key(dep_name)
                        && self
                            .summary
                            .deps
                            .iter()
                            .any(|d| d.name == *dep_name && d.optional)
                    {
                        self.require_feature(dep_name)?;
                    }
                    self.deps
                        .entry(dep_name.as_str())
                        .or_default()
                        .insert(dep_feature.as_str());
                }
            }
        }
        Ok(())
    }
}
