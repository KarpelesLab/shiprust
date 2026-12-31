//! `ship install` and `ship uninstall`: builds the binaries of a package
//! and copies them where programs are kept, as `cargo install` does.
//!
//! # Where the package comes from
//!
//! - `ship install <crate>[@<version>]` (or `--version`): crates.io. The
//!   newest version that is not yanked and matches is taken; without a
//!   version, pre-releases are left out.
//! - `--path <dir>`: a package of this machine, built where it is.
//! - `--git <url>` with `--branch`, `--tag` or `--rev`: a repository; the
//!   package named, or the only one it holds that has binaries.
//!
//! The package is built with the same pipeline as `ship build`
//! ([`super::compile`]), in release mode unless `--debug` or `--profile`
//! says otherwise. One from crates.io or from git is built where the
//! cache keeps its sources, which are not written to
//! ([`compile::prepare_foreign`]): its `Cargo.lock` is used with
//! `--locked` and its dependencies are resolved afresh otherwise, as
//! cargo does, and its build goes to a temporary directory unless
//! `--target-dir` (or `CARGO_TARGET_DIR`) names a place. The binaries (`--bin`, `--bins`, `--example`,
//! `--examples`; all the binaries by default) are then copied into
//! `<root>/bin`, each under a temporary name first and renamed into place.
//!
//! # Where it goes
//!
//! The root is the first of `--root`, `CARGO_INSTALL_ROOT`, the
//! `install.root` configuration key and `$CARGO_HOME`. What is installed
//! there is recorded in cargo's own two files, `.crates.toml` and
//! `.crates2.json`, in cargo's format: `cargo install --list`, `cargo
//! uninstall` and `ship` agree on what is installed, whichever installed
//! it. `--no-track` records nothing and refuses to replace any file.
//!
//! A binary that is already there is replaced when it belongs to the same
//! package (an upgrade), and otherwise only with `--force`. A package from
//! crates.io or git that is installed already is left alone unless
//! `--force`, when it is what would be installed again by cargo's
//! measure: the same version and source, and in `.crates2.json` the same
//! features, profile, target and binaries. (Cargo records the compiler
//! too, as `ship` does, and does not compare it.) A package of a
//! directory is always built again.
//!
//! The warnings of the manifest of the package installed are shown
//! wherever it comes from, a git repository included, as cargo 1.101
//! shows them: the package is the root of what is built.
//!
//! # What differs from cargo
//!
//! - `--registry` and `--index` are not supported yet, nor is installing a
//!   package of the current directory's workspace by its name alone.

use super::compile::{self, Lower};
use super::{Failure, Outcome, Session, select};
use crate::build::{self, Intent};
use crate::cli::{InstallArgs, Targets, UninstallArgs};
use crate::config::Config;
use crate::lock::GitReference;
use crate::manifest::{TargetKind, Workspace};
use crate::registry::{self, CrateRef, Lookup, Registry};
use crate::semver::{Version, VersionReq};
use crate::{git, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env::consts::EXE_SUFFIX;
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The source of crates.io packages, as cargo names it.
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// A directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Where packages are installed: `--root`, `CARGO_INSTALL_ROOT`,
/// `install.root`, the cargo home.
fn install_root(cfg: &Config, cwd: &Path, flag: Option<&Path>) -> Result<PathBuf, Failure> {
    if let Some(root) = flag {
        return Ok(cwd.join(root));
    }
    if let Some(root) = std::env::var_os("CARGO_INSTALL_ROOT").filter(|root| !root.is_empty()) {
        return Ok(cwd.join(root));
    }
    if let Some(root) = cfg.get("install.root").and_then(toml::Value::as_str) {
        return Ok(cwd.join(root));
    }
    crate::config::cargo_home()
        .ok_or_else(|| Failure::new("cannot find the cargo home directory: set CARGO_HOME"))
}

// ---------------------------------------------------------------------------
// What is installed: cargo's `.crates.toml` and `.crates2.json`.

/// What `.crates2.json` keeps about an installed package.
#[derive(Debug, Clone, Default, PartialEq)]
struct Info {
    version_req: Option<String>,
    bins: BTreeSet<String>,
    features: BTreeSet<String>,
    all_features: bool,
    no_default_features: bool,
    profile: String,
    target: Option<String>,
    rustc: Option<String>,
    /// What a newer cargo wrote and `ship` does not know: kept as it is.
    other: Vec<(String, json::Value)>,
}

/// The record of what is installed in a root. The keys are cargo's package
/// ids, `<name> <version> (<source>)`.
#[derive(Debug, Default)]
struct Tracker {
    v1: BTreeMap<String, BTreeSet<String>>,
    v2: BTreeMap<String, Info>,
}

/// The parts of a key: name, version and source.
fn key_parts(key: &str) -> Option<(&str, &str, &str)> {
    let (name, rest) = key.split_once(' ')?;
    let (version, source) = rest.split_once(' ')?;
    Some((name, version, source.strip_prefix('(')?.strip_suffix(')')?))
}

/// `%XX` decoded.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The `file://` URL of a directory, as cargo writes it in a package id.
fn file_url(dir: &Path) -> String {
    let text = dir.to_string_lossy().replace('\\', "/");
    let mut url = String::from("file://");
    if !text.starts_with('/') {
        url.push('/');
    }
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => {
                url.push(byte as char)
            }
            other => url.push_str(&format!("%{other:02X}")),
        }
    }
    url
}

/// A package as cargo shows it: `foo v1.0.0`, `foo v0.1.0 (/dir)`,
/// `foo v0.1.0 (https://host/repo#abcdef12)`.
fn shown(name: &str, version: &str, source: &str) -> String {
    if source == CRATES_IO {
        return format!("{name} v{version}");
    }
    if let Some(url) = source.strip_prefix("path+file://") {
        let path = percent_decode(url);
        // `file:///C:/dir` is `C:/dir`.
        let path = match path.strip_prefix('/') {
            Some(rest) if cfg!(windows) => rest.replace('/', "\\"),
            _ => path,
        };
        return format!("{name} v{version} ({path})");
    }
    if let Some(url) = source.strip_prefix("git+") {
        let short = match url.split_once('#') {
            Some((url, commit)) => format!("{url}#{}", commit.get(..8).unwrap_or(commit)),
            None => url.to_string(),
        };
        return format!("{name} v{version} ({short})");
    }
    format!("{name} v{version} ({source})")
}

/// A key as cargo shows the package.
fn shown_key(key: &str) -> String {
    match key_parts(key) {
        Some((name, version, source)) => shown(name, version, source),
        None => key.to_string(),
    }
}

/// `executable `a``, or `executables `a`, `b``.
fn executables(bins: &BTreeSet<String>) -> String {
    let names: Vec<String> = bins.iter().map(|bin| format!("`{bin}`")).collect();
    let noun = if names.len() == 1 {
        "executable"
    } else {
        "executables"
    };
    format!("{noun} {}", names.join(", "))
}

fn write_json(out: &mut String, value: &json::Value) {
    match value {
        json::Value::Null => out.push_str("null"),
        json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        json::Value::Number(n) => out.push_str(&n.to_string()),
        json::Value::String(text) => json::write_string(out, text),
        json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(out, item);
            }
            out.push(']');
        }
        json::Value::Object(members) => {
            out.push('{');
            for (i, (name, member)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json::write_string(out, name);
                out.push(':');
                write_json(out, member);
            }
            out.push('}');
        }
    }
}

impl Tracker {
    /// Reads the two files of `root`; a root without them holds nothing.
    /// `.crates.toml` says what is installed (every cargo writes it);
    /// `.crates2.json` adds how.
    fn load(root: &Path, v1_text: &str) -> Result<Tracker, String> {
        let mut tracker = Tracker::default();
        let v1_path = root.join(".crates.toml");
        let table: toml::Table = v1_text.parse().map_err(|e| {
            format!(
                "failed to parse crate metadata at `{}`: {e}",
                v1_path.display()
            )
        })?;
        let entries = table.get("v1").and_then(toml::Value::as_table);
        for (key, bins) in entries.into_iter().flatten() {
            let bins = bins.as_array().into_iter().flatten();
            let bins = bins.filter_map(|bin| bin.as_str().map(str::to_string));
            tracker.v1.insert(key.clone(), bins.collect());
        }
        let v2_path = root.join(".crates2.json");
        let v2 = match fs::read_to_string(&v2_path) {
            Ok(text) if !text.trim().is_empty() => Some(json::parse(&text).map_err(|e| {
                format!(
                    "failed to parse crate metadata at `{}`: {e}",
                    v2_path.display()
                )
            })?),
            _ => None,
        };
        let installs = v2.as_ref().and_then(|v2| v2.get("installs")?.as_object());
        for (key, bins) in &tracker.v1 {
            let entry = installs
                .into_iter()
                .flatten()
                .find(|(name, _)| name == key)
                .map(|(_, entry)| entry);
            let mut info = Info {
                bins: bins.clone(),
                profile: "release".to_string(),
                ..Info::default()
            };
            let members = entry.and_then(json::Value::as_object);
            for (name, value) in members.into_iter().flatten() {
                let strings = || -> BTreeSet<String> {
                    let items = value.as_array().into_iter().flatten();
                    items
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                };
                let string = || value.as_str().map(str::to_string);
                match name.as_str() {
                    "version_req" => info.version_req = string(),
                    // `.crates.toml` is the authority on the binaries.
                    "bins" => {}
                    "features" => info.features = strings(),
                    "all_features" => info.all_features = value.as_bool().unwrap_or(false),
                    "no_default_features" => {
                        info.no_default_features = value.as_bool().unwrap_or(false)
                    }
                    "profile" => info.profile = string().unwrap_or_default(),
                    "target" => info.target = string(),
                    "rustc" => info.rustc = string(),
                    _ => info.other.push((name.clone(), value.clone())),
                }
            }
            tracker.v2.insert(key.clone(), info);
        }
        Ok(tracker)
    }

    /// `.crates.toml`, as cargo writes it.
    fn v1_text(&self) -> String {
        let mut text = String::from("[v1]\n");
        for (key, bins) in &self.v1 {
            let mut name = String::new();
            json::write_string(&mut name, key);
            let quoted: Vec<String> = bins.iter().map(|bin| format!("{bin:?}")).collect();
            match quoted.as_slice() {
                [] => text.push_str(&format!("{name} = []\n")),
                [one] => text.push_str(&format!("{name} = [{one}]\n")),
                many => {
                    text.push_str(&format!("{name} = [\n"));
                    for bin in many {
                        text.push_str(&format!("    {bin},\n"));
                    }
                    text.push_str("]\n");
                }
            }
        }
        text
    }

    /// `.crates2.json`, as cargo writes it.
    fn v2_text(&self) -> String {
        let string = |text: &str| json::Value::String(text.to_string());
        let optional = |text: &Option<String>| match text {
            Some(text) => string(text),
            None => json::Value::Null,
        };
        let list = |set: &BTreeSet<String>| {
            json::Value::Array(set.iter().map(|item| string(item)).collect())
        };
        let mut installs = Vec::new();
        for (key, info) in &self.v2 {
            let mut members = vec![
                ("version_req".to_string(), optional(&info.version_req)),
                ("bins".to_string(), list(&info.bins)),
                ("features".to_string(), list(&info.features)),
                (
                    "all_features".to_string(),
                    json::Value::Bool(info.all_features),
                ),
                (
                    "no_default_features".to_string(),
                    json::Value::Bool(info.no_default_features),
                ),
                ("profile".to_string(), string(&info.profile)),
                ("target".to_string(), optional(&info.target)),
                ("rustc".to_string(), optional(&info.rustc)),
            ];
            members.extend(info.other.iter().cloned());
            installs.push((key.clone(), json::Value::Object(members)));
        }
        let root = json::Value::Object(vec![(
            "installs".to_string(),
            json::Value::Object(installs),
        )]);
        let mut text = String::new();
        write_json(&mut text, &root);
        text
    }

    /// The package that has the binary `bin`.
    fn owner(&self, bin: &str) -> Option<&str> {
        self.v1
            .iter()
            .find(|(_, bins)| bins.contains(bin))
            .map(|(key, _)| key.as_str())
    }

    /// Takes `bins` away from the package `key`, which goes when it has
    /// none left.
    fn forget(&mut self, key: &str, bins: &BTreeSet<String>) {
        if let Some(have) = self.v1.get_mut(key) {
            have.retain(|bin| !bins.contains(bin));
            if have.is_empty() {
                self.v1.remove(key);
                self.v2.remove(key);
            } else if let Some(info) = self.v2.get_mut(key) {
                info.bins.retain(|bin| !bins.contains(bin));
            }
        }
    }
}

/// The record of a root, opened and locked: one `ship` (or cargo) at a
/// time changes what is installed there.
struct Locked {
    root: PathBuf,
    /// `.crates.toml`, on which the lock is, as cargo has it.
    file: File,
    tracker: Tracker,
}

impl Locked {
    fn open(root: &Path) -> Result<Locked, Failure> {
        fs::create_dir_all(root)
            .map_err(|e| format!("failed to create directory `{}`: {e}", root.display()))?;
        let path = root.join(".crates.toml");
        let fail = |e: std::io::Error| format!("failed to open `{}`: {e}", path.display());
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(fail)?;
        file.lock().map_err(fail)?;
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(fail)?;
        let tracker = Tracker::load(root, &text)?;
        Ok(Locked {
            root: root.to_path_buf(),
            file,
            tracker,
        })
    }

    /// Writes both files.
    fn save(&mut self) -> Result<(), Failure> {
        let path = self.root.join(".crates.toml");
        let fail = |e: std::io::Error| format!("failed to write `{}`: {e}", path.display());
        self.file.set_len(0).map_err(fail)?;
        self.file.rewind().map_err(fail)?;
        self.file
            .write_all(self.tracker.v1_text().as_bytes())
            .map_err(fail)?;
        self.file.flush().map_err(fail)?;
        let path = self.root.join(".crates2.json");
        fs::write(&path, self.tracker.v2_text())
            .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Where the package comes from.

/// A package to install, with its sources on this machine.
struct Source {
    /// The package's name.
    name: String,
    /// Its version.
    version: String,
    /// Its `Cargo.toml`, to build from.
    manifest_path: PathBuf,
    /// The source part of its package id.
    id: String,
    /// The version requirement it was chosen by.
    version_req: Option<String>,
    /// Whether an installed package of this id is this one for sure: not a
    /// path, whose sources may have changed.
    stable: bool,
    /// A temporary directory for its build, when it is not built where
    /// the user keeps it.
    scratch: Option<Scratch>,
}

impl Source {
    fn key(&self) -> String {
        format!("{} {} ({})", self.name, self.version, self.id)
    }

    fn shown(&self) -> String {
        shown(&self.name, &self.version, &self.id)
    }
}

/// A version requirement as `--version` and `crate@version` take it: a
/// version alone is that version exactly.
fn parse_requirement(text: &str, option: &str) -> Result<VersionReq, Failure> {
    let invalid = |why: &dyn std::fmt::Display, tip: bool| {
        let tip = if tip {
            format!(
                "\n\n  tip: if you want to specify SemVer range, add an explicit qualifier, like \
                 '^{text}'"
            )
        } else {
            String::new()
        };
        Failure {
            message: Some(format!(
                "invalid value '{text}' for '{option}': {why}{tip}\n\n\
                 For more information, try '--help'."
            )),
            code: 1,
        }
    };
    if text.starts_with(['<', '>', '=', '^', '~']) || text.contains('*') {
        VersionReq::parse(text).map_err(|e| invalid(&e, false))
    } else {
        let version = Version::parse(text).map_err(|e| invalid(&e, true))?;
        Ok(VersionReq::exact(&version))
    }
}

/// A new temporary directory for the build of one package.
fn scratch() -> Result<Scratch, Failure> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!("ship-install-{}-{nanos:09}", std::process::id()));
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create directory `{}`: {e}", dir.display()))?;
    // The path the build will show and embed.
    let dir = fs::canonicalize(&dir).unwrap_or(dir);
    Ok(Scratch(dir))
}

/// The package `name` of crates.io in the newest version `req` allows,
/// where the cache keeps its sources.
fn from_registry(
    session: &mut Session,
    name: &str,
    req: Option<&VersionReq>,
) -> Result<Source, Failure> {
    let mut options = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let offline = options.offline;
    let registry = Registry::with_options(options);
    if !offline {
        session
            .shell
            .status("Updating", registry.options().index_shown());
    }
    let lookup = registry.query_many(&[name], &mut |_| {}).pop();
    let file = match lookup {
        Some(Ok(Lookup::Found(file))) => Some(file),
        Some(Ok(Lookup::NotFound)) | None => None,
        Some(Err(e)) => return Err(Failure::new(e)),
    };
    let wanted = req.map_or("*".to_string(), |req| req.to_string());
    let missing = || {
        Failure::new(format!(
            "could not find `{name}` in registry `crates-io` with version `{wanted}`"
        ))
    };
    let entries = file.as_ref().map(|file| file.entries.as_slice());
    let mut best: Option<(Version, &registry::IndexEntry)> = None;
    for entry in entries.unwrap_or_default() {
        let Ok(version) = Version::parse(&entry.vers) else {
            continue;
        };
        let matches = match req {
            Some(req) => req.matches(&version),
            None => !version.is_prerelease(),
        };
        if entry.yanked || !matches {
            continue;
        }
        if best.as_ref().is_none_or(|(have, _)| version > *have) {
            best = Some((version, entry));
        }
    }
    let (_, entry) = best.ok_or_else(missing)?;
    let krate = CrateRef {
        name: entry.name.clone(),
        version: entry.vers.clone(),
        checksum: entry.cksum.clone(),
    };
    let cached = registry.source_dir(&krate);
    if cached.is_none() {
        session.shell.status("Downloading", "crates ...");
    }
    let dir = match registry
        .download_many(std::slice::from_ref(&krate), &mut |_| {})
        .pop()
    {
        Some(Ok(dir)) => dir,
        Some(Err(e)) => return Err(Failure::new(e)),
        None => return Err(missing()),
    };
    if cached.is_none() {
        session.shell.status(
            "Downloaded",
            format_args!("{} v{}", krate.name, krate.version),
        );
    }
    let scratch = scratch()?;
    Ok(Source {
        name: krate.name,
        version: krate.version,
        manifest_path: dir.join("Cargo.toml"),
        id: CRATES_IO.to_string(),
        version_req: req.map(|req| req.to_string()),
        stable: true,
        scratch: Some(scratch),
    })
}

/// Whether the package of the manifest `path` has something to install.
fn has_executables(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let dir = path.parent().unwrap_or(Path::new(""));
    let declared = text.parse::<toml::Table>().is_ok_and(|table| {
        ["bin", "example"].iter().any(|key| {
            table
                .get(*key)
                .and_then(toml::Value::as_array)
                .is_some_and(|a| !a.is_empty())
        })
    });
    declared
        || dir.join("src/main.rs").is_file()
        || dir.join("src/bin").is_dir()
        || dir.join("examples").is_dir()
}

/// The package `name` (or the only one with binaries) of a git repository,
/// in the cache's checkout of the commit.
fn from_git(
    session: &mut Session,
    args: &InstallArgs,
    url: &str,
    name: Option<&str>,
) -> Result<Source, Failure> {
    let (reference, query) = match (&args.branch, &args.tag, &args.rev) {
        (Some(branch), _, _) => (
            GitReference::Branch(branch.clone()),
            format!("?branch={branch}"),
        ),
        (_, Some(tag), _) => (GitReference::Tag(tag.clone()), format!("?tag={tag}")),
        (_, _, Some(rev)) => (GitReference::Rev(rev.clone()), format!("?rev={rev}")),
        _ => (GitReference::DefaultBranch, String::new()),
    };
    let cache = git::Cache::open()?;
    let options = git::Options {
        offline: session.global.is_offline()
            || session.ctx.cfg.cargo("net.offline").is_some_and(|v| {
                matches!(v, toml::Value::Boolean(true)) || v.as_str() == Some("true")
            }),
        quiet: true,
    };
    if !options.offline {
        session
            .shell
            .status("Updating", format_args!("git repository `{url}`"));
    }
    let checkout = cache.checkout(url, &reference, None, &options)?;
    let found = git::packages(&checkout.dir)?;
    let chosen = match name {
        Some(name) => found
            .iter()
            .find(|package| package.name == name)
            .ok_or_else(|| {
                Failure::new(format!("could not find `{name}` in {url} with version `*`"))
            })?,
        None => {
            let with_binaries: Vec<&git::Found> = found
                .iter()
                .filter(|package| has_executables(&package.manifest_path))
                .collect();
            match with_binaries.as_slice() {
                [one] => *one,
                [] => return Err(Failure::new("no packages found with binaries or examples")),
                many => {
                    let names: Vec<&str> = many.iter().map(|p| p.name.as_str()).collect();
                    return Err(Failure::new(format!(
                        "multiple packages with binaries found: {}. When installing a git \
                         repository, ship will always search the entire repo for any Cargo.toml.\n\
                         Please specify a package, e.g. `ship install --git {url} {}`.",
                        names.join(", "),
                        names[0]
                    )));
                }
            }
        }
    };
    // The checkout is shared and not to be written to.
    let scratch = scratch()?;
    let manifest_path = chosen.manifest_path.clone();
    let ws = Workspace::load(&session.ctx.cwd, Some(&manifest_path)).map_err(Failure::new)?;
    let package = ws
        .current
        .map(|index| &ws.members[index])
        .ok_or_else(|| Failure::new("the package found is a virtual manifest"))?;
    Ok(Source {
        name: package.name.clone(),
        version: package.version.clone(),
        manifest_path,
        id: format!("git+{url}{query}#{}", checkout.commit),
        version_req: None,
        stable: true,
        scratch: Some(scratch),
    })
}

/// The package of the directory `path`, or its workspace's member `name`.
fn from_path(session: &Session, path: &Path, name: Option<&str>) -> Result<Source, Failure> {
    let dir = session.ctx.cwd.join(path);
    let manifest = dir.join("Cargo.toml");
    let ws = Workspace::load(&session.ctx.cwd, Some(&manifest)).map_err(Failure::new)?;
    let package = match (name, ws.current) {
        (Some(name), _) => ws
            .members
            .iter()
            .find(|member| member.name == name)
            .ok_or_else(|| {
                Failure::new(format!(
                    "could not find `{name}` in {} with version `*`",
                    dir.display()
                ))
            })?,
        (None, Some(index)) => &ws.members[index],
        (None, None) => {
            return Err(Failure::new(format!(
                "found a virtual manifest at `{}` instead of a package manifest",
                manifest.display()
            )));
        }
    };
    Ok(Source {
        name: package.name.clone(),
        version: package.version.clone(),
        manifest_path: package.manifest_path.clone(),
        id: format!("path+{}", file_url(&package.dir)),
        version_req: None,
        stable: false,
        scratch: None,
    })
}

// ---------------------------------------------------------------------------
// Installing.

/// What installing one package came to.
enum Installed {
    /// Binaries were copied into the root.
    Done,
    /// It was there already.
    Ignored,
}

/// The file name of the binary `name` in the root.
fn exe_name(name: &str) -> String {
    format!("{name}{EXE_SUFFIX}")
}

/// Whether anything has this name.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// The binaries that are new in the destination.
type Fresh = BTreeSet<String>;
/// Those that replace a file there, by the package that had it (`None`
/// for a file nobody recorded).
type Replaced = BTreeMap<Option<String>, BTreeSet<String>>;

/// Sorts the binaries `names` to install in `bin_dir` into new ones and
/// ones that replace a file; fails when a file there is not this package's
/// to replace (and no `--force`).
fn check_destination(
    args: &InstallArgs,
    source: &Source,
    bin_dir: &Path,
    tracker: Option<&Tracker>,
    names: &BTreeSet<String>,
) -> Result<(Fresh, Replaced), Failure> {
    let mut fresh = Fresh::new();
    let mut replaced = Replaced::new();
    let mut conflicts = Vec::new();
    for bin in names {
        let dst = bin_dir.join(bin);
        if !exists(&dst) {
            fresh.insert(bin.clone());
            continue;
        }
        let owner = tracker.and_then(|tracker| tracker.owner(bin));
        let same_package = owner
            .is_some_and(|owner| key_parts(owner).is_some_and(|(name, ..)| name == source.name));
        if args.force || same_package {
            replaced
                .entry(owner.map(str::to_string))
                .or_default()
                .insert(bin.clone());
            continue;
        }
        let shown_bin = bin.strip_suffix(EXE_SUFFIX).unwrap_or(bin);
        conflicts.push(match (owner, tracker) {
            (Some(owner), _) => format!(
                "binary `{shown_bin}` already exists in destination as part of `{}`",
                shown_key(owner)
            ),
            (None, Some(_)) => format!("binary `{shown_bin}` already exists in destination"),
            (None, None) => format!(
                "binary `{shown_bin}` already exists in destination `{}`",
                dst.display()
            ),
        });
    }
    if conflicts.is_empty() {
        Ok((fresh, replaced))
    } else {
        conflicts.push("Add --force to overwrite".to_string());
        Err(Failure::new(conflicts.join("\n")))
    }
}

/// Builds one package and installs its binaries into `root`.
fn install_one(
    session: &mut Session,
    args: &InstallArgs,
    root: &Path,
    source: &Source,
) -> Result<Installed, Failure> {
    let shown = source.shown();
    let key = source.key();
    let bin_dir = root.join("bin");

    // The build: the one package, its binaries unless told otherwise.
    let mut build_args = args.build.clone();
    build_args.manifest_path = Some(source.manifest_path.clone());
    build_args.packages = vec![source.name.clone()];
    let all_programs = build_args.targets.is_default();
    if all_programs {
        build_args.targets = Targets {
            bins: true,
            ..Targets::default()
        };
    }
    if let Some(scratch) = &source.scratch {
        let cfg = &session.ctx.cfg;
        let flag = build_args.target_dir.as_deref();
        if compile::configured_target_dir(cfg, &session.ctx.cwd, flag).is_none() {
            build_args.target_dir = Some(scratch.0.join("target"));
        }
    }

    // What can be known before the build: whether there is anything to
    // install, and whether what it would write is somebody else's.
    let ws =
        Workspace::load(&session.ctx.cwd, Some(&source.manifest_path)).map_err(Failure::new)?;
    let package = ws.members.iter().find(|member| member.name == source.name);
    let names_of = |kind: TargetKind| -> Vec<String> {
        let targets = package
            .into_iter()
            .flat_map(|package| package.targets_of(kind));
        targets.map(|target| target.name.clone()).collect()
    };
    let (bins, examples) = (names_of(TargetKind::Bin), names_of(TargetKind::Example));
    if bins.is_empty() && examples.is_empty() && source.scratch.is_none() {
        return Err(Failure::new("no packages found with binaries or examples"));
    }
    let targets = &build_args.targets;
    if bins.is_empty() && !targets.examples && targets.example.is_empty() {
        return Err(Failure::new(format!(
            "there is nothing to install in `{shown}`, because it has no binaries\n\
             `ship install` is only for installing programs, and can't be used with libraries.\n\
             To use a library crate, add it as a dependency to a Cargo project with `ship add`."
        )));
    }
    let mut expected: BTreeSet<String> = BTreeSet::new();
    let all_bins = bins.iter().filter(|_| targets.bins);
    let all_examples = examples.iter().filter(|_| targets.examples);
    for name in all_bins
        .chain(all_examples)
        .chain(&targets.bin)
        .chain(&targets.example)
    {
        expected.insert(exe_name(name));
    }
    let profile = match build_args.profile_name() {
        Some("dev") | None => "debug",
        Some(name) => name,
    };
    {
        let record = match args.no_track {
            true => None,
            false => Some(Locked::open(root)?),
        };
        let tracker = record.as_ref().map(|record| &record.tracker);
        // What is there already, before anything is built: the same
        // package, built the same way, with the same binaries.
        if let Some(tracker) = tracker
            && source.stable
            && !args.force
            && let Some(bins) = tracker.v1.get(&key)
            && !bins.is_empty()
            && bins.iter().all(|bin| exists(&bin_dir.join(bin)))
        {
            // What only `.crates.toml` knows was installed as cargo
            // installs by default.
            let default = Info {
                bins: bins.clone(),
                profile: "release".to_string(),
                ..Info::default()
            };
            let info = tracker.v2.get(&key).unwrap_or(&default);
            let wanted_target = match &build_args.target {
                Some(target) => target.clone(),
                None => match session.ctx.cfg.cargo("build.target") {
                    Some(toml::Value::String(target)) => target,
                    _ => crate::toolchain::host_triple().to_string(),
                },
            };
            let same = info.features == build_args.features.iter().cloned().collect()
                && info.all_features == build_args.all_features
                && info.no_default_features == build_args.no_default_features
                && info.profile == profile
                && info
                    .target
                    .as_ref()
                    .is_none_or(|target| *target == wanted_target)
                && info.bins == expected;
            if same {
                session.shell.status(
                    "Ignored",
                    format_args!("package `{shown}` is already installed, use --force to override"),
                );
                return Ok(Installed::Ignored);
            }
        }
        check_destination(args, source, &bin_dir, tracker, &expected)?;
    }
    session.shell.status("Installing", &shown);

    let failed = || Failure::new(format!("failed to compile `{shown}`"));
    let mut prepared = match &source.scratch {
        Some(_) => compile::prepare_foreign(session, &build_args, Intent::Build, &source.id)?,
        None => compile::prepare(session, &build_args, Intent::Build)?,
    };
    prepared.exhaustive = all_programs;
    let roots = select::targets(&prepared.packages, &build_args.targets, Intent::Build)?;
    let outcome = compile::build(session, &prepared, &build_args, roots, Lower::Everything)?;
    if outcome.status != build::Status::Success {
        session.shell.error(failed().message.unwrap_or_default());
        return Err(compile::failed(&outcome));
    }
    let mut built: BTreeMap<String, PathBuf> = BTreeMap::new();
    for artifact in &outcome.artifacts {
        if let Some(executable) = &artifact.executable
            && matches!(artifact.kind, TargetKind::Bin | TargetKind::Example)
        {
            built.insert(exe_name(&artifact.target), executable.clone());
        }
    }
    if built.is_empty() {
        return Err(Failure::new(
            "no binaries are available for install using the selected features",
        ));
    }
    let names: BTreeSet<String> = built.keys().cloned().collect();

    // What the compiler says it is, for the record.
    let rustc = std::process::Command::new(&prepared.toolchain.rustc)
        .arg("-vV")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
    let host = rustc.as_deref().and_then(|text| {
        let line = text.lines().find_map(|line| line.strip_prefix("host: "))?;
        Some(line.trim().to_string())
    });

    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("failed to create directory `{}`: {e}", bin_dir.display()))?;
    let mut record = if args.no_track {
        None
    } else {
        Some(Locked::open(root)?)
    };

    // Each binary: new, ours to replace, or somebody else's.
    let tracker = record.as_ref().map(|record| &record.tracker);
    let (fresh, replaced) = check_destination(args, source, &bin_dir, tracker, &names)?;

    // Into place: a copy next to its destination, then a rename.
    for (bin, from) in &built {
        let dst = bin_dir.join(bin);
        let verb = if fresh.contains(bin) {
            "Installing"
        } else {
            "Replacing"
        };
        session.shell.status(verb, dst.display());
        let staged = bin_dir.join(format!(".ship-install-{}-{bin}", std::process::id()));
        let moved = fs::copy(from, &staged)
            .and_then(|_| fs::rename(&staged, &dst))
            .map_err(|e| format!("failed to install `{}`: {e}", dst.display()));
        if moved.is_err() {
            let _ = fs::remove_file(&staged);
        }
        moved?;
    }

    if let Some(record) = &mut record {
        let tracker = &mut record.tracker;
        // What an older version of this package had and this one has not.
        let older: Vec<String> = tracker
            .v1
            .keys()
            .filter(|other| {
                **other != key && key_parts(other).is_some_and(|(name, ..)| name == source.name)
            })
            .cloned()
            .collect();
        for other in &older {
            let stale: Vec<String> = tracker.v1[other]
                .iter()
                .filter(|bin| !names.contains(*bin))
                .cloned()
                .collect();
            for bin in stale {
                let path = bin_dir.join(&bin);
                session.shell.status(
                    "Removing",
                    format_args!(
                        "executable `{}` from previous version {}",
                        path.display(),
                        shown_key(other)
                    ),
                );
                let _ = fs::remove_file(&path);
            }
            tracker.v1.remove(other);
            tracker.v2.remove(other);
        }
        // What was taken from other packages.
        let others: Vec<String> = tracker.v1.keys().filter(|k| **k != key).cloned().collect();
        for other in others {
            tracker.forget(&other, &names);
        }
        tracker
            .v1
            .entry(key.clone())
            .or_default()
            .extend(names.iter().cloned());
        let bins = tracker.v1[&key].clone();
        tracker.v2.insert(
            key.clone(),
            Info {
                version_req: source.version_req.clone(),
                bins,
                features: build_args.features.iter().cloned().collect(),
                all_features: build_args.all_features,
                no_default_features: build_args.no_default_features,
                profile: profile.to_string(),
                target: build_args.target.clone().or(host),
                rustc,
                other: Vec::new(),
            },
        );
        record.save()?;
    }

    let strip = |bins: &BTreeSet<String>| -> BTreeSet<String> {
        bins.iter()
            .map(|bin| bin.strip_suffix(EXE_SUFFIX).unwrap_or(bin).to_string())
            .collect()
    };
    if !fresh.is_empty() {
        session.shell.status(
            "Installed",
            format_args!("package `{shown}` ({})", executables(&strip(&fresh))),
        );
    }
    for (owner, bins) in &replaced {
        let old = owner.as_deref().map_or(shown.clone(), shown_key);
        session.shell.status(
            "Replaced",
            format_args!(
                "package `{old}` with `{shown}` ({})",
                executables(&strip(bins))
            ),
        );
    }
    Ok(Installed::Done)
}

/// `ship install --list`.
fn list(root: &Path) -> Outcome {
    let text = fs::read_to_string(root.join(".crates.toml")).unwrap_or_default();
    let tracker = Tracker::load(root, &text)?;
    let mut out = String::new();
    for (key, bins) in &tracker.v1 {
        out.push_str(&format!("{}:\n", shown_key(key)));
        for bin in bins {
            out.push_str(&format!("    {bin}\n"));
        }
    }
    let _ = std::io::stdout().write_all(out.as_bytes());
    Ok(ExitCode::SUCCESS)
}

/// `ship install`.
pub fn install(session: &mut Session, args: &InstallArgs) -> Outcome {
    let root = install_root(&session.ctx.cfg, &session.ctx.cwd, args.root.as_deref())?;
    if args.list {
        return list(&root);
    }
    if args.crates.is_empty() && args.path.is_none() && args.git.is_none() {
        return Err(Failure::new(
            "using `ship install` to install the binaries from the package in current working \
             directory is no longer supported, use `ship install --path .` instead. note: use \
             `ship build` if you want to simply build the package.",
        ));
    }
    if args.git.is_none() && (args.branch.is_some() || args.tag.is_some() || args.rev.is_some()) {
        return Err(Failure::new(
            "`--branch`, `--tag` and `--rev` name a commit of a `--git` repository",
        ));
    }
    let flag_req = match &args.version {
        Some(text) => Some(parse_requirement(text, "--version <VERSION>")?),
        None => None,
    };
    if flag_req.is_some() && (args.path.is_some() || args.git.is_some()) {
        return Err(Failure::new(
            "`--version` chooses among the versions of a registry; it cannot be used with \
             `--path` or `--git`",
        ));
    }
    // The packages asked for: none named is the one of `--path` or `--git`.
    let mut wanted: Vec<(Option<String>, Option<VersionReq>)> = Vec::new();
    for spec in &args.crates {
        let (name, req) = match spec.split_once('@') {
            Some((name, version)) => {
                if flag_req.is_some() {
                    return Err(Failure::new(
                        "cannot specify both `@<VERSION>` and `--version <VERSION>`",
                    ));
                }
                (
                    name,
                    Some(parse_requirement(version, "[CRATE[@<VER>]]...")?),
                )
            }
            None => (spec.as_str(), flag_req.clone()),
        };
        if name.is_empty() {
            return Err(Failure::new(format!("missing crate name in `{spec}`")));
        }
        wanted.push((Some(name.to_string()), req));
    }
    if wanted.is_empty() {
        wanted.push((None, None));
    }

    let many = wanted.len() > 1;
    let mut succeeded = Vec::new();
    let mut failed = Vec::new();
    let mut installed_any = false;
    for (name, req) in &wanted {
        let label = name.clone().unwrap_or_default();
        let name = name.as_deref();
        let source = match (&args.path, &args.git) {
            (Some(path), _) => from_path(session, path, name),
            (None, Some(url)) => from_git(session, args, url, name),
            (None, None) => from_registry(session, name.unwrap_or_default(), req.as_ref()),
        };
        let result = source.and_then(|source| install_one(session, args, &root, &source));
        session.shell.finish_progress();
        match result {
            Ok(done) => {
                // Cargo says where the binaries are for one that was there
                // already too.
                installed_any |= matches!(done, Installed::Done | Installed::Ignored);
                succeeded.push(label);
            }
            Err(failure) if many => {
                if let Some(message) = &failure.message {
                    session.shell.error(message);
                }
                failed.push(label);
            }
            Err(failure) => return Err(failure),
        }
    }
    if many {
        let mut summary = Vec::new();
        if !succeeded.is_empty() {
            summary.push(format!("Successfully installed {}!", succeeded.join(", ")));
        }
        if !failed.is_empty() {
            summary.push(format!(
                "Failed to install {} (see error(s) above).",
                failed.join(", ")
            ));
        }
        session.shell.status("Summary", summary.join(" "));
    }
    if installed_any {
        let bin_dir = root.join("bin");
        let on_path = std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir == bin_dir));
        if !on_path {
            session.shell.warning(format_args!(
                "be sure to add `{}` to your PATH to be able to run the installed binaries",
                bin_dir.display()
            ));
        }
    }
    if failed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Err(Failure::new("some crates failed to install"))
    }
}

/// `ship uninstall`.
pub fn uninstall(session: &mut Session, args: &UninstallArgs) -> Outcome {
    let root = install_root(&session.ctx.cfg, &session.ctx.cwd, args.root.as_deref())?;
    let bin_dir = root.join("bin");
    let mut record = Locked::open(&root)?;
    // The packages: those named, or the one of the current directory.
    let mut keys = Vec::new();
    if args.specs.is_empty() {
        let source = from_path(session, Path::new(""), None)?;
        let key = source.key();
        if !record.tracker.v1.contains_key(&key) {
            return Err(Failure::new(format!(
                "package `{}` is not installed",
                source.shown()
            )));
        }
        keys.push(key);
    }
    for spec in &args.specs {
        let (name, version) = match spec.split_once(['@', ':']) {
            Some((name, version)) => (name, Some(version)),
            None => (spec.as_str(), None),
        };
        let matching: Vec<&String> = record
            .tracker
            .v1
            .keys()
            .filter(|key| {
                key_parts(key).is_some_and(|(have, have_version, _)| {
                    have == name && version.is_none_or(|version| version == have_version)
                })
            })
            .collect();
        match matching.as_slice() {
            [] => {
                return Err(Failure::new(format!(
                    "package ID specification `{spec}` did not match any packages"
                )));
            }
            [key] => keys.push((*key).clone()),
            many => {
                let mut message = format!(
                    "There are multiple `{name}` packages in your project, and the specification \
                     `{spec}` is ambiguous.\nPlease re-run this command with one of the following \
                     specifications:"
                );
                for key in many {
                    if let Some((name, version, _)) = key_parts(key) {
                        message.push_str(&format!("\n  {name}@{version}"));
                    }
                }
                return Err(Failure::new(message));
            }
        }
    }
    for key in keys {
        let have = record.tracker.v1.get(&key).cloned().unwrap_or_default();
        let bins: BTreeSet<String> = if args.bins.is_empty() {
            have
        } else {
            let mut bins = BTreeSet::new();
            for bin in &args.bins {
                let file = match bin.ends_with(EXE_SUFFIX) {
                    true => bin.clone(),
                    false => exe_name(bin),
                };
                if !have.contains(&file) {
                    return Err(Failure::new(format!(
                        "binary `{bin}` not installed as part of `{}`",
                        shown_key(&key)
                    )));
                }
                bins.insert(file);
            }
            bins
        };
        for bin in &bins {
            let path = bin_dir.join(bin);
            session.shell.status("Removing", path.display());
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(Failure::new(format!(
                        "failed to remove `{}`: {e}",
                        path.display()
                    )));
                }
            }
        }
        record.tracker.forget(&key, &bins);
        record.save()?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_ids() {
        let key = "tiny 0.1.0 (path+file:///tmp/a%20b/tiny)";
        assert_eq!(
            key_parts(key),
            Some(("tiny", "0.1.0", "path+file:///tmp/a%20b/tiny"))
        );
        if cfg!(unix) {
            assert_eq!(shown_key(key), "tiny v0.1.0 (/tmp/a b/tiny)");
            assert_eq!(
                file_url(Path::new("/tmp/a b/tiny")),
                "file:///tmp/a%20b/tiny"
            );
        }
        assert_eq!(
            shown_key("rg 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)"),
            "rg v14.1.0"
        );
        assert_eq!(
            shown_key("x 0.1.0 (git+https://host/repo?branch=b#0123456789abcdef)"),
            "x v0.1.0 (https://host/repo?branch=b#01234567)"
        );
        assert_eq!(shown_key("nonsense"), "nonsense");
    }

    /// The two files are read and written as cargo 1.101 writes them.
    #[test]
    fn the_record_is_cargos() {
        let v1 = "[v1]\n\"tiny 0.1.0 (path+file:///o/tiny)\" = [\n    \"second\",\n    \"tiny\",\n]\n\"z 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"z\"]\n";
        let v2 = "{\"installs\":{\"tiny 0.1.0 (path+file:///o/tiny)\":{\"version_req\":null,\"bins\":[\"second\",\"tiny\"],\"features\":[\"loud\"],\"all_features\":false,\"no_default_features\":false,\"profile\":\"release\",\"target\":\"x86_64-unknown-linux-gnu\",\"rustc\":\"rustc 1.101.0 (4fe83d837 2026-12-22)\\nbinary: rustc\\n\"},\"z 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)\":{\"version_req\":\"=1.0.0\",\"bins\":[\"z\"],\"features\":[],\"all_features\":true,\"no_default_features\":true,\"profile\":\"debug\",\"target\":null,\"rustc\":null,\"later\":[1,{\"a\":true}]}}}";
        let dir = std::env::temp_dir().join(format!("ship-tracker-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".crates2.json"), v2).unwrap();
        let mut tracker = Tracker::load(&dir, v1).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(tracker.v1_text(), v1);
        assert_eq!(tracker.v2_text(), v2);
        assert_eq!(
            tracker.owner("second"),
            Some("tiny 0.1.0 (path+file:///o/tiny)")
        );
        assert_eq!(tracker.owner("nope"), None);

        // Losing a binary, then the last one.
        let key = "tiny 0.1.0 (path+file:///o/tiny)";
        tracker.forget(key, &BTreeSet::from(["second".to_string()]));
        assert!(tracker.v1_text().contains("tiny)\" = [\"tiny\"]\n"));
        assert!(
            tracker
                .v2_text()
                .contains("\"bins\":[\"tiny\"],\"features\":[\"loud\"]")
        );
        tracker.forget(key, &BTreeSet::from(["tiny".to_string()]));
        tracker.forget(
            "z 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
            &BTreeSet::from(["z".to_string()]),
        );
        assert_eq!(tracker.v1_text(), "[v1]\n");
        assert_eq!(tracker.v2_text(), "{\"installs\":{}}");
    }

    #[test]
    fn version_requirements() {
        let req = |text: &str| parse_requirement(text, "--version <VERSION>");
        assert_eq!(req("1.2.3").unwrap().to_string(), "=1.2.3");
        assert_eq!(req("^1.2").unwrap().to_string(), "^1.2");
        let failure = req("1.0").unwrap_err();
        assert_eq!(failure.code, 1);
        let message = failure.message.unwrap();
        assert!(
            message.starts_with("invalid value '1.0' for '--version <VERSION>': ")
                && message.contains("tip: if you want to specify SemVer range, add an explicit qualifier, like '^1.0'"),
            "{message}"
        );
        assert_eq!(
            executables(&BTreeSet::from(["a".to_string()])),
            "executable `a`"
        );
        assert_eq!(
            executables(&BTreeSet::from(["a".to_string(), "b".to_string()])),
            "executables `a`, `b`"
        );
    }
}
