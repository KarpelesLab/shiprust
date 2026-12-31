//! Git dependencies: fetching a repository and checking out a commit.
//!
//! A dependency such as `foo = { git = "https://host/owner/repo", tag = "v1" }`
//! is built from the tree of one commit of that repository. [`Cache::checkout`]
//! makes that tree available as a directory and tells which commit it is;
//! [`packages`] then finds the packages in it. Git itself is the
//! [`puregit`] crate: no `git` program is run, but for the credential
//! helpers of a repository that asks for a password (`credentials`).
//!
//! # What is asked, what is done
//!
//! [`Cache::checkout`] takes the URL as the manifest writes it, a
//! [`GitReference`] (a branch, a tag, a revision, or nothing for the default
//! branch) and, when the lock file has one, the commit the dependency is
//! locked at.
//!
//! - With a locked commit that is already checked out, nothing else happens:
//!   no lock is taken and the network is not used.
//! - With a locked commit that is not, the commit is fetched if the
//!   repository's database does not hold it, and checked out.
//! - Without one, the reference is resolved against the remote from its list
//!   of references alone (what `git ls-remote` shows), and the commit it
//!   names is fetched unless the database holds it already.
//!
//!   | reference | resolves to |
//!   |---|---|
//!   | none | `HEAD` of the remote |
//!   | `branch = "b"` | `refs/heads/b` |
//!   | `tag = "t"` | `refs/tags/t`; an annotated tag is followed to its commit |
//!   | `rev = "refs/..."` | that reference (`refs/pull/12/head`) |
//!   | `rev = "<full id>"` | that commit |
//!   | `rev = "name"` | the tag, else the branch of that name |
//!   | `rev = "<short id>"` | the one commit whose id starts so, after a full fetch |
//!
//! # What is fetched
//!
//! One commit, without its history (a shallow fetch of depth 1): a build
//! needs the tree and nothing else. The commits the database already holds
//! are offered to the remote, so a later commit of the same repository costs
//! what changed. A commit named by its id is asked for by id, which the
//! large hosts allow; a remote that refuses is fetched in full (every branch
//! and tag, with history), as it is for a short id, which only the objects
//! can resolve. cargo fetches full history unless told otherwise.
//!
//! # The cache
//!
//! Everything is under `$CARGO_HOME/ship/git/`, apart from cargo's own
//! `$CARGO_HOME/git/`:
//!
//! ```text
//! db/<name>-<hash>/              the database of one repository: a puregit
//!                                repository (objects and refs in `.git/`)
//!                                whose work tree is never used
//! db/<name>-<hash>.lock          locked while that repository is fetched
//!                                into or checked out from
//! checkouts/<name>-<hash>/<commit>/     the tree of that commit
//! checkouts/<name>-<hash>/<commit>.ok   written once the tree is complete
//! checkouts/<name>-<hash>/.tmp-*        a checkout being written
//! ```
//!
//! `<name>` is the last part of the URL and `<hash>` the start of the
//! SHA-256 of the canonical URL ([`canonical_url`]), so that the spellings of
//! one repository share a database. `<commit>` is the full id.
//!
//! In the database, `refs/ship/commit/<id>` marks a commit that is there
//! with its whole tree, and `refs/ship/{head,branch/*,tag/*,rev/*}` keep what
//! each reference last resolved to, for the offline mode.
//!
//! A checkout is written under a temporary name, renamed to its commit, and
//! only then marked with its `.ok` file: a directory without the mark is
//! never used, and is written again. The time of the mark is when the
//! checkout was last used, to the day: using a checkout whose mark is more
//! than a day old sets it to now. Whoever removes a checkout must remove
//! the mark first. Two `ship` processes (or threads) wanting the same
//! repository take turns on its lock file; the second finds the work done.
//!
//! A checkout holds the files of the tree and no `.git`: regular files with
//! their executable bit, symbolic links as links on Unix (as files holding
//! the target elsewhere, like git without link support), and the submodules
//! `.gitmodules` describes, recursively, each from its own database (a
//! relative submodule URL is taken from the URL of the repository holding
//! it; `update = none` is honoured). How the files are written is in
//! `checkout`: nothing a repository holds can make a write land outside its
//! checkout.
//! On Windows a tree with a name Windows cannot hold (a device such as
//! `aux.rs`, a character it reserves, a trailing dot or space) is refused,
//! as git refuses it there.
//!
//! # Network
//!
//! - `https://` and `http://` are the smart protocol (v2 when the server
//!   has it), through the proxy the environment names: see `http`. A
//!   server that asks for a user name and a password gets those of the URL
//!   or of the user's credential helpers, as with cargo: see
//!   `credentials`.
//! - `file://` is another repository of this machine, read directly:
//!   `file:///path`, with `%XX` decoded; on Windows `file:///C:/dir/repo`,
//!   and what cargo and git also take there (`file://C:/dir/repo`,
//!   backslashes, a `\\?\` prefix, `file://server/share/repo`).
//! - `ssh://` and, for a submodule, `user@host:path` run the user's `ssh`:
//!   see `ssh`. (In a manifest cargo refuses the second, and so does ship.)
//! - `git://` is refused with a message.
//! - With [`Options::offline`], nothing is fetched: a locked commit must be
//!   in the database, and a reference resolves to what it did last time.
//!
//! # Differences from cargo
//!
//! - The cache is ship's own; cargo's databases and checkouts are not used
//!   nor written.
//! - Fetches are shallow.
//! - SSH is always the `ssh` program, with what the user configured for it
//!   and for git; cargo has a client of its own unless
//!   `net.git-fetch-with-cli` is set, a key that ship ignores.
//! - Git LFS files stay pointers, and `.gitattributes` filters (line
//!   endings, `export-ignore`) are not applied; cargo applies neither.

mod checkout;
mod credentials;
mod http;
mod remote;
mod search;
mod ssh;

#[cfg(test)]
pub(crate) mod tests;

pub use crate::lock::GitReference;
// Nothing uses the re-exports until the engine is joined; drop this then.
#[allow(unused_imports)]
#[cfg(test)]
pub use search::find_package;
pub use search::{Found, packages};
pub(crate) use ssh::is_scp_like;

use crate::install::download::hex;
use crate::install::unpack::{self, Made};
use credentials::without_password;
use puregit::Repository;
use puregit::object::Object;
use puregit::oid::{HashAlgo, ObjectId};
use puregit::refs::Reference;
use remote::Remote;
use std::fs::{self, File};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use toctou::Dir;

/// How old the mark of a checkout may get before using the checkout sets
/// its time to now: the collection of the cache ([`crate::gc`]) reads that
/// time as "last used", whatever the file system does with access times.
const MARK_REFRESH: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// How deep submodules may nest.
const MAX_SUBMODULE_DEPTH: usize = 8;

/// How [`Cache::checkout`] goes about it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Do not use the network: fail if what is asked for is not in the
    /// cache (cargo's `--offline`).
    pub offline: bool,
    /// Print nothing. Otherwise a line on the standard error says when a
    /// repository is fetched, or waited for.
    pub quiet: bool,
}

/// A commit of a repository, checked out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// The directory holding the tree of the commit. Shared and kept: it
    /// is not to be written to.
    pub dir: PathBuf,
    /// The full id of the commit, for the lock file.
    pub commit: String,
}

/// Makes the remote for a URL, given the references that will be looked at
/// (as prefixes): the network, or a stand-in for tests.
type Connector = Box<dyn Fn(&str, &[String]) -> Result<Remote, String> + Send + Sync>;

/// The cache of git repositories and their checkouts (see the module
/// documentation for its layout).
pub struct Cache {
    root: PathBuf,
    connect: Connector,
}

impl Cache {
    /// ship's cache: `$CARGO_HOME/ship/git`.
    pub fn open() -> Result<Cache, String> {
        let home = crate::config::cargo_home()
            .ok_or("cannot find the cargo home directory: set CARGO_HOME")?;
        Ok(Cache::at(home.join("ship").join("git")))
    }

    /// A cache in the directory `root`, created when first written to.
    pub fn at(root: impl Into<PathBuf>) -> Cache {
        Cache {
            root: root.into(),
            connect: Box::new(Remote::connect),
        }
    }

    /// The directory of the cache.
    #[cfg(test)]
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Makes the tree of a commit of the repository at `url` available as a
    /// directory.
    ///
    /// The commit is `precise` (a full commit id, as a lock file has it)
    /// when given; otherwise the one `reference` names on the remote now.
    /// With `precise` and that commit already checked out, the network is
    /// not used. See the module documentation.
    pub fn checkout(
        &self,
        url: &str,
        reference: &GitReference,
        precise: Option<&str>,
        options: &Options,
    ) -> Result<Checkout, String> {
        self.checkout_inner(url, reference, precise, options)
            .map_err(|e| format!("git repository {}: {e}", without_password(url)))
    }

    /// The checkout of the commit `commit` (a full id) of the repository at
    /// `url`, if it is in the cache. Nothing is fetched or written.
    pub fn cached(&self, url: &str, commit: &str) -> Option<PathBuf> {
        self.ready(&ident(url), &parse_commit(commit).ok()?)
    }

    fn checkout_inner(
        &self,
        url: &str,
        reference: &GitReference,
        precise: Option<&str>,
        options: &Options,
    ) -> Result<Checkout, String> {
        let ident = ident(url);
        let precise = precise.map(parse_commit).transpose()?;
        let done = |dir: PathBuf, commit: &ObjectId| Checkout {
            dir,
            commit: commit.to_hex(),
        };
        if let Some(commit) = &precise
            && let Some(dir) = self.ready(&ident, commit)
        {
            return Ok(done(dir, commit));
        }

        let mut locked = Vec::new();
        let _lock = self.lock(&ident, &mut locked, options)?;
        let mut db = self.open_db(&ident)?;
        let commit = match precise {
            Some(commit) => self.ensure_commit(url, &ident, &mut db, commit, options)?,
            None => self.resolve(url, &ident, &mut db, reference, options)?,
        };
        // Another ship may have checked it out while this one waited.
        if let Some(dir) = self.ready(&ident, &commit) {
            return Ok(done(dir, &commit));
        }
        let db = db.ok_or("the database of the repository is missing")?;
        let dir = self.build(url, &ident, &db, &commit, &mut locked, options)?;
        Ok(done(dir, &commit))
    }

    fn db_path(&self, ident: &str) -> PathBuf {
        self.root.join("db").join(ident)
    }

    fn checkouts_path(&self, ident: &str) -> PathBuf {
        self.root.join("checkouts").join(ident)
    }

    /// The checkout of `commit`, if it is complete.
    fn ready(&self, ident: &str, commit: &ObjectId) -> Option<PathBuf> {
        let parent = self.checkouts_path(ident);
        let hex = commit.to_hex();
        let mark = parent.join(format!("{hex}.ok"));
        let meta = fs::metadata(&mark).ok().filter(|meta| meta.is_file())?;
        let dir = parent.join(hex);
        if !dir.is_dir() {
            return None;
        }
        // The time of the mark says when the checkout was last used, for
        // the collection of the cache: set to now when it is a day old.
        let now = SystemTime::now();
        let stale = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > MARK_REFRESH);
        if stale && let Ok(file) = File::options().write(true).open(&mark) {
            // Best effort: a cache that cannot be written is still read.
            let _ = file.set_modified(now);
        }
        Some(dir)
    }

    /// Takes the lock of a repository, waiting for another `ship` that has
    /// it. `locked` are the repositories this checkout holds already (a
    /// repository that is its own submodule): those are not locked twice.
    fn lock(
        &self,
        ident: &str,
        locked: &mut Vec<String>,
        options: &Options,
    ) -> Result<Option<File>, String> {
        if locked.iter().any(|held| held == ident) {
            return Ok(None);
        }
        let dir = self.root.join("db");
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        // The lock file stays: it cannot be removed without a race between
        // two waiting processes.
        let path = dir.join(format!("{ident}.lock"));
        let fail = |e: &dyn std::fmt::Display| format!("cannot lock {}: {e}", path.display());
        let file = File::create(&path).map_err(|e| fail(&e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                if !options.quiet {
                    eprintln!("ship: waiting for another ship that is using this git repository");
                }
                file.lock().map_err(|e| fail(&e))?;
            }
            Err(fs::TryLockError::Error(e)) => return Err(fail(&e)),
        }
        locked.push(ident.to_string());
        Ok(Some(file))
    }

    /// The database of a repository, if it has one.
    fn open_db(&self, ident: &str) -> Result<Option<Repository>, String> {
        let path = self.db_path(ident);
        if !path.join(".git").join("HEAD").is_file() {
            return Ok(None);
        }
        remote::open_repository(&path).map(Some)
    }

    /// The database of a repository, created for the object format `algo`
    /// if it has none.
    fn init_db<'a>(
        &self,
        ident: &str,
        db: &'a mut Option<Repository>,
        algo: HashAlgo,
    ) -> Result<&'a mut Repository, String> {
        if db.is_none() {
            let path = self.db_path(ident);
            let fail = |e: &dyn std::fmt::Display| format!("cannot create {}: {e}", path.display());
            fs::create_dir_all(&path).map_err(|e| fail(&e))?;
            *db = Some(Repository::init_with(&path, algo).map_err(|e| fail(&e))?);
        }
        let db = db.as_mut().expect("just created");
        if db.algo() != algo {
            return Err(format!(
                "the repository uses {} object ids, and its database in the cache {}",
                algo.name(),
                db.algo().name()
            ));
        }
        Ok(db)
    }

    /// Connects to the repository at `url` to resolve `reference`, or with
    /// `None` to fetch a commit by its id.
    fn connect(
        &self,
        url: &str,
        reference: Option<&GitReference>,
        options: &Options,
    ) -> Result<Remote, String> {
        if !options.quiet {
            eprintln!("ship: fetching git repository {}", without_password(url));
        }
        // A commit that cannot be had by its id is looked for behind the
        // branches and tags; so is a short id.
        let all = || vec!["refs/heads/".to_string(), "refs/tags/".to_string()];
        let prefixes = match reference {
            Some(GitReference::DefaultBranch) => vec!["HEAD".to_string()],
            Some(GitReference::Branch(name)) => vec![format!("refs/heads/{name}")],
            Some(GitReference::Tag(name)) => vec![format!("refs/tags/{name}")],
            Some(GitReference::Rev(rev)) if rev.starts_with("refs/") => vec![rev.clone()],
            Some(GitReference::Rev(_)) | None => all(),
        };
        (self.connect)(url, &prefixes)
    }

    /// Has the commit `commit` in the database, fetching it if it is not.
    fn ensure_commit(
        &self,
        url: &str,
        ident: &str,
        db: &mut Option<Repository>,
        commit: ObjectId,
        options: &Options,
    ) -> Result<ObjectId, String> {
        if db.as_ref().is_some_and(|db| has_commit(db, &commit)) {
            return Ok(commit);
        }
        if options.offline {
            return Err(format!(
                "commit {commit} is not in the cache, and ship is offline"
            ));
        }
        let mut remote = self.connect(url, None, options)?;
        let db = self.init_db(ident, db, commit.algo())?;
        if remote.algo()? != commit.algo() {
            return Err(format!(
                "commit {commit} is not an object id of this repository"
            ));
        }
        fetch_commit(&mut remote, db, commit)
    }

    /// The commit `reference` names: on the remote, or offline the one it
    /// named last time. The commit is in the database when this returns.
    fn resolve(
        &self,
        url: &str,
        ident: &str,
        db: &mut Option<Repository>,
        reference: &GitReference,
        options: &Options,
    ) -> Result<ObjectId, String> {
        let memo = memo_ref(reference);
        if options.offline {
            let last = db.as_ref().and_then(|db| {
                let commit = db.refs().resolve(memo.as_deref()?).ok()?;
                has_commit(db, &commit).then_some(commit)
            });
            return last.ok_or_else(|| {
                format!(
                    "{} is not known to the cache, and ship is offline",
                    describe(reference)
                )
            });
        }
        let mut remote = self.connect(url, Some(reference), options)?;
        let algo = remote.algo()?;
        let target = pick(&mut remote, reference, algo)?;
        let db = self.init_db(ident, db, algo)?;
        let commit = match target {
            Target::Object(id) => match peel(db, &id) {
                // What the reference names has not moved since it was
                // fetched.
                Ok((commit, _)) if has_commit(db, &commit) => commit,
                _ => fetch_commit(&mut remote, db, id)?,
            },
            Target::Prefix(prefix) => {
                let all = remote.branches_and_tags()?;
                if !all.is_empty() {
                    remote.fetch(db, &all, &held(db), false)?;
                }
                let commit = find_prefix(db, &prefix)?;
                mark(db, &commit)?
            }
        };
        if let Some(memo) = memo {
            // Only a convenience for the offline mode.
            let _ = set_ref(db, &memo, &commit);
        }
        Ok(commit)
    }

    /// Checks `commit` out of `db` and returns the directory.
    fn build(
        &self,
        url: &str,
        ident: &str,
        db: &Repository,
        commit: &ObjectId,
        locked: &mut Vec<String>,
        options: &Options,
    ) -> Result<PathBuf, String> {
        let parent_path = self.checkouts_path(ident);
        let hex = commit.to_hex();
        let final_path = parent_path.join(&hex);
        let fail = |e: &dyn std::fmt::Display| format!("cannot check out {hex}: {e}");
        fs::create_dir_all(&parent_path).map_err(|e| fail(&e))?;

        // What an interrupted checkout left: with the lock of the
        // repository held, nobody is using it.
        if let Ok(entries) = fs::read_dir(&parent_path) {
            for entry in entries.flatten() {
                if entry.file_name().as_encoded_bytes().starts_with(b".tmp-") {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        if fs::symlink_metadata(&final_path).is_ok() {
            fs::remove_dir_all(&final_path).map_err(|e| fail(&e))?;
        }

        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp_name = format!(".tmp-{}-{unique:09}", std::process::id());
        let tmp = Scratch(parent_path.join(&tmp_name));
        let parent = unpack::open_dir(&parent_path)?;
        parent
            .create_dir(tmp_name.as_str(), 0o755)
            .map_err(|e| fail(&e))?;
        let dir = parent.open_dir(tmp_name.as_str()).map_err(|e| fail(&e))?;

        let (_, tree) = peel(db, commit)?;
        let mut made = Made::default();
        self.write(url, db, &tree, &dir, "", &mut made, locked, options, 0)?;

        // Into place in one step (Windows does not rename an open
        // directory), then the mark.
        drop(dir);
        parent
            .rename(tmp_name.as_str(), &parent, hex.as_str())
            .map_err(|e| fail(&e))?;
        drop(tmp);
        fs::write(
            parent_path.join(format!("{hex}.ok")),
            format!("{}\n", without_password(url)),
        )
        .map_err(|e| fail(&e))?;
        Ok(final_path)
    }

    /// Writes the tree `tree` of the repository at `url` under `prefix` in
    /// `dir`, then its submodules in their directories.
    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        url: &str,
        db: &Repository,
        tree: &ObjectId,
        dir: &Dir,
        prefix: &str,
        made: &mut Made,
        locked: &mut Vec<String>,
        options: &Options,
        depth: usize,
    ) -> Result<(), String> {
        let gitlinks = checkout::write_tree(db, tree, dir, prefix, made)?;
        if gitlinks.is_empty() {
            return Ok(());
        }
        let modules = gitmodules(db, tree);
        for link in gitlinks {
            // As git does: a submodule is what `.gitmodules` describes;
            // another commit entry stays an empty directory.
            let inner = link.path.strip_prefix(prefix).unwrap_or(&link.path);
            let inner = inner.trim_start_matches('/');
            let Some(module) = modules.iter().find(|m| m.path == inner && !m.skip) else {
                continue;
            };
            let fail = |e: String| format!("submodule {}: {e}", link.path);
            if depth >= MAX_SUBMODULE_DEPTH {
                return Err(fail("submodules nest too deep".to_string()));
            }
            let sub_url = checkout::submodule_url(url, &module.url);
            let sub_ident = ident(&sub_url);
            let held = locked.len();
            let sub_db = {
                let _lock = self.lock(&sub_ident, locked, options).map_err(fail)?;
                let mut sub_db = self.open_db(&sub_ident).map_err(fail)?;
                self.ensure_commit(&sub_url, &sub_ident, &mut sub_db, link.commit, options)
                    .map_err(|e| fail(format!("{}: {e}", without_password(&sub_url))))?;
                sub_db.ok_or_else(|| fail("its database is missing".to_string()))?
            };
            locked.truncate(held);
            let (_, sub_tree) = peel(&sub_db, &link.commit).map_err(fail)?;
            self.write(
                &sub_url,
                &sub_db,
                &sub_tree,
                dir,
                &link.path,
                made,
                locked,
                options,
                depth + 1,
            )?;
        }
        Ok(())
    }
}

/// A directory removed when dropped, if it is still there.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The URL of a repository in the form that names its place in the cache,
/// so that the ways to write one repository share it. As cargo does:
///
/// - the scheme and the host are lowercased;
/// - a trailing `/`, then a trailing `.git`, are dropped;
/// - for `github.com`, which ignores case, the path is lowercased too and
///   the scheme is `https`.
///
/// The URL that is fetched is the one the manifest wrote, not this one.
pub fn canonical_url(url: &str) -> String {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.trim_end_matches('/').to_string();
    };
    let (authority, path) = match rest.find('/') {
        Some(slash) => rest.split_at(slash),
        None => (rest, ""),
    };
    // `user@Host:port`: only the host ignores case.
    let (user, host) = match authority.rfind('@') {
        Some(at) => authority.split_at(at + 1),
        None => ("", authority),
    };
    let host = host.to_ascii_lowercase();
    let mut scheme = scheme.to_ascii_lowercase();
    let mut path = path.to_string();
    if host == "github.com" {
        scheme = "https".to_string();
        path = path.to_lowercase();
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    format!("{scheme}://{user}{host}{path}")
}

/// The name of a repository in the cache: `<name>-<hash>`.
fn ident(url: &str) -> String {
    let canonical = canonical_url(url);
    let last = canonical.rsplit('/').next().unwrap_or("");
    let name: String = last
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(40)
        .collect();
    let name = match name.trim_start_matches('.') {
        "" => "repo",
        name => name,
    };
    let hash = hex(&purecrypto::hash::sha256(canonical.as_bytes()));
    format!("{name}-{}", &hash[..16])
}

/// Reads a full commit id, of either object format.
fn parse_commit(text: &str) -> Result<ObjectId, String> {
    let algo = match text.len() {
        40 => HashAlgo::Sha1,
        64 => HashAlgo::Sha256,
        _ => return Err(format!("`{text}` is not a full commit id")),
    };
    // Lowercase, as the names in the cache are.
    ObjectId::from_hex(algo, &text.to_ascii_lowercase())
        .map_err(|_| format!("`{text}` is not a full commit id"))
}

/// What a reference is, for messages.
fn describe(reference: &GitReference) -> String {
    match reference {
        GitReference::DefaultBranch => "the default branch".to_string(),
        GitReference::Branch(name) => format!("the branch `{name}`"),
        GitReference::Tag(name) => format!("the tag `{name}`"),
        GitReference::Rev(name) => format!("the revision `{name}`"),
    }
}

/// The reference of the database that remembers what `reference` resolved
/// to, if its name can be one.
fn memo_ref(reference: &GitReference) -> Option<String> {
    let name = match reference {
        GitReference::DefaultBranch => "refs/ship/head".to_string(),
        GitReference::Branch(name) => format!("refs/ship/branch/{name}"),
        GitReference::Tag(name) => format!("refs/ship/tag/{name}"),
        GitReference::Rev(name) => format!("refs/ship/rev/{name}"),
    };
    puregit::refs::is_valid_ref_name(&name).then_some(name)
}

/// What to fetch for a reference.
enum Target {
    /// This object: a commit, or a tag to follow.
    Object(ObjectId),
    /// The commit whose id starts so.
    Prefix(String),
}

/// What `reference` names among the references of the remote (see the
/// table in the module documentation).
fn pick(remote: &mut Remote, reference: &GitReference, algo: HashAlgo) -> Result<Target, String> {
    let missing = || format!("the repository has no {}", &describe(reference)[4..]);
    let named = |remote: &mut Remote, name: String| {
        let found = remote.reference(&name)?;
        found.map(Target::Object).ok_or_else(missing)
    };
    match reference {
        GitReference::DefaultBranch => remote
            .reference("HEAD")?
            .map(Target::Object)
            .ok_or_else(|| "the repository has no default branch (is it empty?)".to_string()),
        GitReference::Branch(name) => named(remote, format!("refs/heads/{name}")),
        GitReference::Tag(name) => named(remote, format!("refs/tags/{name}")),
        GitReference::Rev(rev) if rev.starts_with("refs/") => named(remote, rev.clone()),
        GitReference::Rev(rev) => {
            let is_hex = !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_hexdigit());
            if is_hex && rev.len() == algo.hex_len() {
                return parse_commit(rev).map(Target::Object);
            }
            for name in [format!("refs/tags/{rev}"), format!("refs/heads/{rev}")] {
                if let Some(id) = remote.reference(&name)? {
                    return Ok(Target::Object(id));
                }
            }
            if is_hex && rev.len() >= 4 {
                Ok(Target::Prefix(rev.to_ascii_lowercase()))
            } else {
                Err(missing())
            }
        }
    }
}

/// The commit `id` is, or the commit the tag `id` leads to, with its tree.
fn peel(db: &Repository, id: &ObjectId) -> Result<(ObjectId, ObjectId), String> {
    let mut id = *id;
    // A tag of a tag of ...: not for ever.
    for _ in 0..16 {
        match db.read_object(&id) {
            Ok(Object::Commit(commit)) => return Ok((id, commit.tree)),
            Ok(Object::Tag(tag)) => id = tag.object,
            Ok(_) => break,
            Err(e) => return Err(format!("cannot read object {id}: {e}")),
        }
    }
    Err(format!("object {id} is not a commit"))
}

fn commit_ref(commit: &ObjectId) -> String {
    format!("refs/ship/commit/{commit}")
}

/// Whether `db` holds `commit` with its whole tree: only then is it marked.
fn has_commit(db: &Repository, commit: &ObjectId) -> bool {
    db.refs().resolve(&commit_ref(commit)).is_ok()
}

/// The commits `db` holds.
fn held(db: &Repository) -> Vec<ObjectId> {
    let Ok(refs) = db.refs().list() else {
        return Vec::new();
    };
    let marks = refs
        .into_iter()
        .filter(|(name, _)| name.starts_with("refs/ship/commit/"));
    marks.map(|(_, id)| id).collect()
}

/// Sets a reference of the database. A lock file an interrupted `ship`
/// left for it is removed: the lock of the repository is held.
fn set_ref(db: &Repository, name: &str, id: &ObjectId) -> Result<(), String> {
    let value = Reference::Direct(*id);
    if db.refs().update(name, &value).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(db.git_dir().join(format!("{name}.lock")));
    db.refs()
        .update(name, &value)
        .map_err(|e| format!("cannot write {name}: {e}"))
}

/// Checks that the commit `id` leads to is in `db` with its whole tree, and
/// marks it so. Returns the commit.
fn mark(db: &Repository, id: &ObjectId) -> Result<ObjectId, String> {
    let (commit, tree) = peel(db, id)?;
    let missing = puregit::walk::missing_tree_objects(db.objects(), &tree)
        .map_err(|e| format!("cannot read the tree of {commit}: {e}"))?;
    if !missing.is_empty() {
        return Err(format!(
            "the remote did not send {} of the objects of commit {commit}",
            missing.len()
        ));
    }
    set_ref(db, &commit_ref(&commit), &commit)?;
    Ok(commit)
}

/// Fetches the object `want` (a commit, or a tag leading to one) into `db`
/// and returns the commit.
fn fetch_commit(
    remote: &mut Remote,
    db: &mut Repository,
    want: ObjectId,
) -> Result<ObjectId, String> {
    let haves = held(db);
    // The one commit, by its id.
    let direct = remote.fetch(db, &[want], &haves, true);
    if direct.is_ok() && peel(db, &want).is_ok() {
        return mark(db, &want);
    }
    // The remote may only serve what its references name: all of them
    // then, with their history, which holds the commit if anything does.
    let all = remote.branches_and_tags()?;
    let full = match all.is_empty() {
        true => Err("it has no branch nor tag".to_string()),
        false => remote.fetch(db, &all, &haves, false),
    };
    if peel(db, &want).is_ok() {
        return mark(db, &want);
    }
    Err(match (direct, full) {
        (Err(direct), Err(full)) => format!("cannot fetch {want}: {direct}; and in full: {full}"),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => format!("cannot fetch {want}: {e}"),
        (Ok(()), Ok(())) => format!("commit {want} is not in the repository"),
    })
}

/// The one commit of `db` whose id starts with `prefix`.
fn find_prefix(db: &Repository, prefix: &str) -> Result<ObjectId, String> {
    let ids = db.loose_object_ids().map_err(|e| e.to_string())?;
    let mut commits = ids.into_iter().filter(|id| {
        id.to_hex().starts_with(prefix) && matches!(db.read_object(id), Ok(Object::Commit(_)))
    });
    match (commits.next(), commits.next()) {
        (Some(commit), None) => Ok(commit),
        (Some(_), Some(_)) => Err(format!(
            "short object ID {prefix} is ambiguous: several commits start so"
        )),
        (None, _) => Err(format!("the repository has no revision `{prefix}`")),
    }
}

/// The submodules the `.gitmodules` file of a tree describes.
fn gitmodules(db: &Repository, tree: &ObjectId) -> Vec<checkout::Module> {
    let Ok(Object::Tree(tree)) = db.read_object(tree) else {
        return Vec::new();
    };
    let file = tree
        .get(b".gitmodules")
        .filter(|entry| !entry.mode.is_tree());
    match file.map(|entry| db.read_object(&entry.id)) {
        Some(Ok(Object::Blob(data))) => checkout::parse_gitmodules(&String::from_utf8_lossy(&data)),
        _ => Vec::new(),
    }
}
