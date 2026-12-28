//! What the resolver knows about one version of a package: its identity,
//! its dependencies and its features.
//!
//! A [`Summary`] is made from a manifest (a workspace member or a path
//! dependency) or from a line of a registry index. It is all the resolver
//! and the feature resolver read; neither looks at a manifest again.

use crate::cfgexpr::{CfgSet, Platform};
use crate::json;
use crate::lock::{GitReference, PackageId, SourceId};
use crate::manifest::{self, DepKind, DepSource, FeatureValue, GitRef};
use crate::registry::{self, IndexEntry};
use crate::semver::{Version, VersionReq};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

/// Where a package is, and where a dependency is looked for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Location {
    /// The directory of a local package: a workspace member or a `path`
    /// dependency. A lock file writes such a package without a source.
    Path(PathBuf),
    /// A source that is not on disk: a registry, or a git repository and
    /// what is followed in it (without a locked commit).
    Remote(SourceId),
}

impl Location {
    /// crates.io.
    pub fn crates_io() -> Location {
        Location::Remote(SourceId::crates_io())
    }

    /// The source a lock file names for packages from here: none for a
    /// local package.
    pub fn source_id(&self) -> Option<&SourceId> {
        match self {
            Location::Path(_) => None,
            Location::Remote(id) => Some(id),
        }
    }

    /// Whether this is a directory on disk.
    pub fn is_path(&self) -> bool {
        matches!(self, Location::Path(_))
    }
}

impl fmt::Display for Location {
    /// As cargo's `location searched:` names it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::Path(dir) => write!(f, "{}", dir.display()),
            Location::Remote(id) if id.is_registry() && id.url == SourceId::CRATES_IO => {
                f.write_str("crates.io index")
            }
            Location::Remote(id) if id.is_registry() => {
                write!(f, "registry `{}`", id.url.trim_end_matches('/'))
            }
            Location::Remote(id) => {
                let text = id.without_precise().to_string();
                let shown = text.strip_prefix("git+").unwrap_or(&text);
                write!(f, "Git repository {shown}")
            }
        }
    }
}

/// A minimum Rust version, `major.minor[.patch]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RustVersion {
    /// The first number.
    pub major: u64,
    /// The second number.
    pub minor: u64,
    /// The third number, 0 when not given.
    pub patch: u64,
}

impl RustVersion {
    /// Parses `1.70` or `1.70.1`; a pre-release or build suffix is ignored.
    pub fn parse(text: &str) -> Option<RustVersion> {
        let text = text.trim();
        let text = text.split(['-', '+']).next().unwrap_or(text);
        let mut numbers = text.split('.').map(|part| part.parse::<u64>().ok());
        let major = numbers.next()??;
        let minor = match numbers.next() {
            Some(n) => n?,
            None => 0,
        };
        let patch = match numbers.next() {
            Some(n) => n?,
            None => 0,
        };
        if numbers.next().is_some() {
            return None;
        }
        Some(RustVersion {
            major,
            minor,
            patch,
        })
    }

    /// Whether a package asking for this version builds with the toolchain
    /// `toolchain`: the caret rule, as cargo applies it.
    pub fn is_compatible_with(&self, toolchain: &RustVersion) -> bool {
        self.major == toolchain.major
            && (self.minor, self.patch) <= (toolchain.minor, toolchain.patch)
    }
}

impl fmt::Display for RustVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// One dependency of a [`Summary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dep {
    /// The key in the manifest: what features refer to, and (with `-` as
    /// `_`) the name in code when the dependency is renamed.
    pub name: String,
    /// The name of the package to find.
    pub package: String,
    /// Where to find it.
    pub location: Location,
    /// The version requirement; `None` accepts every version (a path
    /// dependency without `version`).
    pub req: Option<VersionReq>,
    /// The requirement as written, `*` when there is none.
    pub req_text: String,
    /// The table it was declared in.
    pub kind: DepKind,
    /// The `[target.'<spec>']` it is under, as written.
    pub target: Option<String>,
    /// `target`, parsed.
    pub platform: Option<Platform>,
    /// The features asked of it.
    pub features: Vec<String>,
    /// Whether its `default` feature is asked for.
    pub default_features: bool,
    /// Whether a feature must enable it.
    pub optional: bool,
    /// What makes this dependency unusable for now (`registries with a
    /// git index`), if anything: resolving fails when it is needed. A text
    /// that starts with [`DEP_ERROR`] is the whole error instead (a
    /// registry no configuration knows).
    pub unsupported: Option<String>,
}

impl Dep {
    /// Whether the manifest gives the dependency another name than its
    /// package's (`package = "..."`).
    pub fn is_renamed(&self) -> bool {
        self.name != self.package
    }

    /// Whether `version` satisfies the requirement.
    pub fn matches(&self, version: &Version) -> bool {
        match &self.req {
            Some(req) => req.matches(version),
            None => true,
        }
    }

    /// Whether the dependency applies to the platform named `triple` whose
    /// configuration is `cfg`; to [`super::ALL_PLATFORMS`], every
    /// dependency does.
    pub fn applies_to(&self, triple: &str, cfg: &CfgSet) -> bool {
        if triple == super::ALL_PLATFORMS {
            return true;
        }
        match &self.platform {
            Some(platform) => platform.matches(triple, cfg),
            None => true,
        }
    }

    /// The requirement in its canonical form (`^1` for `1`), as cargo's
    /// messages show it.
    pub fn req_display(&self) -> String {
        match &self.req {
            Some(req) => req.to_string(),
            None => "*".to_string(),
        }
    }

    /// `name = "req"`, as error messages show a dependency.
    pub fn display_req(&self) -> String {
        if self.location.is_path() && self.req.is_none() {
            format!("path dependency `{}`", self.package)
        } else {
            format!("dependency `{} = \"{}\"`", self.package, self.req_display())
        }
    }
}

/// One version of a package, as the resolver sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// The name, version and (for a package that is not local) source.
    pub id: PackageId,
    /// Where the package is.
    pub location: Location,
    /// The SHA-256 of the crate file, for a registry package.
    pub checksum: Option<String>,
    /// Every dependency, in the order of the manifest or of the index.
    pub deps: Vec<Dep>,
    /// The features, with the implicit ones of optional dependencies.
    pub features: BTreeMap<String, Vec<FeatureValue>>,
    /// `package.links`.
    pub links: Option<String>,
    /// `package.rust-version`.
    pub rust_version: Option<RustVersion>,
    /// Whether the version was yanked from its registry.
    pub yanked: bool,
}

/// What [`Dep::unsupported`] starts with when it is an error of its own.
pub(super) const DEP_ERROR: &str = "error: ";

/// What the URL of the source of a dependency on a registry named in the
/// manifest starts with, until the configuration says where its index is.
pub(super) const NAMED_REGISTRY: &str = "registry:";

/// The registry whose index is written `index` (`sparse+<url>`, or the
/// URL of a git index), and what makes it unusable, if anything.
pub(super) fn index_location(index: &str) -> (Location, Option<String>) {
    if index == SourceId::CRATES_IO {
        return (Location::crates_io(), None);
    }
    match registry::sparse_index(index) {
        Ok(url) => (Location::Remote(SourceId::sparse(url)), None),
        Err(_) => (
            Location::Remote(SourceId::registry(index)),
            Some(format!("registries with a git index ({index})")),
        ),
    }
}

/// Where a dependency declared with `source` is looked for, and what makes
/// that unusable for now, if anything.
pub(super) fn dep_location(source: &DepSource) -> (Location, Option<String>) {
    match source {
        DepSource::Path(dir) => (Location::Path(dir.clone()), None),
        DepSource::Registry {
            registry: None,
            index: None,
        } => (Location::crates_io(), None),
        DepSource::Registry {
            index: Some(index), ..
        } => index_location(index),
        DepSource::Registry {
            registry: Some(name),
            index: None,
        } => (
            // The configuration has the index: `Sources::settle` puts it
            // here.
            Location::Remote(SourceId::registry(format!("{NAMED_REGISTRY}{name}"))),
            Some(format!("registries without a known index (`{name}`)")),
        ),
        DepSource::Git { url, reference } => {
            let reference = match reference {
                GitRef::Default => GitReference::DefaultBranch,
                GitRef::Branch(name) => GitReference::Branch(name.clone()),
                GitRef::Tag(name) => GitReference::Tag(name.clone()),
                GitRef::Rev(name) => GitReference::Rev(name.clone()),
            };
            let id = super::git_source::source_id(url, reference);
            (Location::Remote(id), None)
        }
    }
}

impl Summary {
    /// Whether the package is a local one.
    pub fn is_local(&self) -> bool {
        self.location.is_path()
    }

    /// `name vX.Y.Z`, with the directory of a local package: how cargo's
    /// messages name a package.
    pub fn describe(&self) -> String {
        match &self.location {
            Location::Path(dir) => {
                format!("{} v{} ({})", self.id.name, self.id.version, dir.display())
            }
            Location::Remote(_) => format!("{} v{}", self.id.name, self.id.version),
        }
    }

    /// The summary of a local package.
    pub fn from_manifest(package: &manifest::Package) -> Result<Summary, String> {
        let at = || package.manifest_path.display();
        let version = Version::parse(&package.version).map_err(|e| {
            format!(
                "{}: invalid version `{}`: {e}",
                package.manifest_path.display(),
                package.version
            )
        })?;
        let mut deps = Vec::with_capacity(package.dependencies.len());
        for dep in &package.dependencies {
            let req = match &dep.version_req {
                Some(text) => Some(VersionReq::parse(text).map_err(|e| {
                    format!(
                        "{}: dependency `{}`: invalid version requirement `{text}`: {e}",
                        at(),
                        dep.name
                    )
                })?),
                None => None,
            };
            let platform = match &dep.target {
                Some(text) => Some(
                    Platform::parse(text)
                        .map_err(|e| format!("{}: dependency `{}`: {e}", at(), dep.name))?,
                ),
                None => None,
            };
            let (location, unsupported) = dep_location(&dep.source);
            deps.push(Dep {
                name: dep.name.clone(),
                package: dep.package.clone(),
                location,
                req_text: dep.version_req.clone().unwrap_or_else(|| "*".to_string()),
                req,
                kind: dep.kind,
                target: dep.target.clone(),
                platform,
                features: dep.features.clone(),
                default_features: dep.default_features,
                optional: dep.optional,
                unsupported,
            });
        }
        Ok(Summary {
            id: PackageId::new(package.name.clone(), version, None),
            location: Location::Path(package.dir.clone()),
            checksum: None,
            deps,
            features: package.features.clone(),
            links: package.links.clone(),
            rust_version: package.rust_version.as_deref().and_then(RustVersion::parse),
            yanked: false,
        })
    }

    /// The summary of a published version, from its index line. `source` is
    /// the registry the index belongs to.
    ///
    /// An entry cargo would leave out is an error that says why: a version
    /// or a requirement that does not parse, a feature that names something
    /// the version does not have.
    pub fn from_index(entry: &IndexEntry, source: &SourceId) -> Result<Summary, String> {
        let version = Version::parse(&entry.vers).map_err(|e| e.to_string())?;
        let mut deps = Vec::with_capacity(entry.deps.len());
        for dep in &entry.deps {
            let req = VersionReq::parse(&dep.req)
                .map_err(|e| format!("dependency `{}`: `{}`: {e}", dep.name, dep.req))?;
            let platform = match &dep.target {
                Some(text) => Some(
                    Platform::parse(text).map_err(|e| format!("dependency `{}`: {e}", dep.name))?,
                ),
                None => None,
            };
            let (location, unsupported) = match &dep.registry {
                None => (Location::Remote(source.clone()), None),
                Some(url) if url == &source.url => (Location::Remote(source.clone()), None),
                Some(url) => match index_location(url) {
                    (Location::Remote(id), None) if id == *source => {
                        (Location::Remote(source.clone()), None)
                    }
                    other => other,
                },
            };
            deps.push(Dep {
                name: dep.name.clone(),
                package: dep.crate_name().to_string(),
                location,
                req: Some(req),
                req_text: dep.req.clone(),
                kind: match dep.kind {
                    registry::DepKind::Normal => DepKind::Normal,
                    registry::DepKind::Dev => DepKind::Dev,
                    registry::DepKind::Build => DepKind::Build,
                },
                target: dep.target.clone(),
                platform,
                features: dep.features.clone(),
                default_features: dep.default_features,
                optional: dep.optional,
                unsupported,
            });
        }
        let features = feature_map(&entry.features, &deps)?;
        Ok(Summary {
            id: PackageId::new(entry.name.clone(), version, Some(source.clone())),
            location: Location::Remote(source.clone()),
            checksum: Some(entry.cksum.clone()),
            deps,
            features,
            links: entry.links.clone(),
            rust_version: entry.rust_version.as_deref().and_then(RustVersion::parse),
            yanked: entry.yanked,
        })
    }

    /// The summary as one line of a registry index (without the line
    /// break), which [`Summary::from_index`] reads back to the same value.
    pub fn to_index_line(&self) -> String {
        let mut out = String::from("{\"name\":");
        json::write_string(&mut out, &self.id.name);
        out.push_str(",\"vers\":");
        json::write_string(&mut out, &self.id.version.to_string());
        out.push_str(",\"deps\":[");
        for (i, dep) in self.deps.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            json::write_string(&mut out, &dep.name);
            out.push_str(",\"req\":");
            json::write_string(&mut out, &dep.req_text);
            out.push_str(",\"features\":[");
            for (j, feature) in dep.features.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                json::write_string(&mut out, feature);
            }
            out.push_str("],\"optional\":");
            out.push_str(if dep.optional { "true" } else { "false" });
            out.push_str(",\"default_features\":");
            out.push_str(if dep.default_features {
                "true"
            } else {
                "false"
            });
            if let Some(target) = &dep.target {
                out.push_str(",\"target\":");
                json::write_string(&mut out, target);
            }
            out.push_str(",\"kind\":");
            json::write_string(
                &mut out,
                match dep.kind {
                    DepKind::Normal => "normal",
                    DepKind::Dev => "dev",
                    DepKind::Build => "build",
                },
            );
            if dep.location != self.location
                && let Location::Remote(id) = &dep.location
            {
                out.push_str(",\"registry\":");
                json::write_string(&mut out, &id.url);
            }
            if dep.is_renamed() {
                out.push_str(",\"package\":");
                json::write_string(&mut out, &dep.package);
            }
            out.push('}');
        }
        out.push_str("],\"cksum\":");
        json::write_string(&mut out, self.checksum.as_deref().unwrap_or(""));
        out.push_str(",\"features\":{},\"features2\":{");
        for (i, (feature, values)) in self.features.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            json::write_string(&mut out, feature);
            out.push_str(":[");
            for (j, value) in values.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                json::write_string(&mut out, &value.to_string());
            }
            out.push(']');
        }
        out.push_str("},\"yanked\":");
        out.push_str(if self.yanked { "true" } else { "false" });
        if let Some(links) = &self.links {
            out.push_str(",\"links\":");
            json::write_string(&mut out, links);
        }
        if let Some(rust_version) = &self.rust_version {
            out.push_str(",\"rust_version\":");
            json::write_string(&mut out, &rust_version.to_string());
        }
        out.push_str(",\"v\":2}");
        out
    }
}

/// The feature map of an index entry: its features, parsed, plus one
/// implicit feature per optional dependency that no feature names with
/// `dep:`. Checked the way cargo checks it, which is what makes cargo skip
/// an entry.
fn feature_map(
    features: &BTreeMap<String, Vec<String>>,
    deps: &[Dep],
) -> Result<BTreeMap<String, Vec<FeatureValue>>, String> {
    let mut map: BTreeMap<String, Vec<FeatureValue>> = features
        .iter()
        .map(|(name, values)| {
            (
                name.clone(),
                values.iter().map(|v| FeatureValue::parse(v)).collect(),
            )
        })
        .collect();
    let all: BTreeSet<&str> = deps.iter().map(|d| d.name.as_str()).collect();
    let optional: BTreeSet<&str> = deps
        .iter()
        .filter(|d| d.optional)
        .map(|d| d.name.as_str())
        .collect();
    let explicit: BTreeSet<String> = map
        .values()
        .flatten()
        .filter_map(|value| match value {
            FeatureValue::Dep { dep_name } => Some(dep_name.clone()),
            _ => None,
        })
        .collect();
    for dep in &optional {
        if !map.contains_key(*dep) && !explicit.contains(*dep) {
            map.insert(
                (*dep).to_string(),
                vec![FeatureValue::Dep {
                    dep_name: (*dep).to_string(),
                }],
            );
        }
    }
    for (feature, values) in &map {
        for value in values {
            let ok = match value {
                FeatureValue::Feature(name) => map.contains_key(name),
                FeatureValue::Dep { dep_name } => optional.contains(dep_name.as_str()),
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    weak,
                } => {
                    !dep_name.starts_with("dep:")
                        && !dep_feature.contains('/')
                        && all.contains(dep_name.as_str())
                        && (!*weak || optional.contains(dep_name.as_str()))
                }
            };
            if !ok {
                return Err(format!(
                    "feature `{feature}` includes `{value}`, which the package does not have"
                ));
            }
        }
    }
    let used: BTreeSet<&str> = map
        .values()
        .flatten()
        .filter_map(|value| match value {
            FeatureValue::Dep { dep_name } | FeatureValue::DepFeature { dep_name, .. } => {
                Some(dep_name.as_str())
            }
            FeatureValue::Feature(_) => None,
        })
        .collect();
    if let Some(dep) = optional.iter().find(|dep| !used.contains(*dep)) {
        return Err(format!(
            "optional dependency `{dep}` is not included in any feature"
        ));
    }
    Ok(map)
}
