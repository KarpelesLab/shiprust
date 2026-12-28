//! `ship metadata`: the workspace and its resolved dependencies as the
//! JSON document `cargo metadata --format-version 1` prints, field for
//! field. This is what editors (rust-analyzer) load a project from.
//!
//! - `packages`: every package of the graph (the workspace members alone
//!   with `--no-deps`) with its manifest fields, targets, features and
//!   declared dependencies. Their sources are downloaded if need be.
//! - `resolve`: for each package the packages its dependencies resolved
//!   to, under the names its code uses, and its features. As in cargo the
//!   features are the unified ones (one set per package, the union of
//!   what anything asks of it with the command line's features on every
//!   member, dev-dependencies included), whatever the resolver version.
//!   `--filter-platform` leaves out what the platform does not need.
//! - `target_directory` is where `ship` builds this workspace
//!   ([`crate::target`]), so not `<workspace>/target` by default.
//!
//! - `build_directory` is what `build.build-dir` of the configuration
//!   (`CARGO_BUILD_BUILD_DIR`) names, with cargo's `{workspace-root}` and
//!   `{cargo-cache-home}` filled in; the target directory without it.
//! - The `metadata` tables come out as cargo writes them: their keys in
//!   the order of the manifest, a date as cargo's
//!   `{"$__toml_private_datetime": ".."}`.
//!
//! # What differs from cargo
//!
//! - `{workspace-path-hash}` in `build.build-dir` is refused: the hash is
//!   cargo's own.
//! - `build_directory` is only reported: `ship` builds everything in the
//!   target directory, whatever `build.build-dir` says.

use super::deps::{self, Platform};
use super::{Failure, Outcome, Session};
use crate::cli::MetadataArgs;
use crate::lock::{PackageId, SourceId};
use crate::manifest::{self, DepKind, DepSource, Package, Publish, TargetKind};
use crate::registry;
use crate::resolve::{
    self, CliFeatures, FeatureRequest, Location, PackageInfo, PackageSet, Resolve,
};
use crate::semver::VersionReq;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use toml::de::{DeTable, DeValue};

/// A JSON value, with the keys of an object in the order given.
#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(&'static str, Json)>),
    /// An object whose keys are data.
    Map(Vec<(String, Json)>),
}

impl Json {
    fn str(text: impl Into<String>) -> Json {
        Json::Str(text.into())
    }

    fn opt(text: Option<&str>) -> Json {
        text.map_or(Json::Null, Json::str)
    }

    fn strings<I: IntoIterator<Item = S>, S: Into<String>>(items: I) -> Json {
        Json::Array(items.into_iter().map(|s| Json::Str(s.into())).collect())
    }

    fn path(path: &Path) -> Json {
        Json::Str(path.to_string_lossy().into_owned())
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Json::Int(value) => out.push_str(&value.to_string()),
            Json::Float(value) if value.is_finite() => {
                let text = value.to_string();
                out.push_str(&text);
                if !text.contains(['.', 'e', 'E']) {
                    out.push_str(".0");
                }
            }
            Json::Float(_) => out.push_str("null"),
            Json::Str(text) => crate::json::write_string(out, text),
            Json::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    crate::json::write_string(out, key);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
            Json::Map(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    crate::json::write_string(out, key);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// A TOML value as JSON, the way cargo turns `[package.metadata]` over:
/// the keys of a table in the order they are written, which `written`
/// (the same value, parsed with the place of everything) knows, and a
/// date as the table cargo's TOML reader makes of it.
fn from_toml(value: &toml::Value, written: Option<&DeValue<'_>>) -> Json {
    match value {
        toml::Value::String(text) => Json::str(text.as_str()),
        toml::Value::Integer(n) => Json::Int(*n),
        toml::Value::Float(f) => Json::Float(*f),
        toml::Value::Boolean(b) => Json::Bool(*b),
        toml::Value::Datetime(date) => Json::Map(vec![(
            "$__toml_private_datetime".to_string(),
            Json::Str(date.to_string()),
        )]),
        toml::Value::Array(items) => {
            let written = match written {
                Some(DeValue::Array(written)) if written.len() == items.len() => Some(written),
                _ => None,
            };
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let written = written.and_then(|list| list.get(index));
                out.push(from_toml(item, written.map(|value| value.get_ref())));
            }
            Json::Array(out)
        }
        toml::Value::Table(table) => {
            let mut keys: Vec<(usize, &String, Option<&DeValue<'_>>)> =
                table.keys().map(|key| (usize::MAX, key, None)).collect();
            if let Some(DeValue::Table(written)) = written {
                for (key, value) in written.iter() {
                    let name: &str = key.get_ref().as_ref();
                    if let Some(entry) = keys.iter_mut().find(|(_, known, _)| *known == name) {
                        entry.0 = key.span().start;
                        entry.2 = Some(value.get_ref());
                    }
                }
            }
            // Stable: the keys nothing places stay sorted.
            keys.sort_by_key(|(at, _, _)| *at);
            Json::Map(
                keys.into_iter()
                    .map(|(_, key, written)| (key.clone(), from_toml(&table[key], written)))
                    .collect(),
            )
        }
    }
}

/// The `metadata` table under `section` (`package`, `workspace`) of a
/// manifest, as JSON; `Null` without one.
fn metadata_of(text: &str, sections: &[&str]) -> Json {
    let Ok(table) = text.parse::<toml::Table>() else {
        return Json::Null;
    };
    let parsed = DeTable::parse(text).ok();
    let section = sections.iter().find(|name| table.contains_key(**name));
    let Some(section) = section else {
        return Json::Null;
    };
    let Some(value) = table[*section].get("metadata") else {
        return Json::Null;
    };
    let written = parsed.as_ref().and_then(|parsed| {
        let section = lookup(parsed.get_ref(), section)?;
        match section {
            DeValue::Table(section) => lookup(section, "metadata"),
            _ => None,
        }
    });
    from_toml(value, written)
}

/// The value of `name` in `table`.
fn lookup<'t, 'a>(table: &'t DeTable<'a>, name: &str) -> Option<&'t DeValue<'a>> {
    let mut entries = table.iter();
    let found = entries.find(|(key, _)| key.get_ref().as_ref() == name)?;
    Some(found.1.get_ref())
}

/// The parts of a manifest [`Package`] does not keep: `keywords`,
/// `categories` and the `metadata` table.
struct Extra {
    keywords: Vec<String>,
    categories: Vec<String>,
    metadata: Json,
}

fn extra(package: &Package, ws: Option<&toml::Table>) -> Extra {
    let text = std::fs::read_to_string(&package.manifest_path).unwrap_or_default();
    let table: toml::Table = text.parse().unwrap_or_default();
    let section = table.get("package").or_else(|| table.get("project"));
    let list = |key: &str| -> Vec<String> {
        let own = section.and_then(|section| section.get(key));
        let value = match own {
            // `key.workspace = true`: the workspace's.
            Some(toml::Value::Table(_)) => ws
                .and_then(|ws| ws.get("workspace"))
                .and_then(|workspace| workspace.get("package"))
                .and_then(|package| package.get(key)),
            other => other,
        };
        match value {
            Some(toml::Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    Extra {
        keywords: list("keywords"),
        categories: list("categories"),
        metadata: metadata_of(&text, &["package", "project"]),
    }
}

/// The id of a package as `cargo metadata` writes it.
fn spec(location: &Location, id: &PackageId) -> Json {
    Json::Str(deps::package_spec_of(location, id))
}

/// The source of a package, as its `source` field.
fn source_of(id: &PackageId) -> Json {
    match &id.source {
        Some(source) => Json::Str(source.to_string()),
        None => Json::Null,
    }
}

/// One declared dependency.
fn dependency(dep: &manifest::Dependency, of: &PackageId, registries: &registry::Options) -> Json {
    let req = match &dep.version_req {
        Some(text) => VersionReq::parse(text).map_or_else(|_| text.clone(), |req| req.to_string()),
        None => "*".to_string(),
    };
    let mut registry = Json::Null;
    let mut path = None;
    let source = match &dep.source {
        DepSource::Path(dir) => match &of.source {
            // A package of a git repository depends on its neighbours
            // there.
            Some(source) if source.is_git() => Json::Str(source.without_precise().to_string()),
            _ => {
                path = Some(dir.clone());
                Json::Null
            }
        },
        other => match resolve::dependency_source(other, registries) {
            Some(source) => {
                if source.is_registry() && source.url != SourceId::CRATES_IO {
                    // The index, as the configuration writes it.
                    registry = Json::Str(source.to_string());
                }
                Json::Str(source.to_string())
            }
            None => Json::Null,
        },
    };
    let mut fields = vec![
        ("name", Json::str(dep.package.as_str())),
        ("source", source),
        ("req", Json::Str(req)),
        (
            "kind",
            match dep.kind {
                DepKind::Normal => Json::Null,
                DepKind::Dev => Json::str("dev"),
                DepKind::Build => Json::str("build"),
            },
        ),
        (
            "rename",
            if dep.name == dep.package {
                Json::Null
            } else {
                Json::str(dep.name.as_str())
            },
        ),
        ("optional", Json::Bool(dep.optional)),
        ("uses_default_features", Json::Bool(dep.default_features)),
        ("features", Json::strings(dep.features.iter().cloned())),
        ("target", Json::opt(dep.target.as_deref())),
        ("registry", registry),
    ];
    if let Some(path) = path {
        fields.push(("path", Json::path(&path)));
    }
    Json::Object(fields)
}

/// One target.
fn target(target: &manifest::Target) -> Json {
    let (kind, crate_types): (Vec<String>, Vec<String>) = match target.kind {
        TargetKind::Lib => (target.crate_types.clone(), target.crate_types.clone()),
        TargetKind::Example if target.crate_types.iter().any(|t| t != "bin") => {
            (target.crate_types.clone(), target.crate_types.clone())
        }
        other => {
            let name = match other {
                TargetKind::Bin => "bin",
                TargetKind::Example => "example",
                TargetKind::Test => "test",
                TargetKind::Bench => "bench",
                _ => "custom-build",
            };
            (vec![name.to_string()], vec!["bin".to_string()])
        }
    };
    let name = match target.kind {
        TargetKind::Lib => target.crate_name(),
        _ => target.name.clone(),
    };
    let mut fields = vec![
        ("kind", Json::strings(kind)),
        ("crate_types", Json::strings(crate_types)),
        ("name", Json::Str(name)),
        ("src_path", Json::path(&target.path)),
        ("edition", Json::str(target.edition.as_str())),
    ];
    if !target.required_features.is_empty() {
        fields.push((
            "required-features",
            Json::strings(target.required_features.iter().cloned()),
        ));
    }
    fields.push(("doc", Json::Bool(target.doc)));
    fields.push(("doctest", Json::Bool(target.doctest)));
    fields.push(("test", Json::Bool(target.test)));
    Json::Object(fields)
}

/// One package.
fn package(
    package: &Package,
    id: &PackageId,
    location: &Location,
    root: Option<&toml::Table>,
    registries: &registry::Options,
) -> Json {
    let extra = extra(package, root);
    Json::Object(vec![
        ("name", Json::str(package.name.as_str())),
        ("version", Json::Str(id.version.to_string())),
        ("id", spec(location, id)),
        ("license", Json::opt(package.license.as_deref())),
        ("license_file", Json::opt(package.license_file.as_deref())),
        ("description", Json::opt(package.description.as_deref())),
        ("source", source_of(id)),
        (
            "dependencies",
            Json::Array(
                package
                    .dependencies
                    .iter()
                    .map(|dep| dependency(dep, id, registries))
                    .collect(),
            ),
        ),
        (
            "targets",
            Json::Array(package.targets.iter().map(target).collect()),
        ),
        (
            "features",
            Json::Map(
                package
                    .features
                    .iter()
                    .map(|(name, values)| {
                        (
                            name.clone(),
                            Json::strings(values.iter().map(|value| value.to_string())),
                        )
                    })
                    .collect(),
            ),
        ),
        ("manifest_path", Json::path(&package.manifest_path)),
        ("metadata", extra.metadata),
        (
            "publish",
            match &package.publish {
                Publish::Anywhere => Json::Null,
                Publish::Never => Json::Array(Vec::new()),
                Publish::Registries(names) => Json::strings(names.iter().cloned()),
            },
        ),
        ("authors", Json::strings(package.authors.iter().cloned())),
        ("categories", Json::strings(extra.categories)),
        ("keywords", Json::strings(extra.keywords)),
        ("readme", Json::opt(package.readme.as_deref())),
        ("repository", Json::opt(package.repository.as_deref())),
        ("homepage", Json::opt(package.homepage.as_deref())),
        ("documentation", Json::opt(package.documentation.as_deref())),
        ("edition", Json::str(package.edition.as_str())),
        ("links", Json::opt(package.links.as_deref())),
        ("default_run", Json::opt(package.default_run.as_deref())),
        ("rust_version", Json::opt(package.rust_version.as_deref())),
    ])
}

/// The `resolve` object and the packages it reaches, in order.
fn resolve_graph(
    resolved: &Resolve,
    packages: &PackageSet,
    activation: &resolve::Activation,
    filter: &[Platform],
) -> (Json, BTreeSet<usize>) {
    // Per package: its features, and its dependencies by package with
    // the declarations each satisfies.
    let mut features: BTreeMap<usize, BTreeSet<&str>> = BTreeMap::new();
    let mut edges: BTreeMap<usize, BTreeMap<usize, BTreeSet<usize>>> = BTreeMap::new();
    for active in activation.packages() {
        let Some(pkg) = resolved.index_of(&active.id) else {
            continue;
        };
        features
            .entry(pkg)
            .or_default()
            .extend(active.features.iter().map(String::as_str));
        let own = edges.entry(pkg).or_default();
        for dep in &active.deps {
            if let Some(dep_pkg) = resolved.index_of(&dep.id) {
                own.entry(dep_pkg).or_default().insert(dep.decl);
            }
        }
    }
    let id_of = |pkg: usize| {
        let package = &resolved.packages()[pkg];
        spec(&package.summary.location, &package.id)
    };
    let mut nodes: BTreeMap<usize, Json> = BTreeMap::new();
    let mut todo: Vec<usize> = resolved.member_indexes().collect();
    while let Some(pkg) = todo.pop() {
        if nodes.contains_key(&pkg) {
            continue;
        }
        let package = &resolved.packages()[pkg];
        let mut dependencies = Vec::new();
        let mut deps = Vec::new();
        for (&dep_pkg, decls) in edges.get(&pkg).into_iter().flatten() {
            let wanted = filter.is_empty()
                || decls.iter().any(|&decl| {
                    let dep = &package.summary.deps[decl];
                    filter.iter().any(|p| dep.applies_to(&p.triple, &p.cfg))
                });
            if !wanted {
                continue;
            }
            let dep_id = &resolved.packages()[dep_pkg].id;
            // What has no library cannot be named in code.
            if packages.lib_name(dep_id).is_none() {
                continue;
            }
            let first = &package.summary.deps[*decls.iter().next().unwrap_or(&0)];
            let name = if first.is_renamed() {
                first.name.replace('-', "_")
            } else {
                packages.lib_name(dep_id).unwrap_or_default()
            };
            let mut kinds: Vec<(u8, Option<(bool, &str)>)> = decls
                .iter()
                .map(|&decl| {
                    let dep = &package.summary.deps[decl];
                    let kind = match dep.kind {
                        DepKind::Normal => 0,
                        DepKind::Dev => 1,
                        DepKind::Build => 2,
                    };
                    // A triple sorts before a `cfg(...)`.
                    let target = dep
                        .target
                        .as_deref()
                        .map(|text| (text.starts_with("cfg("), text));
                    (kind, target)
                })
                .collect();
            kinds.sort();
            kinds.dedup();
            dependencies.push(id_of(dep_pkg));
            deps.push(Json::Object(vec![
                ("name", Json::Str(name)),
                ("pkg", id_of(dep_pkg)),
                (
                    "dep_kinds",
                    Json::Array(
                        kinds
                            .into_iter()
                            .map(|(kind, target)| {
                                Json::Object(vec![
                                    (
                                        "kind",
                                        match kind {
                                            0 => Json::Null,
                                            1 => Json::str("dev"),
                                            _ => Json::str("build"),
                                        },
                                    ),
                                    ("target", Json::opt(target.map(|(_, text)| text))),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]));
            todo.push(dep_pkg);
        }
        nodes.insert(
            pkg,
            Json::Object(vec![
                ("id", id_of(pkg)),
                ("dependencies", Json::Array(dependencies)),
                ("deps", Json::Array(deps)),
                (
                    "features",
                    Json::strings(features.get(&pkg).into_iter().flatten().copied()),
                ),
            ]),
        );
    }
    let reached: BTreeSet<usize> = nodes.keys().copied().collect();
    let root = resolved.current().map_or(Json::Null, id_of);
    let graph = Json::Object(vec![
        ("nodes", Json::Array(nodes.into_values().collect())),
        ("root", root),
    ]);
    (graph, reached)
}

/// The directory `build.build-dir` of the configuration names for the
/// workspace in `root`, as cargo works it out: relative to the directory
/// that holds the `.cargo` of the file that sets it (to the current
/// directory for the environment and `--config`), with `{workspace-root}`
/// and `{cargo-cache-home}` filled in.
fn build_dir(cfg: &crate::config::Config, root: &Path) -> Result<Option<PathBuf>, Failure> {
    let Some(text) = cfg
        .cargo_str("build.build-dir")
        .filter(|dir| !dir.is_empty())
    else {
        return Ok(None);
    };
    if text.contains("{workspace-path-hash}") {
        return Err(Failure::new(
            "`{workspace-path-hash}` in `build.build-dir` is not supported yet",
        ));
    }
    let home = crate::config::cargo_home().unwrap_or_default();
    let known = "available template variables are `{workspace-root}`, `{cargo-cache-home}`";
    let filled = text
        .replace("{workspace-root}", &root.display().to_string())
        .replace("{cargo-cache-home}", &home.display().to_string());
    if let Some(open) = filled.find('{') {
        let name = filled[open..].split('}').next().unwrap_or_default();
        return Err(Failure::new(format!(
            "unexpected variable `{}` in build.build-dir path `{text}`\n\nhelp: {known}",
            name.trim_start_matches('{')
        )));
    }
    Ok(Some(cfg.base_dir(&["build", "build-dir"]).join(filled)))
}

/// `ship metadata`.
pub fn metadata(session: &mut Session, args: &MetadataArgs) -> Outcome {
    match args.format_version.as_deref() {
        Some("1") => {}
        None => session.shell.warning(
            "please specify `--format-version` flag explicitly to avoid compatibility problems",
        ),
        Some(other) => {
            return Err(Failure::new(format!(
                "invalid value '{other}' for '--format-version <VERSION>'\n  [possible values: 1]"
            )));
        }
    }
    let (ws, packages_json, resolve_json, members, default_members) = if args.no_deps {
        let ws = deps::workspace(session, args.manifest_path.as_deref())?;
        let root = manifest::read_table(&ws.root_manifest).ok();
        let registries = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
        let id_of = |member: &Package| -> Result<(PackageId, Location), Failure> {
            let version = member.version.parse().map_err(|e| {
                Failure::new(format!(
                    "{}: invalid version `{}`: {e}",
                    member.manifest_path.display(),
                    member.version
                ))
            })?;
            Ok((
                PackageId::new(member.name.clone(), version, None),
                Location::Path(member.dir.clone()),
            ))
        };
        let mut listed = Vec::new();
        for member in &ws.members {
            let (id, location) = id_of(member)?;
            listed.push((
                id.clone(),
                package(member, &id, &location, root.as_ref(), &registries),
            ));
        }
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        let ids = |members: Vec<&Package>| -> Result<Vec<Json>, Failure> {
            members
                .into_iter()
                .map(|member| id_of(member).map(|(id, location)| spec(&location, &id)))
                .collect()
        };
        let members = ids(ws.members.iter().collect())?;
        let default_members = ids(ws.default_packages())?;
        let packages = listed.into_iter().map(|(_, json)| json).collect();
        (ws, packages, Json::Null, members, default_members)
    } else {
        let graph = deps::load(session, args.manifest_path.as_deref(), false, false)?;
        let resolved = &graph.resolved;
        let (_, filter) = deps::platforms(session, &args.filter_platform)?;
        let member_ids: Vec<PackageId> = resolved.members().map(|p| p.id.clone()).collect();
        let every = Platform::all();
        let needed = if filter.is_empty() {
            resolved.reachable(&member_ids, true, &[every.target_cfg()])
        } else {
            let cfgs: Vec<_> = filter.iter().map(Platform::target_cfg).collect();
            resolved.reachable(&member_ids, true, &cfgs)
        };
        let packages = deps::load_packages(session, &graph, &needed)?;
        let cli = CliFeatures::parse(
            &args.features.features,
            args.features.all_features,
            args.features.no_default_features,
        )
        .map_err(Failure::new)?;
        let request = FeatureRequest {
            members: &member_ids,
            cli: &cli,
            dev: true,
            target: every.target_cfg(),
            host: every.target_cfg(),
        };
        let activation =
            resolve::unified_features(resolved, &packages, &request).map_err(Failure::new)?;
        let (resolve_json, reached) = resolve_graph(resolved, &packages, &activation, &filter);
        let root = manifest::read_table(&graph.ws.root_manifest).ok();
        let mut listed = Vec::new();
        for &index in &reached {
            let entry = &resolved.packages()[index];
            let Some(manifest) = packages.get(&entry.id) else {
                continue;
            };
            let root = if entry.member { root.as_ref() } else { None };
            listed.push(package(
                manifest,
                &entry.id,
                &entry.summary.location,
                root,
                graph.registry.options(),
            ));
        }
        let id_of =
            |package: &resolve::ResolvedPackage| spec(&package.summary.location, &package.id);
        let members = resolved.members().map(id_of).collect();
        let default_members = resolved
            .default_members()
            .iter()
            .filter_map(|id| resolved.get(id))
            .map(id_of)
            .collect();
        (graph.ws, listed, resolve_json, members, default_members)
    };

    let cfg = &session.ctx.cfg;
    let target_dir = match super::compile::configured_target_dir(cfg, &session.ctx.cwd, None) {
        Some(dir) => dir,
        None => crate::target::default_dir(cfg, &ws.root_dir)?,
    };
    let workspace_metadata = std::fs::read_to_string(&ws.root_manifest)
        .map_or(Json::Null, |text| metadata_of(&text, &["workspace"]));
    let build_dir = match build_dir(cfg, &ws.root_dir)? {
        Some(dir) => dir,
        None => target_dir.clone(),
    };
    let document = Json::Object(vec![
        ("packages", Json::Array(packages_json)),
        ("workspace_members", Json::Array(members)),
        ("workspace_default_members", Json::Array(default_members)),
        ("resolve", resolve_json),
        ("target_directory", Json::path(&target_dir)),
        ("build_directory", Json::path(&build_dir)),
        ("version", Json::Int(1)),
        ("workspace_root", Json::path(&ws.root_dir)),
        ("metadata", workspace_metadata),
    ]);
    let mut out = String::new();
    document.write(&mut out);
    out.push('\n');
    // A reader that stops early is not an error.
    let _ = std::io::stdout().write_all(out.as_bytes());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_written_as_serde_does() {
        let value = Json::Object(vec![
            ("a", Json::Null),
            (
                "b",
                Json::Array(vec![Json::Bool(true), Json::Int(-3), Json::Float(1.5)]),
            ),
            ("c", Json::Map(vec![("k\"".into(), Json::Float(2.0))])),
            ("d", Json::str("x\ny")),
        ]);
        let mut out = String::new();
        value.write(&mut out);
        assert_eq!(
            out,
            r#"{"a":null,"b":[true,-3,1.5],"c":{"k\"":2.0},"d":"x\ny"}"#
        );
    }

    #[test]
    fn toml_becomes_json() {
        let text = "[package.metadata]\nz = 1\nb = [true, 'x', 1.5, { k = 1, a = 2 }]\n\
                    [package.metadata.c]\nd = 1979-05-27\n[package.metadata.a]\nx = 1\n";
        let mut out = String::new();
        metadata_of(text, &["package", "project"]).write(&mut out);
        // In the order written; a date as cargo's reader leaves it.
        assert_eq!(
            out,
            r#"{"z":1,"b":[true,"x",1.5,{"k":1,"a":2}],"c":{"d":{"$__toml_private_datetime":"1979-05-27"}},"a":{"x":1}}"#
        );
        let mut out = String::new();
        metadata_of("[project]\nname = 'p'\n", &["package", "project"]).write(&mut out);
        assert_eq!(out, "null");
    }
}
