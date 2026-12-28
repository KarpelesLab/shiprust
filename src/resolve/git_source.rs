//! Git repositories as a source of packages.
//!
//! A dependency `{ git = "url", branch = "b" }` names a [`SourceId`]: the
//! URL and what to follow in the repository (a branch, a tag, a revision,
//! or its default branch). A [`GitSource`] answers for one such id, through
//! the [`git::Cache`]:
//!
//! - The reference is resolved to a commit once per resolution, so every
//!   dependency on the same repository and reference gets the same commit.
//!   That commit is checked out, and the package a dependency names is
//!   looked for in the whole checkout ([`git::packages`]), as cargo does:
//!   the first package of that name, wherever it is.
//! - The package found is the only candidate. A `version` requirement next
//!   to `git` must match it, or resolving fails naming the version found.
//! - The summary of a git package is made from its manifest. Its `path`
//!   dependencies are packages of the same repository: they become
//!   dependencies on the git source, by name, and are written to the lock
//!   file with the source of the repository. Its other dependencies
//!   (registry, other repositories) are what they are anywhere.
//! - A package of a repository is identified in the lock file by
//!   `git+URL?reference#commit` ([`SourceId::encode`]), without a checksum.
//!
//! # With a lock file
//!
//! The commit a lock file records for a source is the one used
//! ([`GitSources::pin`]): the remote is not asked what the reference names
//! now. When that commit is already checked out the network is not used at
//! all; otherwise that commit alone is fetched. A manifest that changes
//! the reference of a dependency names another source, which the lock file
//! does not have: it is resolved anew and the old entries are dropped.
//!
//! Offline, what the cache does not hold is a
//! [`ResolveError::Offline`] naming the commit or the reference.
//!
//! # One repository, several spellings
//!
//! As in cargo, two URLs that differ in what [`git::canonical_url`] drops
//! (a trailing `/` or `.git`, the case of the host) name one repository:
//! one source, fetched once. The URL that is fetched and written to the
//! lock file is the one met first: the one the lock file has, else the
//! first a manifest writes ([`GitSources::spell`]).
//!
//! # `ship update --precise`
//!
//! A full commit id pins the source to that commit ([`GitSources::pin`]).
//! Anything else is looked up in the repository as a `rev` would be
//! ([`GitSources::pin_rev`]): a tag, a branch, or the start of a commit id,
//! which must name one commit.
//!
//! # Differences from cargo
//!
//! - The URL is written to the lock file as the manifest has it, with the
//!   few normalisations of cargo's URL parser that matter in practice (see
//!   [`source_id`]).

use super::ResolveError;
use super::source::Source;
use super::summary::{Location, Summary};
use crate::git::{self, Cache, GitReference};
use crate::lock::{PackageId, SourceId, SourceKind};
use crate::manifest;
use crate::registry::Progress;
use std::cell::OnceCell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

/// Whether two ids name the same source, the locked commit of a git source
/// and the spelling of its URL aside.
pub(super) fn same_source(a: &SourceId, b: &SourceId) -> bool {
    a.kind == b.kind
        && (a.url == b.url
            || (a.is_git() && git::canonical_url(&a.url) == git::canonical_url(&b.url)))
}

/// The source a git dependency names: the repository at `url` as the
/// manifest writes it, following `reference`.
///
/// cargo writes the URL to the lock file as its URL parser gives it back.
/// For `http` and `https` URLs the same is done here for what that changes
/// in URLs people write: the scheme and the host are lowercased, the
/// default port is dropped, and a URL without a path gets `/`. A trailing
/// `/` or `.git` is kept, as cargo keeps it.
pub(super) fn source_id(url: &str, reference: GitReference) -> SourceId {
    SourceId::git(lock_url(url), reference, None)
}

/// `url` as lock files have it: see [`source_id`].
pub(super) fn lock_url(url: &str) -> String {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => ":443",
        "http" => ":80",
        _ => return url.to_string(),
    };
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(end) => rest.split_at(end),
        None => (rest, ""),
    };
    let (user, host) = match authority.rfind('@') {
        Some(at) => authority.split_at(at + 1),
        None => ("", authority),
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix(default_port).unwrap_or(&host);
    let slash = if path.starts_with('/') { "" } else { "/" };
    format!("{scheme}://{user}{host}{slash}{path}")
}

/// What the git sources of a resolution share.
struct Shared<'a> {
    /// The cache, opened when the first git dependency is met.
    cache: OnceCell<Result<Cache, String>>,
    options: git::Options,
    /// Told the URL of a repository that is about to be fetched; the
    /// cache then stays silent.
    notify: RefCell<Option<Notify<'a>>>,
    /// The URL each repository goes by in this resolution, by canonical
    /// URL: the first spelling met.
    spellings: RefCell<HashMap<String, String>>,
}

/// What is told that a repository is fetched.
pub(super) type Notify<'a> = Box<dyn FnMut(&str) + 'a>;

impl Shared<'_> {
    fn cache(&self) -> Result<&Cache, ResolveError> {
        self.cache
            .get_or_init(Cache::open)
            .as_ref()
            .map_err(|e| ResolveError::Graph(format!("cannot use git dependencies: {e}")))
    }

    /// `id` with the URL its repository goes by in this resolution: the
    /// spelling met first, which `id`'s becomes if it is the first.
    fn spell(&self, id: &SourceId) -> SourceId {
        let mut spellings = self.spellings.borrow_mut();
        let known = spellings
            .entry(git::canonical_url(&id.url))
            .or_insert_with(|| id.url.clone());
        if *known == id.url {
            return id.clone();
        }
        SourceId {
            kind: id.kind.clone(),
            url: known.clone(),
            precise: id.precise.clone(),
        }
    }
}

/// The git sources of one resolution: one [`GitSource`] per repository and
/// reference, made when a dependency first names it.
pub(super) struct GitSources<'a> {
    shared: Rc<Shared<'a>>,
    sources: Vec<GitSource<'a>>,
}

impl<'a> GitSources<'a> {
    /// Has `notify` told, in place of the cache's own line, when a
    /// repository is fetched.
    pub(super) fn on_fetch(&mut self, notify: Notify<'a>) {
        *self.shared.notify.borrow_mut() = Some(notify);
    }

    /// Sources that fetch into and check out from `cache` (`None`: ship's
    /// own, [`Cache::open`], opened when first needed).
    pub(super) fn new(cache: Option<Cache>, options: git::Options) -> GitSources<'a> {
        let cell = OnceCell::new();
        if let Some(cache) = cache {
            let _ = cell.set(Ok(cache));
        }
        GitSources {
            shared: Rc::new(Shared {
                cache: cell,
                options,
                notify: RefCell::new(None),
                spellings: RefCell::new(HashMap::new()),
            }),
            sources: Vec::new(),
        }
    }

    /// The source `id` names; its locked commit plays no part.
    pub(super) fn source(&mut self, id: &SourceId) -> &mut GitSource<'a> {
        let index = match self.sources.iter().position(|s| same_source(&s.id, id)) {
            Some(index) => index,
            None => {
                self.sources.push(GitSource {
                    id: id.without_precise(),
                    shared: self.shared.clone(),
                    pinned: None,
                    moved: None,
                    head: None,
                    repos: HashMap::new(),
                });
                self.sources.len() - 1
            }
        };
        &mut self.sources[index]
    }

    /// Makes the source `id` names use the commit `id` is locked at, rather
    /// than ask the repository what its reference names now.
    pub(super) fn pin(&mut self, id: &SourceId) {
        if let Some(commit) = &id.precise {
            let source = self.source(id);
            if source.pinned.is_none() {
                source.pinned = Some(commit.to_ascii_lowercase());
            }
        }
    }

    /// Makes the source `id` names use the commit `rev` names in its
    /// repository (a tag, a branch, the start of a commit id) in place of
    /// what it follows: `ship update --precise <rev>`.
    pub(super) fn pin_rev(&mut self, id: &SourceId, rev: &str) {
        self.source(id).moved = Some(rev.to_string());
    }

    /// The git source `id` under the URL its repository goes by in this
    /// resolution: see the module documentation.
    pub(super) fn spell(&self, id: &SourceId) -> SourceId {
        self.shared.spell(id)
    }
}

/// One repository and what is followed in it.
pub(super) struct GitSource<'a> {
    /// Without a locked commit.
    id: SourceId,
    shared: Rc<Shared<'a>>,
    /// The commit the lock file has for this source.
    pinned: Option<String>,
    /// What `ship update --precise` named that is not a full commit id.
    moved: Option<String>,
    /// The commit this resolution uses, once it is known; a failure is
    /// kept so that the repository is asked once.
    head: Option<Result<String, ResolveError>>,
    /// The checkouts in use, by commit.
    repos: HashMap<String, Repo>,
}

/// A commit, checked out.
struct Repo {
    /// The checkout.
    dir: PathBuf,
    /// The source with this commit as its locked commit.
    source: SourceId,
    /// The packages of the checkout, in the order of the search.
    found: Vec<git::Found>,
    /// Packages the search did not reach that a `path` dependency of
    /// another package of the checkout points at, by name.
    hints: Vec<(String, PathBuf)>,
    /// The packages asked for so far, by name; `None` when the checkout
    /// has no package of that name.
    loaded: HashMap<String, Result<Option<Loaded>, ResolveError>>,
}

/// A package of a checkout.
#[derive(Clone)]
struct Loaded {
    summary: Summary,
    /// The directory of the package.
    dir: PathBuf,
}

impl Repo {
    /// Reads the package `name` of the checkout, as a package of `id`.
    fn load(
        &mut self,
        name: &str,
        id: &SourceId,
        shared: &Shared<'_>,
    ) -> Result<Option<Loaded>, ResolveError> {
        let by_search = self.found.iter().find(|found| found.name == name);
        let manifest_path = match by_search {
            Some(found) => found.manifest_path.clone(),
            None => match self.hints.iter().find(|(hint, _)| hint == name) {
                Some((_, path)) => path.clone(),
                None => return Ok(None),
            },
        };
        let package = manifest::Package::load(&manifest_path)?;
        if package.name != name {
            return Ok(None);
        }
        // Only ever a dependency: what its dev-dependencies ask for is moot.
        if let Some(unsupported) = package
            .unsupported
            .iter()
            .find(|u| !u.key.contains("dev-dependencies"))
        {
            return Err(ResolveError::Unsupported(unsupported.to_string()));
        }
        let mut summary = Summary::from_manifest(&package).map_err(ResolveError::Graph)?;
        summary.id.source = Some(self.source.clone());
        summary.location = Location::Remote(id.clone());
        for dep in &mut summary.deps {
            // A path in a repository is a package of that repository.
            let Location::Path(dir) = &dep.location else {
                if let Location::Remote(other) = &dep.location
                    && other.is_git()
                {
                    dep.location = Location::Remote(shared.spell(other));
                }
                continue;
            };
            let known = |list: &[(String, PathBuf)]| list.iter().any(|(n, _)| *n == dep.package);
            if dir.starts_with(&self.dir)
                && !self.found.iter().any(|found| found.name == dep.package)
                && !known(&self.hints)
            {
                self.hints
                    .push((dep.package.clone(), dir.join("Cargo.toml")));
            }
            dep.location = Location::Remote(id.clone());
        }
        Ok(Some(Loaded {
            summary,
            dir: package.dir.clone(),
        }))
    }
}

impl GitSource<'_> {
    fn reference(&self) -> GitReference {
        match &self.id.kind {
            SourceKind::Git(reference) => reference.clone(),
            _ => GitReference::DefaultBranch,
        }
    }

    /// Has a commit checked out and its packages listed: `precise`, or the
    /// one `rev` names in the repository, or the one the reference names
    /// now. Returns the commit.
    fn open(&mut self, precise: Option<&str>, rev: Option<&str>) -> Result<String, ResolveError> {
        let precise = precise.map(str::to_ascii_lowercase);
        if let Some(commit) = &precise
            && self.repos.contains_key(commit)
        {
            return Ok(commit.clone());
        }
        let reference = self.reference();
        let cache = self.shared.cache()?;
        let mut options = self.shared.options;
        if let Some(notify) = self.shared.notify.borrow_mut().as_mut() {
            // A locked commit that is checked out already needs no fetch.
            let have = precise
                .as_deref()
                .is_some_and(|commit| cache.cached(&self.id.url, commit).is_some());
            if !have && !options.offline {
                notify(&self.id.url);
            }
            options.quiet = true;
        }
        let followed = match rev {
            Some(rev) => GitReference::Rev(rev.to_string()),
            None => reference.clone(),
        };
        let checkout = cache
            .checkout(&self.id.url, &followed, precise.as_deref(), &options)
            .map_err(|error| self.failed(error, precise.as_deref().or(rev)))?;
        if !self.repos.contains_key(&checkout.commit) {
            let found = git::packages(&checkout.dir).map_err(ResolveError::Graph)?;
            let repo = Repo {
                source: SourceId::git(self.id.url.clone(), reference, Some(&checkout.commit)),
                dir: checkout.dir,
                found,
                hints: Vec::new(),
                loaded: HashMap::new(),
            };
            self.repos.insert(checkout.commit.clone(), repo);
        }
        Ok(checkout.commit)
    }

    /// The error for a checkout that failed.
    fn failed(&self, error: String, precise: Option<&str>) -> ResolveError {
        if !(self.shared.options.offline && error.contains("ship is offline")) {
            let mut shown = self.id.clone();
            shown.precise = precise.map(str::to_string);
            let shown = shown.to_string();
            let prefix = format!("git repository {}: ", self.id.url);
            return ResolveError::Git {
                context: None,
                url: shown.strip_prefix("git+").unwrap_or(&shown).to_string(),
                message: error.strip_prefix(&prefix).unwrap_or(&error).to_string(),
            };
        }
        let what = match (precise, self.reference()) {
            (Some(commit), _) => format!("commit {commit}"),
            (None, GitReference::DefaultBranch) => "the default branch".to_string(),
            (None, GitReference::Branch(name)) => format!("the branch `{name}`"),
            (None, GitReference::Tag(name)) => format!("the tag `{name}`"),
            (None, GitReference::Rev(name)) => format!("the revision `{name}`"),
        };
        ResolveError::Offline(vec![format!(
            "{what} of the git repository {}",
            self.id.url
        )])
    }

    /// The commit this resolution uses: the locked one, else the one the
    /// reference names on the remote, asked once.
    fn head(&mut self) -> Result<String, ResolveError> {
        if let Some(known) = &self.head {
            return known.clone();
        }
        let pinned = self.pinned.clone();
        let moved = self.moved.clone().filter(|_| pinned.is_none());
        let result = self.open(pinned.as_deref(), moved.as_deref());
        self.head = Some(result.clone());
        result
    }

    /// The package `name` of the commit `commit`, which is open.
    fn package(&mut self, commit: &str, name: &str) -> Result<Option<Loaded>, ResolveError> {
        let Some(repo) = self.repos.get_mut(commit) else {
            return Ok(None);
        };
        if !repo.loaded.contains_key(name) {
            let result = repo.load(name, &self.id, &self.shared);
            repo.loaded.insert(name.to_string(), result);
        }
        repo.loaded[name].clone()
    }
}

impl Source for GitSource<'_> {
    fn id(&self) -> &SourceId {
        &self.id
    }

    fn query(
        &mut self,
        names: &[&str],
        _progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Summary>, ResolveError>> {
        let commit = match self.head() {
            Ok(commit) => commit,
            Err(error) => return names.iter().map(|_| Err(error.clone())).collect(),
        };
        names
            .iter()
            .map(|name| {
                let found = self.package(&commit, name)?;
                Ok(found.into_iter().map(|loaded| loaded.summary).collect())
            })
            .collect()
    }

    /// The package `id` at the commit it is locked at. Unlike a registry,
    /// this may fetch: that commit, when it is not in the cache.
    fn cached(&mut self, id: &PackageId, _checksum: Option<&str>) -> Option<Summary> {
        let precise = id.source.as_ref()?.precise.as_ref()?.to_ascii_lowercase();
        // One commit per source and resolution.
        let other = |commit: &String| *commit != precise;
        if self.pinned.as_ref().is_some_and(other) {
            return None;
        }
        match &self.head {
            Some(Ok(commit)) if other(commit) => return None,
            Some(Err(_)) => return None,
            _ => {}
        }
        let commit = self.open(Some(&precise), None).ok()?;
        let loaded = self.package(&commit, &id.name).ok()??;
        if loaded.summary.id.version != id.version {
            return None;
        }
        self.head.get_or_insert(Ok(commit));
        Some(loaded.summary)
    }

    /// Nothing to keep: the checkout is the cache.
    fn remember(&mut self, _selected: &[&Summary]) {}

    fn download(
        &mut self,
        packages: &[&Summary],
        _progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>> {
        packages
            .iter()
            .map(|summary| {
                let locked = summary.id.source.as_ref().and_then(|s| s.precise.as_ref());
                let Some(precise) = locked else {
                    return Err(ResolveError::Graph(format!(
                        "package `{}` has no locked commit",
                        summary.id
                    )));
                };
                let commit = self.open(Some(precise), None)?;
                match self.package(&commit, &summary.id.name)? {
                    Some(loaded) => Ok(loaded.dir),
                    None => Err(ResolveError::Graph(format!(
                        "no package named `{}` in commit {commit} of the git repository {}",
                        summary.id.name, self.id.url
                    ))),
                }
            })
            .collect()
    }
}
