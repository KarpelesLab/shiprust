//! `ship add` and `ship remove`: edit the dependencies of a `Cargo.toml`.
//!
//! Both change the manifest in place through [`super::tomledit`], which
//! touches nothing but the entries concerned, then resolve the workspace
//! again so that `Cargo.lock` follows.
//!
//! # `ship add`
//!
//! The rules are cargo's:
//!
//! - `ship add name` takes the newest version of the registry that the
//!   package's `rust-version` (else the toolchain) can build, unless
//!   `--ignore-rust-version`; `name@req` takes the requirement as given.
//!   A pre-release is only taken when there is no release.
//! - A dependency the manifest already has (in the same table, else in
//!   another one) keeps its source and, in the same table, everything
//!   else: `ship add name -F feature` adds a feature to it.
//! - A name `[workspace.dependencies]` has becomes `name.workspace =
//!   true`; a member of the workspace becomes a `path` dependency.
//! - `--path` and `--git` take the package there (the one named, or the
//!   only one), with its version, except in `[dev-dependencies]`.
//! - `--optional` also adds the feature `name = ["dep:name"]`.
//! - What is said is what cargo says: `Adding name v1.2.3 to
//!   dependencies`, then the features that this enables (`+`) and those
//!   left (`-`), counted when there are more than thirty.
//!
//! # `ship remove`
//!
//! Removes the entry, the table that held nothing else, what the
//! `[features]` table says of the dependency (`dep:name`, `name/feature`,
//! `name?/feature`) when it is gone from every table, and, in the
//! workspace's root manifest as cargo does: the entries of
//! `[workspace.dependencies]` that no member inherits anymore, and the
//! `[profile.<name>.package.<spec>]` and `[replace]` entries whose
//! specification matches no dependency of any member (a glob aside). The
//! headers of the `[profile]` tables that hold nothing of their own go
//! too. `[patch]` entries stay, as with cargo. The lock file follows
//! without a word, as with cargo.
//!
//! # As cargo writes it
//!
//! - A manifest with CRLF line endings is written back with LF.
//! - A dependency written as a table with a header and a single key
//!   (`[dependencies.name]`, `path = ".."`) becomes an inline table when
//!   `ship add` changes it, comments gone, spelled `name= { .. }`.
//! - An inline table that is changed is written on one line.
//!
//! # What differs from cargo
//!
//! - `--registry`, `--public`, `--no-public` and `--base` are not
//!   supported.
//! - Manifest shapes the editor cannot change faithfully are refused (see
//!   [`super::tomledit`]).
//! - A `[profile]` table header that holds nothing is only taken away by
//!   `ship remove` (cargo also does when it rewrites the root manifest for
//!   another reason).
//! - A package name is looked up as given, then with `-` for `_` and `_`
//!   for `-` throughout; cargo tries every mix.

use super::spec::{self, Candidate};
use super::tomledit::{self, Document, Shape};
use super::{Failure, Outcome, Session};
use crate::cli::{AddArgs, RemoveArgs};
use crate::lock::{GitReference, PackageId, SourceId};
use crate::manifest::{self, FeatureValue, Package, Workspace};
use crate::registry::{self, Lookup, Registry};
use crate::resolve::{self, ResolveOptions, RustVersion, RustVersionPolicy, Summary, Unlock};
use crate::semver::{Op, Version, VersionReq};
use crate::ui::{Shell, Verbosity};
use crate::{git, rustc, toolchain};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use toml::{Table, Value};

/// The most features listed one by one.
const MAX_FEATURE_PRINTS: usize = 30;

/// Where a dependency comes from, as its manifest entry says it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// `version = "req"`.
    Registry { version: String },
    /// `path = "dir"`, with a `version` or not.
    Path {
        path: PathBuf,
        version: Option<String>,
    },
    /// `git = "url"`.
    Git {
        url: String,
        reference: GitReference,
        version: Option<String>,
    },
    /// `workspace = true`.
    Workspace,
}

/// A version without its build metadata, which a manifest does not hold.
fn plain(version: &str) -> String {
    version.split('+').next().unwrap_or(version).to_string()
}

/// A dependency as its manifest entry has it, or is about to.
#[derive(Debug, Clone, Default)]
struct Dep {
    /// The name of the package.
    name: String,
    /// The key in the manifest when it is not the name.
    rename: Option<String>,
    source: Option<Source>,
    default_features: Option<bool>,
    /// In the order of the manifest; `None` without a `features` key.
    features: Option<Vec<String>>,
    optional: Option<bool>,
    /// The features `[workspace.dependencies]` asks for.
    inherited_features: Option<Vec<String>>,
    /// The features of the version looked at, each with the features it
    /// enables.
    available_features: BTreeMap<String, Vec<String>>,
    /// The version looked at.
    available_version: Option<Version>,
}

/// How to write a new entry.
enum Written {
    /// `key.workspace = true`.
    Workspace,
    /// `key = <value>`.
    Value(String),
}

impl Dep {
    fn new(name: &str) -> Dep {
        Dep {
            name: name.to_string(),
            ..Dep::default()
        }
    }

    fn toml_key(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }

    /// The dependency as cargo's messages name it.
    fn shown(&self) -> String {
        match &self.source {
            Some(Source::Registry { version }) => format!("{}@{version}", self.name),
            Some(Source::Path { path, .. }) => format!("{}@{}", self.name, path.display()),
            Some(Source::Git { url, .. }) => format!("{}@{url}", self.name),
            Some(Source::Workspace) => format!("{}@workspace", self.name),
            None => self.toml_key().to_string(),
        }
    }

    fn version(&self) -> Option<&str> {
        match &self.source {
            Some(Source::Registry { version }) => Some(version),
            Some(Source::Path { version, .. } | Source::Git { version, .. }) => version.as_deref(),
            _ => None,
        }
    }

    fn clear_version(&mut self) {
        if let Some(Source::Path { version, .. } | Source::Git { version, .. }) = &mut self.source {
            *version = None;
        }
    }

    /// The entry `key = item` of a dependency table of the manifest in
    /// `crate_root`.
    fn from_toml(key: &str, item: &Value, crate_root: &Path) -> Result<Dep, String> {
        let table = match item {
            Value::String(version) => {
                let mut dep = Dep::new(key);
                dep.source = Some(Source::Registry {
                    version: version.clone(),
                });
                return Ok(dep);
            }
            Value::Table(table) => table,
            _ => return Err(format!("unrecognized dependency for `{key}`")),
        };
        let text = |name: &str| -> Result<Option<String>, String> {
            match table.get(name) {
                None => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(format!(
                    "invalid type for `{key}.{name}`: expected a string"
                )),
            }
        };
        let flag = |name: &str| -> Result<Option<bool>, String> {
            match table.get(name) {
                None => Ok(None),
                Some(Value::Boolean(flag)) => Ok(Some(*flag)),
                Some(_) => Err(format!(
                    "invalid type for `{key}.{name}`: expected a boolean"
                )),
            }
        };
        let (name, rename) = match text("package")? {
            Some(package) => (package, Some(key.to_string())),
            None => (key.to_string(), None),
        };
        let version = text("version")?;
        let source = if let Some(url) = text("git")? {
            let reference = if let Some(branch) = text("branch")? {
                GitReference::Branch(branch)
            } else if let Some(tag) = text("tag")? {
                GitReference::Tag(tag)
            } else if let Some(rev) = text("rev")? {
                GitReference::Rev(rev)
            } else {
                GitReference::DefaultBranch
            };
            Source::Git {
                url,
                reference,
                version,
            }
        } else if let Some(path) = text("path")? {
            Source::Path {
                path: manifest::normalize(&crate_root.join(path)),
                version,
            }
        } else if let Some(version) = version {
            Source::Registry { version }
        } else if flag("workspace")? == Some(true) {
            Source::Workspace
        } else {
            return Err(format!("unrecognized dependency source for `{key}`"));
        };
        let features = match table.get("features") {
            None => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
                    .ok_or_else(|| format!("invalid type for `{key}.features`"))?,
            ),
            Some(_) => return Err(format!("invalid type for `{key}.features`")),
        };
        Ok(Dep {
            name,
            rename,
            source: Some(source),
            default_features: match flag("default-features")? {
                Some(value) => Some(value),
                None => flag("default_features")?,
            },
            features,
            optional: flag("optional")?,
            ..Dep::default()
        })
    }

    /// The keys and values of the entry, in cargo's order; `crate_root` is
    /// what a `path` is relative to.
    fn keys(&self, crate_root: &Path) -> Vec<(&'static str, String)> {
        let text = tomledit::string_text;
        let mut keys = Vec::new();
        match &self.source {
            Some(Source::Registry { version }) => keys.push(("version", text(version))),
            Some(Source::Path { path, version }) => {
                if let Some(version) = version {
                    keys.push(("version", text(version)));
                }
                keys.push(("path", text(&path_field(crate_root, path))));
            }
            Some(Source::Git {
                url,
                reference,
                version,
            }) => {
                keys.push(("git", text(url)));
                match reference {
                    GitReference::Branch(name) => keys.push(("branch", text(name))),
                    GitReference::Tag(name) => keys.push(("tag", text(name))),
                    GitReference::Rev(name) => keys.push(("rev", text(name))),
                    GitReference::DefaultBranch => {}
                }
                if let Some(version) = version {
                    keys.push(("version", text(version)));
                }
            }
            Some(Source::Workspace) => keys.push(("workspace", "true".to_string())),
            None => {}
        }
        if self.rename.is_some() {
            keys.push(("package", text(&self.name)));
        }
        if let Some(value) = self.default_features {
            keys.push(("default-features", value.to_string()));
        }
        if let Some(features) = &self.features {
            keys.push(("features", array_text(features)));
        }
        if let Some(value) = self.optional {
            keys.push(("optional", value.to_string()));
        }
        keys
    }

    /// A new entry for the dependency.
    fn written(&self, crate_root: &Path) -> Written {
        let keys = self.keys(crate_root);
        match (&self.source, keys.as_slice()) {
            (Some(Source::Registry { .. }), [(_, version)]) => Written::Value(version.clone()),
            (Some(Source::Workspace), [_]) => Written::Workspace,
            _ => {
                let list: Vec<String> = keys.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                Written::Value(format!("{{ {} }}", list.join(", ")))
            }
        }
    }

    /// The features the entry enables and the ones it leaves, sorted.
    fn features(&self) -> (Vec<String>, Vec<String>) {
        let mut activated: BTreeSet<&str> =
            self.features.iter().flatten().map(String::as_str).collect();
        if self.default_features.unwrap_or(true) {
            activated.insert("default");
        }
        activated.extend(self.inherited_features.iter().flatten().map(String::as_str));
        let mut walk: VecDeque<&str> = activated.iter().copied().collect();
        while let Some(next) = walk.pop_front() {
            for enabled in self.available_features.get(next).into_iter().flatten() {
                if activated.insert(enabled.as_str()) {
                    walk.push_back(enabled);
                }
            }
        }
        activated.remove("default");
        let deactivated = self
            .available_features
            .keys()
            .filter(|key| !activated.contains(key.as_str()) && *key != "default")
            .cloned()
            .collect();
        (
            activated.into_iter().map(str::to_string).collect(),
            deactivated,
        )
    }

    /// Takes the version and the features of `summary`.
    fn apply_summary(&mut self, summary: &Summary) {
        self.available_version = Some(summary.id.version.clone());
        self.available_features = summary
            .features
            .iter()
            .map(|(name, values)| {
                let plain = values
                    .iter()
                    .filter_map(|value| match value {
                        FeatureValue::Feature(feature) => Some(feature.clone()),
                        _ => None,
                    })
                    .collect();
                (name.clone(), plain)
            })
            .collect();
    }
}

/// `items` as a TOML array on one line.
fn array_text(items: &[String]) -> String {
    let list: Vec<String> = items.iter().map(|i| tomledit::string_text(i)).collect();
    format!("[{}]", list.join(", "))
}

/// `path` as a manifest in `crate_root` names it: relative, with `/`.
fn path_field(crate_root: &Path, path: &Path) -> String {
    manifest::relative_to(path, crate_root)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The table an entry goes to: `dependencies`, or
/// `target.<target>.dependencies`.
fn section(dev: bool, build: bool, target: Option<&str>) -> Vec<String> {
    let kind = if dev {
        "dev-dependencies"
    } else if build {
        "build-dependencies"
    } else {
        "dependencies"
    };
    match target {
        Some(target) => vec!["target".to_string(), target.to_string(), kind.to_string()],
        None => vec![kind.to_string()],
    }
}

/// A section as messages name it.
fn section_shown(section: &[String]) -> String {
    match section {
        [_, target, kind] => format!("{kind} for target `{target}`"),
        _ => section[0].clone(),
    }
}

fn refs(path: &[String]) -> Vec<&str> {
    path.iter().map(String::as_str).collect()
}

/// Every dependency table of a manifest, with its path.
fn sections(manifest: &Table) -> Vec<(Vec<String>, &Table)> {
    const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let mut out = Vec::new();
    for kind in KINDS {
        if let Some(Value::Table(table)) = manifest.get(kind) {
            out.push((vec![kind.to_string()], table));
        }
    }
    if let Some(Value::Table(targets)) = manifest.get("target") {
        for (target, value) in targets {
            for kind in KINDS {
                if let Some(Value::Table(table)) = value.get(kind) {
                    out.push((
                        vec!["target".to_string(), target.clone(), kind.to_string()],
                        table,
                    ));
                }
            }
        }
    }
    out
}

/// The member of the workspace a command changes.
fn pick<'a>(
    ws: &'a Workspace,
    package: Option<&str>,
    command: &str,
) -> Result<&'a Package, Failure> {
    let Some(text) = package else {
        let defaults = ws.default_packages();
        return match defaults.as_slice() {
            [] => Err(Failure::new(
                "no packages selected to modify.  Please specify one with `-p <PKGID>`",
            )),
            [one] => Ok(one),
            many => {
                let names: Vec<&str> = many.iter().map(|p| p.name.as_str()).collect();
                Err(Failure::new(format!(
                    "`ship {command}` could not determine which package to modify. Use the \
                     `--package` option to specify a package. \navailable packages: {}",
                    names.join(", ")
                )))
            }
        };
    };
    let ids: Vec<(PackageId, &Package)> = ws
        .members
        .iter()
        .filter_map(|member| {
            let version = Version::parse(&member.version).ok()?;
            Some((PackageId::new(member.name.clone(), version, None), member))
        })
        .collect();
    let candidates: Vec<Candidate<'_>> = ids
        .iter()
        .map(|(id, member)| Candidate {
            id,
            dir: Some(member.dir.as_path()),
        })
        .collect();
    let missing = || {
        Failure::new(format!(
            "package(s) `{text}` not found in workspace `{}`",
            ws.root_dir.display()
        ))
    };
    let found = spec::find(text, &candidates).map_err(|_| missing())?;
    ids.iter()
        .find(|(id, _)| id == found)
        .map(|(_, member)| *member)
        .ok_or_else(missing)
}

/// The version of the compiler in use.
fn rustc_version(session: &Session) -> Option<RustVersion> {
    let selected = toolchain::select(&session.ctx).ok()?;
    let mut cache = rustc::cache::Cache::disabled();
    let version = rustc::version::Version::query(&selected.rustc, &mut cache).ok()?;
    Some(RustVersion {
        major: version.major,
        minor: version.minor,
        patch: version.patch,
    })
}

/// A version of a package and the `rust-version` its registry gives for
/// it, as written.
struct Listed {
    summary: Summary,
    rust_version: Option<String>,
}

/// The registry, asked once per name.
struct Index {
    /// How to reach the registry, until it is needed.
    options: Option<registry::Options>,
    registry: Option<Registry>,
    offline: bool,
    announced: bool,
    seen: HashMap<String, std::rc::Rc<Vec<Listed>>>,
}

impl Index {
    /// The registry of the configuration; offline with `--offline` too.
    fn new(session: &Session) -> Result<Index, Failure> {
        let mut options = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
        options.offline |= session.global.is_offline();
        let offline = options.offline;
        Ok(Index {
            options: Some(options),
            registry: None,
            offline,
            announced: offline,
            seen: HashMap::new(),
        })
    }

    /// Every version of `name` that is not yanked.
    fn versions(
        &mut self,
        session: &mut Session,
        name: &str,
    ) -> Result<std::rc::Rc<Vec<Listed>>, Failure> {
        if let Some(known) = self.seen.get(name) {
            return Ok(known.clone());
        }
        if registry::index::check_name(name).is_err() {
            return Ok(Default::default());
        }
        if let Some(options) = self.options.take() {
            self.registry = Some(Registry::with_options(options));
        }
        let Some(registry) = &self.registry else {
            return Ok(Default::default());
        };
        let announced = &mut self.announced;
        let shell = &mut session.shell;
        let mut answers = registry.query_many(&[name], &mut |_| {
            if !std::mem::replace(announced, true) {
                shell.status("Updating", registry.options().index_shown());
            }
        });
        let file = match answers.pop() {
            Some(Ok(Lookup::Found(file))) => Some(file),
            // Offline, what was never downloaded is not known.
            Some(Ok(Lookup::NotFound)) | Some(Err(registry::Error::Offline(_))) | None => None,
            Some(Err(error)) => return Err(Failure::new(error)),
        };
        let source = SourceId::crates_io();
        let listed: Vec<Listed> = file
            .iter()
            .flat_map(|file| file.entries.iter())
            .filter(|entry| entry.name == name && !entry.yanked)
            .filter_map(|entry| {
                Some(Listed {
                    summary: Summary::from_index(entry, &source).ok()?,
                    rust_version: entry.rust_version.clone(),
                })
            })
            .collect();
        let listed = std::rc::Rc::new(listed);
        self.seen.insert(name.to_string(), listed.clone());
        Ok(listed)
    }

    /// [`Index::versions`], trying `-` for `_` and `_` for `-` when the
    /// name as given has none; the name found comes with them.
    fn fuzzy(
        &mut self,
        session: &mut Session,
        name: &str,
    ) -> Result<(String, std::rc::Rc<Vec<Listed>>), Failure> {
        let mut tried = Vec::new();
        for candidate in [
            name.to_string(),
            name.replace('-', "_"),
            name.replace('_', "-"),
        ] {
            if tried.contains(&candidate) {
                continue;
            }
            let listed = self.versions(session, &candidate)?;
            if !listed.is_empty() {
                return Ok((candidate, listed));
            }
            tried.push(candidate);
        }
        Ok((name.to_string(), Default::default()))
    }
}

/// What one argument of `ship add` asks for.
struct DepOp {
    /// `name` or `name@req`; `None` for the package `--path` or `--git`
    /// holds.
    spec: Option<String>,
    features: Option<Vec<String>>,
}

/// The arguments, each with the features meant for it.
fn dep_ops(args: &AddArgs) -> Result<Vec<DepOp>, Failure> {
    let mut ops: Vec<DepOp> = args
        .crates
        .iter()
        .map(|spec| DepOp {
            spec: Some(spec.clone()),
            features: None,
        })
        .collect();
    let infer = ops.is_empty();
    if infer {
        ops.push(DepOp {
            spec: None,
            features: None,
        });
    }
    let name_of = |op: &DepOp| op.spec.clone().unwrap_or_default();
    for feature in &args.features {
        let push = |op: &mut DepOp, feature: &str| {
            let list = op.features.get_or_insert_with(Vec::new);
            if !list.iter().any(|known| known == feature) {
                list.push(feature.to_string());
            }
        };
        match FeatureValue::parse(feature) {
            FeatureValue::Feature(_) => {
                if ops.len() > 1 {
                    let candidates: Vec<String> = ops
                        .iter()
                        .map(|op| format!("`{}/{feature}`", name_of(op)))
                        .collect();
                    return Err(Failure::new(format!(
                        "feature `{feature}` must be qualified by the dependency it's being \
                         activated for, like {}",
                        candidates.join(", ")
                    )));
                }
                push(&mut ops[0], feature);
            }
            FeatureValue::Dep { .. } => {
                return Err(Failure::new(format!(
                    "feature `{feature}` is not allowed to use explicit `dep:` syntax"
                )));
            }
            FeatureValue::DepFeature {
                dep_name,
                dep_feature,
                ..
            } => {
                if infer {
                    return Err(Failure::new(format!(
                        "`{feature}` is unsupported when inferring the crate name, use \
                         `{dep_feature}`"
                    )));
                }
                if dep_feature.contains('/') {
                    return Err(Failure::new(format!(
                        "multiple slashes in feature `{feature}` is not allowed"
                    )));
                }
                let Some(op) = ops
                    .iter_mut()
                    .find(|op| op.spec.as_deref() == Some(&dep_name))
                else {
                    return Err(Failure::new(format!(
                        "feature `{dep_feature}` activated for crate `{dep_name}` but the crate \
                         wasn't specified"
                    )));
                };
                push(op, &dep_feature);
            }
        }
    }
    if ops.len() > 1 && args.rename.is_some() {
        return Err(Failure::new(
            "cannot specify multiple crates with `--rename`",
        ));
    }
    Ok(ops)
}

/// `name` or `name@req`, checked.
fn crate_spec(text: &str) -> Result<(String, Option<String>), Failure> {
    let (name, version) = match text.split_once('@') {
        Some((name, version)) => (name, Some(version)),
        None => (text, None),
    };
    if name.is_empty() {
        return Err(Failure::new("package name cannot be empty"));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(Failure::new(format!(
            "invalid character `{bad}` in package name: `{name}`, characters must be Unicode \
             XID characters or `-` (numbers, `-`, `_`, or most letters)"
        )));
    }
    if let Some(version) = version {
        VersionReq::parse(version).map_err(|e| {
            Failure::new(format!(
                "invalid version requirement `{version}`\n\nCaused by:\n  {e}"
            ))
        })?;
    }
    Ok((name.to_string(), version.map(str::to_string)))
}

/// Everything `ship add` works with besides the arguments.
struct Adder<'a> {
    ws: &'a Workspace,
    member: &'a Package,
    /// `[workspace.dependencies]` of the root manifest.
    workspace_deps: Table,
    index: Index,
    /// The toolchain, when the package has no `rust-version`.
    rustc: Option<RustVersion>,
    cwd: PathBuf,
    /// The packages of the git repositories looked at.
    checkouts: HashMap<(String, GitReference), std::rc::Rc<Vec<git::Found>>>,
}

impl Adder<'_> {
    /// The entry `key` of `[workspace.dependencies]`.
    fn workspace_dep(&self, key: &str) -> Option<Result<Dep, String>> {
        let item = self.workspace_deps.get(key)?;
        Some(Dep::from_toml(key, item, &self.ws.root_dir))
    }

    /// Looks `dep` up with `lookup` under its name, then with `-` for `_`
    /// and `_` for `-`: only a registry dependency is found that way, and
    /// `dep` then takes the name found.
    fn fuzzy_lookup(
        &self,
        session: &mut Session,
        dep: &mut Dep,
        lookup: impl Fn(&str) -> Result<Option<Dep>, String>,
    ) -> Result<Option<Dep>, Failure> {
        if let Some(rename) = &dep.rename {
            return lookup(rename).map_err(Failure::new);
        }
        let mut tried: Vec<String> = Vec::new();
        for name in [
            dep.name.clone(),
            dep.name.replace('-', "_"),
            dep.name.replace('_', "-"),
        ] {
            if tried.contains(&name) {
                continue;
            }
            tried.push(name.clone());
            let Some(found) = lookup(&name).map_err(Failure::new)? else {
                continue;
            };
            if dep.name != name {
                if !matches!(found.source, Some(Source::Registry { .. })) {
                    continue;
                }
                session
                    .shell
                    .warning(format_args!("translating `{}` to `{name}`", dep.name));
                dep.name = name;
            }
            return Ok(Some(found));
        }
        Ok(None)
    }

    /// The entry of `key` the manifest has for the table `section`: the
    /// one there, else the source of the one in another table.
    fn existing(
        &self,
        manifest: &Table,
        key: &str,
        section: &[String],
    ) -> Result<Option<Dep>, String> {
        // From the least to the most wanted.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Rank {
            Error,
            Dev,
            Build,
            Normal,
            Existing,
        }
        let mut possible: Vec<((Rank, bool), Result<Dep, String>)> = Vec::new();
        for (path, table) in sections(manifest) {
            let Some(item) = table.get(key) else {
                continue;
            };
            let dep = Dep::from_toml(key, item, &self.member.dir);
            let rank = if path == section {
                (Rank::Existing, true)
            } else if dep.is_err() {
                (Rank::Error, path.len() > 1)
            } else {
                let rank = match path.last().map(String::as_str) {
                    Some("dev-dependencies") => Rank::Dev,
                    Some("build-dependencies") => Rank::Build,
                    _ => Rank::Normal,
                };
                (rank, path.len() > 1)
            };
            possible.push((rank, dep));
        }
        possible.sort_by_key(|(rank, _)| *rank);
        let Some((rank, dep)) = possible.pop() else {
            return Ok(None);
        };
        let mut dep = dep?;
        if rank.0 != Rank::Existing {
            // From another table only the source matters.
            let unrelated = dep;
            dep = Dep::new(&unrelated.name);
            dep.source = unrelated.source;
            let registry = matches!(dep.source, Some(Source::Registry { .. }));
            if !registry && is_dev(section) {
                dep.clear_version();
            }
        }
        Ok(Some(dep))
    }

    /// The package in the directory `path`.
    fn at_path(&self, path: &Path, name: Option<&str>) -> Result<Summary, Failure> {
        let missing = |name: &str| {
            Failure::new(format!(
                "the crate `{name}@{}` could not be found at `{}`",
                path.display(),
                path.display()
            ))
        };
        let manifest_path = path.join("Cargo.toml");
        if let (Some(name), false) = (name, manifest_path.is_file()) {
            return Err(missing(name));
        }
        let package = Package::load(&manifest_path).map_err(|e| Failure::new(e.to_string()))?;
        if let Some(name) = name
            && package.name != name
        {
            return Err(missing(name));
        }
        Summary::from_manifest(&package).map_err(Failure::new)
    }

    /// The package `name` of the repository at `url`, or its only one.
    fn in_git(
        &mut self,
        session: &mut Session,
        url: &str,
        reference: &GitReference,
        name: Option<&str>,
    ) -> Result<Summary, Failure> {
        let key = (url.to_string(), reference.clone());
        let found = match self.checkouts.get(&key) {
            Some(found) => found.clone(),
            None => {
                let cache = git::Cache::open()?;
                let options = git::Options {
                    offline: self.index.offline,
                    quiet: true,
                };
                if !options.offline {
                    session
                        .shell
                        .status("Updating", format_args!("git repository `{url}`"));
                }
                let checkout = cache.checkout(url, reference, None, &options)?;
                let found = std::rc::Rc::new(git::packages(&checkout.dir)?);
                self.checkouts.insert(key, found.clone());
                found
            }
        };
        let chosen = match name {
            Some(name) => found.iter().find(|p| p.name == name).ok_or_else(|| {
                Failure::new(format!(
                    "the crate `{name}@{url}` could not be found at `{url}`"
                ))
            })?,
            None => match found.as_slice() {
                [] => {
                    return Err(Failure::new(format!("no packages found at `{url}`")));
                }
                [one] => one,
                many => {
                    let mut names: Vec<&str> = many.iter().map(|p| p.name.as_str()).collect();
                    names.sort_unstable();
                    return Err(Failure::new(format!(
                        "multiple packages found at `{url}`:\n    {}\nTo disambiguate, run \
                         `ship add --git {url} <package>`",
                        wrapped(&names).join("\n    ")
                    )));
                }
            },
        };
        let package =
            Package::load(&chosen.manifest_path).map_err(|e| Failure::new(e.to_string()))?;
        Summary::from_manifest(&package).map_err(Failure::new)
    }

    /// The newest version of the registry for `dep`, as a registry
    /// dependency: the newest the package's Rust can build unless `honor`
    /// is off.
    fn latest(
        &mut self,
        session: &mut Session,
        dep: &Dep,
        honor: bool,
    ) -> Result<(String, String), Failure> {
        let (name, listed) = self.index.fuzzy(session, &dep.name)?;
        let mut all: Vec<&Listed> = listed.iter().collect();
        // A pre-release only when there is no release.
        all.sort_by_key(|l| {
            (
                !l.summary.id.version.is_prerelease(),
                l.summary.id.version.clone(),
            )
        });
        let Some(mut latest) = all.last().copied() else {
            return Err(Failure::new(format!(
                "the crate `{}` could not be found in registry index.",
                dep.shown()
            )));
        };
        let wanted = match self.member.rust_version.as_deref() {
            Some(text) => RustVersion::parse(text).map(|v| (v, text.to_string(), true)),
            None => self.rustc.map(|v| (v, v.to_string(), false)),
        };
        if let (true, Some((wanted, wanted_text, is_msrv))) = (honor, wanted) {
            let compatible = all.iter().copied().rfind(|l| {
                l.summary
                    .rust_version
                    .is_none_or(|msrv| msrv.is_compatible_with(&wanted))
            });
            let latest_version = &latest.summary.id.version;
            let latest_msrv = latest.rust_version.clone().unwrap_or_default();
            let package = &self.member.name;
            let Some(compatible) = compatible else {
                let why = if is_msrv {
                    format!(
                        "no version of crate `{name}` can maintain {package}'s rust-version of \
                         {wanted_text}"
                    )
                } else {
                    format!("no version of crate `{name}` is compatible with rustc {wanted_text}")
                };
                return Err(Failure::new(format!(
                    "{why}\nhelp: pass `--ignore-rust-version` to select \
                     {name}@{latest_version} which requires rustc {latest_msrv}"
                )));
            };
            if compatible.summary.id.version < *latest_version {
                let shown = dep.shown();
                if is_msrv {
                    session.shell.warning(format_args!(
                        "ignoring {shown}@{latest_version} (which requires rustc {latest_msrv}) \
                         to maintain {package}'s rust-version of {wanted_text}"
                    ));
                } else {
                    session.shell.warning(format_args!(
                        "ignoring {shown}@{latest_version} (which requires rustc {latest_msrv}) \
                         as it is incompatible with rustc {wanted_text}"
                    ));
                }
                latest = compatible;
            }
        }
        Ok((name, plain(&latest.summary.id.version.to_string())))
    }

    /// Gives `dep` the features of the version its source has for it: for
    /// a registry, the lowest version the requirement allows, which is
    /// what every version a lock file may hold has.
    fn populate(&mut self, session: &mut Session, mut dep: Dep) -> Result<Dep, Failure> {
        let source = match &dep.source {
            Some(Source::Workspace) => {
                let found = self
                    .workspace_dep(dep.toml_key())
                    .ok_or_else(|| {
                        format!(
                            "could not find `{}` in `workspace.dependencies`",
                            dep.toml_key()
                        )
                    })?
                    .map_err(Failure::new)?;
                dep.inherited_features = found.features.clone();
                let name = found.name.clone();
                (found.source, name)
            }
            other => (other.clone(), dep.name.clone()),
        };
        let summary = match source {
            (Some(Source::Registry { version }), name) => {
                let req = VersionReq::parse(&version).map_err(|e| {
                    Failure::new(format!("invalid version requirement `{version}`: {e}"))
                })?;
                let listed = self.index.versions(session, &name)?;
                listed
                    .iter()
                    .map(|l| &l.summary)
                    .filter(|s| req.matches(&s.id.version))
                    .min_by_key(|s| (s.id.version.is_prerelease(), s.id.version.clone()))
                    .cloned()
                    .ok_or_else(|| {
                        Failure::new(format!(
                            "the crate `{}` could not be found in registry index.",
                            dep.shown()
                        ))
                    })?
            }
            (Some(Source::Path { path, .. }), name) => self.at_path(&path, Some(&name))?,
            (Some(Source::Git { url, reference, .. }), name) => {
                self.in_git(session, &url, &reference, Some(&name))?
            }
            _ => return Ok(dep),
        };
        dep.apply_summary(&summary);
        Ok(dep)
    }

    /// What the argument `op` adds to the table `section`, given the
    /// manifest as it is.
    fn resolve(
        &mut self,
        session: &mut Session,
        manifest: &Table,
        op: &DepOp,
        args: &AddArgs,
        section: &[String],
    ) -> Result<Dep, Failure> {
        let spec = op.spec.as_deref().map(crate_spec).transpose()?;
        let dev = is_dev(section);
        let named = |spec: &Option<(String, Option<String>)>, what: &str, shown: &str| match spec {
            Some((_, Some(version))) => Err(Failure::new(format!(
                "cannot specify a {what} (`{shown}`) with a version (`{version}`)."
            ))),
            Some((name, None)) => Ok(Some(name.clone())),
            None => Ok(None),
        };
        let mut selected = if let Some(url) = &args.git {
            let reference = match (&args.branch, &args.tag, &args.rev) {
                (Some(branch), _, _) => GitReference::Branch(branch.clone()),
                (_, Some(tag), _) => GitReference::Tag(tag.clone()),
                (_, _, Some(rev)) => GitReference::Rev(rev.clone()),
                _ => GitReference::DefaultBranch,
            };
            let name = named(&spec, "git URL", url)?;
            let summary = self.in_git(session, url, &reference, name.as_deref())?;
            let mut dep = Dep::new(&summary.id.name);
            dep.source = Some(Source::Git {
                url: url.clone(),
                reference,
                version: Some(plain(&summary.id.version.to_string())),
            });
            dep
        } else if let Some(raw) = &args.path {
            let path = manifest::normalize(&self.cwd.join(raw));
            let name = named(&spec, "path", &raw.display().to_string())?;
            let summary = self.at_path(&path, name.as_deref())?;
            let mut dep = Dep::new(&summary.id.name);
            dep.source = Some(Source::Path {
                path,
                version: Some(plain(&summary.id.version.to_string())),
            });
            dep
        } else if let Some((name, version)) = &spec {
            let mut dep = Dep::new(name);
            dep.source = version.clone().map(|version| Source::Registry { version });
            dep
        } else {
            return Err(Failure::new("dependency name is required"));
        };
        populate(&mut selected, op, args);

        let old = self.fuzzy_lookup(session, &mut selected, |key| {
            self.existing(manifest, key, section)
        })?;
        let mut dep = match old.clone() {
            Some(mut old) if old.name == selected.name => {
                if selected.source.is_some() {
                    old.source = selected.source;
                }
                populate(&mut old, op, args);
                old
            }
            Some(old) => {
                // Another package under the same key: little carries over.
                if selected.optional.is_none() {
                    selected.optional = old.optional;
                }
                selected
            }
            None => selected,
        };

        if dep.source.is_none() {
            let inherited = self.fuzzy_lookup(session, &mut dep, |key| {
                Ok(self.workspace_dep(key).and_then(Result::ok))
            })?;
            if inherited.is_some() {
                dep.source = Some(Source::Workspace);
            } else if let Some(member) = self.ws.members.iter().find(|m| m.name == dep.name) {
                dep.source = Some(Source::Path {
                    path: member.dir.clone(),
                    version: (!dev).then(|| plain(&member.version)),
                });
            } else {
                let (name, version) = self.latest(session, &dep, !args.ignore_rust_version)?;
                if dep.name != name {
                    session
                        .shell
                        .warning(format_args!("translating `{}` to `{name}`", dep.name));
                    dep.name = name;
                }
                dep.source = Some(Source::Registry { version });
            }
        }

        if dep.source == Some(Source::Workspace) {
            let refuse = |flag: &str, field: &str| {
                Failure::new(format!(
                    "cannot override workspace dependency with `{flag}`, either change \
                     `workspace.dependencies.{}.{field}` or define the dependency exclusively in \
                     the package's manifest",
                    dep.toml_key()
                ))
            };
            if args.default_features.is_some() {
                return Err(refuse("--default-features", "default-features"));
            }
            if args.rename.is_some() {
                return Err(refuse("--rename", "package"));
            }
        }

        let registry = matches!(dep.source, Some(Source::Registry { .. }));
        let keep_version = old.as_ref().is_some_and(|old| old.version().is_some());
        if !registry && !keep_version && dev {
            dep.clear_version();
        }
        self.populate(session, dep)
    }
}

/// Whether `section` is a `dev-dependencies` table.
fn is_dev(section: &[String]) -> bool {
    section.last().map(String::as_str) == Some("dev-dependencies")
}

/// Applies the options of the command line to `dep`.
fn populate(dep: &mut Dep, op: &DepOp, args: &AddArgs) {
    if let Some(value) = args.optional {
        dep.optional = value.then_some(true);
    }
    if let Some(value) = args.default_features {
        dep.default_features = (!value).then_some(false);
    }
    if let Some(features) = &op.features {
        let list = dep.features.get_or_insert_with(Vec::new);
        for feature in features {
            if !list.contains(feature) {
                list.push(feature.clone());
            }
        }
    }
    if let Some(rename) = &args.rename {
        dep.rename = Some(rename.clone());
    }
}

/// `names` joined with `, ` into lines of at most 78 characters or so, as
/// cargo breaks them.
fn wrapped<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for name in names {
        let name = name.as_ref();
        match lines.last_mut() {
            Some(line) if line.len() + name.len() < 78 => {
                line.push_str(", ");
                line.push_str(name);
            }
            _ => lines.push(name.to_string()),
        }
    }
    lines
}

/// `Adding name v1 to dependencies`.
fn say_action(shell: &mut Shell, dep: &Dep, section: &[String]) {
    let mut message = dep.name.clone();
    match &dep.source {
        Some(Source::Registry { version }) => {
            if version.starts_with(|c: char| c.is_ascii_digit()) {
                message.push_str(&format!(" v{version}"));
            } else {
                message.push_str(&format!(" {version}"));
            }
        }
        Some(Source::Path { .. }) => message.push_str(" (local)"),
        Some(Source::Git { .. }) => message.push_str(" (git)"),
        Some(Source::Workspace) => message.push_str(" (workspace)"),
        None => {}
    }
    message.push_str(" to");
    if dep.optional == Some(true) {
        message.push_str(" optional");
    }
    shell.status(
        "Adding",
        format_args!("{message} {}", section_shown(section)),
    );
}

/// The full version a requirement names, when it names one.
fn precise_version(req: &VersionReq) -> Option<String> {
    req.comparators
        .iter()
        .filter(|c| {
            matches!(
                c.op,
                Op::Exact | Op::GreaterEq | Op::LessEq | Op::Tilde | Op::Caret | Op::Wildcard
            )
        })
        .filter_map(|c| {
            let (minor, patch) = (c.minor?, c.patch?);
            let mut version = Version::new(c.major, minor, patch);
            version.pre = c.pre.clone();
            Some(version)
        })
        .max()
        .map(|version| version.to_string())
}

/// The list of features under an `Adding` line.
fn say_features(shell: &mut Shell, dep: &Dep) {
    if shell.verbosity() == Verbosity::Quiet {
        return;
    }
    let (activated, deactivated) = dep.features();
    if activated.is_empty() && deactivated.is_empty() {
        return;
    }
    let prefix = " ".repeat(13);
    let suffix = match &dep.available_version {
        Some(version) => {
            let version = plain(&version.to_string());
            let named = dep
                .version()
                .and_then(|req| VersionReq::parse(req).ok())
                .and_then(|req| precise_version(&req));
            if named.as_deref() == Some(version.as_str()) {
                String::new()
            } else {
                format!(" as of v{version}")
            }
        }
        None => String::new(),
    };
    let (good, bad, reset) = if shell.color() {
        ("\x1b[1m\x1b[32m", "\x1b[1m\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    let mut text = format!("{prefix}Features{suffix}:\n");
    if activated.len() <= MAX_FEATURE_PRINTS {
        for feature in &activated {
            text.push_str(&format!("{prefix}{good}+{reset} {feature}\n"));
        }
    } else {
        text.push_str(&format!("{prefix}{} activated features\n", activated.len()));
    }
    if activated.len() + deactivated.len() <= MAX_FEATURE_PRINTS {
        for feature in &deactivated {
            text.push_str(&format!("{prefix}{bad}-{reset} {feature}\n"));
        }
    } else {
        text.push_str(&format!(
            "{prefix}{} deactivated features\n",
            deactivated.len()
        ));
    }
    shell.diagnostics(&text);
}

/// The error for features `dep` asks for that its package does not have.
fn unknown_features(dep: &Dep) -> Option<String> {
    let mut unknown: Vec<&str> = dep
        .features
        .iter()
        .chain(&dep.inherited_features)
        .flatten()
        .map(String::as_str)
        .filter(|feature| !dep.available_features.contains_key(*feature))
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    if unknown.is_empty() {
        return None;
    }
    let (mut activated, mut deactivated) = dep.features();
    activated.retain(|f| !unknown.contains(&f.as_str()));
    deactivated.retain(|f| !unknown.contains(&f.as_str()));
    let mut message = format!(
        "unrecognized feature{} for crate {}: {}\n\n",
        if unknown.len() == 1 { "" } else { "s" },
        dep.name,
        unknown.join(", ")
    );
    if activated.is_empty() && deactivated.is_empty() {
        message.push_str(&format!("no features available for crate {}", dep.name));
    } else {
        if !deactivated.is_empty() {
            if deactivated.len() <= MAX_FEATURE_PRINTS {
                message.push_str(&format!(
                    "disabled features:\n    {}\n\n",
                    wrapped(&deactivated).join("\n    ")
                ));
            } else {
                message.push_str(&format!(
                    "{} disabled features available\n\n",
                    deactivated.len()
                ));
            }
        }
        if !activated.is_empty() {
            if deactivated.len() + activated.len() <= MAX_FEATURE_PRINTS {
                message.push_str(&format!(
                    "enabled features:\n    {}\n",
                    wrapped(&activated).join("\n    ")
                ));
            } else {
                message.push_str(&format!("{} enabled features available\n", activated.len()));
            }
        }
    }
    Some(message.trim().to_string())
}

/// Writes `dep` to the table `section` of `doc`: a new entry, or the
/// changes to the one there.
fn write_dep(
    doc: &mut Document,
    section: &[String],
    dep: &Dep,
    crate_root: &Path,
    sorted: bool,
) -> Result<(), String> {
    let key = dep.toml_key();
    let table = refs(section);
    let mut path = table.clone();
    path.push(key);
    let Some(shape) = doc.shape(&path) else {
        return match dep.written(crate_root) {
            Written::Workspace => doc.insert(&table, &[key, "workspace"], "true", sorted),
            Written::Value(raw) => doc.insert(&table, &[key], &raw, sorted),
        };
    };
    let value = doc.value();
    let mut current = &value;
    for part in &path[..path.len() - 1] {
        current = current
            .get(*part)
            .and_then(Value::as_table)
            .ok_or("the manifest changed under the edit")?;
    }
    let existing = match current.get(key) {
        Some(Value::Table(table)) => Some(table.clone()),
        _ => None,
    };
    let little = existing.as_ref().is_none_or(|table| table.len() == 1);
    if little && shape == Shape::Header {
        // As cargo: a table of one key is written anew, inline.
        let raw = match dep.written(crate_root) {
            Written::Workspace => "{ workspace = true }".to_string(),
            Written::Value(raw) => raw,
        };
        return doc.inline_header(&path, &raw, sorted);
    }
    if little {
        // Little to keep: the entry is written anew.
        return match (dep.written(crate_root), shape) {
            (Written::Workspace, _) => doc.rewrite(&path, Some("workspace"), "true"),
            (Written::Value(raw), Shape::Dotted) => doc.rewrite(&path, None, &raw),
            (Written::Value(raw), _) => doc.replace_value(&path, &raw),
        };
    }
    let existing = existing.unwrap_or_default();
    let keys = dep.keys(crate_root);
    let find = |name: &str| {
        keys.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, raw)| raw)
    };
    // What the source rules out.
    let gone: &[&str] = match &dep.source {
        Some(Source::Registry { .. }) => {
            &["path", "git", "branch", "tag", "rev", "workspace", "base"]
        }
        Some(Source::Path { .. }) => &["git", "branch", "tag", "rev", "workspace"],
        Some(Source::Git { .. }) => &["path", "workspace", "base"],
        Some(Source::Workspace) => &[
            "version",
            "registry",
            "registry-index",
            "path",
            "git",
            "branch",
            "tag",
            "rev",
            "package",
            "default-features",
            "base",
        ],
        None => &[],
    };
    let source_keys: &[&str] = match &dep.source {
        Some(Source::Registry { .. }) => &["version"],
        Some(Source::Path { .. }) => &["path", "version"],
        Some(Source::Git { .. }) => &["git", "branch", "tag", "rev", "version"],
        Some(Source::Workspace) => &["workspace"],
        None => &[],
    };
    let mut sets: Vec<(&str, String)> = Vec::new();
    let mut removes: Vec<&str> = Vec::new();
    for &name in source_keys {
        match find(name) {
            Some(raw) => sets.push((name, raw.clone())),
            None => removes.push(name),
        }
    }
    removes.extend(gone);
    if !keys.iter().any(|(key, _)| *key == "version") {
        removes.push("registry");
    }
    if let Some(raw) = find("package") {
        sets.push(("package", raw.clone()));
    }
    match find("default-features") {
        Some(raw) => sets.push(("default-features", raw.clone())),
        None => removes.push("default-features"),
    }
    removes.push("default_features");
    match &dep.features {
        Some(new) => {
            // Added to the ones there; kept sorted if they were.
            let mut all: Vec<String> = match existing.get("features") {
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            let was_sorted = all.is_sorted();
            for feature in new {
                if !all.contains(feature) {
                    all.push(feature.clone());
                }
            }
            if was_sorted {
                all.sort();
            }
            sets.push(("features", array_text(&all)));
        }
        None => removes.push("features"),
    }
    match find("optional") {
        Some(raw) => sets.push(("optional", raw.clone())),
        None => removes.push("optional"),
    }
    for (name, raw) in sets {
        // What already says so stays as it is written.
        let same = existing
            .get(name)
            .is_some_and(|old| tomledit::parse_value(&raw).ok().as_ref() == Some(old));
        if !same || shape == Shape::Inline {
            doc.set_key(&path, name, &raw)?;
        }
    }
    for name in removes {
        if existing.contains_key(name) {
            doc.remove_key(&path, name)?;
        }
    }
    Ok(())
}

/// Whether a dependency is in some table of the manifest, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    None,
    Optional,
    Required,
}

fn status(manifest: &Table, key: &str) -> Status {
    let mut status = Status::None;
    for (_, table) in sections(manifest) {
        let Some(item) = table.get(key) else {
            continue;
        };
        let optional = item.get("optional").and_then(Value::as_bool) == Some(true);
        if optional {
            return Status::Optional;
        }
        status = Status::Required;
    }
    status
}

/// Whether a feature names the dependency `key` as `dep:key`.
fn explicit_activation(manifest: &Table, key: &str) -> bool {
    let wanted = format!("dep:{key}");
    manifest
        .get("features")
        .and_then(Value::as_table)
        .is_some_and(|features| {
            features.values().any(|values| {
                values
                    .as_array()
                    .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(&wanted)))
            })
        })
}

/// Brings `[features]` in line with what became of the dependency `key`:
/// gone, its mentions go; required, `dep:key` goes and `key?/f` becomes
/// `key/f`.
fn gc_dep(doc: &mut Document, key: &str) -> Result<(), String> {
    let manifest = doc.value();
    let explicit = explicit_activation(&manifest, key);
    let status = status(&manifest, key);
    if status == Status::Optional {
        return Ok(());
    }
    let Some(Value::Table(features)) = manifest.get("features") else {
        return Ok(());
    };
    for (feature, values) in features {
        let Value::Array(values) = values else {
            continue;
        };
        let mentions = |value: &Value| -> (bool, Option<String>) {
            let Some(text) = value.as_str() else {
                return (false, None);
            };
            match FeatureValue::parse(text) {
                FeatureValue::Feature(name) => (!explicit && name == key, None),
                FeatureValue::Dep { dep_name } => (dep_name == key, None),
                FeatureValue::DepFeature {
                    dep_name,
                    dep_feature,
                    weak,
                } if dep_name == key => match status {
                    Status::None => (true, None),
                    _ => (false, weak.then(|| format!("{dep_name}/{dep_feature}"))),
                },
                _ => (false, None),
            }
        };
        if !values.iter().any(|v| {
            let (remove, rewrite) = mentions(v);
            remove || rewrite.is_some()
        }) {
            continue;
        }
        doc.edit_array(&["features", feature], |array| {
            let found = array.strings();
            for (index, text) in found.iter().rev() {
                if mentions(&Value::String(text.clone())).0 {
                    array.remove(*index);
                }
            }
            for (index, text) in array.strings() {
                if let (false, Some(strong)) = mentions(&Value::String(text)) {
                    array.set_string(index, &strong);
                }
            }
        })?;
    }
    Ok(())
}

/// Reads a manifest to edit: its text as it is, and the document to
/// change, whose lines end with LF whatever the file has (cargo writes a
/// manifest back with LF).
fn read(path: &Path) -> Result<(String, Document), Failure> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Failure::new(format!("failed to read {}: {e}", path.display())))?;
    let doc = Document::parse(&text.replace("\r\n", "\n"))
        .map_err(|e| Failure::new(format!("failed to parse {}: {e}", path.display())))?;
    Ok((text, doc))
}

fn write(path: &Path, doc: &Document) -> Result<(), Failure> {
    registry::cache::write_atomic(path, doc.text().as_bytes())
        .map_err(|e| Failure::new(format!("failed to write {}: {e}", path.display())))
}

/// Resolves the workspace again after its manifests changed, and writes
/// the lock file unless `dry_run`, saying what is new in it as a build
/// does.
fn relock(
    session: &mut Session,
    manifest_path: Option<&Path>,
    toolchain: Option<RustVersion>,
    dry_run: bool,
    quiet: bool,
) -> Result<(), Failure> {
    let ws = Workspace::load(&session.ctx.cwd, manifest_path).map_err(Failure::new)?;
    let lock_path = ws.root_dir.join("Cargo.lock");
    let previous = match std::fs::read_to_string(&lock_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Failure::new(format!(
                "failed to read {}: {e}",
                lock_path.display()
            )));
        }
    };
    let cfg = &session.ctx.cfg;
    let mut options = registry::Options::from_config(cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let registry = Registry::with_options(options);
    let resolve_options = ResolveOptions {
        unlock: Unlock::Nothing,
        find_latest: false,
        locked: session.global.is_locked() && !dry_run,
        rust_version_policy: RustVersionPolicy::from_config(cfg),
        toolchain,
    };
    let shell = &mut session.shell;
    let shared = std::cell::RefCell::new(&mut *shell);
    let mut sources = match quiet {
        true => resolve::Sources::with_registry(&registry),
        false => super::compile::sources(&registry, &shared),
    };
    let resolved = resolve::resolve(
        &ws,
        previous.as_deref(),
        &mut sources,
        &resolve_options,
        &mut |_| {},
    )
    .map_err(Failure::new)?;
    drop(sources);
    if !quiet {
        super::update::report_sync(shell, &resolved, false);
    }
    if !dry_run {
        resolved.write_lock().map_err(|e| {
            Failure::new(format!(
                "failed to write {}: {e}",
                resolved.lock_path().display()
            ))
        })?;
    }
    Ok(())
}

/// `--locked` or `--frozen`, whichever was given.
fn locked_flag(session: &Session) -> Option<&'static str> {
    if session.global.frozen {
        Some("--frozen")
    } else if session.global.locked {
        Some("--locked")
    } else {
        None
    }
}

/// `ship add`.
pub fn add(session: &mut Session, args: &AddArgs) -> Outcome {
    let ws =
        Workspace::load(&session.ctx.cwd, args.manifest_path.as_deref()).map_err(Failure::new)?;
    for warning in ws.warnings() {
        session.shell.warning(warning);
    }
    let member = pick(&ws, args.package.as_deref(), "add")?;
    let (original, mut doc) = read(&member.manifest_path)?;
    let manifest = doc.value();
    let legacy: Vec<String> = legacy_sections(&manifest);
    if !legacy.is_empty() {
        return Err(Failure::new(format!(
            "Deprecated dependency sections are unsupported: {}",
            legacy.join(", ")
        )));
    }
    let section = section(args.dev, args.build, args.target.as_deref());
    let ops = dep_ops(args)?;
    let root = if ws.root_manifest == member.manifest_path {
        manifest.clone()
    } else {
        manifest::read_table(&ws.root_manifest).map_err(Failure::new)?
    };
    let workspace_deps = root
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(Value::as_table)
        .cloned()
        .unwrap_or_default();
    let toolchain = rustc_version(session);
    let mut adder = Adder {
        ws: &ws,
        member,
        workspace_deps,
        index: Index::new(session)?,
        rustc: toolchain,
        cwd: session.ctx.cwd.clone(),
        checkouts: HashMap::new(),
    };
    let mut deps = Vec::with_capacity(ops.len());
    for op in &ops {
        deps.push(adder.resolve(session, &manifest, op, args, &section)?);
    }

    let was_sorted = doc.entry_keys(&refs(&section)).is_sorted();
    let namespaced = member
        .rust_version
        .as_deref()
        .and_then(RustVersion::parse)
        .is_none_or(|msrv| (msrv.major, msrv.minor) >= (1, 60));
    let edit = |e: String| Failure::new(format!("{}: {e}", member.manifest_path.display()));
    for dep in &deps {
        say_action(&mut session.shell, dep, &section);
        if let Some(Source::Path { path, .. }) = &dep.source
            && *path == member.dir
        {
            return Err(Failure::new(format!(
                "cannot add `{}` as a dependency to itself",
                member.name
            )));
        }
        if let Some(message) = unknown_features(dep) {
            return Err(Failure::new(message));
        }
        say_features(&mut session.shell, dep);
        write_dep(&mut doc, &section, dep, &member.dir, was_sorted).map_err(edit)?;
        let key = dep.toml_key();
        if dep.optional == Some(true) && namespaced && !explicit_activation(&doc.value(), key) {
            let raw = array_text(&[format!("dep:{key}")]);
            let result = match doc.shape(&["features", key]) {
                Some(_) => doc.replace_value(&["features", key], &raw),
                None => doc.insert(&["features"], &[key], &raw, false),
            };
            result.map_err(edit)?;
            session
                .shell
                .status("Adding", format_args!("feature `{key}`"));
        }
        gc_dep(&mut doc, key).map_err(edit)?;
    }

    if let Some(flag) = locked_flag(session)
        && doc.text() != original
    {
        return Err(Failure::new(format!(
            "the manifest file {} needs to be updated but {flag} was passed to prevent this",
            member.manifest_path.display()
        )));
    }
    if args.dry_run {
        session.shell.warning("aborting add due to dry run");
    } else if doc.text() != original {
        write(&member.manifest_path, &doc)?;
    }
    // As cargo: the workspace is resolved even when nothing was written.
    relock(
        session,
        args.manifest_path.as_deref(),
        toolchain,
        args.dry_run,
        false,
    )?;
    Ok(ExitCode::SUCCESS)
}

/// The dependency tables under their old names, which are not edited.
fn legacy_sections(manifest: &Table) -> Vec<String> {
    const LEGACY: [&str; 2] = ["dev_dependencies", "build_dependencies"];
    let mut found = Vec::new();
    for name in LEGACY {
        if manifest.contains_key(name) {
            found.push(name.to_string());
        }
    }
    if let Some(Value::Table(targets)) = manifest.get("target") {
        for (target, value) in targets {
            for name in LEGACY {
                if value.get(name).is_some() {
                    found.push(format!("target.{target}.{name}"));
                }
            }
        }
    }
    found
}

/// The name of `names` nearest to `name`, if one is near.
fn closest<'a>(name: &str, names: impl Iterator<Item = &'a String>) -> Option<&'a String> {
    names
        .filter_map(|other| Some((crate::cli::edit_distance(name, other, 3)?, other)))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, other)| other)
}

/// Removes from `[workspace.dependencies]` of `root` what no member
/// inherits anymore; `members` are the manifests of the workspace.
fn gc_workspace(root: &mut Document, members: &[Table]) -> Result<(), String> {
    let used: BTreeSet<&String> = members
        .iter()
        .flat_map(|manifest| sections(manifest))
        .flat_map(|(_, table)| table.iter())
        .filter(|(_, item)| item.get("workspace").and_then(Value::as_bool) == Some(true))
        .map(|(key, _)| key)
        .collect();
    let value = root.value();
    let Some(Value::Table(deps)) = value.get("workspace").and_then(|w| w.get("dependencies"))
    else {
        return Ok(());
    };
    for key in deps.keys().filter(|key| !used.contains(key)) {
        root.remove(&["workspace", "dependencies", key], true)?;
    }
    Ok(())
}

/// A dependency as a package ID specification is compared with it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Declared {
    /// The package's name.
    name: String,
    /// The version requirement, when one is written.
    version: Option<String>,
    /// The URL of its source, when it is known by one: a git repository,
    /// crates.io.
    url: Option<String>,
}

/// The dependencies the manifests `members` declare, what they inherit
/// taken from `[workspace.dependencies]` of `root`.
fn declared(root: &Table, members: &[Table]) -> Vec<Declared> {
    let inherited = root
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"));
    let mut out = Vec::new();
    for manifest in members {
        for (_, table) in sections(manifest) {
            for (key, item) in table {
                let item = match item.get("workspace").and_then(Value::as_bool) {
                    Some(true) => match inherited.and_then(|deps| deps.get(key)) {
                        Some(item) => item,
                        None => continue,
                    },
                    _ => item,
                };
                let text = |name: &str| item.get(name).and_then(Value::as_str);
                let version = item.as_str().or_else(|| text("version"));
                let url = match (text("git"), text("path"), text("registry-index")) {
                    (Some(git), _, _) => Some(git.to_string()),
                    (None, Some(_), _) => None,
                    (None, None, Some(index)) => Some(index.to_string()),
                    (None, None, None) if text("registry").is_none() => {
                        Some(SourceId::CRATES_IO.to_string())
                    }
                    _ => None,
                };
                out.push(Declared {
                    name: text("package").unwrap_or(key).to_string(),
                    version: version.map(str::to_string),
                    url,
                });
            }
        }
    }
    out
}

/// Whether the package ID specification `spec` (a key of
/// `[profile.<name>.package]` or of `[replace]`) names one of `deps`, the
/// way cargo decides it: the name, the version when the specification has
/// a whole one (a dependency without a requirement then does not match),
/// the URL when it has one. A specification that cannot be read is taken
/// to match: it is not for `ship remove` to judge.
fn spec_has_match(spec: &str, deps: &[Declared]) -> bool {
    let Ok(spec) = spec::Spec::parse(spec) else {
        return true;
    };
    let version = spec.version().and_then(|v| Version::parse(v).ok());
    deps.iter().any(|dep| {
        // Only a URL: nothing here can tell.
        let Some(name) = spec.name() else {
            return true;
        };
        if name != dep.name {
            return false;
        }
        let version_matches = match (&version, &dep.version) {
            (Some(version), Some(req)) => {
                VersionReq::parse(req).is_ok_and(|req| req.matches(version))
            }
            (Some(_), None) => false,
            (None, _) => true,
        };
        let trim = |url: &str| url.trim_end_matches('/').to_string();
        let url_matches = match (spec.url(), &dep.url) {
            (Some(wanted), Some(have)) => trim(wanted) == trim(have),
            // A path, another registry: not told apart here.
            _ => true,
        };
        version_matches && url_matches
    })
}

/// Removes from the `[profile.<name>.package]` tables and from
/// `[replace]` of `root` the entries whose specification names no
/// dependency of the workspace anymore, then the headers of the tables
/// this (or anything before) left with nothing of their own. `members`
/// are the manifests of the workspace.
fn gc_specs(root: &mut Document, members: &[Table]) -> Result<(), String> {
    let value = root.value();
    let deps = declared(&value, members);
    let is_glob = |key: &str| key.contains(['*', '?', '[', ']']);
    let stale = |table: Option<&Value>| -> Vec<String> {
        let Some(Value::Table(table)) = table else {
            return Vec::new();
        };
        let keys = table.keys();
        keys.filter(|key| !is_glob(key) && !spec_has_match(key, &deps))
            .cloned()
            .collect()
    };
    let profiles: Vec<String> = match value.get("profile") {
        Some(Value::Table(profiles)) => profiles.keys().cloned().collect(),
        _ => Vec::new(),
    };
    for profile in &profiles {
        let packages = value["profile"][profile.as_str()].get("package");
        for key in stale(packages) {
            root.remove(&["profile", profile, "package", &key], true)?;
        }
        root.hide_header(&["profile", profile, "package"])?;
        root.hide_header(&["profile", profile])?;
    }
    root.hide_header(&["profile"])?;
    for key in stale(value.get("replace")) {
        root.remove(&["replace", &key], true)?;
    }
    root.hide_header(&["replace"])
}

/// `ship remove`.
pub fn remove(session: &mut Session, args: &RemoveArgs) -> Outcome {
    let ws =
        Workspace::load(&session.ctx.cwd, args.manifest_path.as_deref()).map_err(Failure::new)?;
    let member = pick(&ws, args.package.as_deref(), "remove")?;
    let (original, mut doc) = read(&member.manifest_path)?;
    let section = section(args.dev, args.build, args.target.as_deref());
    let table = refs(&section);
    let edit = |e: String| Failure::new(format!("{}: {e}", member.manifest_path.display()));
    for name in &args.dependencies {
        session.shell.status(
            "Removing",
            format_args!("{name} from {}", section_shown(&section)),
        );
        let manifest = doc.value();
        let all = sections(&manifest);
        let entries = all
            .iter()
            .find(|(path, _)| *path == section)
            .map(|(_, entries)| *entries);
        if !entries.is_some_and(|entries| entries.contains_key(name)) {
            let mut message = format!(
                "the dependency `{name}` could not be found in `{}`",
                section.join(".")
            );
            let elsewhere = all.iter().find(|(_, table)| table.contains_key(name));
            if let Some((found, _)) = elsewhere {
                // What to pass to mean that table.
                let mut flags = Vec::new();
                let kind = found.last().map(String::as_str);
                if kind != section.last().map(String::as_str) {
                    match kind {
                        Some("dev-dependencies") => flags.push("--dev".to_string()),
                        Some("build-dependencies") => flags.push("--build".to_string()),
                        _ => {}
                    }
                }
                if let ([_, target, _], None) = (found.as_slice(), &args.target) {
                    flags.push(format!("--target {target}"));
                }
                let found = found.join(".");
                if flags.is_empty() {
                    message.push_str(&format!(
                        "\n\nhelp: a dependency with the same name exists in `{found}`"
                    ));
                } else {
                    message.push_str(&format!(
                        "\n\nhelp: pass `{}` to remove `{name}` from `{found}`",
                        flags.join(" ")
                    ));
                }
            } else if let Some(near) = entries.and_then(|entries| closest(name, entries.keys())) {
                message.push_str(&format!(
                    "\n\nhelp: a dependency with a similar name exists: `{near}`"
                ));
            }
            return Err(Failure::new(message));
        }
        let mut path = table.clone();
        path.push(name);
        doc.remove(&path, true).map_err(edit)?;
        gc_dep(&mut doc, name).map_err(edit)?;
    }
    if args.dry_run {
        session.shell.warning("aborting remove due to dry run");
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(flag) = locked_flag(session)
        && doc.text() != original
    {
        return Err(Failure::new(format!(
            "the manifest file {} needs to be updated but {flag} was passed to prevent this",
            member.manifest_path.display()
        )));
    }

    // What the workspace declared for its members and none uses anymore.
    let own_root = ws.root_manifest == member.manifest_path;
    let mut members = Vec::with_capacity(ws.members.len());
    for other in &ws.members {
        members.push(if other.manifest_path == member.manifest_path {
            doc.value()
        } else {
            manifest::read_table(&other.manifest_path).map_err(Failure::new)?
        });
    }
    let root_edit = |e: String| Failure::new(format!("{}: {e}", ws.root_manifest.display()));
    if own_root {
        gc_workspace(&mut doc, &members).map_err(root_edit)?;
        gc_specs(&mut doc, &members).map_err(root_edit)?;
    } else {
        let (before, mut root) = read(&ws.root_manifest)?;
        gc_workspace(&mut root, &members).map_err(root_edit)?;
        gc_specs(&mut root, &members).map_err(root_edit)?;
        if root.text() != before {
            write(&ws.root_manifest, &root)?;
        }
    }
    write(&member.manifest_path, &doc)?;
    let toolchain = rustc_version(session);
    // As cargo: what removing does to the lock file is not said.
    relock(
        session,
        args.manifest_path.as_deref(),
        toolchain,
        false,
        true,
    )?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(key: &str, toml: &str) -> Dep {
        let value: Table = format!("v = {toml}").parse().unwrap();
        Dep::from_toml(key, &value["v"], Path::new("/ws/pkg")).unwrap()
    }

    fn apply(text: &str, section: &[&str], dep: &Dep) -> String {
        let mut doc = Document::parse(text).unwrap();
        let section: Vec<String> = section.iter().map(|s| s.to_string()).collect();
        let sorted = doc.entry_keys(&refs(&section)).is_sorted();
        write_dep(&mut doc, &section, dep, Path::new("/ws/pkg"), sorted).unwrap();
        gc_dep(&mut doc, dep.toml_key()).unwrap();
        doc.text().to_string()
    }

    #[test]
    fn new_entries_are_written_as_cargo_writes_them() {
        let base = "[package]\nname = \"p\"\n\n[dependencies]\n";
        let out = apply(base, &["dependencies"], &dep("serde", "\"1.0.230\""));
        assert_eq!(out, format!("{base}serde = \"1.0.230\"\n"));
        let mut d = dep("serde", "\"1.0.230\"");
        d.features = Some(vec!["rc".into(), "derive".into()]);
        d.default_features = Some(false);
        d.optional = Some(true);
        d.rename = Some("ser".into());
        assert_eq!(
            apply(base, &["dependencies"], &d),
            format!(
                "{base}ser = {{ version = \"1.0.230\", package = \"serde\", default-features = \
                 false, features = [\"rc\", \"derive\"], optional = true }}\n"
            )
        );
        let d = dep("pl", "{ path = \"../pl\", version = \"0.3.1\" }");
        assert_eq!(
            apply(base, &["dependencies"], &d),
            format!("{base}pl = {{ version = \"0.3.1\", path = \"../pl\" }}\n")
        );
        let d = dep(
            "g",
            "{ git = \"https://h/r\", tag = \"v1\", version = \"1.0.0\" }",
        );
        assert_eq!(
            apply(base, &["dev-dependencies"], &d),
            format!(
                "{base}\n[dev-dependencies]\ng = {{ git = \"https://h/r\", tag = \"v1\", version \
                 = \"1.0.0\" }}\n"
            )
        );
        let d = dep("w", "{ workspace = true }");
        assert_eq!(
            apply(base, &["dependencies"], &d),
            format!("{base}w.workspace = true\n")
        );
        let mut d = dep("w", "{ workspace = true }");
        d.features = Some(vec!["x".into()]);
        assert_eq!(
            apply(base, &["target", "cfg(unix)", "dependencies"], &d),
            format!(
                "{base}\n[target.\"cfg(unix)\".dependencies]\nw = {{ workspace = true, features \
                 = [\"x\"] }}\n"
            )
        );
    }

    #[test]
    fn existing_entries_keep_what_they_have() {
        // A string becomes a table when it has to.
        let base = "[dependencies]\ncfg-if = \"1\"   # why\n";
        let mut d = dep("cfg-if", "\"1\"");
        d.default_features = Some(false);
        assert_eq!(
            apply(base, &["dependencies"], &d),
            "[dependencies]\ncfg-if = { version = \"1\", default-features = false }   # why\n"
        );
        // An inline table: features are added, sorted when they were.
        let base = "[dependencies]\nserde = { version = \"1\", features = [\"derive\"], optional = true }\n";
        let mut d = dep(
            "serde",
            "{ version = \"1\", features = [\"derive\"], optional = true }",
        );
        d.features.as_mut().unwrap().push("alloc".into());
        assert_eq!(
            apply(base, &["dependencies"], &d),
            "[dependencies]\nserde = { version = \"1\", features = [\"alloc\", \"derive\"], \
             optional = true }\n"
        );
        // A table with a header: cargo 1.101 gives the same lines.
        let base =
            "[dependencies.ryu]\nversion = \"1\" # v\nfeatures = [\"small\"]\n\n[features]\n";
        let mut d = dep("ryu", "{ version = \"1\", features = [\"small\"] }");
        d.features.as_mut().unwrap().push("no-panic".into());
        d.optional = Some(true);
        assert_eq!(
            apply(base, &["dependencies"], &d),
            "[dependencies.ryu]\nversion = \"1\" # v\nfeatures = [\"no-panic\", \"small\"]\n\
             optional = true\n\n[features]\n"
        );
        // Dotted keys; nothing to change changes nothing.
        let base = "[dependencies]\nitoa.workspace = true\n";
        assert_eq!(
            apply(
                base,
                &["dependencies"],
                &dep("itoa", "{ workspace = true }")
            ),
            base
        );
        let mut d = dep("itoa", "{ workspace = true }");
        d.features = Some(vec!["x".into()]);
        assert_eq!(
            apply(base, &["dependencies"], &d),
            "[dependencies]\nitoa = { workspace = true, features = [\"x\"] }\n"
        );
        // A registry version in place of a path.
        let base = "[dependencies]\np = { path = \"../p\", version = \"1\", features = [\"a\"] }\n";
        let mut d = dep("p", "{ version = \"2\", features = [\"a\"] }");
        d.optional = None;
        assert_eq!(
            apply(base, &["dependencies"], &d),
            "[dependencies]\np = { version = \"2\", features = [\"a\"] }\n"
        );
    }

    #[test]
    fn features_follow_the_dependency() {
        let base = "[dependencies]\na = { version = \"1\", optional = true }\n\n[features]\n\
                    x = [\"dep:a\", \"a?/f\", \"y\"]\ny = [\"a/g\"]\n";
        // Required now: `dep:a` goes, the weak one becomes strong.
        let mut d = dep("a", "{ version = \"1\", optional = true }");
        d.optional = None;
        assert_eq!(
            apply(base, &["dependencies"], &d),
            "[dependencies]\na = { version = \"1\" }\n\n[features]\nx = [ \"a/f\", \"y\"]\ny = \
             [\"a/g\"]\n"
        );
        // Gone: every mention goes.
        let mut doc = Document::parse(base).unwrap();
        doc.remove(&["dependencies", "a"], true).unwrap();
        gc_dep(&mut doc, "a").unwrap();
        assert_eq!(doc.text(), "\n[features]\nx = [ \"y\"]\ny = []\n");
    }

    #[test]
    fn feature_lists() {
        let mut d = dep(
            "serde",
            "{ version = \"1\", features = [\"derive\", \"nope\"] }",
        );
        for (name, enables) in [
            ("default", vec!["std"]),
            ("std", vec![]),
            ("alloc", vec![]),
            ("derive", vec!["serde_derive"]),
            ("serde_derive", vec![]),
        ] {
            d.available_features
                .insert(name.into(), enables.into_iter().map(String::from).collect());
        }
        let (on, off) = d.features();
        assert_eq!(on, ["derive", "nope", "serde_derive", "std"]);
        assert_eq!(off, ["alloc"]);
        assert_eq!(
            unknown_features(&d).unwrap(),
            "unrecognized feature for crate serde: nope\n\ndisabled features:\n    alloc\n\n\
             enabled features:\n    derive, serde_derive, std"
        );
        assert_eq!(
            precise_version(&VersionReq::parse(">=1.0, <2").unwrap()),
            None
        );
        assert_eq!(
            precise_version(&VersionReq::parse("=1.0.100").unwrap()).as_deref(),
            Some("1.0.100")
        );
    }

    #[test]
    fn workspace_dependencies_nobody_inherits_go() {
        let mut root = Document::parse(
            "[workspace]\nmembers = [\"m\"]\n\n[workspace.dependencies]\nitoa = \"1\"\nryu = \
             \"1\"\n\n[package]\nname = \"r\"\n",
        )
        .unwrap();
        let member: Table = "[dependencies]\nitoa.workspace = true\nryu = \"1\"\n"
            .parse()
            .unwrap();
        gc_workspace(&mut root, std::slice::from_ref(&member)).unwrap();
        assert_eq!(
            root.text(),
            "[workspace]\nmembers = [\"m\"]\n\n[workspace.dependencies]\nitoa = \"1\"\n\n\
             [package]\nname = \"r\"\n"
        );
        gc_workspace(&mut root, &[]).unwrap();
        assert_eq!(
            root.text(),
            "[workspace]\nmembers = [\"m\"]\n\n[package]\nname = \"r\"\n"
        );
    }
}
