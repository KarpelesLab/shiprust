//! The sparse index format: where a crate's file is, what its lines say,
//! and the registry's `config.json`.
//!
//! The protocol is cargo's, described in
//! <https://doc.rust-lang.org/cargo/reference/registry-index.html>. Nothing
//! here does I/O. Versions and version requirements are kept as the strings
//! the index holds.

use crate::json::{self, Value};
use std::collections::BTreeMap;

/// The newest index schema version (`v`) understood. Version 2 added
/// `features2`. Like cargo, entries with a newer version are ignored: they
/// may use syntax this code would misread.
pub const MAX_SCHEMA_VERSION: u64 = 2;

/// What a dependency is needed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepKind {
    /// `[dependencies]`.
    Normal,
    /// `[dev-dependencies]`.
    Dev,
    /// `[build-dependencies]`.
    Build,
}

/// One dependency of a published version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dep {
    /// The name the depending crate uses for it: the key in its manifest.
    /// For a renamed dependency this is the new name, and [`Dep::package`]
    /// is the crate to look for; see [`Dep::crate_name`].
    pub name: String,
    /// The version requirement, as written (`^1.0`, `>=0.2, <0.4`).
    pub req: String,
    /// The features of the dependency that are enabled.
    pub features: Vec<String>,
    /// Whether the dependency is optional.
    pub optional: bool,
    /// Whether the dependency's default features are enabled.
    pub default_features: bool,
    /// The platform the dependency is for: a target triple or a `cfg(...)`
    /// expression. `None` for every platform.
    pub target: Option<String>,
    pub kind: DepKind,
    /// The index URL of the registry the dependency comes from, when it is
    /// not the registry of the depending crate.
    pub registry: Option<String>,
    /// The real name of a renamed dependency.
    pub package: Option<String>,
}

impl Dep {
    /// The name of the crate to look up in the registry.
    pub fn crate_name(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.name)
    }
}

/// One published version of a crate: one line of its index file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// The crate's name, in the case it was published with.
    pub name: String,
    /// The version.
    pub vers: String,
    pub deps: Vec<Dep>,
    /// The SHA-256 of the `.crate` file, 64 lowercase hexadecimal digits.
    pub cksum: String,
    /// The features and what each enables: the index's `features` and
    /// `features2` merged.
    pub features: BTreeMap<String, Vec<String>>,
    /// Whether the version was yanked: only a lock file may select it.
    pub yanked: bool,
    /// The `links` value of the manifest.
    pub links: Option<String>,
    /// The minimum Rust version the crate declares.
    pub rust_version: Option<String>,
    /// The schema version of the line (1 when absent).
    pub v: u64,
}

impl IndexEntry {
    /// What [`super::Registry::download`] needs to fetch this version.
    #[cfg(test)]
    pub fn crate_ref(&self) -> CrateRef {
        CrateRef {
            name: self.name.clone(),
            version: self.vers.clone(),
            checksum: self.cksum.clone(),
        }
    }
}

/// A version of a crate to download: what a lock file records.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CrateRef {
    /// The crate's name, as the index spells it.
    pub name: String,
    pub version: String,
    /// The SHA-256 of the `.crate` file, in hexadecimal.
    pub checksum: String,
}

impl CrateRef {
    /// `<name>-<version>`: the directory the crate's tarball holds, and the
    /// stem of every cache file about it.
    pub fn dir_name(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }
}

/// The index file of one crate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexFile {
    /// The published versions, in the order of the file (publication order).
    pub entries: Vec<IndexEntry>,
    /// How many lines were left out: a schema version newer than
    /// [`MAX_SCHEMA_VERSION`], or a line that could not be read. cargo skips
    /// those too.
    pub skipped: usize,
}

/// The registry's `config.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryConfig {
    /// The download URL template, see [`RegistryConfig::download_url`].
    pub dl: String,
    /// The base URL of the web API, if the registry has one.
    pub api: Option<String>,
    /// Whether the registry asks for a token on every request.
    pub auth_required: bool,
}

impl RegistryConfig {
    /// Parses `config.json`.
    pub fn parse(text: &str) -> Result<RegistryConfig, String> {
        let value = json::parse(text).map_err(|e| format!("config.json: {e}"))?;
        let dl = value
            .str("dl")
            .ok_or("config.json: no `dl` download URL")?
            .to_string();
        Ok(RegistryConfig {
            dl,
            api: value.str("api").map(str::to_string),
            auth_required: value
                .get("auth-required")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// The URL of a crate's `.crate` file.
    ///
    /// `dl` may contain the markers `{crate}`, `{version}`, `{prefix}` (the
    /// directory of the crate's index file), `{lowerprefix}` (the same,
    /// lowercased) and `{sha256-checksum}`. Without any marker,
    /// `/{crate}/{version}/download` is appended.
    pub fn download_url(&self, krate: &CrateRef) -> String {
        const MARKERS: [&str; 5] = [
            "{crate}",
            "{version}",
            "{prefix}",
            "{lowerprefix}",
            "{sha256-checksum}",
        ];
        if !MARKERS.iter().any(|m| self.dl.contains(m)) {
            return format!(
                "{}/{}/{}/download",
                self.dl.trim_end_matches('/'),
                krate.name,
                krate.version
            );
        }
        self.dl
            .replace("{crate}", &krate.name)
            .replace("{version}", &krate.version)
            .replace("{prefix}", &prefix(&krate.name))
            .replace("{lowerprefix}", &prefix(&krate.name.to_ascii_lowercase()))
            .replace("{sha256-checksum}", &krate.checksum)
    }
}

/// Checks that `name` can be a crate on crates.io, so that it can be part
/// of a URL and of a file name: ASCII letters, digits, `-` and `_`, at most
/// 64 characters, starting with a letter or a digit.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    // Names Windows reserves for devices; crates.io refuses them as well.
    let lower = name.to_ascii_lowercase();
    let reserved = matches!(lower.as_str(), "con" | "prn" | "aux" | "nul")
        || (lower.len() == 4
            && (lower.starts_with("com") || lower.starts_with("lpt"))
            && lower.as_bytes()[3].is_ascii_digit());
    if ok && !reserved {
        Ok(())
    } else {
        Err(format!("{name:?} is not a valid crate name"))
    }
}

/// Checks that `version` can be part of a URL and of a file name: it starts
/// with a digit and holds only what a semantic version may.
pub fn check_version(version: &str) -> Result<(), String> {
    let ok = version.len() <= 128
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
    if ok {
        Ok(())
    } else {
        Err(format!("{version:?} is not a valid version"))
    }
}

/// Checks that `checksum` is a SHA-256 in hexadecimal.
pub fn check_checksum(checksum: &str) -> Result<(), String> {
    if checksum.len() == 64 && checksum.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("{checksum:?} is not a SHA-256 checksum"))
    }
}

/// The directory of a crate's index file: `1`, `2`, `3/a` for names of one
/// to three characters, `ab/cd` (the first four characters) otherwise. The
/// case of `name` is kept. `name` must have passed [`check_name`].
pub fn prefix(name: &str) -> String {
    match name.len() {
        1 => "1".to_string(),
        2 => "2".to_string(),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    }
}

/// The path of a crate's file in the index: [`prefix`] and the name, all
/// lowercased (`se/rd/serde`, `3/s/syn`). `name` must have passed
/// [`check_name`].
pub fn index_path(name: &str) -> String {
    let name = name.to_ascii_lowercase();
    format!("{}/{name}", prefix(&name))
}

/// Parses a crate's index file: one JSON object per line.
pub fn parse_file(text: &str) -> IndexFile {
    let mut file = IndexFile::default();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match parse_line(line) {
            Some(entry) => file.entries.push(entry),
            None => file.skipped += 1,
        }
    }
    file
}

/// Parses one line of an index file. `None` for a line to leave out.
pub fn parse_line(line: &str) -> Option<IndexEntry> {
    let value = json::parse(line).ok()?;
    let v = match value.get("v") {
        None | Some(Value::Null) => 1,
        Some(v) => v.as_u64()?,
    };
    if v > MAX_SCHEMA_VERSION {
        return None;
    }
    let name = value.str("name")?.to_string();
    let vers = value.str("vers")?.to_string();
    let cksum = value.str("cksum")?.to_ascii_lowercase();
    check_name(&name).ok()?;
    check_version(&vers).ok()?;
    check_checksum(&cksum).ok()?;

    let mut deps = Vec::new();
    for dep in optional(&value, "deps", Value::as_array)?.unwrap_or(&[]) {
        deps.push(parse_dep(dep)?);
    }
    let mut features: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in ["features", "features2"] {
        for (feature, enables) in optional(&value, key, Value::as_object)?.unwrap_or(&[]) {
            features
                .entry(feature.clone())
                .or_default()
                .extend(strings(enables)?);
        }
    }
    Some(IndexEntry {
        name,
        vers,
        deps,
        cksum,
        features,
        yanked: optional(&value, "yanked", Value::as_bool)?.unwrap_or(false),
        links: optional(&value, "links", Value::as_str)?.map(str::to_string),
        rust_version: optional(&value, "rust_version", Value::as_str)?.map(str::to_string),
        v,
    })
}

fn parse_dep(value: &Value) -> Option<Dep> {
    value.as_object()?;
    let string = |key| Some(optional(value, key, Value::as_str)?.map(str::to_string));
    let kind = match optional(value, "kind", Value::as_str)? {
        None | Some("normal") => DepKind::Normal,
        Some("dev") => DepKind::Dev,
        Some("build") => DepKind::Build,
        Some(_) => return None,
    };
    Some(Dep {
        name: value.str("name")?.to_string(),
        req: value.str("req")?.to_string(),
        features: match value.get("features") {
            None | Some(Value::Null) => Vec::new(),
            Some(list) => strings(list)?,
        },
        optional: optional(value, "optional", Value::as_bool)?.unwrap_or(false),
        default_features: optional(value, "default_features", Value::as_bool)?.unwrap_or(true),
        target: string("target")?,
        kind,
        registry: string("registry")?,
        package: string("package")?,
    })
}

/// The member `key` read with `read`: `Some(None)` when absent or null,
/// `None` when it has another type.
fn optional<'a, T>(
    value: &'a Value,
    key: &str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Option<Option<T>> {
    match value.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(member) => read(member).map(Some),
    }
}

/// An array of strings.
fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect()
}
