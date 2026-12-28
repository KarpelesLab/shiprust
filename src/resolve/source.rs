//! Where packages come from: the providers the resolver asks for
//! candidates.
//!
//! A [`Source`] answers for one [`SourceId`]: which versions of a package
//! exist ([`Source::query`], in batches), what a version already chosen
//! looks like without asking anyone ([`Source::cached`]), and where its
//! code is ([`Source::download`]). [`RegistrySource`] does this for
//! crates.io and for the other sparse registries, `dir_source` for a
//! directory that replaces crates.io, and `git_source` for git
//! repositories.
//!
//! A dependency names another registry by the name the configuration
//! gives it (`registry = "<name>"`): [`Sources::settle`] turns the name
//! into the source, `sparse+<index url>` as cargo writes it in lock files.
//! The provider of such a source is made the first time it is asked for,
//! with a cache directory of its own.
//!
//! # What is told
//!
//! [`Sources::on_status`] is given cargo's status lines as things happen,
//! each a verb and what follows it, with the registry named as cargo names
//! it (`crates.io`, the name the configuration gives another registry,
//! else its URL):
//!
//! | when | line |
//! |---|---|
//! | the index of a registry is first asked | ``Updating crates.io index``, ``Updating `alt` index`` |
//! | a crate file arrived and is unpacked | ``Downloaded foo v1.0.0``, ``Downloaded foo v1.0.0 (registry `alt`)`` |
//! | a crate of a local registry is unpacked | ``Unpacking foo v1.0.0 (registry `/dir`)`` |
//!
//! Nothing is told offline, nor for what the cache answers.
//!
//! [`Sources`] holds the providers of one resolution, keyed by their
//! `SourceId` (those of git repositories are made as dependencies name
//! them, once [`Sources::enable_git`] was called), together with the local
//! packages (workspace members and
//! path dependencies), which need no provider: a directory holds one
//! package.

use super::ResolveError;
use super::dir_source::DirectorySource;
use super::git_source::{GitSources, same_source};
use super::summary::{DEP_ERROR, Location, NAMED_REGISTRY, Summary};
use crate::git;
use crate::lock::SourceKind;
use crate::lock::{PackageId, SourceId};
use crate::manifest;
use crate::registry::{self, CrateRef, Lookup, Progress, Registry};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

/// What is given the status lines of a resolution: the verb (`Updating`)
/// and what follows it. See the module documentation.
pub type Status<'a> = Box<dyn FnMut(&str, &str) + 'a>;

/// The [`Status`] of a [`Sources`], which its providers share.
type Told<'a> = Rc<RefCell<Option<Status<'a>>>>;

/// Says a status line, if someone listens.
fn tell(told: &Told<'_>, verb: &str, text: &str) {
    if let Some(status) = told.borrow_mut().as_mut() {
        status(verb, text);
    }
}

/// The registry `id` as cargo's messages name it: `crates.io`, the name
/// the configuration `options` gives it, else its URL as lock files have
/// it.
pub(super) fn registry_label(options: Option<&registry::Options>, id: &SourceId) -> String {
    if id.url == SourceId::CRATES_IO {
        return "crates.io".to_string();
    }
    let named = match id.kind {
        SourceKind::SparseRegistry => options.and_then(|options| options.registry_name(&id.url)),
        _ => None,
    };
    match named {
        Some(name) => name.to_string(),
        None => id.to_string(),
    }
}

/// A provider of packages: a registry, or anything else a [`SourceId`] can
/// name.
pub trait Source {
    /// The source this provider answers for, as lock files name it.
    fn id(&self) -> &SourceId;

    /// Every version of each of the packages `names`, in one batch, in the
    /// order of `names`. A package the source does not have is an empty
    /// list, not an error. Only exact names count.
    fn query(
        &mut self,
        names: &[&str],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Summary>, ResolveError>>;

    /// The summary of the version `id`, if it can be had without asking
    /// the source: this is what lets a complete lock file resolve without
    /// any request. `checksum` is the one the lock file records; a cached
    /// summary with another one must not be returned.
    fn cached(&mut self, id: &PackageId, checksum: Option<&str>) -> Option<Summary>;

    /// Told the versions a resolution selected, so that [`Source::cached`]
    /// can answer for them next time.
    fn remember(&mut self, selected: &[&Summary]);

    /// Told what the lock file has for this source (`id`, with its locked
    /// commit when it is a git repository). Only a source that stands for
    /// a git repository without being one needs to know.
    fn pin(&mut self, _id: &SourceId) {}

    /// Makes the code of each package available and says where it is, in
    /// the order of `packages`.
    fn download(
        &mut self,
        packages: &[&Summary],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>>;
}

/// The [`Registry`] a [`RegistrySource`] asks: the caller's, or its own.
enum Client<'a> {
    Shared(&'a Registry),
    Own(Box<Registry>),
}

impl Client<'_> {
    fn get(&self) -> &Registry {
        match self {
            Client::Shared(registry) => registry,
            Client::Own(registry) => registry,
        }
    }
}

/// A registry with a sparse index (crates.io for one), through the
/// [`Registry`] client.
///
/// The summaries of the versions a resolution selects are kept under
/// `summaries/` in the registry's cache directory, one small file per
/// version (the index line of that version), so that the next resolution
/// with the same lock file reads those instead of whole index files, and
/// asks the registry nothing.
pub struct RegistrySource<'a> {
    registry: Client<'a>,
    id: SourceId,
    /// Where selected summaries are kept; `None` keeps none.
    cache: Option<PathBuf>,
    /// Who is told that the index is updated and crates are downloaded.
    told: Told<'a>,
    /// The registry as messages name it: see [`registry_label`].
    label: String,
    /// Whether the update of the index was told.
    announced: bool,
}

impl<'a> RegistrySource<'a> {
    /// crates.io as `registry` reaches it.
    pub fn new(registry: &'a Registry) -> RegistrySource<'a> {
        RegistrySource {
            registry: Client::Shared(registry),
            id: SourceId::crates_io(),
            cache: Some(registry.options().root.join("summaries")),
            told: Told::default(),
            label: match &registry.options().mirror {
                Some(name) => name.clone(),
                None => "crates.io".to_string(),
            },
            announced: false,
        }
    }

    /// The registry `id`, which `registry` reaches and messages call
    /// `label`.
    fn other(registry: Registry, id: SourceId, label: String) -> RegistrySource<'a> {
        RegistrySource {
            cache: Some(registry.options().root.join("summaries")),
            registry: Client::Own(Box::new(registry)),
            id,
            told: Told::default(),
            label,
            announced: false,
        }
    }

    /// Has `told` given the status lines of this registry.
    fn telling(mut self, told: Told<'a>) -> RegistrySource<'a> {
        self.told = told;
        self
    }

    /// `name vX.Y.Z` and where it is from, as cargo's `Downloaded` and
    /// `Unpacking` lines have it, with the verb.
    fn arrival(&self, krate: &CrateRef) -> (&'static str, String) {
        let package = format!("{} v{}", krate.name, krate.version);
        match &self.registry.get().options().local {
            Some(dir) => (
                "Unpacking",
                format!("{package} (registry `{}`)", dir.display()),
            ),
            None if self.label == "crates.io" => ("Downloaded", package),
            None => (
                "Downloaded",
                format!("{package} (registry `{}`)", self.label),
            ),
        }
    }

    /// The file a version's summary is kept in.
    fn cache_file(&self, name: &str, version: &str) -> Option<PathBuf> {
        let dir = self.cache.as_ref()?;
        registry::index::check_name(name).ok()?;
        registry::index::check_version(version).ok()?;
        Some(
            dir.join(registry::index::index_path(name))
                .join(format!("{version}.json")),
        )
    }
}

impl Source for RegistrySource<'_> {
    fn id(&self) -> &SourceId {
        &self.id
    }

    fn query(
        &mut self,
        names: &[&str],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Summary>, ResolveError>> {
        // A directory is read, not updated: nothing to tell about.
        let mut silent = |_: Progress<'_>| {};
        let options = self.registry.get().options();
        let mut announce = !self.announced && !options.offline;
        let mut loud = |progress_now: Progress<'_>| {
            if std::mem::replace(&mut announce, false) {
                let index = match self.label.as_str() {
                    "crates.io" => "crates.io index".to_string(),
                    label => format!("`{label}` index"),
                };
                tell(&self.told, "Updating", &index);
            }
            progress(progress_now);
        };
        let progress: &mut dyn FnMut(Progress<'_>) = match options.local {
            Some(_) => &mut silent,
            None => &mut loud,
        };
        let lookups = self.registry.get().query_many(names, progress);
        self.announced |= !announce;
        lookups
            .into_iter()
            .zip(names)
            .map(|(lookup, name)| match lookup {
                Ok(Lookup::NotFound) => Ok(Vec::new()),
                Ok(Lookup::Found(file)) => Ok(file
                    .entries
                    .iter()
                    .filter(|entry| entry.name == *name)
                    .filter_map(|entry| Summary::from_index(entry, &self.id).ok())
                    .collect()),
                Err(error) => Err(ResolveError::from(error)),
            })
            .collect()
    }

    fn cached(&mut self, id: &PackageId, checksum: Option<&str>) -> Option<Summary> {
        let file = self.cache_file(&id.name, &id.version.to_string())?;
        let text = std::fs::read_to_string(file).ok()?;
        let entry = registry::index::parse_line(text.trim_end())?;
        let summary = Summary::from_index(&entry, &self.id).ok()?;
        let same = summary.id == *id
            && match checksum {
                Some(checksum) => summary.checksum.as_deref() == Some(checksum),
                None => true,
            };
        same.then_some(summary)
    }

    fn remember(&mut self, selected: &[&Summary]) {
        for summary in selected {
            let Some(file) = self.cache_file(&summary.id.name, &summary.id.version.to_string())
            else {
                continue;
            };
            if file.is_file() {
                continue;
            }
            // A cache: failing to write it only costs the next run a request.
            let mut line = summary.to_index_line();
            line.push('\n');
            let _ = registry::cache::write_atomic(&file, line.as_bytes());
        }
    }

    fn download(
        &mut self,
        packages: &[&Summary],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>> {
        let crates: Vec<CrateRef> = packages
            .iter()
            .map(|summary| CrateRef {
                name: summary.id.name.clone(),
                version: summary.id.version.to_string(),
                checksum: summary.checksum.clone().unwrap_or_default(),
            })
            .collect();
        // What is already unpacked needs no request, not even for the
        // registry's configuration.
        let mut dirs: Vec<Option<Result<PathBuf, ResolveError>>> = crates
            .iter()
            .map(|krate| self.registry.get().source_dir(krate).map(Ok))
            .collect();
        let missing: Vec<usize> = (0..crates.len()).filter(|&i| dirs[i].is_none()).collect();
        if !missing.is_empty() {
            let wanted: Vec<CrateRef> = missing.iter().map(|&i| crates[i].clone()).collect();
            let registry = self.registry.get();
            // What is unpacked again from a crate file the cache kept
            // did not arrive from anywhere: nothing is said, as in cargo.
            let mut said: Vec<bool> = wanted
                .iter()
                .map(|krate| registry.options().local.is_none() && registry.has_crate_file(krate))
                .collect();
            let mut arrivals = |now: Progress<'_>| {
                // An item that finished and is there arrived; one that
                // failed is in the results.
                let index = now
                    .finished
                    .and_then(|item| wanted.iter().position(|krate| krate.dir_name() == item));
                if let Some(index) = index
                    && !said[index]
                    && registry.source_dir(&wanted[index]).is_some()
                {
                    said[index] = true;
                    // The progress first: whoever shows it says that
                    // downloads began before one is said to be over.
                    progress(now);
                    let (verb, text) = self.arrival(&wanted[index]);
                    tell(&self.told, verb, &text);
                    return;
                }
                progress(now);
            };
            let results = registry.download_many(&wanted, &mut arrivals);
            for (i, result) in missing.into_iter().zip(results) {
                dirs[i] = Some(result.map_err(ResolveError::from));
            }
        }
        dirs.into_iter().flatten().collect()
    }
}

/// A local package: its manifest and the summary made from it.
#[derive(Debug, Clone)]
pub(super) struct Local {
    pub manifest: Arc<manifest::Package>,
    pub summary: Arc<Summary>,
}

/// The providers of one resolution and its local packages.
pub struct Sources<'a> {
    remotes: Vec<Box<dyn Source + 'a>>,
    /// The local packages loaded so far, by directory; an error is kept so
    /// that it is reported, once, when the package is needed.
    locals: HashMap<PathBuf, Result<Local, ResolveError>>,
    /// The git repositories, when git dependencies can be resolved.
    git: Option<GitSources<'a>>,
    /// The `[patch]` tables of the cargo configuration.
    config_patches: Vec<manifest::PatchTable>,
    /// How registries are reached, and the ones the configuration names:
    /// what the providers of other registries are made from.
    registries: Option<registry::Options>,
    /// Who is given the status lines.
    told: Told<'a>,
}

impl<'a> Sources<'a> {
    /// No provider: only local packages can be resolved.
    pub fn new() -> Sources<'a> {
        Sources {
            remotes: Vec::new(),
            locals: HashMap::new(),
            git: None,
            config_patches: Vec::new(),
            registries: None,
            told: Told::default(),
        }
    }

    /// Has `status` given cargo's status lines as the index of a registry
    /// is updated and as crates arrive: see the module documentation.
    pub fn on_status(&mut self, status: Status<'a>) {
        *self.told.borrow_mut() = Some(status);
    }

    /// The registry `id` as cargo's messages name it: `crates.io`, the
    /// name the configuration gives it, else its URL.
    pub fn registry_label(&self, id: &SourceId) -> String {
        registry_label(self.registries.as_ref(), id)
    }

    /// The providers of a normal build: crates.io through `registry`, and
    /// git repositories through ship's git cache, offline when the
    /// registry is.
    pub fn with_registry(registry: &'a Registry) -> Sources<'a> {
        let mut sources = Sources::new();
        match &registry.options().replacement {
            // crates.io is a directory of unpacked packages.
            Some(dir) => sources.add(Box::new(DirectorySource::new(
                dir.clone(),
                SourceId::crates_io(),
            ))),
            None => {
                let told = sources.told.clone();
                sources.add(Box::new(RegistrySource::new(registry).telling(told)));
            }
        }
        sources.config_patches = registry.options().patches.clone();
        sources.registries = Some(registry.options().clone());
        let options = git::Options {
            offline: registry.options().offline,
            quiet: false,
        };
        sources.enable_git(None, options);
        sources
    }

    /// Lets git dependencies resolve: repositories are fetched into and
    /// checked out from `cache`, or ship's own ([`git::Cache::open`], which
    /// is only opened if a git dependency is met) for `None`.
    /// [`git::Options::offline`] is `--offline` for them.
    pub fn enable_git(&mut self, cache: Option<git::Cache>, options: git::Options) {
        self.git = Some(GitSources::new(cache, options));
    }

    /// Has `notify` told the URL of each git repository that is about to
    /// be fetched, in place of the line the git cache prints itself. For
    /// after [`Sources::enable_git`].
    pub fn on_git_fetch(&mut self, notify: Box<dyn FnMut(&str) + 'a>) {
        if let Some(git) = &mut self.git {
            git.on_fetch(notify);
        }
    }

    /// The `[patch]` tables the cargo configuration adds to the root
    /// manifest's.
    pub(super) fn config_patches(&self) -> &[manifest::PatchTable] {
        &self.config_patches
    }

    /// The URL of the source a `[patch.<key>]` table names: `crates-io`,
    /// the name of a registry of the configuration, or a URL (of a
    /// registry index or a git repository), written as dependencies on it
    /// have it.
    pub(super) fn source_url(&self, key: &str) -> Option<String> {
        if key == "crates-io" {
            return Some(SourceId::CRATES_IO.to_string());
        }
        if let Some(url) = key.strip_prefix("sparse+") {
            return Some(url.to_string());
        }
        if key.contains("://") {
            return Some(super::git_source::lock_url(key));
        }
        self.registry_id(key).ok().map(|id| id.url)
    }

    /// The source of the registry the configuration calls `name`.
    fn registry_id(&self, name: &str) -> Result<SourceId, ResolveError> {
        let index = self
            .registries
            .as_ref()
            .and_then(|options| options.registry_index(name))
            .ok_or_else(|| {
                ResolveError::Graph(format!(
                    "registry index was not found in any configuration: `{name}`"
                ))
            })?;
        match super::summary::index_location(&index) {
            (Location::Remote(id), None) => Ok(id),
            (_, what) => Err(ResolveError::Unsupported(format!(
                "registry `{name}`: {} are not supported yet",
                what.unwrap_or_default()
            ))),
        }
    }

    /// Where a dependency really is: `location` itself, or the registry
    /// of the configuration it names.
    pub(super) fn settle(
        &self,
        location: Location,
        unsupported: Option<String>,
    ) -> Result<(Location, Option<String>), ResolveError> {
        match &location {
            Location::Remote(id) if id.url.starts_with(NAMED_REGISTRY) => {
                let name = &id.url[NAMED_REGISTRY.len()..];
                Ok((Location::Remote(self.registry_id(name)?), None))
            }
            _ => Ok((self.spell(location), unsupported)),
        }
    }

    /// `location`, under the URL its git repository goes by in this
    /// resolution: two spellings of one repository are one source, named
    /// as it was first.
    pub(super) fn spell(&self, location: Location) -> Location {
        match (&location, &self.git) {
            (Location::Remote(id), Some(git)) if id.is_git() => Location::Remote(git.spell(id)),
            _ => location,
        }
    }

    /// Has the git repositories of a lock file go by the URLs it has for
    /// them, however the manifests spell them now.
    pub(super) fn keep_spellings(&self, lock: &crate::lock::Lockfile) {
        let Some(git) = &self.git else {
            return;
        };
        let used = lock.packages.iter().filter_map(|p| p.source.as_ref());
        let unused = lock
            .unused_patches
            .iter()
            .filter_map(|id| id.source.as_ref());
        for source in used.chain(unused).filter(|source| source.is_git()) {
            git.spell(source);
        }
    }

    /// Tells the git source `id` names to use the commit `rev` names in
    /// its repository: `ship update --precise` with something that is not
    /// a full commit id.
    pub(super) fn pin_rev(&mut self, id: &SourceId, rev: &str) {
        if id.is_git()
            && let Some(git) = &mut self.git
        {
            git.pin_rev(id, rev);
        }
    }

    /// Tells the git source `id` names to use the commit `id` is locked
    /// at: what a lock file records.
    pub(super) fn pin(&mut self, id: &SourceId) {
        if !id.is_git() {
            return;
        }
        if self.replaced_by(id).is_some() {
            if let Some(source) = self.remote(id) {
                source.pin(id);
            }
            return;
        }
        if let Some(git) = &mut self.git {
            git.pin(id);
        }
    }

    /// The directory of unpacked packages the configuration puts in place
    /// of the source `id` (a git repository, a registry other than
    /// crates.io), and the source as the configuration names it.
    fn replaced_by(&self, id: &SourceId) -> Option<(SourceId, PathBuf)> {
        let options = self.registries.as_ref()?;
        options.replaced.iter().find_map(|replaced| {
            let source = match &replaced.source {
                registry::ReplacedSource::Git(url, reference) => {
                    super::git_source::source_id(url, reference.clone())
                }
                registry::ReplacedSource::Registry(index) => {
                    match super::summary::index_location(index) {
                        (Location::Remote(source), _) => source,
                        _ => return None,
                    }
                }
            };
            same_source(&source, id).then(|| (source, replaced.directory.clone()))
        })
    }

    /// Adds a provider. The one added last wins for its [`SourceId`].
    pub fn add(&mut self, source: Box<dyn Source + 'a>) {
        self.remotes.retain(|s| s.id() != source.id());
        self.remotes.push(source);
    }

    /// The provider for `id`; the locked commit of a git source plays no
    /// part.
    fn remote(&mut self, id: &SourceId) -> Option<&mut (dyn Source + 'a)> {
        if let Some(index) = self.remotes.iter().position(|s| same_source(s.id(), id)) {
            return Some(&mut *self.remotes[index]);
        }
        if let Some((source, dir)) = self.replaced_by(id) {
            // A vendored source: the directory answers for it.
            self.remotes
                .push(Box::new(DirectorySource::new(dir, source)));
            return self.remotes.last_mut().map(|source| &mut **source);
        }
        if id.kind == SourceKind::SparseRegistry
            && let Some(options) = &self.registries
        {
            // Another registry: its client is made when it is first met.
            let registry = Registry::with_options(options.for_index(&id.url));
            let label = registry_label(Some(options), id);
            let source = RegistrySource::other(registry, id.clone(), label);
            self.remotes
                .push(Box::new(source.telling(self.told.clone())));
            return self.remotes.last_mut().map(|source| &mut **source);
        }
        match &mut self.git {
            Some(git) if id.is_git() => Some(git.source(id)),
            _ => None,
        }
    }

    /// Registers a local package that is already loaded (a workspace
    /// member) and returns its summary.
    pub(super) fn add_local(
        &mut self,
        package: &manifest::Package,
    ) -> Result<Arc<Summary>, ResolveError> {
        let local = self.make_local(package.clone())?;
        let summary = local.summary.clone();
        self.locals.insert(package.dir.clone(), Ok(local));
        Ok(summary)
    }

    /// The local package in `dir`, loading its manifest the first time.
    pub(super) fn local(&mut self, dir: &Path) -> Result<Local, ResolveError> {
        if let Some(known) = self.locals.get(dir) {
            return known.clone();
        }
        let loaded = manifest::Package::load(&dir.join("Cargo.toml"))
            .map_err(ResolveError::from)
            .and_then(|package| {
                // A package outside the workspace is only ever a
                // dependency: what its dev-dependencies ask for is moot.
                match package
                    .unsupported
                    .iter()
                    .find(|u| !u.key.contains("dev-dependencies"))
                {
                    Some(unsupported) => Err(ResolveError::Unsupported(unsupported.to_string())),
                    None => self.make_local(package),
                }
            });
        self.locals.insert(dir.to_path_buf(), loaded.clone());
        loaded
    }

    /// The manifest of a local package that was resolved.
    pub(super) fn local_manifest(&self, dir: &Path) -> Option<Arc<manifest::Package>> {
        match self.locals.get(dir) {
            Some(Ok(local)) => Some(local.manifest.clone()),
            _ => None,
        }
    }

    /// Every version of each `(location, name)`, in the order of `wanted`:
    /// one batch per provider.
    pub(super) fn fetch(
        &mut self,
        wanted: &[(Location, String)],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Arc<Summary>>, ResolveError>> {
        let mut results: Vec<Option<Result<Vec<Arc<Summary>>, ResolveError>>> =
            vec![None; wanted.len()];
        let mut batches: Vec<(SourceId, Vec<usize>)> = Vec::new();
        for (i, (location, name)) in wanted.iter().enumerate() {
            match location {
                Location::Path(dir) => {
                    results[i] = Some(self.local(dir).map(|local| {
                        if local.summary.id.name == *name {
                            vec![local.summary]
                        } else {
                            Vec::new()
                        }
                    }));
                }
                Location::Remote(id) => match batches.iter_mut().find(|(known, _)| known == id) {
                    Some((_, batch)) => batch.push(i),
                    None => batches.push((id.clone(), vec![i])),
                },
            }
        }
        for (id, batch) in batches {
            let names: Vec<&str> = batch.iter().map(|&i| wanted[i].1.as_str()).collect();
            match self.remote(&id) {
                Some(source) => {
                    let answers = source.query(&names, progress);
                    for (i, answer) in batch.into_iter().zip(answers) {
                        results[i] =
                            Some(answer.map(|list| list.into_iter().map(Arc::new).collect()));
                    }
                }
                None => {
                    for i in batch {
                        results[i] = Some(Err(no_provider(&id, &wanted[i].1)));
                    }
                }
            }
        }
        results.into_iter().flatten().collect()
    }

    /// See [`Source::cached`].
    pub(super) fn cached(&mut self, id: &PackageId, checksum: Option<&str>) -> Option<Summary> {
        let source = id.source.as_ref()?;
        self.remote(source)?.cached(id, checksum)
    }

    /// See [`Source::remember`].
    pub(super) fn remember(&mut self, selected: &[&Summary]) {
        for source in &mut self.remotes {
            let own: Vec<&Summary> = selected
                .iter()
                .copied()
                .filter(|s| s.id.source.as_ref() == Some(source.id()))
                .collect();
            if !own.is_empty() {
                source.remember(&own);
            }
        }
    }

    /// See [`Source::download`]; the packages may be of several sources.
    pub(super) fn download(
        &mut self,
        packages: &[&Summary],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>> {
        let mut results: Vec<Option<Result<PathBuf, ResolveError>>> = vec![None; packages.len()];
        let mut batches: Vec<(SourceId, Vec<usize>)> = Vec::new();
        for (i, summary) in packages.iter().enumerate() {
            match &summary.location {
                Location::Path(dir) => results[i] = Some(Ok(dir.clone())),
                Location::Remote(id) => match batches.iter_mut().find(|(known, _)| known == id) {
                    Some((_, batch)) => batch.push(i),
                    None => batches.push((id.clone(), vec![i])),
                },
            }
        }
        // One count over the batches, for whoever shows the progress.
        let (mut done, mut total, mut bytes) = (0, 0, 0);
        for (id, batch) in batches {
            let wanted: Vec<&Summary> = batch.iter().map(|&i| packages[i]).collect();
            match self.remote(&id) {
                Some(source) => {
                    let mut last = (0, 0, 0);
                    let mut counted = |now: Progress<'_>| {
                        last = (now.done, now.total, now.bytes);
                        progress(Progress {
                            done: done + now.done,
                            total: total + now.total,
                            bytes: bytes + now.bytes,
                            finished: now.finished,
                        });
                    };
                    let answers = source.download(&wanted, &mut counted);
                    done += last.0;
                    total += last.1;
                    bytes += last.2;
                    for (i, answer) in batch.into_iter().zip(answers) {
                        results[i] = Some(answer);
                    }
                }
                None => {
                    for i in batch {
                        results[i] = Some(Err(no_provider(&id, &packages[i].id.name)));
                    }
                }
            }
        }
        results.into_iter().flatten().collect()
    }
}

impl Sources<'_> {
    fn make_local(&self, package: manifest::Package) -> Result<Local, ResolveError> {
        let mut summary = Summary::from_manifest(&package).map_err(ResolveError::Graph)?;
        for dep in &mut summary.deps {
            // A registry nothing knows only matters if the dependency is
            // used.
            match self.settle(dep.location.clone(), dep.unsupported.take()) {
                Ok((location, unsupported)) => {
                    dep.location = location;
                    dep.unsupported = unsupported;
                }
                Err(error) => dep.unsupported = Some(format!("{DEP_ERROR}{error}")),
            }
        }
        Ok(Local {
            manifest: Arc::new(package),
            summary: Arc::new(summary),
        })
    }
}

impl Default for Sources<'_> {
    fn default() -> Self {
        Sources::new()
    }
}

/// The error for a package of a source nothing provides.
fn no_provider(id: &SourceId, name: &str) -> ResolveError {
    if id.is_git() {
        // `Sources::enable_git` was not called.
        return ResolveError::Unsupported(format!(
            "package `{name}` comes from the git repository {}, and this resolution was not \
             given git sources",
            id.url
        ));
    }
    ResolveError::Unsupported(format!(
        "package `{name}` comes from {}: this resolution was not given that registry, and \
         registries with a git index are not supported yet",
        id.url
    ))
}
