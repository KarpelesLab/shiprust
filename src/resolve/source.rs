//! Where packages come from: the providers the resolver asks for
//! candidates.
//!
//! A [`Source`] answers for one [`SourceId`]: which versions of a package
//! exist ([`Source::query`], in batches), what a version already chosen
//! looks like without asking anyone ([`Source::cached`]), and where its
//! code is ([`Source::download`]). [`RegistrySource`] does this for
//! crates.io, and `git_source` for git repositories.
//!
//! [`Sources`] holds the providers of one resolution, keyed by their
//! `SourceId` (those of git repositories are made as dependencies name
//! them, once [`Sources::enable_git`] was called), together with the local
//! packages (workspace members and
//! path dependencies), which need no provider: a directory holds one
//! package.

use super::ResolveError;
use super::git_source::{GitSources, same_source};
use super::summary::{Location, Summary};
use crate::git;
use crate::lock::{PackageId, SourceId};
use crate::manifest;
use crate::registry::{self, CrateRef, Lookup, Progress, Registry};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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

    /// Makes the code of each package available and says where it is, in
    /// the order of `packages`.
    fn download(
        &mut self,
        packages: &[&Summary],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>>;
}

/// crates.io, through the [`Registry`] client.
///
/// The summaries of the versions a resolution selects are kept under
/// `summaries/` in the registry's cache directory, one small file per
/// version (the index line of that version), so that the next resolution
/// with the same lock file reads those instead of whole index files, and
/// asks the registry nothing.
pub struct RegistrySource<'a> {
    registry: &'a Registry,
    id: SourceId,
    /// Where selected summaries are kept; `None` keeps none.
    cache: Option<PathBuf>,
}

impl<'a> RegistrySource<'a> {
    /// crates.io as `registry` reaches it.
    pub fn new(registry: &'a Registry) -> RegistrySource<'a> {
        RegistrySource {
            registry,
            id: SourceId::crates_io(),
            cache: Some(registry.options().root.join("summaries")),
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
        let lookups = self.registry.query_many(names, progress);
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
            .map(|krate| self.registry.source_dir(krate).map(Ok))
            .collect();
        let missing: Vec<usize> = (0..crates.len()).filter(|&i| dirs[i].is_none()).collect();
        if !missing.is_empty() {
            let wanted: Vec<CrateRef> = missing.iter().map(|&i| crates[i].clone()).collect();
            let results = self.registry.download_many(&wanted, progress);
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
}

impl<'a> Sources<'a> {
    /// No provider: only local packages can be resolved.
    pub fn new() -> Sources<'a> {
        Sources {
            remotes: Vec::new(),
            locals: HashMap::new(),
            git: None,
            config_patches: Vec::new(),
        }
    }

    /// The providers of a normal build: crates.io through `registry`, and
    /// git repositories through ship's git cache, offline when the
    /// registry is.
    pub fn with_registry(registry: &'a Registry) -> Sources<'a> {
        let mut sources = Sources::new();
        sources.add(Box::new(RegistrySource::new(registry)));
        sources.config_patches = registry.options().patches.clone();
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
    /// or a URL (of a registry index or a git repository), written as
    /// dependencies on it have it.
    pub(super) fn source_url(&self, key: &str) -> Option<String> {
        if key == "crates-io" {
            return Some(SourceId::CRATES_IO.to_string());
        }
        key.contains("://")
            .then(|| super::git_source::lock_url(key))
    }

    /// Tells the git source `id` names to use the commit `id` is locked
    /// at: what a lock file records.
    pub(super) fn pin(&mut self, id: &SourceId) {
        if id.is_git()
            && let Some(git) = &mut self.git
        {
            git.pin(id);
        }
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
        let local = make_local(package.clone())?;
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
                    None => make_local(package),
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
        for (id, batch) in batches {
            let wanted: Vec<&Summary> = batch.iter().map(|&i| packages[i]).collect();
            match self.remote(&id) {
                Some(source) => {
                    let answers = source.download(&wanted, progress);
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

impl Default for Sources<'_> {
    fn default() -> Self {
        Sources::new()
    }
}

fn make_local(package: manifest::Package) -> Result<Local, ResolveError> {
    let summary = Summary::from_manifest(&package).map_err(ResolveError::Graph)?;
    Ok(Local {
        manifest: Arc::new(package),
        summary: Arc::new(summary),
    })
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
        "package `{name}` comes from {}: registries other than crates.io are not supported yet",
        id.url
    ))
}
