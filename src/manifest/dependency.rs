//! The dependency tables: `[dependencies]`, `[dev-dependencies]`,
//! `[build-dependencies]`, their `[target.'<spec>'.*]` forms and
//! `[workspace.dependencies]`.

use super::package::InheritCtx;
use super::table::{Diag, Tbl, expected};
use super::{Error, normalize};
use std::path::{Path, PathBuf};
use toml::Value;

/// Which table a dependency was declared in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DepKind {
    /// `[dependencies]`.
    Normal,
    /// `[dev-dependencies]`: for tests, examples and benchmarks only.
    Dev,
    /// `[build-dependencies]`: for the build script only.
    Build,
}

/// What a git dependency points at in its repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRef {
    /// The default branch.
    Default,
    /// `branch = "..."`.
    Branch(String),
    /// `tag = "..."`.
    Tag(String),
    /// `rev = "..."`.
    Rev(String),
}

/// Where a dependency comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepSource {
    /// A registry: crates.io when both fields are `None`. Anything else is
    /// reported as [`Unsupported`](super::Unsupported).
    Registry {
        /// `registry = "name"`, unless the name is `crates-io`.
        registry: Option<String>,
        /// `registry-index = "url"`.
        index: Option<String>,
    },
    /// `path = "..."`: the absolute, normalized directory of the package.
    Path(PathBuf),
    /// `git = "url"`: a package of a git repository.
    Git {
        /// The repository.
        url: String,
        /// The branch, tag or revision.
        reference: GitRef,
    },
}

/// One dependency of a package, with `workspace = true` already merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    /// The key in the manifest: the name the code uses (before `-` becomes
    /// `_`), and the name features refer to.
    pub name: String,
    /// The name of the package to find: `package = "..."`, else the key.
    pub package: String,
    /// The table it was declared in.
    pub kind: DepKind,
    /// The `<spec>` of `[target.'<spec>'.dependencies]`: a `cfg(...)`
    /// expression or a target triple, unparsed.
    pub target: Option<String>,
    /// The version requirement, unparsed. `None` (a path or git dependency
    /// without `version`) accepts any version.
    pub version_req: Option<String>,
    /// Where it comes from.
    pub source: DepSource,
    /// The features asked of it, in order, without duplicates.
    pub features: Vec<String>,
    /// Whether its `default` feature is asked for.
    pub default_features: bool,
    /// Whether it is only used when a feature enables it.
    pub optional: bool,
    /// Whether it was declared with `workspace = true`.
    pub inherited: bool,
}

impl Dependency {
    /// The name the dependency has in code: the manifest key with `-`
    /// replaced by `_`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn crate_name(&self) -> String {
        self.name.replace('-', "_")
    }

    /// The directory of a path dependency.
    pub fn path(&self) -> Option<&Path> {
        match &self.source {
            DepSource::Path(path) => Some(path),
            _ => None,
        }
    }
}

/// A dependency as written, before `default-features` gets its default.
struct Parsed {
    dep: Dependency,
    default_features: Option<bool>,
}

/// The section names of each kind: the current spelling and the legacy one.
const SECTIONS: [(&str, &str, DepKind); 3] = [
    ("dependencies", "", DepKind::Normal),
    ("dev-dependencies", "dev_dependencies", DepKind::Dev),
    ("build-dependencies", "build_dependencies", DepKind::Build),
];

/// Every dependency of the manifest whose top-level table is `root`, which
/// lives in `dir`.
pub(super) fn collect(
    root: &Tbl<'_>,
    dir: &Path,
    ctx: &mut InheritCtx<'_>,
    diag: &mut Diag,
) -> Result<Vec<Dependency>, Error> {
    let mut out = Vec::new();
    sections(root, None, dir, ctx, diag, &mut out)?;
    if let Some(targets) = root.table("target")? {
        for (spec, value) in targets.entries() {
            let Value::Table(table) = value else {
                return Err(targets.err(spec, expected("a table", value)));
            };
            if spec.is_empty() || (spec.starts_with("cfg(") && !spec.ends_with(')')) {
                return Err(
                    targets.err(spec, "expected a target triple or a `cfg(...)` expression")
                );
            }
            let tbl = Tbl::new(root.file(), targets.key(spec), table);
            sections(&tbl, Some(spec), dir, ctx, diag, &mut out)?;
            tbl.finish(diag);
        }
    }
    Ok(out)
}

fn sections(
    tbl: &Tbl<'_>,
    target: Option<&str>,
    dir: &Path,
    ctx: &mut InheritCtx<'_>,
    diag: &mut Diag,
    out: &mut Vec<Dependency>,
) -> Result<(), Error> {
    for (new, old, kind) in SECTIONS {
        let current = tbl.table(new)?;
        let legacy = if old.is_empty() {
            None
        } else {
            tbl.table(old)?
        };
        let section = match (current, legacy) {
            (Some(section), Some(_)) => {
                diag.warn(format!(
                    "`{}` is redundant with `{}`, preferring `{new}`",
                    tbl.key(old),
                    tbl.key(new)
                ));
                section
            }
            (None, Some(section)) => {
                diag.warn(format!(
                    "`{}` is deprecated in favor of `{new}` and will not work in the 2024 edition",
                    tbl.key(old)
                ));
                section
            }
            (Some(section), None) => section,
            (None, None) => continue,
        };
        for (name, value) in section.entries() {
            let mut parsed = match value {
                Value::Table(table) if table.contains_key("workspace") => {
                    let tbl = Tbl::new(section.file(), section.key(name), table);
                    let parsed = inherited(name, &tbl, ctx, diag)?;
                    tbl.finish(diag);
                    parsed
                }
                _ => parse(name, value, &section, dir, diag)?,
            };
            parsed.dep.kind = kind;
            parsed.dep.target = target.map(str::to_string);
            parsed.dep.default_features = parsed.default_features.unwrap_or(true);
            if kind == DepKind::Dev && parsed.dep.optional {
                return Err(section.err(
                    name,
                    format!("dev-dependencies are not allowed to be optional: `{name}`"),
                ));
            }
            out.push(parsed.dep);
        }
    }
    Ok(())
}

/// One entry of a `[patch.<source>]` table: a dependency as anywhere else,
/// whose `path` is relative to `base`. What a patch cannot say (features)
/// is warned about, as cargo does.
pub(super) fn patch_entry(
    name: &str,
    value: &Value,
    section: &Tbl<'_>,
    base: &Path,
    diag: &mut Diag,
) -> Result<Dependency, Error> {
    if let Value::Table(table) = value {
        if table.contains_key("workspace") {
            return Err(section.err(name, "a patch cannot use `workspace = true`"));
        }
        for key in ["features", "default-features", "default_features"] {
            if table.contains_key(key) {
                diag.warn(format!(
                    "unused field in patch for `{name}`: `{key}`\n  |\n  = help: configure \
                     `{key}` in the `dependencies` entry"
                ));
            }
        }
    }
    let parsed = parse(name, value, section, base, diag)?;
    let mut dep = parsed.dep;
    dep.default_features = parsed.default_features.unwrap_or(true);
    Ok(dep)
}

/// Checks every entry of `[workspace.dependencies]`, for the diagnostics.
pub(super) fn check_workspace_table(
    section: &Tbl<'_>,
    root_dir: &Path,
    diag: &mut Diag,
) -> Result<(), Error> {
    for (name, value) in section.entries() {
        workspace_entry(name, value, section, root_dir, diag)?;
    }
    Ok(())
}

/// One entry of `[workspace.dependencies]`.
fn workspace_entry(
    name: &str,
    value: &Value,
    section: &Tbl<'_>,
    root_dir: &Path,
    diag: &mut Diag,
) -> Result<Parsed, Error> {
    if let Value::Table(table) = value {
        if table.contains_key("workspace") {
            return Err(section.err(
                name,
                "a workspace dependency cannot itself use `workspace = true`",
            ));
        }
        if table.contains_key("optional") {
            return Err(section.err(
                name,
                format!("{name} is optional, but workspace dependencies cannot be optional"),
            ));
        }
    }
    parse(name, value, section, root_dir, diag)
}

fn check_name(name: &str, section: &Tbl<'_>) -> Result<(), Error> {
    if name.is_empty() {
        return Err(section.err(name, "dependency name cannot be empty"));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(section.err(
            name,
            format!(
                "invalid character `{bad}` in dependency name: `{name}`, characters must be \
                 Unicode XID characters or `-` (numbers, `-`, `_`, or most letters)"
            ),
        ));
    }
    Ok(())
}

/// A dependency given as a version string or a table without `workspace`.
/// Its `path` is relative to `base`.
fn parse(
    name: &str,
    value: &Value,
    section: &Tbl<'_>,
    base: &Path,
    diag: &mut Diag,
) -> Result<Parsed, Error> {
    check_name(name, section)?;
    let mut dep = Dependency {
        name: name.to_string(),
        package: name.to_string(),
        kind: DepKind::Normal,
        target: None,
        version_req: None,
        source: DepSource::Registry {
            registry: None,
            index: None,
        },
        features: Vec::new(),
        default_features: true,
        optional: false,
        inherited: false,
    };
    let table = match value {
        Value::String(req) => {
            dep.version_req = Some(req.clone());
            return Ok(Parsed {
                dep,
                default_features: None,
            });
        }
        Value::Table(table) => table,
        other => {
            return Err(section.err(name, expected("a version string or a table", other)));
        }
    };
    let tbl = Tbl::new(section.file(), section.key(name), table);
    let subject = format!("dependency ({name})");

    dep.version_req = tbl.string("version")?;
    if let Some(package) = tbl.string("package")? {
        dep.package = package;
    }
    dep.features = dedup(tbl.strings("features")?.unwrap_or_default());
    dep.optional = tbl.bool("optional")?.unwrap_or(false);
    let default_features = default_features(&tbl, diag)?;

    let path = tbl.str("path")?;
    let git = tbl.string("git")?;
    let mut refs = Vec::new();
    for key in ["branch", "tag", "rev"] {
        if let Some(value) = tbl.string(key)? {
            refs.push((key, value));
        }
    }
    let registry = tbl.string("registry")?.filter(|name| name != "crates-io");
    let index = tbl.string("registry-index")?;

    if git.is_none()
        && let Some((key, _)) = refs.first()
    {
        return Err(tbl.err(key, format!("key `{key}` is ignored for {subject}.")));
    }
    if refs.len() > 1 && git.is_some() {
        return Err(tbl.err_here(format!(
            "{subject} specification is ambiguous. Only one of `branch`, `tag` or `rev` is allowed."
        )));
    }
    if git.is_some() && path.is_some() {
        return Err(tbl.err_here(format!(
            "{subject} specification is ambiguous. Only one of `git` or `path` is allowed."
        )));
    }
    if git.is_some() && (registry.is_some() || index.is_some()) {
        return Err(tbl.err_here(format!(
            "{subject} specification is ambiguous. Only one of `git` or `registry` is allowed."
        )));
    }
    if registry.is_some() && index.is_some() {
        return Err(tbl.err_here(format!(
            "{subject} specification is ambiguous. Only one of `registry` or `registry-index` is \
             allowed."
        )));
    }
    if dep.version_req.is_none() && path.is_none() && git.is_none() {
        return Err(tbl.err_here(format!(
            "{subject} specified without providing a local path, Git repository, version, or \
             workspace dependency to use"
        )));
    }

    if tbl.contains("public") {
        tbl.ignore("public");
        diag.warn(format!(
            "ignoring `public` on dependency {name}, pass `-Zpublic-dependency` to enable \
             support for it"
        ));
    }
    for key in ["artifact", "lib", "target"] {
        if tbl.contains(key) {
            tbl.ignore(key);
            diag.unsupported(tbl.key(key), "artifact dependencies");
        }
    }
    if tbl.contains("base") {
        tbl.ignore("base");
        diag.unsupported(tbl.key("base"), "path bases");
    }

    dep.source = if let Some(url) = git {
        let reference = match refs.pop() {
            Some(("branch", value)) => GitRef::Branch(value),
            Some(("tag", value)) => GitRef::Tag(value),
            Some((_, value)) => GitRef::Rev(value),
            None => GitRef::Default,
        };
        DepSource::Git { url, reference }
    } else if let Some(path) = path {
        DepSource::Path(normalize(&base.join(path)))
    } else {
        if registry.is_some() {
            diag.unsupported(tbl.key("registry"), "registries other than crates.io");
        }
        if index.is_some() {
            diag.unsupported(tbl.key("registry-index"), "registries other than crates.io");
        }
        DepSource::Registry { registry, index }
    };
    tbl.finish(diag);
    Ok(Parsed {
        dep,
        default_features,
    })
}

/// `default-features`, also under its legacy spelling.
fn default_features(tbl: &Tbl<'_>, diag: &mut Diag) -> Result<Option<bool>, Error> {
    let current = tbl.bool("default-features")?;
    let legacy = tbl.bool("default_features")?;
    Ok(match (current, legacy) {
        (Some(value), Some(_)) => {
            diag.warn(format!(
                "`default_features` is redundant with `default-features`, preferring \
                 `default-features` in `{}`",
                tbl.path()
            ));
            Some(value)
        }
        (None, Some(value)) => {
            diag.warn(format!(
                "`{}` is deprecated in favor of `default-features` and will not work in the \
                 2024 edition",
                tbl.key("default_features")
            ));
            Some(value)
        }
        (value, None) => value,
    })
}

/// A dependency declared with `workspace = true`: the entry of the same name
/// in `[workspace.dependencies]`, with this package's additions.
fn inherited(
    name: &str,
    tbl: &Tbl<'_>,
    ctx: &mut InheritCtx<'_>,
    diag: &mut Diag,
) -> Result<Parsed, Error> {
    if tbl.bool("workspace")? != Some(true) {
        return Err(tbl.err("workspace", "`workspace` cannot be false"));
    }
    let optional = tbl.bool("optional")?.unwrap_or(false);
    let features = tbl.strings("features")?.unwrap_or_default();
    let own_default = default_features(tbl, diag)?;
    if tbl.contains("public") {
        tbl.ignore("public");
        diag.warn(format!(
            "ignoring `public` on dependency {name}, pass `-Zpublic-dependency` to enable \
             support for it"
        ));
    }

    let inherit = ctx
        .get()
        .map_err(|e| tbl.err_here(format!("cannot inherit from the workspace: {e}")))?;
    let Some(value) = inherit.dependencies.get(name) else {
        return Err(tbl.err_here(format!(
            "`dependency.{name}` was not found in `workspace.dependencies` of {}",
            inherit.root_manifest.display()
        )));
    };
    // The workspace's own warnings are reported with the workspace; what it
    // asks for that is unsupported matters to this package too.
    let mut scratch = Diag::new(&inherit.root_manifest);
    let section = Tbl::new(
        &inherit.root_manifest,
        "workspace.dependencies",
        &inherit.dependencies,
    );
    let mut parsed = workspace_entry(name, value, &section, &inherit.root_dir, &mut scratch)?;
    diag.unsupported.append(&mut scratch.unsupported);

    parsed.dep.inherited = true;
    parsed.dep.optional = optional;
    parsed.dep.features.extend(features);
    parsed.dep.features = dedup(std::mem::take(&mut parsed.dep.features));
    match (own_default, parsed.default_features) {
        (Some(true), Some(false)) => parsed.default_features = Some(true),
        (Some(false), Some(true)) => diag.warn(format!(
            "`default-features` is ignored for {name}, since `default-features` was true for \
             `workspace.dependencies.{name}`, this could become a hard error in the future"
        )),
        (Some(false), None) => diag.warn(format!(
            "`default-features` is ignored for {name}, since `default-features` was not \
             specified for `workspace.dependencies.{name}`, this could become a hard error in \
             the future"
        )),
        _ => {}
    }
    Ok(parsed)
}

/// `items` without its repeated entries, in the same order.
fn dedup(items: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}
