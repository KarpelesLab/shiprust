//! Package ID specifications: what `-p` takes, in cargo's forms and with
//! cargo's messages.
//!
//! ```text
//! name            name@1    name@1.2    name@1.2.3    name:1.2.3
//! URL             URL#name  URL#1.2.3   URL#name@1.2.3
//! kind+URL...     registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0
//!                 path+file:///abs/dir#name@0.1.0     git+https://host/repo?tag=v1#name
//! ```
//!
//! A specification names one package of the dependency graph
//! ([`Spec::query`]): none is cargo's "did not match any packages" with the
//! nearest name, several is its "is ambiguous" with the specifications
//! that tell them apart.
//!
//! # What differs from cargo
//!
//! - The URL of a registry is compared as text with the one the lock file
//!   records; crates.io is known by the index URL cargo writes
//!   (`https://github.com/rust-lang/crates.io-index`) only.
//! - The query of a git URL (`?branch=`) is not compared: the repository
//!   and, when given, the name and version are.

use crate::cli::edit_distance;
use crate::lock::{PackageId, SourceKind};
use std::path::Path;

/// A package a specification may name.
#[derive(Debug, Clone, Copy)]
pub struct Candidate<'a> {
    /// The package.
    pub id: &'a PackageId,
    /// Its directory, for a local package.
    pub dir: Option<&'a Path>,
}

/// A parsed package ID specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// As it was written.
    text: String,
    /// The package's name; `None` when only a URL was given and its last
    /// component did not give one.
    name: Option<String>,
    /// The version, whole or its first components (`1`, `1.2`).
    version: Option<String>,
    /// The URL, without the kind, the query and the fragment.
    url: Option<String>,
    /// `registry`, `sparse`, `git` or `path`, when the URL has it.
    kind: Option<String>,
}

/// Whether `name` can be a package's name.
fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("package name cannot be empty".to_string());
    }
    match name
        .chars()
        .find(|c| !(c.is_alphanumeric() || *c == '-' || *c == '_'))
    {
        Some(bad) => Err(format!(
            "invalid character `{bad}` in package name: `{name}`, characters must be Unicode \
             XID characters (numbers, `-`, `_`, or most letters)"
        )),
        None => Ok(()),
    }
}

/// Whether `text` is a version or the first components of one.
fn valid_version(text: &str) -> bool {
    let core = text.split(['-', '+']).next().unwrap_or(text);
    let parts: Vec<&str> = core.split('.').collect();
    let numbers = parts
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    numbers && parts.len() <= 3 && (parts.len() == 3 || core.len() == text.len())
}

/// Whether the version `have` is what the specification's `wanted` names:
/// equal, or `wanted` gives its first components.
fn version_matches(wanted: &str, have: &str) -> bool {
    let parts: Vec<&str> = wanted.split('.').collect();
    if parts.len() >= 3 {
        // Build metadata is not part of what a version is.
        let strip = |v: &str| v.split('+').next().unwrap_or(v).to_string();
        return strip(wanted) == strip(have) || wanted == have;
    }
    let core = have.split(['-', '+']).next().unwrap_or(have);
    // `1.2` does not name the pre-release 1.2.0-beta.
    if core.len() != have.len() && have[core.len()..].starts_with('-') {
        return false;
    }
    let have: Vec<&str> = core.split('.').collect();
    have.len() >= parts.len() && have[..parts.len()] == parts[..]
}

impl Spec {
    /// Reads a specification. The error is cargo's, without the similar
    /// name [`Spec::query`] adds.
    pub fn parse(text: &str) -> Result<Spec, String> {
        let invalid = |why: String| {
            format!("invalid package ID specification: `{text}`\n\nCaused by:\n  {why}")
        };
        let name_version = |part: &str| -> Result<(String, Option<String>), String> {
            let (name, version) = match part.split_once(['@', ':']) {
                Some((name, version)) => (name, Some(version)),
                None => (part, None),
            };
            valid_name(name).map_err(invalid)?;
            if let Some(version) = version
                && !valid_version(version)
            {
                return Err(invalid(
                    "unexpected version requirement, expected a version like \"1.32\"".to_string(),
                ));
            }
            Ok((name.to_string(), version.map(str::to_string)))
        };
        if !text.contains("://") {
            let (name, version) = name_version(text)?;
            return Ok(Spec {
                text: text.to_string(),
                name: Some(name),
                version,
                url: None,
                kind: None,
            });
        }
        let (kind, rest) = match text.split_once('+') {
            Some((kind, rest)) if !kind.contains("://") => {
                if !matches!(kind, "registry" | "sparse" | "git" | "path") {
                    return Err(invalid(format!("unsupported source protocol: {kind}")));
                }
                (Some(kind.to_string()), rest)
            }
            _ => (None, text),
        };
        let (location, fragment) = match rest.split_once('#') {
            Some((location, fragment)) => (location, Some(fragment)),
            None => (rest, None),
        };
        let url = location.split('?').next().unwrap_or(location);
        let url = url.trim_end_matches('/').to_string();
        let last = url.rsplit('/').next().unwrap_or("");
        let last = last.strip_suffix(".git").unwrap_or(last);
        let (name, version) = match fragment {
            // `URL#1.2.3`: the name is the last component of the URL.
            Some(fragment) if fragment.starts_with(|c: char| c.is_ascii_digit()) => {
                if !valid_version(fragment) {
                    return Err(invalid(
                        "unexpected version requirement, expected a version like \"1.32\""
                            .to_string(),
                    ));
                }
                (None, Some(fragment.to_string()))
            }
            Some(fragment) => {
                let (name, version) = name_version(fragment)?;
                (Some(name), version)
            }
            None => (None, None),
        };
        // A registry's URL does not end with a package's name.
        let from_url =
            !matches!(kind.as_deref(), Some("registry" | "sparse")) && valid_name(last).is_ok();
        Ok(Spec {
            text: text.to_string(),
            name: name.or_else(|| from_url.then(|| last.to_string())),
            version,
            url: Some(url),
            kind,
        })
    }

    /// The name the specification gives, if it gives one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The version the specification gives, whole or in part.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// The URL the specification gives, without the kind, the query and
    /// the fragment.
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    /// Whether `candidate` is what the specification names.
    pub fn matches(&self, candidate: &Candidate<'_>) -> bool {
        let id = candidate.id;
        if let Some(version) = &self.version
            && !version_matches(version, &id.version.to_string())
        {
            return false;
        }
        let Some(url) = &self.url else {
            return self.name.as_deref() == Some(id.name.as_str());
        };
        let same_url = |other: &str| {
            let trim = |u: &str| {
                let u = u.trim_end_matches('/');
                u.strip_suffix(".git").unwrap_or(u).to_string()
            };
            trim(other) == trim(url)
        };
        match (&id.source, candidate.dir) {
            (Some(source), _) => {
                let kind = match source.kind {
                    SourceKind::Registry => "registry",
                    SourceKind::SparseRegistry => "sparse",
                    SourceKind::Git(_) => "git",
                };
                if self.kind.as_deref().is_some_and(|wanted| wanted != kind) {
                    return false;
                }
                if !same_url(&source.url) {
                    return false;
                }
                match (&self.name, &source.kind) {
                    // The name a git URL ends with is the repository's.
                    (Some(name), SourceKind::Git(_)) => {
                        *name == id.name || !self.text.contains('#') || self.fragment_is_version()
                    }
                    (Some(name), _) => *name == id.name,
                    (None, _) => true,
                }
            }
            (None, Some(dir)) => {
                if self.kind.as_deref().is_some_and(|kind| kind != "path") {
                    return false;
                }
                if !url.starts_with("file://") {
                    return false;
                }
                let same_dir = same_file_url(url, dir, cfg!(windows))
                    || file_url_path(url, cfg!(windows)).is_some_and(|path| {
                        std::fs::canonicalize(path)
                            .is_ok_and(|real| std::fs::canonicalize(dir).is_ok_and(|d| d == real))
                    });
                let named = !self.text.contains('#') || self.fragment_is_version();
                same_dir && (named || self.name.as_deref() == Some(id.name.as_str()))
            }
            (None, None) => false,
        }
    }

    /// Whether what follows `#` is a version alone.
    fn fragment_is_version(&self) -> bool {
        self.text
            .split_once('#')
            .is_some_and(|(_, fragment)| fragment.starts_with(|c: char| c.is_ascii_digit()))
    }

    /// The one package among `candidates` the specification names, or
    /// cargo's error.
    pub fn query<'a>(&self, candidates: &[Candidate<'a>]) -> Result<&'a PackageId, String> {
        let found: Vec<&Candidate<'a>> = candidates.iter().filter(|c| self.matches(c)).collect();
        match found.as_slice() {
            [one] => Ok(one.id),
            [] => {
                // As cargo: the packages a looser specification names,
                // else a name that is near.
                let looser = |spec: Spec| -> Vec<&Candidate<'a>> {
                    candidates.iter().filter(|c| spec.matches(c)).collect()
                };
                let mut near = Vec::new();
                if self.url.is_some() && self.name.is_some() {
                    near = looser(Spec {
                        url: None,
                        kind: None,
                        ..self.clone()
                    });
                }
                let whole = |version: &String| version.parse::<crate::semver::Version>().is_ok();
                if near.is_empty()
                    && self.name.is_some()
                    && self.version.as_ref().is_some_and(whole)
                {
                    near = looser(Spec {
                        url: None,
                        kind: None,
                        version: None,
                        ..self.clone()
                    });
                }
                let help = if near.is_empty() {
                    similar(self.name.as_deref().unwrap_or(&self.text), candidates)
                } else {
                    format!(
                        "\nhelp: there are similar package ID specifications:\n{}",
                        minimal(&near)
                    )
                };
                Err(format!(
                    "package ID specification `{}` did not match any packages{help}",
                    self.text
                ))
            }
            many => Err(format!(
                "specification `{}` is ambiguous\nhelp: re-run this command with one of the \
                 following specifications{}",
                self.text,
                minimal(many)
            )),
        }
    }
}

/// The shortest specification of each of `many`, one per line: the
/// version, and the source when two share a name and a version.
fn minimal(many: &[&Candidate<'_>]) -> String {
    let mut text = String::new();
    for candidate in many {
        let id = candidate.id;
        let short = format!("{}@{}", id.name, id.version);
        let unique = many
            .iter()
            .filter(|other| other.id.name == id.name && other.id.version == id.version)
            .count()
            == 1;
        let shown = match (&id.source, unique) {
            (_, true) => short,
            (Some(source), false) => {
                format!("{}#{short}", source.without_precise())
            }
            (None, false) => match candidate.dir {
                Some(dir) => format!("path+{}#{short}", super::deps::file_url(dir)),
                None => short,
            },
        };
        text.push_str(&format!("\n  {shown}"));
    }
    text
}

/// Whether the `file://` URL `url` is the one of the directory `dir`, as
/// [`super::deps::file_url`] writes it (`file:///C:/dir` on Windows, where
/// neither the case of the drive letter nor of the rest counts).
fn same_file_url(url: &str, dir: &Path, windows: bool) -> bool {
    let own = super::deps::file_url(dir);
    let (a, b) = (url.trim_end_matches('/'), own.trim_end_matches('/'));
    if windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The path a `file://` URL names, when it holds nothing encoded:
/// `file:///C:/dir` is `C:/dir` on Windows, `file:///dir` is `/dir`.
fn file_url_path(url: &str, windows: bool) -> Option<&str> {
    let path = url.strip_prefix("file://")?;
    if path.contains('%') {
        return None;
    }
    let drive = |text: &str| {
        let bytes = text.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    };
    match path.strip_prefix('/') {
        Some(rest) if windows && drive(rest) => Some(rest),
        _ => Some(path),
    }
}

/// Cargo's help naming the candidate whose name is nearest to `name`, or
/// nothing when none is near.
fn similar(name: &str, candidates: &[Candidate<'_>]) -> String {
    let nearest = candidates
        .iter()
        .filter_map(|c| Some((edit_distance(name, &c.id.name, 3)?, c.id.name.as_str())))
        .min_by_key(|(distance, _)| *distance);
    match nearest {
        Some((_, found)) => format!("\n\nhelp: a package with a similar name exists: `{found}`"),
        None => String::new(),
    }
}

/// Reads `text` and finds the one package of `candidates` it names, with
/// cargo's errors, a similar name included when the specification itself
/// cannot be read.
pub fn find<'a>(text: &str, candidates: &[Candidate<'a>]) -> Result<&'a PackageId, String> {
    match Spec::parse(text) {
        Ok(spec) => spec.query(candidates),
        Err(error) => {
            let name = text.split(['@', ':', '#']).next().unwrap_or(text);
            let help = similar(name, candidates);
            // Cargo puts the help before the cause.
            Err(match error.split_once("\n\nCaused by:") {
                Some((head, cause)) => format!("{head}{help}\n\nCaused by:{cause}"),
                None => format!("{error}{help}"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::SourceId;

    /// Where the local package of the fixture is: an absolute path of the
    /// platform.
    #[cfg(windows)]
    const APP_DIR: &str = r"C:\work\app";
    #[cfg(not(windows))]
    const APP_DIR: &str = "/work/app";

    fn id(name: &str, version: &str, source: Option<SourceId>) -> PackageId {
        PackageId::new(name, version.parse().unwrap(), source)
    }

    fn graph() -> Vec<PackageId> {
        let io = || Some(SourceId::crates_io());
        let git = SourceId::git(
            "https://example.com/org/repo.git",
            crate::lock::GitReference::Tag("v1".into()),
            Some("0123456789abcdef0123456789abcdef01234567"),
        );
        vec![
            id("app", "0.1.0", None),
            id("bitflags", "1.3.2", io()),
            id("bitflags", "2.4.0", io()),
            id("itoa", "1.0.5", io()),
            id("gitdep", "0.3.0", Some(git)),
            id("pre", "1.0.0-beta.2", io()),
        ]
    }

    fn found(text: &str) -> Result<String, String> {
        let ids = graph();
        let dir = Path::new(APP_DIR);
        let candidates: Vec<Candidate<'_>> = ids
            .iter()
            .map(|id| Candidate {
                id,
                dir: id.source.is_none().then_some(dir),
            })
            .collect();
        find(text, &candidates).map(|id| format!("{}@{}", id.name, id.version))
    }

    #[test]
    fn names_and_versions() {
        assert_eq!(found("itoa").unwrap(), "itoa@1.0.5");
        assert_eq!(found("itoa@1").unwrap(), "itoa@1.0.5");
        assert_eq!(found("itoa@1.0").unwrap(), "itoa@1.0.5");
        assert_eq!(found("itoa:1.0.5").unwrap(), "itoa@1.0.5");
        assert_eq!(found("bitflags@2").unwrap(), "bitflags@2.4.0");
        assert_eq!(found("bitflags:1").unwrap(), "bitflags@1.3.2");
        assert_eq!(found("app").unwrap(), "app@0.1.0");
        assert_eq!(found("pre@1.0.0-beta.2").unwrap(), "pre@1.0.0-beta.2");
        assert!(found("pre@1.0").is_err());
    }

    #[test]
    fn urls() {
        let io = "https://github.com/rust-lang/crates.io-index";
        assert_eq!(found(&format!("{io}#itoa")).unwrap(), "itoa@1.0.5");
        assert_eq!(
            found(&format!("registry+{io}#bitflags@2")).unwrap(),
            "bitflags@2.4.0"
        );
        assert!(found(&format!("sparse+{io}#itoa")).is_err());
        assert!(found(&format!("git+{io}#itoa")).is_err());
        let app = super::super::deps::file_url(Path::new(APP_DIR));
        assert_eq!(found(&app).unwrap(), "app@0.1.0");
        assert_eq!(
            found(&format!("path+{app}#app@0.1.0")).unwrap(),
            "app@0.1.0"
        );
        assert_eq!(found(&format!("path+{app}#0.1.0")).unwrap(), "app@0.1.0");
        assert!(found("path+file:///work/other#app").is_err());
        assert_eq!(
            found("https://example.com/org/repo#gitdep").unwrap(),
            "gitdep@0.3.0"
        );
        assert_eq!(
            found("git+https://example.com/org/repo.git?tag=v1#gitdep@0.3.0").unwrap(),
            "gitdep@0.3.0"
        );
        assert_eq!(
            found("https://example.com/org/repo").unwrap(),
            "gitdep@0.3.0"
        );
        assert_eq!(
            found("https://example.com/org/repo#0.3.0").unwrap(),
            "gitdep@0.3.0"
        );
    }

    #[test]
    fn file_urls_of_both_platforms() {
        // What Windows has: a drive, backslashes, the `\\?\` prefix.
        for dir in [r"C:\work\app", r"\\?\C:\work\app", "C:/work/app/"] {
            let dir = Path::new(dir);
            assert!(same_file_url("file:///C:/work/app", dir, true), "{dir:?}");
            assert!(same_file_url("file:///c:/Work/app/", dir, true), "{dir:?}");
            assert!(!same_file_url("file:///C:/work/other", dir, true));
        }
        assert!(same_file_url(
            "file:///work/app",
            Path::new("/work/app"),
            false
        ));
        assert!(same_file_url(
            "file:///work/my%20app",
            Path::new("/work/my app"),
            false
        ));
        assert!(!same_file_url(
            "file:///Work/app",
            Path::new("/work/app"),
            false
        ));
        assert_eq!(
            file_url_path("file:///C:/work/app", true),
            Some("C:/work/app")
        );
        assert_eq!(file_url_path("file:///work/app", true), Some("/work/app"));
        assert_eq!(file_url_path("file:///C:/work", false), Some("/C:/work"));
        assert_eq!(file_url_path("file:///work/my%20app", false), None);
    }

    #[test]
    fn cargo_errors() {
        assert_eq!(
            found("bitflags").unwrap_err(),
            "specification `bitflags` is ambiguous\nhelp: re-run this command with one of the \
             following specifications\n  bitflags@1.3.2\n  bitflags@2.4.0"
        );
        assert_eq!(
            found("itao").unwrap_err(),
            "package ID specification `itao` did not match any packages\n\nhelp: a package with \
             a similar name exists: `itoa`"
        );
        assert_eq!(
            found("bitflags@3").unwrap_err(),
            "package ID specification `bitflags@3` did not match any packages\n\nhelp: a \
             package with a similar name exists: `bitflags`"
        );
        assert_eq!(
            found("bitflags@3.0.0").unwrap_err(),
            "package ID specification `bitflags@3.0.0` did not match any packages\nhelp: there \
             are similar package ID specifications:\n\n  bitflags@1.3.2\n  bitflags@2.4.0"
        );
        assert_eq!(
            found("https://example.com/x#itoa").unwrap_err(),
            "package ID specification `https://example.com/x#itoa` did not match any \
             packages\nhelp: there are similar package ID specifications:\n\n  itoa@1.0.5"
        );
        assert_eq!(
            found("nothing-like-it").unwrap_err(),
            "package ID specification `nothing-like-it` did not match any packages"
        );
        assert_eq!(
            found("itoa@x").unwrap_err(),
            "invalid package ID specification: `itoa@x`\n\nhelp: a package with a similar name \
             exists: `itoa`\n\nCaused by:\n  unexpected version requirement, expected a version \
             like \"1.32\""
        );
        let error = found("a/b").unwrap_err();
        assert!(
            error.starts_with("invalid package ID specification: `a/b`"),
            "{error}"
        );
        assert!(
            error.contains("invalid character `/` in package name: `a/b`"),
            "{error}"
        );
    }
}
