//! The dependency tables: `[dependencies]`, `[dev-dependencies]`,
//! `[build-dependencies]`, their `[target.'<spec>'.*]` forms and
//! `[workspace.dependencies]`.

use super::package::{Edition, InheritCtx};
use super::table::{Diag, Tbl, expected};
use super::{Error, Stage, normalize};
use crate::cfgexpr::Platform;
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
    /// A registry: crates.io when both fields are `None`. The resolver
    /// finds the index a name stands for in the configuration.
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

/// The package whose dependencies are read.
pub(super) struct Of<'a> {
    /// The directory of its manifest.
    pub dir: &'a Path,
    /// Its name.
    pub name: &'a str,
    /// Its edition.
    pub edition: Edition,
}

/// Every dependency of the manifest whose top-level table is `root`, which
/// is of the package `of`.
pub(super) fn collect(
    root: &Tbl<'_>,
    of: &Of<'_>,
    ctx: &mut InheritCtx<'_>,
    diag: &mut Diag,
) -> Result<Vec<Dependency>, Error> {
    let mut out = Vec::new();
    sections(root, None, of, ctx, diag, &mut out)?;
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
            let tbl = targets.sub(spec, table);
            // One that does not parse is an error of the resolution.
            if let Ok(platform) = Platform::parse(spec) {
                for warning in platform.warnings() {
                    diag.warn(Stage::DependencyKeys, warning);
                }
            }
            sections(&tbl, Some(spec), of, ctx, diag, &mut out)?;
            tbl.finish(Stage::Keys, diag);
        }
    }
    Ok(out)
}

fn sections(
    tbl: &Tbl<'_>,
    target: Option<&str>,
    of: &Of<'_>,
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
        if !old.is_empty() {
            let place = match target {
                Some(spec) => format!("the `{spec}` platform target"),
                None => format!("the `{}` package", of.name),
            };
            diag.underscore(Stage::Dependencies, of.edition, tbl, (old, new), &place)?;
        }
        let Some(section) = current.or(legacy) else {
            continue;
        };
        // Unknown keys are named with the section's new name and the
        // platform as cargo writes it.
        let section = match target.and_then(|spec| Platform::parse(spec).ok()) {
            Some(platform) => section.named_at(format!("target.{platform}.{new}")),
            None => section.named_at(tbl.plain_key(new)),
        };
        for (name, value) in section.entries() {
            let mut parsed = match value {
                Value::Table(table) if table.contains_key("workspace") => {
                    let tbl = section.sub(name, table);
                    let parsed = inherited(name, &tbl, kind, of.edition, ctx, diag)?;
                    tbl.finish(Stage::DependencyKeys, diag);
                    parsed
                }
                _ => {
                    if let Value::Table(table) = value {
                        let tbl = section.sub(name, table);
                        default_features_spelling(name, &tbl, of.edition, diag)?;
                        public(name, &tbl, kind, diag);
                    }
                    parse(name, value, &section, of.dir, Stage::DependencyKeys, diag)?
                }
            };
            requirement(&parsed.dep, diag);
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

/// Warns about the build metadata of a version requirement.
fn requirement(dep: &Dependency, diag: &mut Diag) {
    if let Some(req) = &dep.version_req
        && req.contains('+')
    {
        diag.warn(
            Stage::Requirements,
            format!(
                "version requirement `{req}` for dependency `{}` includes semver metadata which \
                 will be ignored, removing the metadata is recommended to avoid confusion",
                dep.name
            ),
        );
    }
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
        let off = |key: &str| table.get(key) == Some(&Value::Boolean(false));
        let mut fields = Vec::new();
        if table.contains_key("features") {
            fields.push("`features`");
        }
        if off("default-features")
            || off("default_features") && !table.contains_key("default-features")
        {
            fields.push("`default-features`");
        }
        if !fields.is_empty() {
            let fields = fields.join(", ");
            diag.warn(
                Stage::Patch,
                format!(
                    "unused field in patch for `{name}`: {fields}\n  |\n  = help: configure \
                     {fields} in the `dependencies` entry"
                ),
            );
        }
    }
    let parsed = parse(name, value, section, base, Stage::Keys, diag)?;
    let mut dep = parsed.dep;
    requirement(&dep, diag);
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
        if table.contains_key("public") {
            return Err(section.err(
                name,
                format!("{name} is public, but workspace dependencies cannot be public"),
            ));
        }
    }
    parse(
        name,
        value,
        section,
        root_dir,
        Stage::WorkspaceDependencies,
        diag,
    )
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
/// Its `path` is relative to `base`; what it says that means nothing is a
/// warning of the stage `stage`.
fn parse(
    name: &str,
    value: &Value,
    section: &Tbl<'_>,
    base: &Path,
    stage: Stage,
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
    let tbl = section.sub(name, table);
    let subject = format!("dependency ({name})");

    dep.version_req = tbl.string("version")?;
    if let Some(package) = tbl.string("package")? {
        dep.package = package;
    }
    dep.features = dedup(tbl.strings("features")?.unwrap_or_default());
    dep.optional = tbl.bool("optional")?.unwrap_or(false);
    let default_features = default_features(&tbl)?;

    let path = tbl.str("path")?;
    let git = tbl.string("git")?;
    // `git@host:path` is not a URL, and cargo says what is.
    if let Some(url) = git.as_ref().filter(|url| crate::git::is_scp_like(url)) {
        return Err(tbl.err(
            "git",
            format!(
                "invalid url `{url}`: relative URL without a base; try using `ssh://{}` instead",
                url.replacen(':', "/", 1)
            ),
        ));
    }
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

    tbl.ignore("public");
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
        DepSource::Registry { registry, index }
    };
    tbl.finish(stage, diag);
    Ok(Parsed {
        dep,
        default_features,
    })
}

/// `default-features`, also under its legacy spelling.
fn default_features(tbl: &Tbl<'_>) -> Result<Option<bool>, Error> {
    let current = tbl.bool("default-features")?;
    let legacy = tbl.bool("default_features")?;
    Ok(current.or(legacy))
}

/// Reports the legacy spelling of `default-features` in the entry `tbl` of
/// the dependency `name`.
fn default_features_spelling(
    name: &str,
    tbl: &Tbl<'_>,
    edition: Edition,
    diag: &mut Diag,
) -> Result<(), Error> {
    diag.underscore(
        Stage::Dependencies,
        edition,
        tbl,
        ("default_features", "default-features"),
        &format!("the `{name}` dependency"),
    )
}

/// `public`, which stable cargo reads and ignores.
fn public(name: &str, tbl: &Tbl<'_>, kind: DepKind, diag: &mut Diag) {
    if !tbl.contains("public") {
        return;
    }
    tbl.ignore("public");
    let kind = match kind {
        DepKind::Normal => {
            diag.warn(
                Stage::Dependencies,
                format!(
                    "ignoring `public` on dependency {name}, pass `-Zpublic-dependency` to \
                     enable support for it"
                ),
            );
            return;
        }
        DepKind::Dev => "dev-dependencies",
        DepKind::Build => "build-dependencies",
    };
    diag.warn(
        Stage::Dependencies,
        format!("'public' specifier can only be used on regular dependencies, not {kind}"),
    );
}

/// A dependency declared with `workspace = true`: the entry of the same name
/// in `[workspace.dependencies]`, with this package's additions.
fn inherited(
    name: &str,
    tbl: &Tbl<'_>,
    kind: DepKind,
    edition: Edition,
    ctx: &mut InheritCtx<'_>,
    diag: &mut Diag,
) -> Result<Parsed, Error> {
    if tbl.bool("workspace")? != Some(true) {
        return Err(tbl.err("workspace", "`workspace` cannot be false"));
    }
    let optional = tbl.bool("optional")?.unwrap_or(false);
    let features = tbl.strings("features")?.unwrap_or_default();
    // Under either spelling: as in cargo, only the workspace's is reported.
    let own_default = default_features(tbl)?;
    public(name, tbl, kind, diag);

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
        // The 2024 edition lets a package turn them off (cargo 1.99).
        (Some(false), _) if edition >= Edition::E2024 => parsed.default_features = Some(false),
        (Some(false), workspace @ (Some(true) | None)) => {
            let said = match workspace {
                Some(_) => "true",
                None => "not specified",
            };
            diag.warn(
                Stage::Dependencies,
                format!(
                    "`default-features` is ignored for {name}, since `default-features` was \
                     {said} for `workspace.dependencies.{name}`; overriding workspace \
                     `default-features` to false requires Rust 1.99+ and the 2024 edition"
                ),
            );
        }
        _ => {}
    }
    // Whether the workspace may use the old spelling goes by the edition of
    // the package that inherits it.
    if let Value::Table(table) = value {
        default_features_spelling(name, &section.sub(name, table), edition, diag)?;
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
