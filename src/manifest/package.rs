//! The `[package]` table and everything hanging off one package manifest.

use super::dependency::{self, Dependency};
use super::features::{self, FeatureValue};
use super::lints::{self, Lints};
use super::table::{Diag, Tbl, expected, string_array};
use super::targets::{self, Target, TargetKind};
use super::workspace::find_root;
use super::{Error, Stage, Unsupported, Warning, normalize, read_table, relative_to};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use toml::{Table, Value};

/// A Rust edition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Edition {
    /// 2015, the default when a manifest names none.
    E2015,
    /// 2018.
    E2018,
    /// 2021.
    E2021,
    /// 2024.
    E2024,
}

impl Edition {
    /// Parses `2015`, `2018`, `2021` or `2024`.
    pub fn parse(text: &str) -> Option<Edition> {
        match text {
            "2015" => Some(Edition::E2015),
            "2018" => Some(Edition::E2018),
            "2021" => Some(Edition::E2021),
            "2024" => Some(Edition::E2024),
            _ => None,
        }
    }

    /// The edition as `--edition` wants it.
    pub fn as_str(self) -> &'static str {
        match self {
            Edition::E2015 => "2015",
            Edition::E2018 => "2018",
            Edition::E2021 => "2021",
            Edition::E2024 => "2024",
        }
    }
}

/// `package.publish`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Publish {
    /// Absent or `true`: any registry.
    Anywhere,
    /// `false` or `[]`: never.
    Never,
    /// Only to these registries.
    Registries(Vec<String>),
}

/// The inheritable tables of a workspace root manifest.
pub(super) struct Inherit {
    pub root_manifest: PathBuf,
    pub root_dir: PathBuf,
    /// `[workspace.package]`.
    pub package: Table,
    /// `[workspace.dependencies]`.
    pub dependencies: Table,
    /// `[workspace.lints]`.
    pub lints: Option<Table>,
}

impl Inherit {
    /// Reads the inheritable tables of the root manifest `table`.
    pub fn from_root(root_manifest: &Path, table: &Table) -> Result<Inherit, Error> {
        let empty = Table::new();
        let workspace = match table.get("workspace") {
            Some(Value::Table(workspace)) => workspace,
            Some(other) => {
                return Err(Error::new(
                    root_manifest,
                    Some("workspace".into()),
                    expected("a table", other),
                ));
            }
            None => &empty,
        };
        let sub = |key: &str| match workspace.get(key) {
            Some(Value::Table(table)) => Ok(Some(table.clone())),
            Some(other) => Err(Error::new(
                root_manifest,
                Some(format!("workspace.{key}")),
                expected("a table", other),
            )),
            None => Ok(None),
        };
        Ok(Inherit {
            root_manifest: root_manifest.to_path_buf(),
            root_dir: root_manifest
                .parent()
                .unwrap_or(root_manifest)
                .to_path_buf(),
            package: sub("package")?.unwrap_or_default(),
            dependencies: sub("dependencies")?.unwrap_or_default(),
            lints: sub("lints")?,
        })
    }
}

/// Where a manifest inherits from: a workspace root that is already known,
/// or one to look for the first time something is inherited.
pub(super) struct InheritCtx<'a> {
    manifest: &'a Path,
    known: Option<&'a Inherit>,
    found: Option<Inherit>,
}

impl<'a> InheritCtx<'a> {
    /// Inherit from the workspace root `inherit`.
    pub fn known(manifest: &'a Path, inherit: &'a Inherit) -> InheritCtx<'a> {
        InheritCtx {
            manifest,
            known: Some(inherit),
            found: None,
        }
    }

    /// Look for the workspace root of `manifest` when needed.
    pub fn discover(manifest: &'a Path) -> InheritCtx<'a> {
        InheritCtx {
            manifest,
            known: None,
            found: None,
        }
    }

    /// The workspace tables, or why there are none.
    pub fn get(&mut self) -> Result<&Inherit, String> {
        if let Some(known) = self.known {
            return Ok(known);
        }
        if self.found.is_none() {
            let root = find_root(self.manifest).map_err(|e| e.to_string())?;
            let table = read_table(&root).map_err(|e| e.to_string())?;
            if !table.contains_key("workspace") {
                return Err("failed to find a workspace root".to_string());
            }
            self.found = Some(Inherit::from_root(&root, &table).map_err(|e| e.to_string())?);
        }
        Ok(self.found.as_ref().expect("just set"))
    }
}

/// A `[package]` value, its own or the workspace's.
struct Field {
    value: Value,
    /// The file and key the value was read from.
    file: PathBuf,
    key: String,
    /// The workspace root directory, when the value is inherited.
    inherited_from: Option<PathBuf>,
}

impl Field {
    fn err(&self, message: impl Into<String>) -> Error {
        Error::new(&self.file, Some(self.key.clone()), message)
    }

    fn string(&self) -> Result<String, Error> {
        match &self.value {
            Value::String(s) => Ok(s.clone()),
            other => Err(self.err(expected("a string", other))),
        }
    }

    fn strings(&self) -> Result<Vec<String>, Error> {
        string_array(&self.value).map_err(|message| self.err(message))
    }
}

/// The value of the inheritable key `key` of `[package]`: `{ workspace =
/// true }` is replaced by the value in `[workspace.package]`.
fn field(pkg: &Tbl<'_>, key: &str, ctx: &mut InheritCtx<'_>) -> Result<Option<Field>, Error> {
    let Some(value) = pkg.get(key) else {
        return Ok(None);
    };
    let own = |value: &Value| Field {
        value: value.clone(),
        file: pkg.file().to_path_buf(),
        key: pkg.key(key),
        inherited_from: None,
    };
    let Value::Table(table) = value else {
        return Ok(Some(own(value)));
    };
    match table.get("workspace") {
        Some(Value::Boolean(true)) => {}
        Some(Value::Boolean(false)) => {
            return Err(pkg.err(key, "`workspace` cannot be false"));
        }
        _ => return Ok(Some(own(value))),
    }
    let what = format!(
        "error inheriting `{key}` from workspace root manifest's `workspace.package.{key}`"
    );
    let inherit = ctx
        .get()
        .map_err(|message| pkg.err(key, format!("{what}: {message}")))?;
    let Some(value) = inherit.package.get(key) else {
        return Err(pkg.err(
            key,
            format!(
                "{what}: `workspace.package.{key}` was not defined in {}",
                inherit.root_manifest.display()
            ),
        ));
    };
    Ok(Some(Field {
        value: value.clone(),
        file: inherit.root_manifest.clone(),
        key: format!("workspace.package.{key}"),
        inherited_from: Some(inherit.root_dir.clone()),
    }))
}

/// Whether `text` has the shape of a semantic version: `1.2.3`, with
/// optional `-pre.release` and `+build` parts.
fn looks_like_version(text: &str) -> bool {
    let core = text.split_once('+').map_or(text, |(core, _)| core);
    let core = core.split_once('-').map_or(core, |(core, _)| core);
    let mut parts = 0;
    for part in core.split('.') {
        parts += 1;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    parts == 3
}

/// Whether `text` has the shape of a `rust-version`: one to three numbers.
fn looks_like_rust_version(text: &str) -> bool {
    let mut parts = 0;
    for part in text.split('.') {
        parts += 1;
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    parts <= 3
}

/// What cargo says a package without an `edition` could use instead:
/// the newest edition its `rust-version` has. `None` when that is 2015.
pub(super) fn unspecified_edition(rust_version: Option<&str>) -> Option<String> {
    const LATEST: &str = "the latest is `2024`";
    let Some(rust_version) = rust_version else {
        return Some(LATEST.to_string());
    };
    let mut parts = rust_version.split('.').map(|n| n.parse().unwrap_or(0u64));
    let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    let compatible = if version >= (1, 85) {
        return Some(LATEST.to_string());
    } else if version >= (1, 56) {
        "2021"
    } else if version >= (1, 31) {
        "2018"
    } else {
        return None;
    };
    Some(format!("{compatible} is compatible with `rust-version`"))
}

fn check_package_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("package name cannot be empty".into());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or('_');
    if first.is_ascii_digit() {
        return Err(format!(
            "invalid character `{first}` in package name: `{name}`, the name cannot start with a \
             digit"
        ));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(format!(
            "invalid character `{bad}` in package name: `{name}`, characters must be Unicode XID \
             characters or `-` (numbers, `-`, `_`, or most letters)"
        ));
    }
    Ok(())
}

/// One package: a manifest with a `[package]` table, fully read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The absolute, normalized path of its `Cargo.toml`.
    pub manifest_path: PathBuf,
    /// The directory of the manifest.
    pub dir: PathBuf,
    /// `package.name`.
    pub name: String,
    /// `package.version`, `0.0.0` when absent. Checked for shape only.
    pub version: String,
    /// `package.edition`, 2015 when absent.
    pub edition: Edition,
    /// `package.rust-version`.
    pub rust_version: Option<String>,
    /// `package.authors`.
    pub authors: Vec<String>,
    /// `package.description`.
    pub description: Option<String>,
    /// `package.homepage`.
    pub homepage: Option<String>,
    /// `package.documentation`.
    pub documentation: Option<String>,
    /// `package.repository`.
    pub repository: Option<String>,
    /// `package.license`.
    pub license: Option<String>,
    /// `package.license-file`, relative to [`Package::dir`].
    pub license_file: Option<String>,
    /// The readme file relative to [`Package::dir`]: `package.readme`, or
    /// the first of `README.md`, `README.txt` and `README` that exists.
    pub readme: Option<String>,
    /// `package.links`: the native library the build script links.
    pub links: Option<String>,
    /// `package.default-run`: the binary `ship run` picks.
    pub default_run: Option<String>,
    /// `package.publish`.
    pub publish: Publish,
    /// `package.resolver`, unparsed; only the workspace root's counts (see
    /// [`Workspace::resolver`](super::Workspace)).
    pub resolver: Option<String>,
    /// Every target: the library first, then binaries, examples, tests,
    /// benchmarks and the build script.
    pub targets: Vec<Target>,
    /// Every dependency, of all kinds and platforms.
    pub dependencies: Vec<Dependency>,
    /// The features: the `[features]` table plus the implicit feature of
    /// each optional dependency no feature names with `dep:`.
    pub features: BTreeMap<String, Vec<FeatureValue>>,
    /// The `[lints]` of the package, the workspace's with
    /// `lints.workspace = true`.
    pub lints: Lints,
    /// What cargo would warn about in this manifest.
    pub warnings: Vec<Warning>,
    /// What this manifest asks for that is not supported yet.
    pub unsupported: Vec<Unsupported>,
}

impl Package {
    /// Reads the package manifest at `manifest_path` (a `Cargo.toml`, given
    /// absolute or relative to the current directory).
    ///
    /// This is for a package loaded on its own: a path dependency outside
    /// the workspace or an unpacked registry crate. Targets are discovered
    /// on disk the same way in both cases. When the manifest inherits from a
    /// workspace (`field.workspace = true`), the workspace root is looked
    /// for as cargo does; it is not looked for otherwise.
    pub fn load(manifest_path: &Path) -> Result<Package, Error> {
        let manifest_path = absolute(manifest_path);
        let table = read_table(&manifest_path)?;
        let mut ctx = InheritCtx::discover(&manifest_path);
        Package::from_table(&manifest_path, &table, &mut ctx)
    }

    /// Builds the package of the parsed manifest `table`.
    pub(super) fn from_table(
        manifest_path: &Path,
        table: &Table,
        ctx: &mut InheritCtx<'_>,
    ) -> Result<Package, Error> {
        let dir = manifest_path.parent().unwrap_or(manifest_path);
        let mut diag = Diag::new(manifest_path);
        let root = Tbl::new(manifest_path, "", table);

        let pkg = match (root.table("package")?, root.table("project")?) {
            (Some(pkg), _) | (None, Some(pkg)) => pkg,
            (None, None) if root.contains("workspace") => {
                return Err(root.err_here(
                    "this is a virtual manifest: it has a `[workspace]` but no `[package]`",
                ));
            }
            (None, None) => {
                return Err(
                    root.err_here("manifest is missing either a `[package]` or a `[workspace]`")
                );
            }
        };

        let Some(name) = pkg.string("name")? else {
            return Err(pkg.err("name", "missing field `name`"));
        };
        check_package_name(&name).map_err(|message| pkg.err("name", message))?;

        let version = match field(&pkg, "version", ctx)? {
            Some(f) => {
                let version = f.string()?;
                if !looks_like_version(&version) {
                    return Err(f.err(format!(
                        "`{version}` is not a version: expected MAJOR.MINOR.PATCH"
                    )));
                }
                version
            }
            None => "0.0.0".to_string(),
        };
        let declared_edition = match field(&pkg, "edition", ctx)? {
            Some(f) => {
                let text = f.string()?;
                Some(Edition::parse(&text).ok_or_else(|| {
                    f.err(format!(
                        "unknown edition `{text}`, expected one of 2015, 2018, 2021, 2024"
                    ))
                })?)
            }
            None => None,
        };
        let edition = declared_edition.unwrap_or(Edition::E2015);
        let rust_version = match field(&pkg, "rust-version", ctx)? {
            Some(f) => {
                let text = f.string()?;
                if !looks_like_rust_version(&text) {
                    return Err(f.err(format!(
                        "`{text}` is not a Rust version: expected up to three numbers, as in \
                         `1.85`"
                    )));
                }
                Some(text)
            }
            None => None,
        };
        if declared_edition.is_none()
            && let Some(why) = unspecified_edition(rust_version.as_deref())
        {
            diag.warn(
                Stage::Package,
                format!("`package.edition` is unspecified, defaulting to `2015` while {why}"),
            );
        }
        if root.contains("project") {
            if edition >= Edition::E2024 {
                return Err(root.err_here(
                    "`[project]` is not supported as of the 2024 Edition, please use `[package]`",
                ));
            }
            diag.warn(
                Stage::Package,
                "`[project]` is deprecated in favor of `[package]`",
            );
        }
        let text = |key: &str, ctx: &mut InheritCtx<'_>| -> Result<Option<String>, Error> {
            field(&pkg, key, ctx)?.map(|f| f.string()).transpose()
        };
        let authors = match field(&pkg, "authors", ctx)? {
            Some(f) => f.strings()?,
            None => Vec::new(),
        };
        let description = text("description", ctx)?;
        let homepage = text("homepage", ctx)?;
        let documentation = text("documentation", ctx)?;
        let repository = text("repository", ctx)?;
        let license = text("license", ctx)?;
        // A path inherited from the workspace is relative to its root.
        let from_package = |f: &Field, path: &str| match &f.inherited_from {
            Some(root_dir) => {
                let rel = relative_to(&normalize(&root_dir.join(path)), dir);
                rel.to_string_lossy().into_owned()
            }
            None => path.to_string(),
        };
        let license_file = match field(&pkg, "license-file", ctx)? {
            Some(f) => Some(from_package(&f, &f.string()?)),
            None => None,
        };
        let default_readme = || {
            ["README.md", "README.txt", "README"]
                .into_iter()
                .find(|name| dir.join(name).is_file())
                .map(str::to_string)
        };
        let readme = match field(&pkg, "readme", ctx)? {
            None => default_readme(),
            Some(f) => match &f.value {
                Value::Boolean(false) => None,
                Value::Boolean(true) => Some(from_package(&f, "README.md")),
                Value::String(path) => Some(from_package(&f, path)),
                other => return Err(f.err(expected("a path or a boolean", other))),
            },
        };
        let publish = match field(&pkg, "publish", ctx)? {
            None => Publish::Anywhere,
            Some(f) => match &f.value {
                Value::Boolean(true) => Publish::Anywhere,
                Value::Boolean(false) => Publish::Never,
                Value::Array(_) => {
                    let registries = f.strings()?;
                    if registries.is_empty() {
                        Publish::Never
                    } else {
                        Publish::Registries(registries)
                    }
                }
                other => return Err(f.err(expected("a boolean or an array of strings", other))),
            },
        };
        // Inheritable, but of no use to a build.
        for key in ["keywords", "categories", "exclude", "include"] {
            field(&pkg, key, ctx)?;
        }
        let links = pkg.string("links")?;
        let default_run = pkg.string("default-run")?;
        let resolver = pkg.string("resolver")?;
        for key in ["metadata", "workspace", "im-a-teapot"] {
            pkg.ignore(key);
        }
        for (key, what) in [
            ("metabuild", "metabuild packages"),
            ("default-target", "per-package targets"),
            ("forced-target", "per-package targets"),
        ] {
            if pkg.contains(key) {
                pkg.ignore(key);
                diag.unsupported(pkg.key(key), what);
            }
        }

        let of = dependency::Of {
            dir,
            name: &name,
            edition,
        };
        let dependencies = dependency::collect(&root, &of, ctx, &mut diag)?;
        let features_tbl = root.table("features")?;
        let features = features::build(features_tbl.as_ref(), &dependencies)?;

        let cx = targets::Context {
            dir,
            package_name: &name,
            edition,
        };
        let targets = targets::collect(&root, &pkg, &cx, &mut diag)?;
        if let Some(links) = &links
            && !targets.iter().any(|t| t.kind == TargetKind::CustomBuild)
        {
            return Err(pkg.err(
                "links",
                format!(
                    "package specifies that it links to `{links}` but does not have a custom \
                     build script"
                ),
            ));
        }
        if let Some(run) = &default_run
            && !targets
                .iter()
                .any(|t| t.kind == TargetKind::Bin && t.name == *run)
        {
            return Err(pkg.err(
                "default-run",
                format!("default-run target `{run}` not found"),
            ));
        }

        let lints = package_lints(&root, ctx, &mut diag)?;

        if let Some(features) = root.get("cargo-features") {
            let names = string_array(features).map_err(|m| root.err("cargo-features", m))?;
            for name in names {
                diag.unsupported("cargo-features", format!("unstable features (`{name}`)"));
            }
        }
        // Read by the workspace, and only in its root manifest (`workspace`,
        // `profile`, `patch`, `replace`), or of no use to a build.
        for key in [
            "workspace",
            "profile",
            "patch",
            "replace",
            "badges",
            "hints",
        ] {
            root.ignore(key);
        }
        // `{ workspace = true }` has room for nothing else.
        for (key, value) in pkg.entries_unread() {
            let Value::Table(table) = value else { continue };
            if table.get("workspace") == Some(&Value::Boolean(true)) {
                let tbl = pkg.sub(key, table);
                tbl.ignore("workspace");
                tbl.finish(Stage::Keys, &mut diag);
            }
        }
        pkg.finish(Stage::Keys, &mut diag);
        root.finish(Stage::Keys, &mut diag);

        Ok(Package {
            manifest_path: manifest_path.to_path_buf(),
            dir: dir.to_path_buf(),
            name,
            version,
            edition,
            rust_version,
            authors,
            description,
            homepage,
            documentation,
            repository,
            license,
            license_file,
            readme,
            links,
            default_run,
            publish,
            resolver,
            targets,
            dependencies,
            features,
            lints,
            warnings: Diag::sorted(diag.warnings),
            unsupported: diag.unsupported,
        })
    }

    /// The library target, if the package has one.
    pub fn lib(&self) -> Option<&Target> {
        self.targets.iter().find(|t| t.kind == TargetKind::Lib)
    }

    /// The build script, if the package has one.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn build_script(&self) -> Option<&Target> {
        self.targets
            .iter()
            .find(|t| t.kind == TargetKind::CustomBuild)
    }

    /// The targets of one kind.
    pub fn targets_of(&self, kind: TargetKind) -> impl Iterator<Item = &Target> {
        self.targets.iter().filter(move |t| t.kind == kind)
    }

    /// Whether the library is a procedural macro.
    pub fn is_proc_macro(&self) -> bool {
        self.lib().is_some_and(|lib| lib.proc_macro)
    }
}

/// `[lints]`: its own tables, or the workspace's with `workspace = true`.
fn package_lints(
    root: &Tbl<'_>,
    ctx: &mut InheritCtx<'_>,
    diag: &mut Diag,
) -> Result<Lints, Error> {
    let Some(tbl) = root.table("lints")? else {
        return Ok(Lints::default());
    };
    if !tbl.contains("workspace") {
        return lints::parse(&tbl, Stage::Lints, diag);
    }
    if tbl.bool("workspace")? != Some(true) {
        return Err(tbl.err("workspace", "`workspace` cannot be false"));
    }
    if tbl.entries().count() > 1 {
        return Err(tbl.err_here(
            "cannot override `workspace.lints` in `lints`, either remove the overrides or \
             `lints.workspace = true` and manually specify the lints",
        ));
    }
    let what = "error inheriting `lints` from workspace root manifest's `workspace.lints`";
    let inherit = ctx
        .get()
        .map_err(|message| tbl.err_here(format!("{what}: {message}")))?;
    let Some(table) = &inherit.lints else {
        return Err(tbl.err_here(format!(
            "{what}: `workspace.lints` was not defined in {}",
            inherit.root_manifest.display()
        )));
    };
    let ws = Tbl::new(&inherit.root_manifest, "workspace.lints", table);
    lints::parse(&ws, Stage::Lints, diag)
}

/// `path` made absolute against the current directory, and normalized.
pub(super) fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return normalize(path);
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    normalize(&cwd.join(path))
}
