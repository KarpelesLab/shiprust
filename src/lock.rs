//! Reading and writing `Cargo.lock`.
//!
//! A [`Lockfile`] is the list of the packages of a dependency graph, each
//! with its exact version, where it comes from, its checksum and the packages
//! it depends on. [`Lockfile::parse`] reads the file cargo writes and
//! [`Lockfile::encode`] writes it back the way cargo does, byte for byte, so
//! that `ship` and cargo can share one lock file without churn.
//!
//! All four encodings cargo has used are read and written (see
//! [`LockVersion`]); new lock files use the latest one.
//!
//! In the file, a dependency is written in the shortest form that still
//! names one package: `"name"`, `"name version"` or
//! `"name version (source)"`. That text is a [`DepRef`]. In memory, a
//! dependency is always a full [`PackageId`]; [`Lockfile::find`] and
//! [`Lockfile::dep_ref`] convert between the two.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use toml::{Table, Value};

use crate::semver::Version;

/// Why a lock file could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockError(String);

impl LockError {
    fn new(message: impl Into<String>) -> LockError {
        LockError(message.into())
    }
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LockError {}

/// The encoding of a lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockVersion {
    /// The original encoding: no `version` line, dependencies always written
    /// in full, checksums kept in the `[metadata]` table.
    V1,
    /// No `version` line either. Dependencies in their shortest form and
    /// checksums next to their package. A git branch named `master` is not
    /// told apart from the default branch in dependencies.
    V2,
    /// `version = 3`: as V2, with `?branch=master` always spelled out.
    V3,
    /// `version = 4`: as V3, with the git reference of a source
    /// percent-encoded (`?branch=feat%2Fx`).
    V4,
}

impl LockVersion {
    /// What a new lock file uses when nothing asks for an older encoding.
    pub const DEFAULT: LockVersion = LockVersion::V4;

    /// The number of the encoding, as in `version = 4`.
    pub fn number(self) -> u32 {
        match self {
            LockVersion::V1 => 1,
            LockVersion::V2 => 2,
            LockVersion::V3 => 3,
            LockVersion::V4 => 4,
        }
    }

    /// The encoding with that number.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn from_number(number: u32) -> Option<LockVersion> {
        match number {
            1 => Some(LockVersion::V1),
            2 => Some(LockVersion::V2),
            3 => Some(LockVersion::V3),
            4 => Some(LockVersion::V4),
            _ => None,
        }
    }

    /// The encoding cargo picks for a new lock file, given the lowest
    /// `rust-version` (major, minor) among the workspace members: the latest
    /// one the cargo of that Rust release can read.
    pub fn for_rust_version(rust_version: Option<(u64, u64)>) -> LockVersion {
        match rust_version {
            None => LockVersion::DEFAULT,
            Some(v) if v >= (1, 83) => LockVersion::V4,
            Some(v) if v >= (1, 53) => LockVersion::V3,
            Some(v) if v >= (1, 41) => LockVersion::V2,
            Some(_) => LockVersion::V1,
        }
    }
}

/// What a git source follows.
///
/// The order of the variants is the order cargo sorts sources by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GitReference {
    /// `?tag=name`
    Tag(String),
    /// `?branch=name`
    Branch(String),
    /// `?rev=commit`
    Rev(String),
    /// Nothing given: the default branch of the repository.
    DefaultBranch,
}

/// The kind of a [`SourceId`].
///
/// The order of the variants is the order cargo sorts sources by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceKind {
    /// `registry+URL`: a registry with a git index. crates.io is always
    /// written this way, whatever protocol is used to reach it.
    Registry,
    /// `sparse+URL`: a registry with an HTTP index.
    SparseRegistry,
    /// `git+URL?reference#commit`: a git repository.
    Git(GitReference),
}

/// Where a package comes from, as the `source` of a lock file entry.
///
/// A package without a source is a local one (a workspace member or a
/// `path` dependency).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceId {
    /// A registry, or a git repository and what it follows.
    pub kind: SourceKind,
    /// The URL, without the `kind+` prefix, the query or the fragment.
    pub url: String,
    /// For a git source, the commit that is locked. Dependencies are written
    /// without it.
    pub precise: Option<String>,
}

impl SourceId {
    /// The index of crates.io, as lock files name it.
    pub const CRATES_IO: &'static str = "https://github.com/rust-lang/crates.io-index";

    /// The crates.io registry.
    pub fn crates_io() -> SourceId {
        SourceId::registry(SourceId::CRATES_IO)
    }

    /// The registry whose git index is at `url`.
    pub fn registry(url: impl Into<String>) -> SourceId {
        SourceId {
            kind: SourceKind::Registry,
            url: url.into(),
            precise: None,
        }
    }

    /// The registry whose sparse (HTTP) index is at `url`, written without
    /// `sparse+`.
    pub fn sparse(url: impl Into<String>) -> SourceId {
        SourceId {
            kind: SourceKind::SparseRegistry,
            url: url.into(),
            precise: None,
        }
    }

    /// The git repository at `url`, following `reference`, locked at the
    /// commit `precise`.
    pub fn git(url: impl Into<String>, reference: GitReference, precise: Option<&str>) -> SourceId {
        SourceId {
            kind: SourceKind::Git(reference),
            url: url.into(),
            precise: precise.map(str::to_string),
        }
    }

    /// Parses a source as written in a lock file of that version.
    ///
    /// The git reference is percent-decoded in a V4 file. In older files it
    /// is taken as written, which is how those files are produced.
    pub fn parse(text: &str, version: LockVersion) -> Result<SourceId, LockError> {
        let Some((kind, rest)) = text.split_once('+') else {
            return Err(LockError::new(format!(
                "invalid source `{text}`: expected `registry+URL`, `sparse+URL` or `git+URL`"
            )));
        };
        let plain = |kind| {
            if rest.is_empty() {
                return Err(LockError::new(format!("invalid source `{text}`: no URL")));
            }
            Ok(SourceId {
                kind,
                url: rest.to_string(),
                precise: None,
            })
        };
        match kind {
            "registry" => plain(SourceKind::Registry),
            "sparse" => plain(SourceKind::SparseRegistry),
            "git" => {
                let (rest, precise) = match rest.split_once('#') {
                    Some((rest, precise)) => (rest, Some(precise.to_string())),
                    None => (rest, None),
                };
                let (url, query) = rest.split_once('?').unwrap_or((rest, ""));
                if url.is_empty() {
                    return Err(LockError::new(format!("invalid source `{text}`: no URL")));
                }
                let decode = |s: &str| {
                    if version >= LockVersion::V4 {
                        form_decode(s)
                    } else {
                        s.to_string()
                    }
                };
                let mut reference = GitReference::DefaultBranch;
                for pair in query.split('&') {
                    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                    match decode(key).as_str() {
                        "branch" => reference = GitReference::Branch(decode(value)),
                        "tag" => reference = GitReference::Tag(decode(value)),
                        "rev" => reference = GitReference::Rev(decode(value)),
                        _ => {}
                    }
                }
                Ok(SourceId {
                    kind: SourceKind::Git(reference),
                    url: url.to_string(),
                    precise,
                })
            }
            _ => Err(LockError::new(format!(
                "invalid source `{text}`: unsupported source protocol `{kind}`"
            ))),
        }
    }

    /// The source as written in a lock file of that version.
    pub fn encode(&self, version: LockVersion) -> String {
        let mut out = String::new();
        match &self.kind {
            SourceKind::Registry => out.push_str("registry+"),
            SourceKind::SparseRegistry => out.push_str("sparse+"),
            SourceKind::Git(_) => out.push_str("git+"),
        }
        out.push_str(&self.url);
        if let SourceKind::Git(reference) = &self.kind {
            let (key, value) = match reference {
                GitReference::Tag(value) => ("tag", Some(value)),
                GitReference::Branch(value) => ("branch", Some(value)),
                GitReference::Rev(value) => ("rev", Some(value)),
                GitReference::DefaultBranch => ("", None),
            };
            if let Some(value) = value {
                out.push('?');
                out.push_str(key);
                out.push('=');
                if version >= LockVersion::V4 {
                    form_encode(value, &mut out);
                } else {
                    out.push_str(value);
                }
            }
            if let Some(precise) = &self.precise {
                out.push('#');
                out.push_str(precise);
            }
        }
        out
    }

    /// Whether this is a git repository.
    pub fn is_git(&self) -> bool {
        matches!(self.kind, SourceKind::Git(_))
    }

    /// Whether this is a registry.
    pub fn is_registry(&self) -> bool {
        !self.is_git()
    }

    /// The same source without the locked commit, as dependencies name it.
    pub fn without_precise(&self) -> SourceId {
        SourceId {
            kind: self.kind.clone(),
            url: self.url.clone(),
            precise: None,
        }
    }

    /// The source as a dependency of a lock file of that version names it:
    /// without the locked commit and, up to V2, without `?branch=master`.
    fn for_dep(&self, version: LockVersion) -> SourceId {
        let mut source = self.without_precise();
        if version <= LockVersion::V2
            && matches!(&source.kind, SourceKind::Git(GitReference::Branch(b)) if b == "master")
        {
            source.kind = SourceKind::Git(GitReference::DefaultBranch);
        }
        source
    }
}

impl fmt::Display for SourceId {
    /// The source in the latest encoding.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode(LockVersion::DEFAULT))
    }
}

/// Encodes as `application/x-www-form-urlencoded`: letters, digits and
/// `*-._` stay, a space becomes `+`, any other byte `%XX`.
fn form_encode(text: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 15)]));
            }
        }
    }
}

/// Undoes [`form_encode`]. A `%` that is not followed by two hex digits is
/// kept as it is.
fn form_decode(text: &str) -> String {
    let hex = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = match (bytes[i], bytes.get(i + 1), bytes.get(i + 2)) {
            (b'%', Some(&high), Some(&low)) => hex(high).zip(hex(low)),
            _ => None,
        };
        match escaped {
            Some((high, low)) => {
                out.push(high << 4 | low);
                i += 3;
            }
            None => {
                out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One package of a graph: its name, its version and where it comes from.
///
/// The order (name, version, source, with local packages first) is the
/// order of the packages in a lock file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageId {
    /// The name of the package.
    pub name: String,
    /// Its version.
    pub version: Version,
    /// Its source, or `None` for a local package.
    pub source: Option<SourceId>,
}

impl PackageId {
    /// The package `name` at `version` from `source`.
    pub fn new(name: impl Into<String>, version: Version, source: Option<SourceId>) -> PackageId {
        PackageId {
            name: name.into(),
            version,
            source,
        }
    }
}

impl fmt::Display for PackageId {
    /// `name version (source)`, or `name version` for a local package.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.version)?;
        if let Some(source) = &self.source {
            write!(f, " ({source})")?;
        }
        Ok(())
    }
}

/// A `[[package]]` entry of a lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The name of the package.
    pub name: String,
    /// Its exact version.
    pub version: Version,
    /// Where it comes from, or `None` for a local package.
    pub source: Option<SourceId>,
    /// The SHA-256 of its `.crate` file, in hex, for a registry package.
    pub checksum: Option<String>,
    /// The packages it depends on, in any order.
    pub dependencies: Vec<PackageId>,
    /// The package a `[replace]` section substitutes for this one. Such an
    /// entry is written without dependencies.
    pub replace: Option<PackageId>,
}

impl Package {
    /// A package without checksum or dependencies.
    pub fn new(name: impl Into<String>, version: Version, source: Option<SourceId>) -> Package {
        Package {
            name: name.into(),
            version,
            source,
            checksum: None,
            dependencies: Vec::new(),
            replace: None,
        }
    }

    /// The identity of this package.
    pub fn id(&self) -> PackageId {
        PackageId {
            name: self.name.clone(),
            version: self.version.clone(),
            source: self.source.clone(),
        }
    }

    /// Whether this is the package `id`. The locked commit of a git source
    /// plays no part.
    pub fn is(&self, id: &PackageId) -> bool {
        self.name == id.name && self.version == id.version && same_source(&self.source, &id.source)
    }
}

/// Whether two sources are the same, the locked commit aside.
fn same_source(a: &Option<SourceId>, b: &Option<SourceId>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.kind == b.kind && a.url == b.url,
        _ => false,
    }
}

/// A dependency as written in a lock file: a name, with a version and a
/// source only where needed to tell packages apart.
///
/// The order is the order of a `dependencies` list. It compares versions as
/// text, as cargo does: `foo 0.10.0` comes before `foo 0.9.0`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DepRef {
    /// The name of the package.
    pub name: String,
    /// Its version, if written.
    pub version: Option<String>,
    /// Its source without the locked commit, if written. A local package
    /// never has one.
    pub source: Option<SourceId>,
}

impl DepRef {
    /// Parses `name`, `name version` or `name version (source)`, as found
    /// in a lock file of that version.
    pub fn parse(text: &str, version: LockVersion) -> Result<DepRef, LockError> {
        let mut parts = text.splitn(3, ' ');
        let name = parts.next().unwrap_or_default();
        if name.is_empty() {
            return Err(LockError::new(format!(
                "invalid dependency `{text}`: no package name"
            )));
        }
        let dep_version = parts.next();
        let source = match parts.next() {
            None => None,
            Some(source) => {
                let Some(source) = source.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
                else {
                    return Err(LockError::new(format!(
                        "invalid dependency `{text}`: expected `name version (source)`"
                    )));
                };
                parse_source(source, version)
                    .map_err(|e| LockError::new(format!("invalid dependency `{text}`: {e}")))?
            }
        };
        Ok(DepRef {
            name: name.to_string(),
            version: dep_version.map(str::to_string),
            source,
        })
    }

    /// The dependency as written in a lock file of that version.
    pub fn encode(&self, version: LockVersion) -> String {
        let mut out = self.name.clone();
        if let Some(dep_version) = &self.version {
            out.push(' ');
            out.push_str(dep_version);
        }
        if let Some(source) = &self.source {
            out.push_str(" (");
            out.push_str(&source.encode(version));
            out.push(')');
        }
        out
    }
}

impl fmt::Display for DepRef {
    /// The dependency in the latest encoding.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode(LockVersion::DEFAULT))
    }
}

/// Parses the `source` of an entry. A `path+` source, which cargo never
/// writes but accepts, makes a local package.
fn parse_source(text: &str, version: LockVersion) -> Result<Option<SourceId>, LockError> {
    if text.starts_with("path+") {
        return Ok(None);
    }
    SourceId::parse(text, version).map(Some)
}

/// The contents of a `Cargo.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lockfile {
    /// The encoding the file was read in, and is written in.
    pub version: LockVersion,
    /// The packages of the graph, in any order: they are sorted when
    /// written.
    pub packages: Vec<Package>,
    /// The `[[patch.unused]]` entries: patches that matched no dependency.
    pub unused_patches: Vec<PackageId>,
    /// The `[metadata]` table, without the checksums a V1 file keeps there
    /// (those are in [`Package::checksum`]).
    pub metadata: BTreeMap<String, String>,
    /// The comment lines at the top of the file that was read. The two
    /// lines cargo always writes are added when missing; any other line is
    /// kept.
    pub header: Vec<String>,
}

/// The first comment line of every lock file.
const MARKER_LINE: &str = "# This file is automatically @generated by Cargo.";
/// The second one.
const EXTRA_LINE: &str = "# It is not intended for manual editing.";

impl Lockfile {
    /// An empty lock file in the given encoding.
    pub fn new(version: LockVersion) -> Lockfile {
        Lockfile {
            version,
            packages: Vec::new(),
            unused_patches: Vec::new(),
            metadata: BTreeMap::new(),
            header: Vec::new(),
        }
    }

    /// Reads the text of a `Cargo.lock`.
    ///
    /// As cargo does, this drops a dependency that names no package of the
    /// file (the trace of a bad merge) rather than failing, and ignores
    /// keys it does not know.
    pub fn parse(text: &str) -> Result<Lockfile, LockError> {
        let table: Table = text
            .parse()
            .map_err(|e| LockError::new(format!("the lock file is not valid TOML: {e}")))?;

        // Without a `version` line the file is V1 until something in it can
        // only be V2.
        let mut version = match table.get("version") {
            None => LockVersion::V1,
            Some(Value::Integer(3)) => LockVersion::V3,
            Some(Value::Integer(4)) => LockVersion::V4,
            Some(Value::Integer(n)) => {
                return Err(LockError::new(format!(
                    "lock file version `{n}` was found, but this version of ship does not \
                     understand this lock file, perhaps ship needs to be updated?"
                )));
            }
            Some(_) => return Err(LockError::new("`version` must be a number")),
        };

        let mut raw = Vec::new();
        if let Some(root) = table.get("root") {
            let Value::Table(root) = root else {
                return Err(LockError::new("`root` must be a table"));
            };
            raw.push(RawPackage::read(root, version)?);
        }
        for entry in tables(table.get("package"), "package")? {
            raw.push(RawPackage::read(entry, version)?);
        }

        let mut packages = Vec::with_capacity(raw.len());
        let mut seen = HashSet::new();
        for entry in &raw {
            let source = entry.source.as_ref().map(|s| (&s.kind, &s.url));
            if !seen.insert((&entry.name, &entry.version, source)) {
                return Err(LockError::new(format!(
                    "package `{}` is specified twice in the lockfile",
                    entry.name
                )));
            }
            if entry.checksum.is_some() {
                version = version.max(LockVersion::V2);
            }
            let mut package =
                Package::new(&entry.name, entry.version.clone(), entry.source.clone());
            package.checksum.clone_from(&entry.checksum);
            packages.push(package);
        }

        let mut lock = Lockfile::new(version);
        lock.packages = packages;
        lock.header = text
            .lines()
            .take_while(|line| line.starts_with('#'))
            .map(str::to_string)
            .collect();

        // Dependencies, now that every package is known.
        let mut short_form = false;
        for (i, entry) in raw.iter().enumerate() {
            let mut dependencies = Vec::with_capacity(entry.dependencies.len());
            for dep in &entry.dependencies {
                if let Some((found, short)) = lock.lookup(dep) {
                    short_form |= short;
                    dependencies.push(lock.packages[found].id());
                }
            }
            let replace = entry.replace.as_ref().and_then(|dep| {
                let (found, short) = lock.lookup(dep)?;
                short_form |= short;
                Some(lock.packages[found].id())
            });
            lock.packages[i].dependencies = dependencies;
            lock.packages[i].replace = replace;
        }
        if short_form {
            lock.version = lock.version.max(LockVersion::V2);
        }

        if let Some(patch) = table.get("patch") {
            let unused = match patch {
                Value::Table(patch) => patch.get("unused"),
                _ => return Err(LockError::new("`patch` must be a table")),
            };
            for entry in tables(unused, "patch.unused")? {
                let entry = RawPackage::read(entry, version)?;
                lock.unused_patches.push(PackageId {
                    name: entry.name,
                    version: entry.version,
                    source: entry.source,
                });
            }
        }

        match table.get("metadata") {
            None => {}
            Some(Value::Table(metadata)) => {
                for (key, value) in metadata {
                    let Value::String(value) = value else {
                        return Err(LockError::new(format!(
                            "`{key}` in `[metadata]` must be a string"
                        )));
                    };
                    let Some(id) = key.strip_prefix("checksum ") else {
                        lock.metadata.insert(key.clone(), value.clone());
                        continue;
                    };
                    // A V1 checksum. In a later file it is the trace of a
                    // bad merge, and dropped.
                    let dep = DepRef::parse(id, version)
                        .map_err(|e| LockError::new(format!("in `[metadata]`: {e}")))?;
                    if lock.version >= LockVersion::V2 || value == "<none>" {
                        continue;
                    }
                    if let Some((found, _)) = lock.lookup(&dep) {
                        lock.packages[found].checksum = Some(value.clone());
                    }
                }
            }
            Some(_) => return Err(LockError::new("`metadata` must be a table")),
        }

        // A V2 file with a single package and nothing else has no sign of
        // its encoding but the way it ends: V1 left a blank line there.
        if lock.version == LockVersion::V1
            && lock.packages.len() == 1
            && text.ends_with('\n')
            && !text.ends_with("\n\n")
        {
            lock.version = LockVersion::V2;
        }
        Ok(lock)
    }

    /// The package a dependency of this file names, if it names exactly one.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn find(&self, dep: &DepRef) -> Option<&Package> {
        self.lookup(dep).map(|(i, _)| &self.packages[i])
    }

    /// The package with that identity. The locked commit of a git source
    /// plays no part.
    pub fn package(&self, id: &PackageId) -> Option<&Package> {
        self.packages.iter().find(|p| p.is(id))
    }

    /// Finds the package `dep` names: its index, and whether `dep` was in a
    /// short form that only exists from V2 on.
    fn lookup(&self, dep: &DepRef) -> Option<(usize, bool)> {
        let mut short = false;
        let named = || {
            self.packages
                .iter()
                .enumerate()
                .filter(|(_, p)| p.name == dep.name)
        };
        // The version, or the only version there is of that name.
        let version = match &dep.version {
            Some(version) => version.clone(),
            None => {
                short = true;
                let mut versions = named().map(|(_, p)| &p.version);
                let first = versions.next()?;
                if versions.any(|v| v != first) {
                    return None;
                }
                first.to_string()
            }
        };
        let candidates: Vec<usize> = named()
            .filter(|(_, p)| p.version.to_string() == version)
            .map(|(i, _)| i)
            .collect();
        let found = match &dep.source {
            Some(source) => {
                let wanted = source.for_dep(self.version);
                candidates.into_iter().find(|&i| {
                    self.packages[i]
                        .source
                        .as_ref()
                        .is_some_and(|s| s.for_dep(self.version) == wanted)
                })?
            }
            None => {
                // A local package never has a source, so it wins. Failing
                // that, the only package of that name and version.
                let mut local = candidates
                    .iter()
                    .filter(|&&i| self.packages[i].source.is_none());
                match (local.next(), local.next()) {
                    (Some(&i), None) => i,
                    (Some(_), Some(_)) => return None,
                    (None, _) if candidates.len() == 1 => {
                        short = true;
                        candidates[0]
                    }
                    (None, _) => return None,
                }
            }
        };
        Some((found, short))
    }

    /// How a dependency on `id` is written in this file: in full in a V1
    /// file, otherwise as the name alone if the file has one package of
    /// that name, with the version if it has one package of that name and
    /// version, and with the source too if not.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn dep_ref(&self, id: &PackageId) -> DepRef {
        self.dep_ref_with(id, self.counts().as_ref())
    }

    /// For each package name, how many packages there are of each version.
    /// `None` in a V1 file, which never shortens.
    fn counts(&self) -> Option<Counts<'_>> {
        if self.version < LockVersion::V2 {
            return None;
        }
        let mut counts: Counts<'_> = HashMap::new();
        for package in &self.packages {
            *counts
                .entry(&package.name)
                .or_default()
                .entry(&package.version)
                .or_default() += 1;
        }
        Some(counts)
    }

    fn dep_ref_with(&self, id: &PackageId, counts: Option<&Counts<'_>>) -> DepRef {
        let mut dep = DepRef {
            name: id.name.clone(),
            version: Some(id.version.to_string()),
            source: id.source.as_ref().map(|s| s.for_dep(self.version)),
        };
        let versions = counts.and_then(|counts| counts.get(id.name.as_str()));
        if let Some(versions) = versions
            && versions.get(&id.version) == Some(&1)
        {
            dep.source = None;
            if versions.len() == 1 {
                dep.version = None;
            }
        }
        dep
    }

    /// The text of the lock file, exactly as cargo writes it: the packages
    /// sorted by name, version and source, each with its dependencies
    /// sorted and in their shortest form.
    pub fn encode(&self) -> String {
        let version = self.version;
        let mut out = String::new();

        out.push_str(MARKER_LINE);
        out.push('\n');
        out.push_str(EXTRA_LINE);
        out.push('\n');
        let mut comments = self.header.iter();
        if let Some(first) = comments.next() {
            if first != MARKER_LINE {
                out.push_str(first);
                out.push('\n');
            }
            if let Some(second) = comments.next() {
                if second != EXTRA_LINE {
                    out.push_str(second);
                    out.push('\n');
                }
                for line in comments {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }

        if version >= LockVersion::V3 {
            out.push_str(&format!("version = {}\n\n", version.number()));
        }

        let counts = self.counts();
        let mut packages: Vec<&Package> = self.packages.iter().collect();
        packages.sort_by(|a, b| {
            (&a.name, &a.version, &a.source).cmp(&(&b.name, &b.version, &b.source))
        });
        for package in packages {
            out.push_str("[[package]]\n");
            emit_id(
                &mut out,
                &package.name,
                &package.version,
                &package.source,
                version,
            );
            if version >= LockVersion::V2
                && let Some(checksum) = &package.checksum
            {
                out.push_str(&format!("checksum = {}\n", quote(checksum)));
            }
            if let Some(replace) = &package.replace {
                let replace = self.dep_ref_with(replace, counts.as_ref());
                out.push_str(&format!("replace = {}\n", quote(&replace.encode(version))));
            } else if !package.dependencies.is_empty() {
                let mut deps: Vec<DepRef> = package
                    .dependencies
                    .iter()
                    .map(|id| self.dep_ref_with(id, counts.as_ref()))
                    .collect();
                deps.sort();
                out.push_str("dependencies = [\n");
                for dep in deps {
                    out.push_str(&format!(" {},\n", quote(&dep.encode(version))));
                }
                out.push_str("]\n");
            }
            out.push('\n');
        }

        for patch in &self.unused_patches {
            out.push_str("[[patch.unused]]\n");
            emit_id(
                &mut out,
                &patch.name,
                &patch.version,
                &patch.source,
                version,
            );
            out.push('\n');
        }

        let mut metadata = self.metadata.clone();
        if version == LockVersion::V1 {
            for package in self.packages.iter().filter(|p| p.source.is_some()) {
                let id = self.dep_ref_with(&package.id(), None).encode(version);
                let checksum = package.checksum.as_deref().unwrap_or("<none>");
                metadata.insert(format!("checksum {id}"), checksum.to_string());
            }
        }
        if !metadata.is_empty() {
            let metadata: Table = metadata
                .into_iter()
                .map(|(key, value)| (key, Value::String(value)))
                .collect();
            let mut document = Table::new();
            document.insert("metadata".to_string(), Value::Table(metadata));
            out.push_str(&document.to_string());
        }

        // V1 left a blank line at the end of a file without metadata.
        if version >= LockVersion::V2 {
            while out.ends_with("\n\n") {
                out.pop();
            }
        }
        out
    }
}

impl fmt::Display for Lockfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode())
    }
}

/// Whether two lock file texts are the same but for their line endings.
/// cargo leaves a lock file alone when what it would write only differs
/// that way, so a file checked out with CRLF line endings stays as it is.
pub fn same_text(a: &str, b: &str) -> bool {
    a.lines().eq(b.lines())
}

/// The number of packages of each version, by package name.
type Counts<'a> = HashMap<&'a str, HashMap<&'a Version, usize>>;

/// Writes the `name`, `version` and `source` lines of an entry.
fn emit_id(
    out: &mut String,
    name: &str,
    package_version: &Version,
    source: &Option<SourceId>,
    version: LockVersion,
) {
    out.push_str(&format!("name = {}\n", quote(name)));
    out.push_str(&format!(
        "version = {}\n",
        quote(&package_version.to_string())
    ));
    if let Some(source) = source {
        out.push_str(&format!("source = {}\n", quote(&source.encode(version))));
    }
}

/// A TOML string, quoted the way cargo's TOML writer quotes it.
fn quote(text: &str) -> String {
    Value::String(text.to_string()).to_string()
}

/// The tables of an optional array of tables.
fn tables<'a>(value: Option<&'a Value>, what: &str) -> Result<Vec<&'a Table>, LockError> {
    let error = || LockError::new(format!("`{what}` must be an array of tables"));
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(entries)) => entries
            .iter()
            .map(|entry| entry.as_table().ok_or_else(error))
            .collect(),
        Some(_) => Err(error()),
    }
}

/// A `[[package]]` entry as written, before its dependencies are matched
/// with the packages of the file.
struct RawPackage {
    name: String,
    version: Version,
    source: Option<SourceId>,
    checksum: Option<String>,
    dependencies: Vec<DepRef>,
    replace: Option<DepRef>,
}

impl RawPackage {
    fn read(table: &Table, version: LockVersion) -> Result<RawPackage, LockError> {
        let name = match table.get("name") {
            Some(Value::String(name)) => name.clone(),
            Some(_) => return Err(LockError::new("the `name` of a package must be a string")),
            None => return Err(LockError::new("a package has no `name`")),
        };
        let string = |key: &str| match table.get(key) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.as_str())),
            Some(_) => Err(LockError::new(format!(
                "package `{name}`: `{key}` must be a string"
            ))),
        };
        let in_package = |e: String| LockError::new(format!("package `{name}`: {e}"));

        let Some(package_version) = string("version")? else {
            return Err(LockError::new(format!("package `{name}` has no `version`")));
        };
        let package_version = Version::parse(package_version)
            .map_err(|e| in_package(format!("invalid version `{package_version}`: {e}")))?;
        let source = match string("source")? {
            Some(source) => parse_source(source, version).map_err(|e| in_package(e.0))?,
            None => None,
        };
        let checksum = string("checksum")?.map(str::to_string);
        let replace = match string("replace")? {
            Some(replace) => Some(DepRef::parse(replace, version).map_err(|e| in_package(e.0))?),
            None => None,
        };
        let mut dependencies = Vec::new();
        match table.get("dependencies") {
            None => {}
            Some(Value::Array(entries)) => {
                for entry in entries {
                    let Value::String(entry) = entry else {
                        return Err(in_package(
                            "`dependencies` must be an array of strings".to_string(),
                        ));
                    };
                    dependencies.push(DepRef::parse(entry, version).map_err(|e| in_package(e.0))?);
                }
            }
            Some(_) => {
                return Err(in_package(
                    "`dependencies` must be an array of strings".to_string(),
                ));
            }
        }
        Ok(RawPackage {
            name,
            version: package_version,
            source,
            checksum,
            dependencies,
            replace,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The fixtures below were written by cargo 1.101 for one workspace: two
    // local packages, three versions of `itertools`, `itoa` 1.0.15 from both
    // crates.io and a git branch, `gitdep` and `other` from a tag and from
    // the `master` branch of the same repository, and an unused patch. Only
    // the URL of the git repository was changed afterwards.

    /// The same workspace locked with no `rust-version`.
    const V4: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "either",
 "gitdep 0.3.0 (git+https://example.com/repo.git?tag=v1.0%2Ba)",
 "helper",
 "itertools 0.10.5",
 "itertools 0.9.0",
 "itoa 1.0.15 (registry+https://github.com/rust-lang/crates.io-index)",
 "itoa 1.0.15 (git+https://example.com/repo.git?branch=feat%2Fx%2By)",
]

[[package]]
name = "either"
version = "1.19.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0e9c71c2167ca323c882b99918929403426e2373ea17242ff5653e0d5e1058be"

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?tag=v1.0%2Ba#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git?tag=v1.0%2Ba)",
]

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git?branch=master)",
]

[[package]]
name = "helper"
version = "0.1.0"
dependencies = [
 "gitdep 0.3.0 (git+https://example.com/repo.git?branch=master)",
 "itertools 0.14.0",
]

[[package]]
name = "itertools"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "284f18f85651fe11e8a991b2adb42cb078325c996ed026d994719efcfca1d54b"
dependencies = [
 "either",
]

[[package]]
name = "itertools"
version = "0.10.5"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "b0fd2260e829bddf4cb6ea802289de2f86d6a7a690192fbe91b3f46e0f2c8473"
dependencies = [
 "either",
]

[[package]]
name = "itertools"
version = "0.14.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2b192c782037fadd9cfa75548310488aabdbf3d2da73885b31bd0abd03351285"
dependencies = [
 "either",
]

[[package]]
name = "itoa"
version = "1.0.15"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "4a5f13b858c8d314ee3e8f639011f7ccefe71f97f96e50151fb991f267928e2c"

[[package]]
name = "itoa"
version = "1.0.15"
source = "git+https://example.com/repo.git?branch=feat%2Fx%2By#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?tag=v1.0%2Ba#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"

[[patch.unused]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git#e7f96e80a321c41c83716417e4feed413980a5e1"
"#;

    /// The same workspace locked with `rust-version = "1.60"`.
    const V3: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 3

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "either",
 "gitdep 0.3.0 (git+https://example.com/repo.git?tag=v1.0+a)",
 "helper",
 "itertools 0.10.5",
 "itertools 0.9.0",
 "itoa 1.0.15 (registry+https://github.com/rust-lang/crates.io-index)",
 "itoa 1.0.15 (git+https://example.com/repo.git?branch=feat/x+y)",
]

[[package]]
name = "either"
version = "1.19.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0e9c71c2167ca323c882b99918929403426e2373ea17242ff5653e0d5e1058be"

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?tag=v1.0+a#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git?tag=v1.0+a)",
]

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git?branch=master)",
]

[[package]]
name = "helper"
version = "0.1.0"
dependencies = [
 "gitdep 0.3.0 (git+https://example.com/repo.git?branch=master)",
 "itertools 0.14.0",
]

[[package]]
name = "itertools"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "284f18f85651fe11e8a991b2adb42cb078325c996ed026d994719efcfca1d54b"
dependencies = [
 "either",
]

[[package]]
name = "itertools"
version = "0.10.5"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "b0fd2260e829bddf4cb6ea802289de2f86d6a7a690192fbe91b3f46e0f2c8473"
dependencies = [
 "either",
]

[[package]]
name = "itertools"
version = "0.14.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2b192c782037fadd9cfa75548310488aabdbf3d2da73885b31bd0abd03351285"
dependencies = [
 "either",
]

[[package]]
name = "itoa"
version = "1.0.15"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "4a5f13b858c8d314ee3e8f639011f7ccefe71f97f96e50151fb991f267928e2c"

[[package]]
name = "itoa"
version = "1.0.15"
source = "git+https://example.com/repo.git?branch=feat/x+y#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?tag=v1.0+a#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"

[[patch.unused]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git#e7f96e80a321c41c83716417e4feed413980a5e1"
"#;

    /// The same workspace locked with `rust-version = "1.52"`.
    const V2: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "either",
 "gitdep 0.3.0 (git+https://example.com/repo.git?tag=v1.0+a)",
 "helper",
 "itertools 0.10.5",
 "itertools 0.9.0",
 "itoa 1.0.15 (registry+https://github.com/rust-lang/crates.io-index)",
 "itoa 1.0.15 (git+https://example.com/repo.git?branch=feat/x+y)",
]

[[package]]
name = "either"
version = "1.19.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0e9c71c2167ca323c882b99918929403426e2373ea17242ff5653e0d5e1058be"

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?tag=v1.0+a#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git?tag=v1.0+a)",
]

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git)",
]

[[package]]
name = "helper"
version = "0.1.0"
dependencies = [
 "gitdep 0.3.0 (git+https://example.com/repo.git)",
 "itertools 0.14.0",
]

[[package]]
name = "itertools"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "284f18f85651fe11e8a991b2adb42cb078325c996ed026d994719efcfca1d54b"
dependencies = [
 "either",
]

[[package]]
name = "itertools"
version = "0.10.5"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "b0fd2260e829bddf4cb6ea802289de2f86d6a7a690192fbe91b3f46e0f2c8473"
dependencies = [
 "either",
]

[[package]]
name = "itertools"
version = "0.14.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "2b192c782037fadd9cfa75548310488aabdbf3d2da73885b31bd0abd03351285"
dependencies = [
 "either",
]

[[package]]
name = "itoa"
version = "1.0.15"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "4a5f13b858c8d314ee3e8f639011f7ccefe71f97f96e50151fb991f267928e2c"

[[package]]
name = "itoa"
version = "1.0.15"
source = "git+https://example.com/repo.git?branch=feat/x+y#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?tag=v1.0+a#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"

[[patch.unused]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git#e7f96e80a321c41c83716417e4feed413980a5e1"
"#;

    /// The same workspace locked with `rust-version = "1.40"`.
    const V1: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "either 1.19.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "gitdep 0.3.0 (git+https://example.com/repo.git?tag=v1.0+a)",
 "helper 0.1.0",
 "itertools 0.10.5 (registry+https://github.com/rust-lang/crates.io-index)",
 "itertools 0.9.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "itoa 1.0.15 (registry+https://github.com/rust-lang/crates.io-index)",
 "itoa 1.0.15 (git+https://example.com/repo.git?branch=feat/x+y)",
]

[[package]]
name = "either"
version = "1.19.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?tag=v1.0+a#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git?tag=v1.0+a)",
]

[[package]]
name = "gitdep"
version = "0.3.0"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"
dependencies = [
 "other 0.1.0+meta.1 (git+https://example.com/repo.git)",
]

[[package]]
name = "helper"
version = "0.1.0"
dependencies = [
 "gitdep 0.3.0 (git+https://example.com/repo.git)",
 "itertools 0.14.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "itertools"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "either 1.19.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "itertools"
version = "0.10.5"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "either 1.19.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "itertools"
version = "0.14.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "either 1.19.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "itoa"
version = "1.0.15"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "itoa"
version = "1.0.15"
source = "git+https://example.com/repo.git?branch=feat/x+y#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?tag=v1.0+a#e7f96e80a321c41c83716417e4feed413980a5e1"

[[package]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git?branch=master#e7f96e80a321c41c83716417e4feed413980a5e1"

[[patch.unused]]
name = "other"
version = "0.1.0+meta.1"
source = "git+https://example.com/repo.git#e7f96e80a321c41c83716417e4feed413980a5e1"

[metadata]
"checksum either 1.19.0 (registry+https://github.com/rust-lang/crates.io-index)" = "0e9c71c2167ca323c882b99918929403426e2373ea17242ff5653e0d5e1058be"
"checksum gitdep 0.3.0 (git+https://example.com/repo.git)" = "<none>"
"checksum gitdep 0.3.0 (git+https://example.com/repo.git?tag=v1.0+a)" = "<none>"
"checksum itertools 0.10.5 (registry+https://github.com/rust-lang/crates.io-index)" = "b0fd2260e829bddf4cb6ea802289de2f86d6a7a690192fbe91b3f46e0f2c8473"
"checksum itertools 0.14.0 (registry+https://github.com/rust-lang/crates.io-index)" = "2b192c782037fadd9cfa75548310488aabdbf3d2da73885b31bd0abd03351285"
"checksum itertools 0.9.0 (registry+https://github.com/rust-lang/crates.io-index)" = "284f18f85651fe11e8a991b2adb42cb078325c996ed026d994719efcfca1d54b"
"checksum itoa 1.0.15 (git+https://example.com/repo.git?branch=feat/x+y)" = "<none>"
"checksum itoa 1.0.15 (registry+https://github.com/rust-lang/crates.io-index)" = "4a5f13b858c8d314ee3e8f639011f7ccefe71f97f96e50151fb991f267928e2c"
"checksum other 0.1.0+meta.1 (git+https://example.com/repo.git)" = "<none>"
"checksum other 0.1.0+meta.1 (git+https://example.com/repo.git?tag=v1.0+a)" = "<none>"
"#;

    const REPO: &str = "https://example.com/repo.git";
    const COMMIT: &str = "e7f96e80a321c41c83716417e4feed413980a5e1";

    fn parse(text: &str) -> Lockfile {
        Lockfile::parse(text).unwrap_or_else(|e| panic!("{e}"))
    }

    fn error(text: &str) -> String {
        Lockfile::parse(text).unwrap_err().to_string()
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn dep(text: &str) -> DepRef {
        DepRef::parse(text, LockVersion::V4).unwrap()
    }

    fn crates_io(name: &str, version: &str) -> PackageId {
        PackageId::new(name, v(version), Some(SourceId::crates_io()))
    }

    fn local(name: &str, version: &str) -> PackageId {
        PackageId::new(name, v(version), None)
    }

    #[test]
    fn own_lockfile_round_trips() {
        // A checkout may have converted the line endings.
        let text = include_str!("../Cargo.lock").replace("\r\n", "\n");
        let lock = parse(&text);
        assert_eq!(lock.version, LockVersion::V4);
        assert!(lock.packages.iter().any(|p| p.name == "shiprust"));
        assert!(lock.packages.len() > 10);
        assert_eq!(lock.encode(), text);
        assert_eq!(lock.to_string(), text);

        // Every dependency names a package of the file.
        for package in &lock.packages {
            for id in &package.dependencies {
                assert!(lock.package(id).is_some(), "{id}");
            }
        }
    }

    #[test]
    fn cargo_lockfiles_round_trip_in_every_version() {
        for (text, version) in [
            (V4, LockVersion::V4),
            (V3, LockVersion::V3),
            (V2, LockVersion::V2),
            (V1, LockVersion::V1),
        ] {
            let lock = parse(text);
            assert_eq!(lock.version, version);
            assert_eq!(lock.packages.len(), 12);
            assert_eq!(lock.unused_patches.len(), 1);
            assert!(lock.metadata.is_empty());
            assert_eq!(lock.encode(), text, "{version:?}");
        }
    }

    #[test]
    fn versions_hold_the_same_graph_and_convert() {
        let v4 = parse(V4);
        for (text, version) in [
            (V3, LockVersion::V3),
            (V2, LockVersion::V2),
            (V1, LockVersion::V1),
        ] {
            let mut lock = parse(text);
            lock.version = LockVersion::V4;
            assert_eq!(lock, v4, "{version:?} read");

            let mut lock = v4.clone();
            lock.version = version;
            assert_eq!(lock.encode(), text, "{version:?} written");
        }
    }

    #[test]
    fn reads_packages() {
        let lock = parse(V4);

        let app = lock.package(&local("app", "0.1.0")).unwrap();
        assert_eq!(app.source, None);
        assert_eq!(app.checksum, None);
        assert_eq!(app.dependencies.len(), 7);
        assert_eq!(app.id(), local("app", "0.1.0"));

        let either = lock.package(&crates_io("either", "1.19.0")).unwrap();
        assert_eq!(either.source, Some(SourceId::crates_io()));
        assert_eq!(
            either.checksum.as_deref(),
            Some("0e9c71c2167ca323c882b99918929403426e2373ea17242ff5653e0d5e1058be")
        );
        assert!(either.dependencies.is_empty());

        // Dependencies are full identities, whatever their written form.
        assert!(app.dependencies.contains(&crates_io("either", "1.19.0")));
        assert!(app.dependencies.contains(&local("helper", "0.1.0")));
        assert!(app.dependencies.contains(&crates_io("itertools", "0.9.0")));
        assert!(app.dependencies.contains(&crates_io("itertools", "0.10.5")));
        assert!(app.dependencies.contains(&crates_io("itoa", "1.0.15")));
        let branch = GitReference::Branch("feat/x+y".to_string());
        let itoa_git = PackageId::new(
            "itoa",
            v("1.0.15"),
            Some(SourceId::git(REPO, branch, Some(COMMIT))),
        );
        assert!(app.dependencies.contains(&itoa_git));
        let tag = GitReference::Tag("v1.0+a".to_string());
        let tagged = SourceId::git(REPO, tag, Some(COMMIT));
        let gitdep = PackageId::new("gitdep", v("0.3.0"), Some(tagged.clone()));
        assert!(app.dependencies.contains(&gitdep));

        // The package is found with or without the locked commit.
        let gitdep = lock.package(&gitdep).unwrap();
        assert_eq!(
            gitdep.dependencies,
            [PackageId::new(
                "other",
                v("0.1.0+meta.1"),
                Some(tagged.clone())
            )]
        );
        let unlocked = PackageId::new("gitdep", v("0.3.0"), Some(tagged.without_precise()));
        assert_eq!(lock.package(&unlocked), Some(gitdep));
        assert_eq!(lock.package(&local("gitdep", "0.3.0")), None);
        assert_eq!(lock.package(&crates_io("either", "1.18.0")), None);

        assert_eq!(
            lock.unused_patches,
            [PackageId::new(
                "other",
                v("0.1.0+meta.1"),
                Some(SourceId::git(
                    REPO,
                    GitReference::DefaultBranch,
                    Some(COMMIT)
                ))
            )]
        );
        assert_eq!(lock.header, [MARKER_LINE, EXTRA_LINE]);
    }

    #[test]
    fn decodes_dependencies() {
        let lock = parse(V4);
        let found = |text: &str| lock.find(&dep(text)).map(|p| p.id().to_string());
        let registry = "registry+https://github.com/rust-lang/crates.io-index";

        // One package of that name.
        assert_eq!(found("either"), Some(format!("either 1.19.0 ({registry})")));
        assert_eq!(found("helper"), Some("helper 0.1.0".to_string()));
        assert_eq!(found("either 1.19.0"), found("either"));
        assert_eq!(
            found(&format!("either 1.19.0 ({registry})")),
            found("either")
        );
        assert_eq!(found("helper 0.1.0"), found("helper"));

        // Several versions of one name.
        assert_eq!(found("itertools"), None);
        assert_eq!(
            found("itertools 0.9.0"),
            Some(format!("itertools 0.9.0 ({registry})"))
        );
        assert_eq!(
            found("itertools 0.10.5"),
            Some(format!("itertools 0.10.5 ({registry})"))
        );

        // Two sources for one name and version.
        assert_eq!(found("itoa"), None);
        assert_eq!(found("itoa 1.0.15"), None);
        assert_eq!(
            found(&format!("itoa 1.0.15 ({registry})")),
            Some(format!("itoa 1.0.15 ({registry})"))
        );
        assert_eq!(
            found(&format!("itoa 1.0.15 (git+{REPO}?branch=feat%2Fx%2By)")),
            Some(format!(
                "itoa 1.0.15 (git+{REPO}?branch=feat%2Fx%2By#{COMMIT})"
            ))
        );
        assert_eq!(
            found(&format!("gitdep 0.3.0 (git+{REPO}?branch=master)")),
            Some(format!("gitdep 0.3.0 (git+{REPO}?branch=master#{COMMIT})"))
        );

        // Nothing by that name, version or source.
        assert_eq!(found("nothing"), None);
        assert_eq!(found("either 1.0.0"), None);
        assert_eq!(found(&format!("either 1.19.0 (git+{REPO})")), None);
        assert_eq!(found(&format!("helper 0.1.0 ({registry})")), None);
        assert_eq!(found(&format!("gitdep 0.3.0 (git+{REPO})")), None);
        assert_eq!(
            found(&format!("gitdep 0.3.0 (git+{REPO}?branch=main)")),
            None
        );

        // Up to V2, the default branch and `master` are one.
        let v2 = parse(V2);
        let master = v2
            .find(&DepRef::parse(&format!("gitdep 0.3.0 (git+{REPO})"), LockVersion::V2).unwrap());
        assert_eq!(
            master.unwrap().source.as_ref().unwrap().kind,
            SourceKind::Git(GitReference::Branch("master".to_string()))
        );
    }

    #[test]
    fn encodes_dependencies_in_their_shortest_form() {
        let lock = parse(V4);
        let shown = |lock: &Lockfile, id: &PackageId| lock.dep_ref(id).encode(lock.version);
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let itoa_git = PackageId::new(
            "itoa",
            v("1.0.15"),
            Some(SourceId::git(
                REPO,
                GitReference::Branch("feat/x+y".to_string()),
                Some(COMMIT),
            )),
        );
        let master = PackageId::new(
            "gitdep",
            v("0.3.0"),
            Some(SourceId::git(
                REPO,
                GitReference::Branch("master".to_string()),
                Some(COMMIT),
            )),
        );

        assert_eq!(shown(&lock, &crates_io("either", "1.19.0")), "either");
        assert_eq!(shown(&lock, &local("helper", "0.1.0")), "helper");
        assert_eq!(
            shown(&lock, &crates_io("itertools", "0.10.5")),
            "itertools 0.10.5"
        );
        assert_eq!(
            shown(&lock, &crates_io("itoa", "1.0.15")),
            format!("itoa 1.0.15 ({registry})")
        );
        assert_eq!(
            shown(&lock, &itoa_git),
            format!("itoa 1.0.15 (git+{REPO}?branch=feat%2Fx%2By)")
        );
        assert_eq!(
            shown(&lock, &master),
            format!("gitdep 0.3.0 (git+{REPO}?branch=master)")
        );
        // A package the file does not have is written in full.
        assert_eq!(
            shown(&lock, &crates_io("serde", "1.0.0")),
            format!("serde 1.0.0 ({registry})")
        );

        // What is written is read back as the same package.
        for package in &lock.packages {
            let written = lock.dep_ref(&package.id());
            assert_eq!(lock.find(&written), Some(package), "{written}");
            let reread = DepRef::parse(&written.encode(lock.version), lock.version).unwrap();
            assert_eq!(reread, written);
        }

        let mut v3 = lock.clone();
        v3.version = LockVersion::V3;
        assert_eq!(
            shown(&v3, &itoa_git),
            format!("itoa 1.0.15 (git+{REPO}?branch=feat/x+y)")
        );
        let mut v2 = lock.clone();
        v2.version = LockVersion::V2;
        assert_eq!(shown(&v2, &master), format!("gitdep 0.3.0 (git+{REPO})"));
        assert_eq!(shown(&v2, &crates_io("either", "1.19.0")), "either");
        let mut v1 = lock.clone();
        v1.version = LockVersion::V1;
        assert_eq!(
            shown(&v1, &crates_io("either", "1.19.0")),
            format!("either 1.19.0 ({registry})")
        );
        assert_eq!(shown(&v1, &local("helper", "0.1.0")), "helper 0.1.0");
    }

    #[test]
    fn dependency_references() {
        let full = dep("foo 1.2.3 (registry+https://example.com/index)");
        assert_eq!(full.name, "foo");
        assert_eq!(full.version.as_deref(), Some("1.2.3"));
        assert_eq!(
            full.source,
            Some(SourceId::registry("https://example.com/index"))
        );
        assert_eq!(
            full.to_string(),
            "foo 1.2.3 (registry+https://example.com/index)"
        );
        assert_eq!(dep("foo 1.2.3").to_string(), "foo 1.2.3");
        assert_eq!(dep("foo").to_string(), "foo");
        assert_eq!(dep("foo").version, None);
        // A path source is no source.
        assert_eq!(dep("foo 1.2.3 (path+file:///src/foo)"), dep("foo 1.2.3"));

        // The order of a `dependencies` list: versions compare as text.
        let mut deps = [
            dep("b"),
            dep("a 0.9.0"),
            dep("a 0.10.0"),
            dep("a 0.10.0 (git+https://example.com/a)"),
            dep("a 0.10.0 (registry+https://example.com/index)"),
            dep("a"),
        ];
        deps.sort();
        assert_eq!(
            deps.map(|d| d.to_string()),
            [
                "a",
                "a 0.10.0",
                "a 0.10.0 (registry+https://example.com/index)",
                "a 0.10.0 (git+https://example.com/a)",
                "a 0.9.0",
                "b",
            ]
        );

        let error = |text: &str| {
            DepRef::parse(text, LockVersion::V4)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(error(""), "invalid dependency ``: no package name");
        assert_eq!(
            error("foo 1.2.3 registry+https://example.com"),
            "invalid dependency `foo 1.2.3 registry+https://example.com`: \
             expected `name version (source)`"
        );
        assert_eq!(
            error("foo 1.2.3 (svn+https://example.com)"),
            "invalid dependency `foo 1.2.3 (svn+https://example.com)`: invalid source \
             `svn+https://example.com`: unsupported source protocol `svn`"
        );
    }

    #[test]
    fn sources() {
        let parse = |text: &str, version| SourceId::parse(text, version).unwrap();

        let registry = parse(
            "registry+https://github.com/rust-lang/crates.io-index",
            LockVersion::V4,
        );
        assert_eq!(registry, SourceId::crates_io());
        assert!(registry.is_registry());
        assert!(!registry.is_git());
        assert_eq!(
            registry.to_string(),
            "registry+https://github.com/rust-lang/crates.io-index"
        );

        let sparse = parse("sparse+https://example.com/index/", LockVersion::V4);
        assert_eq!(sparse.kind, SourceKind::SparseRegistry);
        assert_eq!(sparse.url, "https://example.com/index/");
        assert_eq!(sparse.to_string(), "sparse+https://example.com/index/");

        let git = parse("git+https://example.com/r.git#abc123", LockVersion::V4);
        assert_eq!(git.kind, SourceKind::Git(GitReference::DefaultBranch));
        assert_eq!(git.url, "https://example.com/r.git");
        assert_eq!(git.precise.as_deref(), Some("abc123"));
        assert!(git.is_git());
        assert_eq!(git.to_string(), "git+https://example.com/r.git#abc123");
        assert_eq!(
            git.without_precise().to_string(),
            "git+https://example.com/r.git"
        );

        for (text, reference) in [
            ("branch=dev", GitReference::Branch("dev".to_string())),
            ("tag=v1.0", GitReference::Tag("v1.0".to_string())),
            ("rev=0a1b2c", GitReference::Rev("0a1b2c".to_string())),
        ] {
            let text = format!("git+https://example.com/r.git?{text}#abc123");
            for version in [LockVersion::V1, LockVersion::V3, LockVersion::V4] {
                let source = parse(&text, version);
                assert_eq!(source.kind, SourceKind::Git(reference.clone()));
                assert_eq!(source.encode(version), text);
            }
        }

        // V4 percent-encodes the reference; older versions write it as is.
        let branch = GitReference::Branch("feat/a b+c&d=é".to_string());
        let source = SourceId::git("https://example.com/r.git", branch, Some("abc"));
        let v4 = "git+https://example.com/r.git?branch=feat%2Fa+b%2Bc%26d%3D%C3%A9#abc";
        assert_eq!(source.encode(LockVersion::V4), v4);
        assert_eq!(parse(v4, LockVersion::V4), source);
        assert_eq!(
            source.encode(LockVersion::V3),
            "git+https://example.com/r.git?branch=feat/a b+c&d=é#abc"
        );
        let v3 = parse(
            "git+https://example.com/r.git?branch=feat/x+y%2F#abc",
            LockVersion::V3,
        );
        assert_eq!(
            v3.kind,
            SourceKind::Git(GitReference::Branch("feat/x+y%2F".to_string()))
        );
        // Unknown parameters are dropped, and a stray `%` is kept.
        let odd = parse(
            "git+https://example.com/r.git?x=1&tag=100%&y",
            LockVersion::V4,
        );
        assert_eq!(
            odd.kind,
            SourceKind::Git(GitReference::Tag("100%".to_string()))
        );
        assert_eq!(odd.to_string(), "git+https://example.com/r.git?tag=100%25");

        // The order cargo sorts sources by.
        let mut sources = [
            parse("git+https://a.example/r", LockVersion::V4),
            parse("git+https://a.example/r?rev=1", LockVersion::V4),
            parse("git+https://a.example/r?branch=b", LockVersion::V4),
            parse("git+https://a.example/r?tag=t", LockVersion::V4),
            parse("sparse+https://a.example/", LockVersion::V4),
            parse("registry+https://z.example/", LockVersion::V4),
            parse("registry+https://a.example/", LockVersion::V4),
        ];
        sources.sort();
        assert_eq!(
            sources.map(|s| s.to_string()),
            [
                "registry+https://a.example/",
                "registry+https://z.example/",
                "sparse+https://a.example/",
                "git+https://a.example/r?tag=t",
                "git+https://a.example/r?branch=b",
                "git+https://a.example/r?rev=1",
                "git+https://a.example/r",
            ]
        );

        let error = |text: &str| {
            SourceId::parse(text, LockVersion::V4)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            error("https://example.com"),
            "invalid source `https://example.com`: expected `registry+URL`, `sparse+URL` \
             or `git+URL`"
        );
        assert_eq!(
            error("hg+https://example.com"),
            "invalid source `hg+https://example.com`: unsupported source protocol `hg`"
        );
        assert_eq!(error("registry+"), "invalid source `registry+`: no URL");
        assert_eq!(
            error("git+?branch=x"),
            "invalid source `git+?branch=x`: no URL"
        );
    }

    #[test]
    fn writes_a_new_lockfile() {
        let registry = Some(SourceId::crates_io());
        let git = Some(SourceId::git(
            "https://example.com/dep.git",
            GitReference::Branch("release/1.x".to_string()),
            Some("0123abcd"),
        ));
        let mut lock = Lockfile::new(LockVersion::DEFAULT);

        // Packages and dependencies are given in no particular order.
        let mut root = Package::new("root", v("0.1.0"), None);
        root.dependencies = vec![
            PackageId::new("zeta", v("0.10.0"), registry.clone()),
            PackageId::new("zeta", v("0.9.1"), registry.clone()),
            PackageId::new("gitdep", v("2.0.0"), git.clone()),
            local("alpha", "0.0.0"),
            PackageId::new("twin", v("1.0.0"), registry.clone()),
            PackageId::new("twin", v("1.0.0"), git.clone()),
        ];
        let mut zeta10 = Package::new("zeta", v("0.10.0"), registry.clone());
        zeta10.checksum = Some("10".repeat(32));
        zeta10.dependencies = vec![PackageId::new("zeta", v("0.9.1"), registry.clone())];
        let mut zeta9 = Package::new("zeta", v("0.9.1"), registry.clone());
        zeta9.checksum = Some("09".repeat(32));
        let mut twin = Package::new("twin", v("1.0.0"), registry.clone());
        twin.checksum = Some("aa".repeat(32));
        lock.packages = vec![
            zeta10,
            root,
            Package::new("twin", v("1.0.0"), git.clone()),
            twin,
            zeta9,
            Package::new("gitdep", v("2.0.0"), git.clone()),
            Package::new("alpha", v("0.0.0"), None),
        ];

        let expected = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "alpha"
version = "0.0.0"

[[package]]
name = "gitdep"
version = "2.0.0"
source = "git+https://example.com/dep.git?branch=release%2F1.x#0123abcd"

[[package]]
name = "root"
version = "0.1.0"
dependencies = [
 "alpha",
 "gitdep",
 "twin 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "twin 1.0.0 (git+https://example.com/dep.git?branch=release%2F1.x)",
 "zeta 0.10.0",
 "zeta 0.9.1",
]

[[package]]
name = "twin"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[[package]]
name = "twin"
version = "1.0.0"
source = "git+https://example.com/dep.git?branch=release%2F1.x#0123abcd"

[[package]]
name = "zeta"
version = "0.9.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0909090909090909090909090909090909090909090909090909090909090909"

[[package]]
name = "zeta"
version = "0.10.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "1010101010101010101010101010101010101010101010101010101010101010"
dependencies = [
 "zeta 0.9.1",
]
"#;
        assert_eq!(lock.encode(), expected);

        // Reading it back gives the same graph, in the order of the file.
        let reread = parse(expected);
        assert_eq!(reread.encode(), expected);
        assert_eq!(reread.packages.len(), lock.packages.len());
        for package in &lock.packages {
            let other = reread.package(&package.id()).unwrap();
            assert_eq!(other.checksum, package.checksum);
            let mut wanted = package.dependencies.clone();
            wanted.sort();
            let mut found = other.dependencies.clone();
            found.sort();
            assert_eq!(found, wanted);
        }

        // A lock file with no package at all.
        let empty = Lockfile::new(LockVersion::V4);
        let text = format!("{MARKER_LINE}\n{EXTRA_LINE}\nversion = 4\n");
        assert_eq!(empty.encode(), text);
        assert_eq!(parse(&text), {
            let mut lock = empty.clone();
            lock.header = vec![MARKER_LINE.to_string(), EXTRA_LINE.to_string()];
            lock
        });
    }

    #[test]
    fn keeps_metadata_and_extra_comments() {
        let text = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
# A note someone added.
# And another.
version = 3

[[package]]
name = "solo"
version = "1.0.0"

[metadata]
"a b" = 'c"d'
plain = "value"
"#;
        let lock = parse(text);
        assert_eq!(lock.version, LockVersion::V3);
        assert_eq!(lock.header.len(), 4);
        assert_eq!(lock.metadata.len(), 2);
        assert_eq!(lock.metadata["a b"], "c\"d");
        assert_eq!(lock.metadata["plain"], "value");
        assert_eq!(lock.encode(), text);

        // Missing or foreign leading comments: cargo's two lines come first.
        let bare = "version = 3\n\n[[package]]\nname = \"solo\"\nversion = \"1.0.0\"\n";
        let lock = parse(bare);
        assert!(lock.header.is_empty());
        assert_eq!(
            lock.encode(),
            format!("{MARKER_LINE}\n{EXTRA_LINE}\n{bare}")
        );
        let foreign = format!("# Mine.\n{bare}");
        assert_eq!(
            parse(&foreign).encode(),
            format!("{MARKER_LINE}\n{EXTRA_LINE}\n# Mine.\n{bare}")
        );
    }

    #[test]
    fn replaced_packages() {
        let text = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "dep 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "dep"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
replace = "dep 1.0.0 (git+https://example.com/dep.git)"

[[package]]
name = "dep"
version = "1.0.0"
source = "git+https://example.com/dep.git#0123abcd"
"#;
        let lock = parse(text);
        let replaced = lock.package(&crates_io("dep", "1.0.0")).unwrap();
        let by = replaced.replace.as_ref().unwrap();
        assert_eq!(
            by.source.as_ref().unwrap().precise.as_deref(),
            Some("0123abcd")
        );
        assert!(replaced.dependencies.is_empty());
        assert_eq!(lock.encode(), text);
    }

    #[test]
    fn tolerates_what_cargo_tolerates() {
        // A dependency on a package the file does not have is dropped, an
        // unknown key ignored, a `path+` source taken as none.
        let text = r#"version = 4
unknown = true

[[package]]
name = "app"
version = "0.1.0"
source = "path+file:///src/app"
extra = 1
dependencies = [
 "gone 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "here",
 "twice",
]

[[package]]
name = "here"
version = "0.2.0"

[[package]]
name = "twice"
version = "1.0.0"

[[package]]
name = "twice"
version = "2.0.0"
"#;
        let lock = parse(text);
        let app = lock.package(&local("app", "0.1.0")).unwrap();
        assert_eq!(app.dependencies, [local("here", "0.2.0")]);

        // Windows line endings read the same, and compare equal as text.
        let crlf = V4.replace('\n', "\r\n");
        assert_eq!(parse(&crlf), parse(V4));
        assert!(same_text(&crlf, V4));
        assert!(same_text(&parse(&crlf).encode(), &crlf));
        assert!(!same_text(V4, V3));

        // The `[root]` table of very old lock files is one more package.
        let old = r#"[root]
name = "app"
version = "0.1.0"
dependencies = [
 "dep 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "dep"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[metadata]
"checksum dep 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)" = "abcd"
"#;
        let lock = parse(old);
        assert_eq!(lock.version, LockVersion::V1);
        let dep = lock.package(&crates_io("dep", "1.0.0")).unwrap();
        assert_eq!(dep.checksum.as_deref(), Some("abcd"));
        assert!(lock.metadata.is_empty());
        let app = lock.package(&local("app", "0.1.0")).unwrap();
        assert_eq!(app.dependencies, [crates_io("dep", "1.0.0")]);
    }

    #[test]
    fn tells_v1_from_v2() {
        let header = format!("{MARKER_LINE}\n{EXTRA_LINE}\n");
        let registry = "registry+https://github.com/rust-lang/crates.io-index";

        // A single package: only the end of the file tells.
        let solo = format!("{header}[[package]]\nname = \"solo\"\nversion = \"1.0.0\"\n");
        assert_eq!(parse(&solo).version, LockVersion::V2);
        assert_eq!(parse(&solo).encode(), solo);
        let solo_v1 = format!("{solo}\n");
        assert_eq!(parse(&solo_v1).version, LockVersion::V1);
        assert_eq!(parse(&solo_v1).encode(), solo_v1);

        // A checksum next to its package, or a short dependency, is V2.
        let pair = |dep: &str, checksum: &str| {
            format!(
                "{header}[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\
                 dependencies = [\n \"{dep}\",\n]\n\n\
                 [[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n\
                 source = \"{registry}\"\n{checksum}"
            )
        };
        let full = format!("dep 1.0.0 ({registry})");
        assert_eq!(parse(&pair(&full, "")).version, LockVersion::V1);
        assert_eq!(
            parse(&pair(&full, "checksum = \"abcd\"\n")).version,
            LockVersion::V2
        );
        assert_eq!(parse(&pair("dep", "")).version, LockVersion::V2);
        assert_eq!(parse(&pair("dep 1.0.0", "")).version, LockVersion::V2);

        // Checksums left in the metadata of a V2 file are dropped.
        let merged = format!(
            "{}\n[metadata]\n\"checksum {full}\" = \"ffff\"\nkept = \"yes\"\n",
            pair("dep", "checksum = \"abcd\"\n")
        );
        let lock = parse(&merged);
        assert_eq!(lock.version, LockVersion::V2);
        let dep = lock.package(&crates_io("dep", "1.0.0")).unwrap();
        assert_eq!(dep.checksum.as_deref(), Some("abcd"));
        assert_eq!(lock.metadata.len(), 1);
        assert_eq!(lock.metadata["kept"], "yes");
    }

    #[test]
    fn lock_versions() {
        assert_eq!(LockVersion::DEFAULT, LockVersion::V4);
        for version in [
            LockVersion::V1,
            LockVersion::V2,
            LockVersion::V3,
            LockVersion::V4,
        ] {
            assert_eq!(LockVersion::from_number(version.number()), Some(version));
        }
        assert_eq!(LockVersion::from_number(0), None);
        assert_eq!(LockVersion::from_number(5), None);

        // What cargo 1.101 picks for a workspace with that `rust-version`.
        let pick = LockVersion::for_rust_version;
        assert_eq!(pick(None), LockVersion::V4);
        assert_eq!(pick(Some((1, 95))), LockVersion::V4);
        assert_eq!(pick(Some((1, 83))), LockVersion::V4);
        assert_eq!(pick(Some((1, 82))), LockVersion::V3);
        assert_eq!(pick(Some((1, 78))), LockVersion::V3);
        assert_eq!(pick(Some((1, 53))), LockVersion::V3);
        assert_eq!(pick(Some((1, 52))), LockVersion::V2);
        assert_eq!(pick(Some((1, 41))), LockVersion::V2);
        assert_eq!(pick(Some((1, 40))), LockVersion::V1);
        assert_eq!(pick(Some((2, 0))), LockVersion::V4);
    }

    #[test]
    fn errors() {
        assert!(error("version = ").starts_with("the lock file is not valid TOML: "));
        for n in [1, 2, 5] {
            assert_eq!(
                error(&format!("version = {n}\n")),
                format!(
                    "lock file version `{n}` was found, but this version of ship does not \
                     understand this lock file, perhaps ship needs to be updated?"
                )
            );
        }
        assert_eq!(error("version = \"4\"\n"), "`version` must be a number");
        assert_eq!(
            error("package = 1\n"),
            "`package` must be an array of tables"
        );
        assert_eq!(
            error("[[package]]\nversion = \"1.0.0\"\n"),
            "a package has no `name`"
        );
        assert_eq!(
            error("[[package]]\nname = \"a\"\n"),
            "package `a` has no `version`"
        );
        assert_eq!(
            error("[[package]]\nname = \"a\"\nversion = 1\n"),
            "package `a`: `version` must be a string"
        );
        assert_eq!(
            error("[[package]]\nname = \"a\"\nversion = \"1.19\"\n"),
            "package `a`: invalid version `1.19`: unexpected end of input while parsing \
             minor version number"
        );
        assert_eq!(
            error("[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"bogus+x\"\n"),
            "package `a`: invalid source `bogus+x`: unsupported source protocol `bogus`"
        );
        assert_eq!(
            error("[[package]]\nname = \"a\"\nversion = \"1.0.0\"\ndependencies = [1]\n"),
            "package `a`: `dependencies` must be an array of strings"
        );
        assert_eq!(
            error(
                "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n\
                 dependencies = [\"b 1.0.0 nonsense\"]\n"
            ),
            "package `a`: invalid dependency `b 1.0.0 nonsense`: expected \
             `name version (source)`"
        );
        let twice = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\n";
        assert_eq!(
            error(&format!("{twice}{twice}")),
            "package `a` is specified twice in the lockfile"
        );
        assert_eq!(
            error("[metadata]\nfoo = 1\n"),
            "`foo` in `[metadata]` must be a string"
        );
        assert_eq!(
            error("[patch]\nunused = 1\n"),
            "`patch.unused` must be an array of tables"
        );
    }
}
