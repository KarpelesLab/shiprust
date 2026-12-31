//! The crates.io registry: the sparse index and crate downloads.
//!
//! A [`Registry`] answers the two questions a build has for crates.io:
//!
//! - which versions of a crate exist, and what each depends on
//!   ([`Registry::query_many`]): the resolver's
//!   question, answered from the sparse index at <https://index.crates.io/>;
//! - where the source of a version is ([`Registry::download_many`]): the
//!   `.crate` file is downloaded, checked
//!   against its SHA-256 and unpacked; the answer is the unpacked directory.
//!
//! The second does not need the first: a [`CrateRef`] is a name, a version
//! and a checksum, which is what a lock file records. A build with a lock
//! file whose crates are all unpacked makes no request at all
//! ([`Registry::source_dir`] does not even take a lock); one that misses
//! some crates asks for the registry's `config.json` and for those crates.
//!
//! # The cache
//!
//! Everything is kept under `$CARGO_HOME/ship/registry/crates.io/`. cargo's
//! own `registry` directory is never read or written.
//!
//! ```text
//! index/config.json            the registry's configuration
//! index/se/rd/serde            index files, at their path in the index
//! index/3/s/syn
//! crates/serde-1.0.0.crate     downloaded crate files, checksum verified
//! src/serde-1.0.0/             unpacked sources; usable once they hold .ship-ok
//! locks/serde-1.0.0.lock       held while a crate is downloaded and unpacked
//! summaries/se/rd/serde/1.0.0.json   the resolver's: one version's index line
//! ```
//!
//! Index files are kept with the `ETag` and `Last-Modified` the server sent
//! (see [`cache`]). Like cargo, `ship` asks the server about every index
//! file it consults, once per [`Registry`]: with a cached copy the request
//! is conditional (`If-None-Match`, or `If-Modified-Since`) and the usual
//! answer is an empty `304 Not Modified`. Nothing is taken as fresh by age.
//!
//! [`Options::offline`] answers from the cache alone; what is not there is
//! an [`Error::Offline`] that names it.
//!
//! `summaries/` is not this module's: the resolver ([`crate::resolve`])
//! keeps there, at `summaries/<index path>/<version>.json`, the index line
//! of each version a resolution selected (one line of JSON, as in the index
//! file, written once and never changed: a published version does not
//! change, but for `yanked`). A resolution whose lock file still holds
//! reads those few hundred small files instead of whole index files, and
//! asks the registry nothing. Nothing here reads or removes them; they can
//! be deleted at any time, at the cost of the requests they saved.
//!
//! # Downloads
//!
//! A crate file is downloaded under a temporary name and gets its final
//! name only once its SHA-256 is the one asked for; a file already in the
//! cache is hashed again before it is used. It is unpacked into a temporary
//! directory ([`source`]) which is renamed to `src/<name>-<version>` in one
//! step, with a `.ship-ok` file inside; a directory without that file is not
//! used, and is replaced. All of this happens with an exclusive lock on the
//! crate's lock file, so that threads and other `ship` processes asking for
//! the same crate wait for the first and use its result. Different crates
//! do not wait for each other.
//!
//! # Concurrency
//!
//! [`Registry::query_many`] and [`Registry::download_many`] run on up to
//! [`Options::connections`] threads and report progress to a callback, on
//! the calling thread: for every item that is ready, as bytes arrive, and
//! several times a second when nothing happens, so that what shows the
//! progress is not frozen while a request waits or is made again.
//!
//! Connections are [`rsurl`]'s ([`http`] says what was measured): all the
//! threads share one HTTP/2 connection per host, through a proxy too.
//!
//! # A network that does not answer
//!
//! No request waits long for nothing ([`http`] has the details): an attempt
//! is given up when the connection does not open, or the other side stays
//! silent, for 3 seconds (up to 12 when the network proves slow), and made
//! again on a new connection; a request fails after 28 seconds of that, or
//! four refusals. After a silence fewer requests run at once, and none for
//! a moment. When nothing answers at all the rest fail at once: a registry
//! that cannot be reached costs about half a minute, whatever the number
//! of crates. One that did answer, then stops, is waited for three times
//! as long.
//! [`Stats::retries`] counts the attempts made again.
//!
//! # Other registries, and crates.io replaced
//!
//! A [`Registry`] is one index and one cache directory. crates.io is at
//! `ship/registry/crates.io`; [`Options::for_index`] gives the options of
//! another sparse registry (`[registries.<name>] index =
//! "sparse+https://..."`, whose names [`Options::registries`] holds), kept
//! in a directory of its own, named after its URL.
//!
//! `[source.crates-io] replace-with = "<name>"` has crates.io's packages
//! come from somewhere else, the lock file naming crates.io all the same.
//! [`Options::from_config`] follows it to what `[source.<name>]` says:
//!
//! - `registry = "sparse+https://..."` (or a `[registries]` name): a
//!   mirror. The options are simply those of that index.
//! - `local-registry = "<dir>"`: a directory with an `index/` laid out as
//!   a registry's and the `<name>-<version>.crate` files next to it
//!   ([`Options::local`]). Nothing is requested; crate files are still
//!   checked and unpacked into the cache.
//! - `directory = "<dir>"`: unpacked packages, as `cargo vendor` leaves
//!   them ([`Options::replacement`]). Those are not this module's: the
//!   resolver reads them (`resolve::dir_source`).
//!
//! A git repository or another registry replaced by such a directory
//! (`[source."git+URL?tag=v1"] git = "URL"`, `tag = "v1"`, `replace-with =
//! "vendored-sources"`: what `cargo vendor` says to write) is an
//! [`Options::replaced`], for the resolver too.
//!
//! Every `[source]` table is checked, used or not, with cargo's errors: one
//! location each, a string where there has to be one, no two sources at
//! one place. A `replace-with` that leads nowhere or in a circle is an
//! error as soon as the configuration is read; cargo only finds it when a
//! package of that source is wanted.
//!
//! # Not supported yet
//!
//! Each of these is an [`Error::Unsupported`]: a registry with a git index
//! (`registries.crates-io.protocol = "git"`, an index URL without
//! `sparse+`), the replacement of a source other than crates.io by
//! anything but a directory, and a replacement by a git repository.
//!
//! # Authentication and the web API
//!
//! A registry whose `config.json` says `auth-required` gets the token of
//! [`auth`] in the `Authorization` header of every request for its index
//! and its crate files; one that answers 401 for `config.json` itself is
//! asked again with the token. No other registry is ever sent a token by
//! this module. [`api`] is the registry's web API (publish, yank, owners,
//! search), which `ship publish` and its like use.
//!
//! # Configuration
//!
//! - `net.offline` (cargo's key, or `CARGO_NET_OFFLINE`): do not use the
//!   network.
//! - `[ship] registry-connections` (16): how many requests run at once.
//! - The proxy environment variables (`https_proxy`, `no_proxy`, ...) are
//!   honoured.

pub mod api;
pub mod auth;
pub mod cache;
pub mod http;
pub mod index;
pub mod source;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tunnel_tests;

// Not all used until the resolver is joined.
#[allow(unused_imports)]
pub use index::{CrateRef, Dep, DepKind, IndexEntry, IndexFile, RegistryConfig};

use crate::config::Config;
use crate::install::unpack;
use http::Reply;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

/// The sparse index of crates.io.
pub const CRATES_IO_INDEX: &str = "https://index.crates.io";

/// The most an index file may weigh (the largest are a few MiB).
const MAX_INDEX_FILE: u64 = 256 << 20;
/// The most a crate file may weigh (crates.io accepts 10 MiB by default,
/// more for some crates).
const MAX_CRATE_FILE: u64 = 2 << 30;
/// How many requests run at once by default.
const DEFAULT_CONNECTIONS: usize = 16;
/// How old the marker of an unpacked source gets before using the source
/// sets its time again.
const MARKER_REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a batch call stays silent at most: when nothing happened for
/// this long, its progress callback is called all the same.
const HEARTBEAT: Duration = Duration::from_millis(200);

/// Why the registry could not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Something `ship` does not do yet (another registry, source
    /// replacement, ...). The message says what.
    Unsupported(String),
    /// Offline, and this is not in the cache: what is missing.
    Offline(String),
    /// A crate file is not the one the index (or the lock file) describes.
    /// Nothing was kept or unpacked.
    Checksum {
        /// `<name>-<version>`.
        krate: String,
        expected: String,
        actual: String,
    },
    /// Anything else: the network, the server, the file system.
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Unsupported(what) => write!(f, "{what} is not supported yet"),
            Error::Offline(what) => write!(
                f,
                "{what} is not in ship's cache, and ship is offline; run again with network access"
            ),
            Error::Checksum {
                krate,
                expected,
                actual,
            } => write!(
                f,
                "the crate file of {krate} does not match its checksum (expected {expected}, got {actual}); it was not used"
            ),
            Error::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(msg: String) -> Error {
        Error::Other(msg)
    }
}

/// A source other than crates.io that the configuration replaces with a
/// directory of unpacked packages: `[source.<name>]` with `git` (and
/// `branch`, `tag` or `rev`) or `registry`, and `replace-with`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaced {
    /// What is replaced.
    pub source: ReplacedSource,
    /// The directory that stands for it.
    pub directory: PathBuf,
}

/// What a [`Replaced`] replaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplacedSource {
    /// The git repository at this URL, followed at this reference.
    Git(String, crate::lock::GitReference),
    /// The registry whose index is written so (`sparse+https://...`).
    Registry(String),
}

/// Where the registry is and how to talk to it.
#[derive(Debug, Clone)]
pub struct Options {
    /// The cache directory (`$CARGO_HOME/ship/registry/crates.io`).
    pub root: PathBuf,
    /// The URL of the sparse index, without a trailing `/`.
    pub index_url: String,
    /// Answer from the cache only.
    pub offline: bool,
    /// How many requests the batch calls run at once.
    pub connections: usize,
    /// When a request is given up, and how many times it is made.
    pub timeouts: http::Timeouts,
    /// The `[patch]` tables of the cargo configuration, for the resolver.
    pub patches: Vec<crate::manifest::PatchTable>,
    /// The registries the configuration names (`[registries.<name>]
    /// index`), with their index as written there, for the resolver.
    pub registries: Vec<(String, String)>,
    /// A directory that stands for the registry: its index is read from
    /// `<dir>/index` and its crate files are in `<dir>`. Nothing is asked
    /// of [`Options::index_url`].
    pub local: Option<PathBuf>,
    /// The name the configuration gives the sparse registry that stands
    /// for crates.io (`[source.crates-io] replace-with`), which is what
    /// cargo's `Updating` and `Downloaded` lines then name.
    pub mirror: Option<String>,
    /// The directory of unpacked packages that replaces crates.io
    /// (`[source.<name>] directory`), for the resolver.
    pub replacement: Option<PathBuf>,
    /// The other sources a directory of unpacked packages replaces (a git
    /// repository, another registry: what `cargo vendor` says to write),
    /// for the resolver.
    pub replaced: Vec<Replaced>,
    /// The configuration, where the token of a registry that requires
    /// authentication is looked for ([`auth`]); without it no token is
    /// ever sent.
    pub credentials: Option<Arc<Config>>,
}

impl Options {
    /// The options for crates.io with its cache at `root`.
    pub fn new(root: PathBuf) -> Options {
        Options {
            root,
            index_url: CRATES_IO_INDEX.to_string(),
            offline: false,
            connections: DEFAULT_CONNECTIONS,
            timeouts: http::Timeouts::default(),
            patches: Vec::new(),
            registries: Vec::new(),
            local: None,
            mirror: None,
            replacement: None,
            replaced: Vec::new(),
            credentials: None,
        }
    }

    /// The options of another sparse registry, whose index is at `url`
    /// (without `sparse+`): the same as these, with a cache directory of
    /// its own next to this one's.
    pub fn for_index(&self, url: &str) -> Options {
        let index_url = url.trim_end_matches('/').to_string();
        Options {
            root: self.root.with_file_name(cache_dir_name(&index_url)),
            connections: self.connections,
            local: None,
            mirror: None,
            replacement: None,
            index_url,
            ..self.clone()
        }
    }

    /// What `Updating` says of the index these options read when they
    /// are the session's: `crates.io index`, or the name of the registry
    /// that stands for crates.io, between backticks.
    pub fn index_shown(&self) -> String {
        match &self.mirror {
            Some(name) => format!("`{name}` index"),
            None => "crates.io index".to_string(),
        }
    }

    /// The name the configuration gives the registry whose sparse index
    /// is at `url` (without `sparse+`), if it has one.
    pub fn registry_name(&self, url: &str) -> Option<&str> {
        self.registries
            .iter()
            .find(|(_, index)| {
                let index = index.strip_prefix("sparse+");
                index.map(|index| index.trim_end_matches('/')) == Some(url.trim_end_matches('/'))
            })
            .map(|(name, _)| name.as_str())
    }

    /// The index of the registry the configuration or the environment
    /// (`CARGO_REGISTRIES_<NAME>_INDEX`) calls `name`, as written there.
    pub fn registry_index(&self, name: &str) -> Option<String> {
        let var = format!(
            "CARGO_REGISTRIES_{}_INDEX",
            name.to_ascii_uppercase().replace('-', "_")
        );
        std::env::var(var)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                self.registries
                    .iter()
                    .find(|(known, _)| known == name)
                    .map(|(_, index)| index.clone())
            })
    }

    /// The options the cargo configuration and the environment ask for.
    /// Configurations `ship` cannot honour yet are an
    /// [`Error::Unsupported`].
    pub fn from_config(cfg: &Config) -> Result<Options, Error> {
        Options::read(cfg, true)
    }

    /// [`Options::from_config`] without the `[source]` replacements of
    /// the configuration: every source is itself. What `ship vendor`
    /// reads its packages from, as `cargo vendor` does.
    pub fn from_config_unreplaced(cfg: &Config) -> Result<Options, Error> {
        Options::read(cfg, false)
    }

    fn read(cfg: &Config, replace: bool) -> Result<Options, Error> {
        let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let setting = |key: &str, var: &str| {
            env(var).or_else(|| match cfg.get(key)? {
                toml::Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            })
        };
        let replaced = setting(
            "source.crates-io.replace-with",
            "CARGO_SOURCE_CRATES_IO_REPLACE_WITH",
        );
        if let Some(protocol) = setting(
            "registries.crates-io.protocol",
            "CARGO_REGISTRIES_CRATES_IO_PROTOCOL",
        ) && protocol != "sparse"
        {
            return Err(Error::Unsupported(format!(
                "the {protocol} index protocol (registries.crates-io.protocol)"
            )));
        }
        let home = crate::config::cargo_home()
            .ok_or_else(|| Error::Other("cannot find the cargo home directory".into()))?;
        let mut options = Options::new(home.join("ship").join("registry").join("crates.io"));
        options.credentials = Some(Arc::new(cfg.clone()));
        options.offline = setting("net.offline", "CARGO_NET_OFFLINE")
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1"));
        if cfg.ship("registry-connections").is_some() {
            options.connections = cfg
                .ship_int("registry-connections")
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (1..=256).contains(n))
                .ok_or_else(|| {
                    Error::Other(
                        "[ship] registry-connections must be a number from 1 to 256".into(),
                    )
                })?;
        }
        if let Some(toml::Value::Table(patch)) = cfg.get("patch") {
            // A path the configuration did not make absolute is taken from
            // the current directory, as one of `--config` is.
            let base = std::env::current_dir().unwrap_or_default();
            let (tables, _) =
                crate::manifest::config_patches(Path::new("the configuration"), patch, &base)
                    .map_err(|e| Error::Other(e.to_string()))?;
            options.patches = tables;
        }
        if let Some(toml::Value::Table(registries)) = cfg.get("registries") {
            for (name, value) in registries {
                if let Some(index) = value.get("index").and_then(toml::Value::as_str) {
                    options.registries.push((name.clone(), index.to_string()));
                }
            }
        }
        if !replace {
            return Ok(options);
        }
        let mut sources = sources(cfg)?;
        if let Some(name) = replaced {
            sources.entry(CRATES_IO.to_string()).or_default().with = Some(name);
        }
        // crates.io first: its cycle is the one to say.
        let stands_for = match sources.get(CRATES_IO) {
            Some(own) if own.with.is_some() || own.location.is_some() => {
                Some(replacement_of(&sources, &options, CRATES_IO)?)
            }
            _ => None,
        };
        for (name, source) in &sources {
            if name == CRATES_IO || source.with.is_none() {
                continue;
            }
            let replaced = match &source.location {
                Some(Location::Git(url, reference)) => {
                    ReplacedSource::Git(url.clone(), reference.clone())
                }
                Some(Location::Registry(index)) => ReplacedSource::Registry(index.clone()),
                // Nothing in a manifest names one of these: this is a step
                // on the way from another source.
                _ => continue,
            };
            match replacement_of(&sources, &options, name) {
                Ok(Replacement::Directory(directory)) => options.replaced.push(Replaced {
                    source: replaced,
                    directory,
                }),
                Ok(_) => {
                    return Err(Error::Unsupported(format!(
                        "replacing a source other than crates.io by anything but a \
                         directory ([source.{name:?}] replace-with)"
                    )));
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(replacement) = stands_for {
            match replacement {
                Replacement::Sparse(url, _) if url.trim_end_matches('/') == CRATES_IO_INDEX => {}
                Replacement::Sparse(url, name) => {
                    options.mirror = Some(name);
                    let mirror = options.for_index(&url);
                    options.root = mirror.root;
                    options.index_url = mirror.index_url;
                }
                Replacement::Local(dir) => {
                    options.root = options
                        .root
                        .with_file_name(cache_dir_name(&format!("local {}", dir.display())));
                    options.local = Some(dir);
                }
                Replacement::Directory(dir) => options.replacement = Some(dir),
            }
        }
        Ok(options)
    }
}

/// What stands for crates.io.
enum Replacement {
    /// A sparse index, without `sparse+`, and the name of the source
    /// that has it.
    Sparse(String, String),
    /// A `local-registry` directory.
    Local(PathBuf),
    /// A `directory` of unpacked packages.
    Directory(PathBuf),
}

/// The name of crates.io among the sources.
const CRATES_IO: &str = "crates-io";

/// Where a `[source.<name>]` is.
#[derive(Debug, PartialEq, Eq)]
enum Location {
    Registry(String),
    Local(PathBuf),
    Directory(PathBuf),
    Git(String, crate::lock::GitReference),
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::lock::GitReference::{Branch, DefaultBranch, Rev, Tag};
        match self {
            Location::Registry(index) if is_crates_io(index) => {
                write!(f, "registry `{CRATES_IO}`")
            }
            Location::Registry(index) => write!(f, "registry `{index}`"),
            Location::Local(dir) => write!(f, "registry `{}`", dir.display()),
            Location::Directory(dir) => write!(f, "dir {}", dir.display()),
            Location::Git(url, reference) => match reference {
                Branch(branch) => write!(f, "{url}?branch={branch}"),
                Tag(tag) => write!(f, "{url}?tag={tag}"),
                Rev(rev) => write!(f, "{url}?rev={rev}"),
                DefaultBranch => f.write_str(url),
            },
        }
    }
}

/// Whether `index` is one of the two ways to write crates.io.
fn is_crates_io(index: &str) -> bool {
    let index = index.trim_end_matches('/');
    index == "https://github.com/rust-lang/crates.io-index"
        || index.strip_prefix("sparse+") == Some(CRATES_IO_INDEX)
}

/// A `[source.<name>]` of the configuration.
#[derive(Debug, Default)]
struct Source {
    /// Where it is; `None` only for crates.io.
    location: Option<Location>,
    /// Its `replace-with`.
    with: Option<String>,
}

/// The `[source]` tables, all of them checked, used or not, with cargo's
/// errors.
fn sources(cfg: &Config) -> Result<BTreeMap<String, Source>, Error> {
    let mut found: BTreeMap<String, Source> = BTreeMap::new();
    let not_a_table = |key: &str, value: &toml::Value, path: &[&str]| {
        Error::Other(format!(
            "invalid configuration for key `{key}`\nexpected a table, but found a {} for \
             `{key}`{}",
            value.type_str(),
            set_in(cfg, path)
        ))
    };
    let tables = match cfg.get("source") {
        None => return Ok(found),
        Some(toml::Value::Table(tables)) => tables,
        Some(other) => return Err(not_a_table("source", other, &["source"])),
    };
    let mut names: Vec<&String> = tables.keys().collect();
    names.sort();
    for name in names {
        let key = format!("source.{name}");
        let table = match &tables[name] {
            toml::Value::Table(table) => table,
            other => return Err(not_a_table(&key, other, &["source", name])),
        };
        let place = |field: &str| set_in(cfg, &["source", name, field]);
        let text = |field: &str| match table.get(field) {
            None => Ok(None),
            Some(toml::Value::String(text)) => Ok(Some(text.clone())),
            Some(other) => Err(Error::Other(format!(
                "`{key}.{field}` expected a string, but found a {}{}",
                other.type_str(),
                place(field)
            ))),
        };
        let url = |field: &str| -> Result<Option<String>, Error> {
            let url = text(field)?;
            match &url {
                Some(text) if !text.contains(':') => Err(Error::Other(format!(
                    "configuration key `{key}.{field}` specified an invalid URL{}\n\nCaused \
                     by:\n  invalid url `{text}`: relative URL without a base",
                    match place(field).strip_prefix(" in ") {
                        Some(place) => format!(" (in {place})"),
                        None => String::new(),
                    }
                ))),
                _ => Ok(url),
            }
        };
        let with = text("replace-with")?;
        let mut locations = Vec::new();
        locations.extend(url("registry")?.map(Location::Registry));
        locations.extend(text("local-registry")?.map(|dir| Location::Local(dir.into())));
        locations.extend(text("directory")?.map(|dir| Location::Directory(dir.into())));
        let git = url("git")?;
        let mut reference = None;
        for (field, make) in [
            (
                "branch",
                crate::lock::GitReference::Branch as fn(String) -> crate::lock::GitReference,
            ),
            ("tag", crate::lock::GitReference::Tag),
            ("rev", crate::lock::GitReference::Rev),
        ] {
            let Some(value) = text(field)? else {
                continue;
            };
            if git.is_none() {
                return Err(Error::Other(format!(
                    "source definition `{key}` specifies `{field}`, but that requires a `git` \
                     key to be specified{}",
                    match place(field).strip_prefix(" in ") {
                        Some(place) => format!(" (in {place})"),
                        None => String::new(),
                    }
                )));
            }
            // The first of them is the one that counts.
            reference.get_or_insert(make(value));
        }
        if let Some(url) = git {
            let reference = reference.unwrap_or(crate::lock::GitReference::DefaultBranch);
            locations.push(Location::Git(url, reference));
        }
        if locations.len() > 1 {
            return Err(Error::Other(format!(
                "more than one source location specified for `{key}`"
            )));
        }
        let location = locations.pop();
        if location.is_none() && name != CRATES_IO {
            return Err(Error::Other(format!(
                "no source location specified for `{key}`, need `registry`, \
                 `local-registry`, `directory`, or `git` defined"
            )));
        }
        if let Some(location) = &location {
            let same = |source: &Source| source.location.as_ref() == Some(location);
            let already = match location {
                Location::Registry(index) if is_crates_io(index) && name != CRATES_IO => {
                    Some(CRATES_IO)
                }
                _ => found
                    .iter()
                    .find(|(_, source)| same(source))
                    .map(|(name, _)| name.as_str()),
            };
            if let Some(already) = already {
                return Err(Error::Other(format!(
                    "source `{name}` defines source {location}, but that source is already \
                     defined by `{already}`\nnote: Sources are not allowed to be defined \
                     multiple times."
                )));
            }
        }
        found.insert(name.clone(), Source { location, with });
    }
    Ok(found)
}

/// Where the configuration sets the key at `path`, as ` in <place>`;
/// nothing when that is not known.
fn set_in(cfg: &Config, path: &[&str]) -> String {
    let sets = |table: &toml::Table| {
        let (first, rest) = path.split_first()?;
        rest.iter()
            .try_fold(table.get(*first)?, |value, key| value.get(*key))
            .map(|_| ())
    };
    cfg.layers()
        .into_iter()
        .find(|(_, table)| sets(table).is_some())
        .map(|(origin, _)| format!(" in {origin}"))
        .unwrap_or_default()
}

/// What the `replace-with` of the source `from` leads to in the end, or
/// `from` itself when it has none.
fn replacement_of(
    sources: &BTreeMap<String, Source>,
    options: &Options,
    from: &str,
) -> Result<Replacement, Error> {
    let mut name = from;
    let mut before = from;
    let mut seen: Vec<&str> = Vec::new();
    loop {
        if seen.contains(&name) {
            return Err(Error::Other(format!(
                "detected a cycle of `replace-with` sources, the source `{name}` is eventually \
                 replaced with itself"
            )));
        }
        seen.push(name);
        let source = match sources.get(name) {
            Some(source) => source,
            None if name == CRATES_IO => &Source {
                location: None,
                with: None,
            },
            // A registry of `[registries]` can be named as well.
            None => {
                return match options.registry_index(name) {
                    Some(index) => {
                        sparse_index(&index).map(|url| Replacement::Sparse(url, name.to_string()))
                    }
                    None => Err(Error::Other(format!(
                        "could not find a configured source with the name `{name}` when \
                         attempting to lookup `{before}` (configuration key `source.{name}`)"
                    ))),
                };
            }
        };
        if let Some(next) = &source.with {
            before = name;
            name = next;
            continue;
        }
        return match &source.location {
            None => Ok(Replacement::Sparse(
                CRATES_IO_INDEX.to_string(),
                name.to_string(),
            )),
            Some(Location::Registry(index)) if is_crates_io(index) => Ok(Replacement::Sparse(
                CRATES_IO_INDEX.to_string(),
                name.to_string(),
            )),
            Some(Location::Registry(index)) => {
                sparse_index(index).map(|url| Replacement::Sparse(url, name.to_string()))
            }
            Some(Location::Local(dir)) => Ok(Replacement::Local(dir.clone())),
            Some(Location::Directory(dir)) => Ok(Replacement::Directory(dir.clone())),
            Some(Location::Git(..)) => Err(Error::Unsupported(format!(
                "replacing crates.io with a git repository ([source.{name}] git)"
            ))),
        };
    }
}

/// The URL of a sparse index written `sparse+<url>`; anything else is a
/// git index.
pub fn sparse_index(index: &str) -> Result<String, Error> {
    match index.strip_prefix("sparse+") {
        Some(url) if url.starts_with("https://") || url.starts_with("http://") => {
            Ok(url.to_string())
        }
        _ => Err(Error::Unsupported(format!(
            "a registry with a git index ({index}; only `sparse+http(s)://` indexes are read)"
        ))),
    }
}

/// The name of the cache directory of the registry `key` names: what can
/// be read of it, and a hash of all of it.
fn cache_dir_name(key: &str) -> String {
    let host: String = key
        .split("://")
        .nth(1)
        .unwrap_or("local")
        .split('/')
        .next()
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let hash = crate::install::download::hex(&purecrypto::hash::sha256(key.as_bytes()));
    format!("{host}-{}", &hash[..16])
}

/// What the index says about a crate name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// The crate's index file.
    Found(Arc<IndexFile>),
    /// The registry has no crate of that name (HTTP 404, 410 or 451).
    NotFound,
}

impl Lookup {
    /// The published versions; none for a crate that does not exist.
    #[cfg(test)]
    pub fn entries(&self) -> &[IndexEntry] {
        match self {
            Lookup::Found(file) => &file.entries,
            Lookup::NotFound => &[],
        }
    }
}

/// How far a batch call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress<'a> {
    /// How many items are finished (successfully or not).
    pub done: usize,
    /// How many items the call was given.
    pub total: usize,
    /// The bytes received so far: index files as stored, crate files as
    /// downloaded. Nothing is counted for what the cache answered.
    pub bytes: u64,
    /// The item that just finished (a crate name, or `<name>-<version>`);
    /// `None` when only `bytes` moved, or when nothing did: the callback
    /// is called several times a second while requests are waited for
    /// (or tried again), so that whatever shows the progress stays alive.
    pub finished: Option<&'a str>,
}

/// What a [`Registry`] did so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Requests for index files (and `config.json`) that were answered.
    pub index_requests: u64,
    /// Those answered `304 Not Modified`.
    pub index_not_modified: u64,
    /// The bytes of the index files received.
    pub index_bytes: u64,
    /// Crate files downloaded.
    pub crate_downloads: u64,
    /// Their bytes.
    pub crate_bytes: u64,
    /// Requests made again after a failure of the network or the server.
    pub retries: u64,
}

#[derive(Default)]
struct Counters {
    index_requests: AtomicU64,
    index_not_modified: AtomicU64,
    index_bytes: AtomicU64,
    crate_downloads: AtomicU64,
    crate_bytes: AtomicU64,
}

/// The crates.io registry and `ship`'s cache of it. See the
/// [module documentation](self).
///
/// A `Registry` is meant to live for one command: it remembers the index
/// files it consulted and does not ask the server about them twice. It can
/// be shared between threads.
pub struct Registry {
    options: Options,
    /// The answers given so far, by lowercased crate name.
    seen: Mutex<HashMap<String, Lookup>>,
    config: Mutex<Option<Arc<RegistryConfig>>>,
    counters: Counters,
    client: http::Client,
}

impl Registry {
    /// The registry the configuration describes: crates.io, cached under
    /// `$CARGO_HOME/ship/registry/crates.io`.
    #[cfg(test)]
    pub fn new(cfg: &Config) -> Result<Registry, Error> {
        Ok(Registry::with_options(Options::from_config(cfg)?))
    }

    /// A registry with explicit options.
    pub fn with_options(mut options: Options) -> Registry {
        options.index_url = options.index_url.trim_end_matches('/').to_string();
        options.connections = options.connections.clamp(1, 256);
        // Keep one idle connection per thread, should HTTP/1.1 be spoken.
        rsurl::pool::configure(
            options.connections.max(4),
            (options.connections * 2).max(32),
        );
        let client = http::Client::new(options.timeouts.clone(), options.connections);
        Registry {
            options,
            seen: Mutex::default(),
            config: Mutex::default(),
            counters: Counters::default(),
            client,
        }
    }

    /// The options in use.
    pub fn options(&self) -> &Options {
        &self.options
    }

    /// What was requested and downloaded so far.
    pub fn stats(&self) -> Stats {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Stats {
            index_requests: get(&self.counters.index_requests),
            index_not_modified: get(&self.counters.index_not_modified),
            index_bytes: get(&self.counters.index_bytes),
            crate_downloads: get(&self.counters.crate_downloads),
            crate_bytes: get(&self.counters.crate_bytes),
            retries: self.client.retries(),
        }
    }

    // ─── The index ──────────────────────────────────────────────────────

    /// The registry's `config.json`: revalidated once, then remembered.
    pub fn config(&self) -> Result<Arc<RegistryConfig>, Error> {
        let mut slot = self.config.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(config) = &*slot {
            return Ok(config.clone());
        }
        let (body, _) = self
            .index_file("config.json", "the registry's config.json")?
            .ok_or_else(|| {
                Error::Other(format!(
                    "{} is not a sparse registry index: it has no config.json",
                    self.options.index_url
                ))
            })?;
        let text = String::from_utf8(body)
            .map_err(|_| Error::Other("config.json is not valid UTF-8".into()))?;
        let config = RegistryConfig::parse(&text)?;
        if config.auth_required {
            self.authorize()?;
        }
        let config = Arc::new(config);
        *slot = Some(config.clone());
        Ok(config)
    }

    /// Has the requests carry the token of this registry, which requires
    /// authentication: cargo's error when no token is found for it.
    fn authorize(&self) -> Result<(), Error> {
        if self.client.authorized() {
            return Ok(());
        }
        let token = self
            .options
            .credentials
            .as_ref()
            .and_then(|cfg| auth::token_for_index(cfg, &self.options, &self.options.index_url));
        match token {
            Some(token) => {
                self.client.authorize(token);
                Ok(())
            }
            None => Err(Error::Other(format!(
                "the registry at {} requires authentication, and no token was found for it; \
                 run `ship login --registry <name>` or set `CARGO_REGISTRIES_<NAME>_TOKEN`",
                self.options.index_url
            ))),
        }
    }

    /// The versions of the crate `name`, from its index file.
    ///
    /// The server is asked once per `Registry` (a conditional request when
    /// the file is cached); offline, the cached file is the answer. A crate
    /// that does not exist is [`Lookup::NotFound`], not an error. The name
    /// is looked up as given, in any case: `-` and `_` are different names
    /// in the index.
    #[cfg(test)]
    pub fn query(&self, name: &str) -> Result<Lookup, Error> {
        self.query_counted(name).map(|(lookup, _)| lookup)
    }

    /// The versions of the crate `name` (what [`Registry::query_many`]
    /// asks for each name), and the bytes received for it.
    fn query_counted(&self, name: &str) -> Result<(Lookup, u64), Error> {
        index::check_name(name)?;
        let key = name.to_ascii_lowercase();
        if let Some(lookup) = self.seen().get(&key) {
            return Ok((lookup.clone(), 0));
        }
        let what = format!("the index entry of crate `{name}`");
        let (lookup, received) = match self.index_file(&index::index_path(name), &what)? {
            None => (Lookup::NotFound, 0),
            Some((body, received)) => {
                let text = String::from_utf8(body).map_err(|_| {
                    Error::Other(format!("the index entry of crate `{name}` is not UTF-8"))
                })?;
                (Lookup::Found(Arc::new(index::parse_file(&text))), received)
            }
        };
        self.seen().insert(key, lookup.clone());
        Ok((lookup, received))
    }

    /// The versions of many crates, asked for [`Options::connections`] at a
    /// time. The results are in the order of `names`; `progress` is called
    /// on this thread as answers arrive.
    pub fn query_many(
        &self,
        names: &[&str],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Lookup, Error>> {
        self.batch(
            names,
            |name| name.to_string(),
            |name, received| {
                let (lookup, bytes) = self.query_counted(name)?;
                received(bytes);
                Ok(lookup)
            },
            progress,
        )
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, HashMap<String, Lookup>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The current content of the index file at `path` (relative to the
    /// index URL), through the cache, and how many bytes were received for
    /// it. `None` when the index has no such file. `what` names the file in
    /// an [`Error::Offline`].
    ///
    /// A registry that requires authentication answers 401 to a request
    /// without the token (for its `config.json` already, which is where
    /// it says so): it is then asked again, with the token of this
    /// registry if there is one.
    fn index_file(&self, path: &str, what: &str) -> Result<Option<(Vec<u8>, u64)>, Error> {
        match self.index_file_once(path, what) {
            Err(Error::Other(message))
                if message.contains("HTTP status 401") && !self.client.authorized() =>
            {
                self.authorize()?;
                self.index_file_once(path, what)
            }
            other => other,
        }
    }

    /// [`Registry::index_file`], asked once.
    fn index_file_once(&self, path: &str, what: &str) -> Result<Option<(Vec<u8>, u64)>, Error> {
        if let Some(local) = &self.options.local {
            let file = local.join("index").join(path);
            return match fs::read(&file) {
                Ok(body) => Ok(Some((body, 0))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(Error::Other(format!("cannot read {}: {e}", file.display()))),
            };
        }
        let file = self.options.root.join("index").join(path);
        let cached = cache::read(&file);
        if self.options.offline {
            return match cached {
                Some((_, body)) => Ok(Some((body, 0))),
                None => Err(Error::Offline(what.to_string())),
            };
        }
        let url = format!("{}/{path}", self.options.index_url);
        let reply = self
            .client
            .get(&url, cached.as_ref().map(|(v, _)| v), MAX_INDEX_FILE)?;
        self.counters.index_requests.fetch_add(1, Ordering::Relaxed);
        match reply {
            Reply::Body { data, validators } => {
                let received = data.len() as u64;
                self.counters
                    .index_bytes
                    .fetch_add(received, Ordering::Relaxed);
                cache::write(&file, &validators, &data)?;
                Ok(Some((data, received)))
            }
            Reply::NotModified => {
                self.counters
                    .index_not_modified
                    .fetch_add(1, Ordering::Relaxed);
                // `http::get` only reports this for a conditional request.
                let (_, body) = cached.ok_or_else(|| {
                    Error::Other(format!("{url}: not modified, but nothing is cached"))
                })?;
                Ok(Some((body, 0)))
            }
            Reply::Missing => {
                // The crate was removed from the registry: forget it.
                let _ = fs::remove_file(&file);
                Ok(None)
            }
        }
    }

    // ─── Crates ─────────────────────────────────────────────────────────

    /// Whether the crate file of `krate` is in the cache: what is unpacked
    /// from it then was not downloaded. No request, no lock, and the file
    /// is not verified.
    pub fn has_crate_file(&self, krate: &CrateRef) -> bool {
        check_crate(krate).is_ok()
            && self
                .options
                .root
                .join("crates")
                .join(format!("{}.crate", krate.dir_name()))
                .is_file()
    }

    /// The unpacked source of `krate`, if it is in the cache. No request,
    /// no lock.
    ///
    /// The time of its marker file says when the source was last used,
    /// for the collection of the cache ([`crate::gc`]): it is set to now
    /// when it is more than a day old.
    pub fn source_dir(&self, krate: &CrateRef) -> Option<PathBuf> {
        check_crate(krate).ok()?;
        let dir = self.options.root.join("src").join(krate.dir_name());
        let marker = dir.join(source::MARKER);
        let meta = fs::metadata(&marker).ok().filter(|meta| meta.is_file())?;
        let now = SystemTime::now();
        let stale = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > MARKER_REFRESH);
        if stale {
            // Best effort: a cache that cannot be written is still read.
            if let Ok(file) = File::options().write(true).open(&marker) {
                let _ = file.set_modified(now);
            }
        }
        Some(dir)
    }

    /// The directory holding the source of `krate`
    /// (`.../src/<name>-<version>`), downloading and unpacking it if it is
    /// not there yet.
    ///
    /// The crate file must have the SHA-256 `krate.checksum`, or nothing is
    /// kept and the result is an [`Error::Checksum`]. Offline, a crate that
    /// was never downloaded is an [`Error::Offline`].
    #[cfg(test)]
    pub fn download(&self, krate: &CrateRef) -> Result<PathBuf, Error> {
        self.download_counted(krate, &mut |_| {})
    }

    /// The sources of many crates, downloaded [`Options::connections`] at a
    /// time. The results are in the order of `crates`; `progress` is called
    /// on this thread as bytes arrive and as crates are ready.
    pub fn download_many(
        &self,
        crates: &[CrateRef],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, Error>> {
        self.batch(
            crates,
            CrateRef::dir_name,
            |krate, received| self.download_counted(krate, received),
            progress,
        )
    }

    /// The source of `krate` (what [`Registry::download_many`] asks for
    /// each crate); `received` is told how many bytes of the
    /// crate file arrived so far.
    fn download_counted(
        &self,
        krate: &CrateRef,
        received: &mut dyn FnMut(u64),
    ) -> Result<PathBuf, Error> {
        check_crate(krate)?;
        if let Some(dir) = self.source_dir(krate) {
            return Ok(dir);
        }
        let name = krate.dir_name();
        let root = &self.options.root;
        let dirs = [root.join("crates"), root.join("src"), root.join("locks")];
        for dir in &dirs {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let [crates_path, src_path, locks_path] = dirs;

        // One thread of one ship works on this crate at a time; the others
        // wait and find it done. The lock file stays: it cannot be removed
        // without a race between two waiting processes.
        let lock_path = locks_path.join(format!("{name}.lock"));
        let lock = File::create(&lock_path)
            .map_err(|e| format!("cannot create {}: {e}", lock_path.display()))?;
        lock.lock()
            .map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;
        if let Some(dir) = self.source_dir(krate) {
            return Ok(dir);
        }

        let tarball = crates_path.join(format!("{name}.crate"));
        self.fetch_crate(krate, &tarball, received)?;

        // What an interrupted unpacking left: with the lock held, nobody is
        // using it.
        let final_path = src_path.join(&name);
        // `@` is in no crate name or version: the stem matches this crate only.
        let stem = format!(".tmp-{name}@");
        if let Ok(entries) = fs::read_dir(&src_path) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&stem) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
        if fs::symlink_metadata(&final_path).is_ok() {
            remove_all(&final_path)?;
        }

        // Unpack next to the final place (same file system), then rename.
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let work = Scratch(src_path.join(format!("{stem}{}-{unique:09}", std::process::id())));
        fs::create_dir(&work.0).map_err(|e| format!("cannot create {}: {e}", work.0.display()))?;
        let work_dir = unpack::open_dir(&work.0)?;
        if let Err(e) = source::unpack_crate(&tarball, &name, &work_dir) {
            // The file had the right checksum, so downloading it again
            // would not help; keep it out of the way of the next attempt
            // all the same.
            let _ = fs::remove_file(&tarball);
            return Err(Error::Other(format!("cannot unpack {name}: {e}")));
        }
        let src_dir = unpack::open_dir(&src_path)?;
        work_dir
            .rename(name.as_str(), &src_dir, name.as_str())
            .map_err(|e| format!("cannot move {name} to {}: {e}", final_path.display()))?;
        drop(lock);
        Ok(final_path)
    }

    /// Makes sure the verified crate file of `krate` is at `tarball`.
    fn fetch_crate(
        &self,
        krate: &CrateRef,
        tarball: &Path,
        received: &mut dyn FnMut(u64),
    ) -> Result<(), Error> {
        let name = krate.dir_name();
        // A file in the cache was verified when it was downloaded; it is
        // verified again, should the disk or somebody have changed it.
        if let Ok(actual) = source::hash_file(tarball) {
            if actual.eq_ignore_ascii_case(&krate.checksum) {
                return Ok(());
            }
            fs::remove_file(tarball)
                .map_err(|e| format!("cannot remove {}: {e}", tarball.display()))?;
        }
        if let Some(local) = &self.options.local {
            let file = local.join(format!("{name}.crate"));
            let actual = source::hash_file(&file)
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            if !actual.eq_ignore_ascii_case(&krate.checksum) {
                return Err(Error::Checksum {
                    krate: name,
                    expected: krate.checksum.to_ascii_lowercase(),
                    actual,
                });
            }
            fs::copy(&file, tarball).map_err(|e| format!("cannot copy {}: {e}", file.display()))?;
            return Ok(());
        }
        if self.options.offline {
            return Err(Error::Offline(format!("the crate file of {name}")));
        }
        let config = self.config()?;
        let url = config.download_url(krate);
        // An index fetched over HTTPS must not send us to plain HTTP.
        if !(url.starts_with("https://")
            || (url.starts_with("http://") && self.options.index_url.starts_with("http://")))
        {
            return Err(Error::Other(format!(
                "refusing to download {url}: not an https URL"
            )));
        }

        let part = tarball.with_file_name(cache::temp_name(tarball));
        let part = Scratch(part);
        let mut file = File::create(&part.0)
            .map_err(|e| format!("cannot create {}: {e}", part.0.display()))?;
        let actual = self
            .client
            .download(
                &url,
                &mut file,
                MAX_CRATE_FILE,
                &mut |file| {
                    file.set_len(0)?;
                    file.rewind()
                },
                received,
            )?
            .ok_or_else(|| {
                Error::Other(format!("{name} is not on the registry ({url}: not found)"))
            })?;
        if !actual.eq_ignore_ascii_case(&krate.checksum) {
            return Err(Error::Checksum {
                krate: name,
                expected: krate.checksum.to_ascii_lowercase(),
                actual,
            });
        }
        let size = file
            .flush()
            .and_then(|()| file.metadata())
            .map_err(|e| format!("cannot write {}: {e}", part.0.display()))?
            .len();
        drop(file);
        fs::rename(&part.0, tarball)
            .map_err(|e| format!("cannot write {}: {e}", tarball.display()))?;
        self.counters
            .crate_downloads
            .fetch_add(1, Ordering::Relaxed);
        self.counters.crate_bytes.fetch_add(size, Ordering::Relaxed);
        Ok(())
    }

    // ─── Batches ────────────────────────────────────────────────────────

    /// Runs `job` on every item, on up to [`Options::connections`] threads.
    /// A job reports the bytes it received so far through its second
    /// argument. `progress` is called on the calling thread: for every
    /// event, and every [`HEARTBEAT`] when there is none.
    ///
    /// Every item gets a result. The threads take the items from one
    /// counter, so an item is run once, and none waits for a particular
    /// thread; a job that panics is an error for its item, and its thread
    /// goes on with the next. Threads that cannot be started are done
    /// without: with none, the items are run on the calling thread.
    fn batch<I: Sync, T: Send>(
        &self,
        items: &[I],
        label: impl Fn(&I) -> String + Sync,
        job: impl Fn(&I, &mut dyn FnMut(u64)) -> Result<T, Error> + Sync,
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<T, Error>> {
        enum Event<T> {
            Bytes(usize, u64),
            Done(usize, Result<T, Error>),
        }
        let total = items.len();
        let mut results: Vec<Option<Result<T, Error>>> = (0..total).map(|_| None).collect();
        let workers = self.options.connections.min(total);
        let next = AtomicUsize::new(0);
        let (sender, receiver) = mpsc::channel::<Event<T>>();
        let work = |sender: mpsc::Sender<Event<T>>| {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let run = std::panic::AssertUnwindSafe(|| {
                    job(item, &mut |bytes| {
                        let _ = sender.send(Event::Bytes(i, bytes));
                    })
                });
                let result = std::panic::catch_unwind(run).unwrap_or_else(|panic| {
                    let why = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("unknown reason");
                    Err(Error::Other(format!(
                        "internal error while fetching {}: {why}",
                        label(item)
                    )))
                });
                let _ = sender.send(Event::Done(i, result));
            }
        };
        std::thread::scope(|scope| {
            let mut started = 0;
            for _ in 0..workers {
                let sender = sender.clone();
                let work = &work;
                let thread = std::thread::Builder::new().name("ship-registry".into());
                if thread.spawn_scoped(scope, move || work(sender)).is_ok() {
                    started += 1;
                }
            }
            if started == 0 {
                // The events wait in the channel.
                work(sender);
            } else {
                drop(sender);
            }

            // Bytes per item, so that a download tried again is not
            // counted twice.
            let mut bytes = vec![0u64; total];
            let mut sum = 0u64;
            let mut done = 0;
            loop {
                let finished = match receiver.recv_timeout(HEARTBEAT) {
                    Ok(Event::Bytes(i, so_far)) => {
                        sum = sum - bytes[i] + so_far;
                        bytes[i] = so_far;
                        None
                    }
                    Ok(Event::Done(i, result)) => {
                        done += 1;
                        results[i] = Some(result);
                        Some(label(&items[i]))
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                progress(Progress {
                    done,
                    total,
                    bytes: sum,
                    finished: finished.as_deref(),
                });
            }
        });
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(Error::Other("the request was not run".into()))))
            .collect()
    }
}

/// Checks that the parts of `krate` can be used in URLs and file names.
fn check_crate(krate: &CrateRef) -> Result<(), Error> {
    index::check_name(&krate.name)?;
    index::check_version(&krate.version)?;
    index::check_checksum(&krate.checksum)?;
    Ok(())
}

/// Removes a directory tree, or whatever else has that name.
fn remove_all(path: &Path) -> Result<(), Error> {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(_) => return Ok(()),
    };
    result.map_err(|e| Error::Other(format!("cannot remove {}: {e}", path.display())))
}

/// A file or directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.0).is_ok_and(|m| m.is_dir()) {
            let _ = fs::remove_dir_all(&self.0);
        } else {
            let _ = fs::remove_file(&self.0);
        }
    }
}
