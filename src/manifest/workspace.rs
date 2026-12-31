//! Workspaces: finding the root manifest, its members, and what the root
//! alone decides (profiles, the resolver version, `[patch]`).

use super::package::{Edition, Inherit, InheritCtx, Package, absolute};
use super::profile::Profiles;
use super::table::{Diag, Tbl, string_array};
use super::{Error, Stage, Unsupported, Warning, dependency, glob, lints, normalize, read_table};
use std::path::{Path, PathBuf};
use toml::{Table, Value};

/// The version of the feature resolver a workspace asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Resolver {
    /// `"1"`: features are unified across all uses of a package.
    V1,
    /// `"2"`: build dependencies, dev dependencies and other platforms no
    /// longer add features to normal ones. The default from edition 2021.
    V2,
    /// `"3"`: as 2, and versions are picked with `rust-version` in mind. The
    /// default from edition 2024.
    V3,
}

/// One `[patch.<source>]` table: the packages that stand in for those of
/// a source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchTable {
    /// The source that is patched, as written: `crates-io`, the name of a
    /// registry, or the URL of a registry index or of a git repository.
    pub source: String,
    /// The replacements: each is looked for where its declaration says
    /// (a path, a git repository, another registry).
    pub deps: Vec<dependency::Dependency>,
}

/// Reads the tables under `[patch]`; a relative `path` is taken from
/// `base`.
fn patch_tables(tbl: &Tbl<'_>, base: &Path, diag: &mut Diag) -> Result<Vec<PatchTable>, Error> {
    let mut out = Vec::new();
    for (source, value) in tbl.entries() {
        let Value::Table(table) = value else {
            return Err(tbl.err(source, super::table::expected("a table", value)));
        };
        let section = tbl.sub(source, table);
        let mut deps = Vec::new();
        for (name, value) in section.entries() {
            deps.push(dependency::patch_entry(name, value, &section, base, diag)?);
        }
        out.push(PatchTable {
            source: source.to_string(),
            deps,
        });
    }
    Ok(out)
}

/// The `[patch]` table of a cargo configuration file: `patch` is the
/// table, `file` the file to name in errors, and a relative `path` is
/// taken from `base`. With the warnings cargo would print.
pub fn config_patches(
    file: &Path,
    patch: &Table,
    base: &Path,
) -> Result<(Vec<PatchTable>, Vec<Warning>), Error> {
    let mut diag = Diag::new(file);
    let tbl = Tbl::new(file, "patch", patch);
    let tables = patch_tables(&tbl, base, &mut diag)?;
    Ok((tables, diag.warnings))
}

/// The keys of `[workspace.package]`.
const INHERITABLE: [&str; 17] = [
    "authors",
    "badges",
    "categories",
    "description",
    "documentation",
    "edition",
    "exclude",
    "homepage",
    "include",
    "keywords",
    "license",
    "license-file",
    "publish",
    "readme",
    "repository",
    "rust-version",
    "version",
];

/// The warnings of one manifest; see [`Workspace::manifest_warnings`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestWarnings {
    /// The manifest, relative to the root directory of the workspace.
    pub file: PathBuf,
    /// The package; `None` for a root manifest without one.
    pub package: Option<String>,
    /// The warnings.
    pub messages: Vec<String>,
}

/// A workspace: a root manifest and the packages it covers. A package that
/// is in no workspace is a workspace of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// The directory of the root manifest.
    pub root_dir: PathBuf,
    /// The root manifest: the one with the `[workspace]` table, or the
    /// package's own.
    pub root_manifest: PathBuf,
    /// Every member, the root package (if any) first, then the `members` in
    /// order, each followed by the path dependencies that made it in.
    pub members: Vec<Package>,
    /// The index in `members` of the package of the root manifest; `None`
    /// for a virtual manifest.
    pub root_package: Option<usize>,
    /// The index in `members` of the package whose manifest the load
    /// started from; `None` when it started from a virtual manifest.
    pub current: Option<usize>,
    /// The indexes of the members a command applies to when started from
    /// the root with no package selection: `workspace.default-members`,
    /// else the root package, else every member.
    pub default_members: Vec<usize>,
    /// The feature resolver version.
    pub resolver: Resolver,
    /// The profiles of the root manifest.
    pub profiles: Profiles,
    /// The `[patch]` tables of the root manifest.
    pub patches: Vec<PatchTable>,
    /// Warnings about the workspace itself; see [`Workspace::warnings`].
    pub root_warnings: Vec<Warning>,
    /// Unsupported findings about the workspace itself; see
    /// [`Workspace::unsupported`].
    pub root_unsupported: Vec<Unsupported>,
}

/// The nearest `Cargo.toml`, from `dir` up.
pub fn find_manifest(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|dir| dir.join("Cargo.toml"))
        .find(|manifest| manifest.is_file())
}

/// The `package.workspace` key of a manifest: an explicit pointer to the
/// directory of the workspace root.
fn workspace_pointer(manifest: &Table, dir: &Path) -> Option<PathBuf> {
    let pointer = manifest.get("package")?.get("workspace")?.as_str()?;
    Some(normalize(&dir.join(pointer)).join("Cargo.toml"))
}

/// The `members` or `exclude` paths of a `[workspace]` table.
fn path_list(workspace: &Table, key: &str) -> Vec<String> {
    workspace
        .get(key)
        .and_then(|v| string_array(v).ok())
        .unwrap_or_default()
}

/// Whether the workspace at `root_dir` refuses the package at `manifest`:
/// it is under an `exclude` entry and not under a `members` one. As in
/// cargo, the entries are plain paths here, not glob patterns.
fn is_excluded(members: &[String], exclude: &[String], root_dir: &Path, manifest: &Path) -> bool {
    let covers = |paths: &[String]| {
        paths
            .iter()
            .any(|p| manifest.starts_with(normalize(&root_dir.join(p))))
    };
    covers(exclude) && !covers(members)
}

/// The root manifest of the workspace the package at `manifest` (absolute
/// and normalized) belongs to; `manifest` itself when it is in none.
///
/// This is cargo's search: the manifest is the root if it has a
/// `[workspace]` table; otherwise the root is where `package.workspace`
/// points, or the nearest parent directory whose manifest has a
/// `[workspace]` table that does not exclude the package. The walk does not
/// go above the cargo home nor out of a `target/package` directory. Whether
/// the root really lists the package is for the caller to check.
pub fn find_root(manifest: &Path) -> Result<PathBuf, Error> {
    let dir = manifest.parent().unwrap_or(manifest);
    let table = read_table(manifest)?;
    if table.contains_key("workspace") {
        return Ok(manifest.to_path_buf());
    }
    if let Some(root) = workspace_pointer(&table, dir) {
        return Ok(root);
    }
    let cargo_home = crate::config::cargo_home();
    let mut last: Option<&Path> = None;
    for curr in dir.ancestors().skip(1) {
        if curr.ends_with("target/package") || (last.is_some() && last == cargo_home.as_deref()) {
            break;
        }
        last = Some(curr);
        let candidate = curr.join("Cargo.toml");
        if !candidate.is_file() {
            continue;
        }
        let parent = read_table(&candidate)?;
        match parent.get("workspace").and_then(Value::as_table) {
            Some(workspace) => {
                let members = path_list(workspace, "members");
                let exclude = path_list(workspace, "exclude");
                if !is_excluded(&members, &exclude, curr, manifest) {
                    return Ok(candidate);
                }
            }
            None => {
                if let Some(root) = workspace_pointer(&parent, curr) {
                    return Ok(root);
                }
            }
        }
    }
    Ok(manifest.to_path_buf())
}

/// Collects the members of a workspace.
struct Loader<'a> {
    root_manifest: &'a Path,
    root_dir: &'a Path,
    inherit: &'a Inherit,
    /// `workspace.members` and `workspace.exclude` as written.
    members: Vec<String>,
    exclude: Vec<String>,
    /// Whether path dependencies become members: the root has a
    /// `[workspace]` table.
    follow_path_deps: bool,
    /// The manifests taken so far, in the order of `packages`.
    seen: Vec<PathBuf>,
    packages: Vec<Package>,
    /// Warnings about members that only the workspace can give.
    warnings: Vec<Warning>,
}

impl Loader<'_> {
    /// Takes the package at `manifest` as a member, then its path
    /// dependencies. `via` says what led here, for the error.
    fn add(&mut self, manifest: PathBuf, is_path_dep: bool, via: &str) -> Result<(), Error> {
        if self.seen.contains(&manifest) {
            return Ok(());
        }
        let is_root = manifest == self.root_manifest;
        if is_path_dep && !manifest.starts_with(self.root_dir) {
            // A path dependency outside the root directory is a member only
            // if it points back here.
            match find_root(&manifest) {
                Ok(root) if root == self.root_manifest => {}
                _ => return Ok(()),
            }
        }
        if is_excluded(&self.members, &self.exclude, self.root_dir, &manifest) {
            return Ok(());
        }
        let table = read_table(&manifest).map_err(|e| {
            Error::new(
                &e.file,
                None,
                format!(
                    "{} ({via} of the workspace at {})",
                    e.message,
                    self.root_manifest.display()
                ),
            )
        })?;
        if !is_root {
            if table.contains_key("workspace") {
                return Err(Error::new(
                    self.root_manifest,
                    Some("workspace".into()),
                    format!(
                        "multiple workspace roots found in the same workspace:\n  {}\n  {}",
                        manifest.display(),
                        self.root_manifest.display()
                    ),
                ));
            }
            let believed = find_root(&manifest)?;
            if believed != self.root_manifest {
                return Err(Error::new(
                    &manifest,
                    None,
                    format!(
                        "package is a member of the wrong workspace\nexpected: {}\nactual:   {}",
                        self.root_manifest.display(),
                        believed.display()
                    ),
                ));
            }
            for key in ["profile", "patch", "replace"] {
                if table.contains_key(key) {
                    let what = if key == "profile" { "profiles" } else { key };
                    self.warnings.push(Warning {
                        stage: Stage::Notice,
                        file: manifest.clone(),
                        message: format!(
                            "{what} for the non root package will be ignored, specify {what} at \
                             the workspace root:\npackage:   {}\nworkspace: {}",
                            manifest.display(),
                            self.root_manifest.display()
                        ),
                    });
                }
            }
        }
        let mut ctx = InheritCtx::known(&manifest, self.inherit);
        let package = Package::from_table(&manifest, &table, &mut ctx)?;
        if !is_root && package.resolver.is_some() {
            self.warnings.push(Warning {
                stage: Stage::Notice,
                file: manifest.clone(),
                message: format!(
                    "resolver for the non root package will be ignored, specify resolver at the \
                     workspace root:\npackage:   {}\nworkspace: {}",
                    manifest.display(),
                    self.root_manifest.display()
                ),
            });
        }
        let path_deps: Vec<(String, PathBuf)> = package
            .dependencies
            .iter()
            .filter_map(|d| Some((d.name.clone(), d.path()?.join("Cargo.toml"))))
            .collect();
        self.seen.push(manifest);
        self.packages.push(package);
        if self.follow_path_deps {
            for (name, dep_manifest) in path_deps {
                self.add(dep_manifest, true, &format!("path dependency `{name}`"))?;
            }
        }
        Ok(())
    }

    /// Takes the packages the patterns of `members` stand for.
    fn add_patterns(&mut self, patterns: &[String]) -> Result<(), Error> {
        for (manifest, pattern) in member_manifests(self.root_dir, patterns) {
            let via = match pattern {
                Some(pattern) => format!("member matching `{pattern}`"),
                None => "member".to_string(),
            };
            self.add(manifest, false, &via)?;
        }
        Ok(())
    }
}

/// The manifests a `members` or `default-members` list stands for, each
/// with the wildcard pattern that found it, if one did. A pattern matching
/// nothing is kept as a plain path (and fails later); of what a wildcard
/// matches, only directories count.
fn member_manifests(root_dir: &Path, patterns: &[String]) -> Vec<(PathBuf, Option<String>)> {
    let mut out = Vec::new();
    for pattern in patterns {
        let plain = normalize(&root_dir.join(pattern));
        let expanded = glob::expand(root_dir, pattern);
        if expanded.is_empty() {
            out.push((plain.join("Cargo.toml"), None));
            continue;
        }
        let used_glob = expanded.len() > 1 || normalize(&expanded[0]) != plain;
        for path in expanded {
            if path.is_dir() {
                let manifest = normalize(&path).join("Cargo.toml");
                out.push((manifest, used_glob.then(|| pattern.clone())));
            }
        }
    }
    out
}

impl Workspace {
    /// Loads the workspace a command run in `start` is about.
    ///
    /// The manifest is `manifest_path` (relative to `start`; it must name a
    /// `Cargo.toml`) or the nearest `Cargo.toml` from `start` up. Its
    /// workspace root is then found as cargo finds it, and every member is
    /// loaded with its inherited fields in place.
    pub fn load(start: &Path, manifest_path: Option<&Path>) -> Result<Workspace, Error> {
        let start = absolute(start);
        let manifest = match manifest_path {
            Some(path) => {
                let path = normalize(&start.join(path));
                if path.file_name() != Some(std::ffi::OsStr::new("Cargo.toml")) {
                    return Err(Error::new(
                        &path,
                        None,
                        "the manifest-path must be a path to a Cargo.toml file",
                    ));
                }
                if !path.is_file() {
                    return Err(Error::new(&path, None, "manifest path does not exist"));
                }
                path
            }
            None => find_manifest(&start).ok_or_else(|| {
                Error::new(
                    &start,
                    None,
                    "could not find `Cargo.toml` in this directory or any parent directory",
                )
            })?,
        };
        let root_manifest = find_root(&manifest)?;
        let root_dir = root_manifest
            .parent()
            .unwrap_or(&root_manifest)
            .to_path_buf();
        let table = read_table(&root_manifest)?;
        let inherit = Inherit::from_root(&root_manifest, &table)?;
        let mut diag = Diag::new(&root_manifest);
        let root = Tbl::new(&root_manifest, "", &table);
        let workspace = root.table("workspace")?;
        let is_virtual = !table.contains_key("package") && !table.contains_key("project");

        if is_virtual {
            for key in [
                "lib",
                "bin",
                "example",
                "test",
                "bench",
                "dependencies",
                "dev-dependencies",
                "dev_dependencies",
                "build-dependencies",
                "build_dependencies",
                "features",
                "target",
                "badges",
                "lints",
            ] {
                if root.contains(key) {
                    return Err(root.err(
                        key,
                        format!(
                            "this virtual manifest specifies a `{key}` section, which is not \
                             allowed"
                        ),
                    ));
                }
            }
            if workspace.is_none() {
                return Err(
                    root.err_here("manifest is missing either a `[package]` or a `[workspace]`")
                );
            }
        }

        let (members, exclude, default_members) = match &workspace {
            Some(ws) => (
                ws.strings("members")?.unwrap_or_default(),
                ws.strings("exclude")?.unwrap_or_default(),
                ws.strings("default-members")?,
            ),
            None => (Vec::new(), Vec::new(), None),
        };
        let mut loader = Loader {
            root_manifest: &root_manifest,
            root_dir: &root_dir,
            inherit: &inherit,
            members: members.clone(),
            exclude,
            follow_path_deps: workspace.is_some(),
            seen: Vec::new(),
            packages: Vec::new(),
            warnings: Vec::new(),
        };
        if !is_virtual {
            loader.add(root_manifest.clone(), false, "root")?;
        }
        loader.add_patterns(&members)?;
        let Loader {
            seen,
            packages,
            warnings,
            ..
        } = loader;
        diag.warnings.extend(warnings);

        let index_of = |manifest: &Path| seen.iter().position(|m| m == manifest);
        let root_package = index_of(&root_manifest);
        let current = index_of(&manifest);
        if current.is_none() && manifest != root_manifest {
            return Err(Error::new(
                &manifest,
                None,
                format!(
                    "current package believes it's in a workspace when it's not:\ncurrent:   \
                     {}\nworkspace: {}\n\nthis may be fixable by adding `{}` to the \
                     `workspace.members` array of the manifest located at: {}\nAlternatively, to \
                     keep it out of the workspace, add the package to the `workspace.exclude` \
                     array, or add an empty `[workspace]` table to the package's manifest.",
                    manifest.display(),
                    root_manifest.display(),
                    super::relative_to(manifest.parent().unwrap_or(&manifest), &root_dir).display(),
                    root_manifest.display()
                ),
            ));
        }
        for (i, package) in packages.iter().enumerate() {
            if let Some(other) = packages[..i].iter().find(|p| p.name == package.name) {
                return Err(Error::new(
                    &root_manifest,
                    Some("workspace.members".into()),
                    format!(
                        "two packages named `{}` in this workspace:\n- {}\n- {}",
                        package.name,
                        other.manifest_path.display(),
                        package.manifest_path.display()
                    ),
                ));
            }
        }

        let default_members = match default_members {
            Some(patterns) => {
                let mut indexes = Vec::new();
                for (manifest, _) in member_manifests(&root_dir, &patterns) {
                    let Some(index) = index_of(&manifest) else {
                        return Err(Error::new(
                            &root_manifest,
                            Some("workspace.default-members".into()),
                            format!(
                                "package `{}` is listed in default-members but is not a member \
                                 of the workspace",
                                manifest.parent().unwrap_or(&manifest).display()
                            ),
                        ));
                    };
                    if !indexes.contains(&index) {
                        indexes.push(index);
                    }
                }
                indexes
            }
            None => match root_package {
                Some(index) => vec![index],
                None => (0..packages.len()).collect(),
            },
        };

        let resolver = resolver(
            &root,
            workspace.as_ref(),
            root_package.map(|i| &packages[i]),
            &packages,
            &mut diag,
        )?;
        let profiles = match root.table("profile")? {
            Some(tbl) => Profiles::parse(&tbl, &mut diag)?,
            None => Profiles::default(),
        };
        let patches = match root.table("patch")? {
            Some(tbl) => patch_tables(&tbl, &root_dir, &mut diag)?,
            None => Vec::new(),
        };
        if let Some(tbl) = root.table("replace")?
            && !tbl.is_empty()
        {
            diag.unsupported("replace", "`[replace]` sections");
        }
        if let Some(ws) = &workspace {
            if let Some(deps) = ws.table("dependencies")? {
                dependency::check_workspace_table(&deps, &root_dir, &mut diag)?;
            }
            if let Some(tbl) = ws.table("lints")? {
                lints::parse(&tbl, Stage::WorkspaceLints, &mut diag)?;
            }
            ws.ignore("metadata");
            if let Some(package) = ws.table("package")? {
                for key in INHERITABLE {
                    package.ignore(key);
                }
                package.finish(Stage::Keys, &mut diag);
            }
            ws.finish(Stage::Keys, &mut diag);
        }
        if is_virtual {
            if let Some(features) = root.get("cargo-features") {
                let names = string_array(features).map_err(|m| root.err("cargo-features", m))?;
                for name in names {
                    diag.unsupported("cargo-features", format!("unstable features (`{name}`)"));
                }
            }
            root.ignore("hints");
            root.finish(Stage::Keys, &mut diag);
        }

        Ok(Workspace {
            root_dir,
            root_manifest,
            members: packages,
            root_package,
            current,
            default_members,
            resolver,
            profiles,
            patches,
            root_warnings: Diag::sorted(diag.warnings),
            root_unsupported: diag.unsupported,
        })
    }

    /// Whether the root manifest has no package of its own.
    pub fn is_virtual(&self) -> bool {
        self.root_package.is_none()
    }

    /// The member whose manifest is `manifest_path` (absolute, normalized).
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn member_at(&self, manifest_path: &Path) -> Option<&Package> {
        self.members
            .iter()
            .find(|p| p.manifest_path == manifest_path)
    }

    /// The member named `name`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn member(&self, name: &str) -> Option<&Package> {
        self.members.iter().find(|p| p.name == name)
    }

    /// The packages a command applies to when no package is selected: the
    /// one the load started from, or the default members when it started
    /// from the root manifest.
    pub fn default_packages(&self) -> Vec<&Package> {
        match self.current {
            Some(index) if Some(index) != self.root_package => vec![&self.members[index]],
            _ => self
                .default_members
                .iter()
                .map(|&i| &self.members[i])
                .collect(),
        }
    }

    /// Every warning: the workspace's own, then each member's.
    #[cfg(test)]
    pub fn warnings(&self) -> Vec<&Warning> {
        self.root_warnings
            .iter()
            .chain(self.members.iter().flat_map(|p| &p.warnings))
            .collect()
    }

    fn of_stage(&self, stage: Stage) -> impl Iterator<Item = &str> {
        self.root_warnings
            .iter()
            .filter(move |warning| warning.stage == stage)
            .map(|warning| warning.message.as_str())
    }

    /// What to warn about for any command that loads the workspace: a
    /// `[profile]` that is not in the root manifest, the resolver version.
    pub fn notices(&self) -> impl Iterator<Item = &str> {
        self.of_stage(Stage::Notice)
    }

    /// What to warn about when the graph is resolved: the fields of the
    /// `[patch]` entries that mean nothing.
    pub fn patch_warnings(&self) -> impl Iterator<Item = &str> {
        self.of_stage(Stage::Patch)
    }

    /// What to warn about before a build: what each manifest says that
    /// means nothing or is deprecated. The workspace's own warnings are
    /// with those of the root package, or first when there is none; the
    /// others follow in the order of the members (cargo's order is that of
    /// a hash table).
    pub fn manifest_warnings(&self) -> Vec<ManifestWarnings> {
        let own = self
            .root_warnings
            .iter()
            .filter(|w| !matches!(w.stage, Stage::Notice | Stage::Patch));
        let mut out = Vec::new();
        let mut add = |package: Option<&str>, warnings: Vec<Warning>| {
            let Some(first) = warnings.first() else {
                return;
            };
            out.push(ManifestWarnings {
                file: super::relative_to(&first.file, &self.root_dir),
                messages: Diag::sorted(warnings)
                    .into_iter()
                    .map(|warning| warning.message)
                    .collect(),
                package: package.map(str::to_string),
            });
        };
        if self.is_virtual() {
            add(None, own.clone().cloned().collect());
        }
        for (i, package) in self.members.iter().enumerate() {
            let mut warnings = Vec::new();
            if self.root_package == Some(i) {
                warnings.extend(own.clone().cloned());
            }
            warnings.extend(package.warnings.iter().cloned());
            add(Some(&package.name), warnings);
        }
        out
    }

    /// Everything the workspace and its members ask for that is not
    /// supported yet. A build must fail when this is not empty.
    pub fn unsupported(&self) -> Vec<&Unsupported> {
        self.root_unsupported
            .iter()
            .chain(self.members.iter().flat_map(|p| &p.unsupported))
            .collect()
    }
}

/// The resolver version: `package.resolver` or `workspace.resolver` of the
/// root manifest, else what the root package's edition implies.
fn resolver(
    root: &Tbl<'_>,
    workspace: Option<&Tbl<'_>>,
    root_package: Option<&Package>,
    members: &[Package],
    diag: &mut Diag,
) -> Result<Resolver, Error> {
    let parse = |text: &str, key: String| match text {
        "1" => Ok(Resolver::V1),
        "2" => Ok(Resolver::V2),
        "3" => Ok(Resolver::V3),
        other => Err(Error::new(
            root.file(),
            Some(key),
            format!(
                "`resolver` setting `{other}` is not valid, valid options are \"1\", \"2\" or \"3\""
            ),
        )),
    };
    let from_workspace = match workspace {
        Some(ws) => ws.str("resolver")?,
        None => None,
    };
    let from_package = root_package.and_then(|p| p.resolver.as_deref());
    if let Some(text) = from_package {
        if from_workspace.is_some() {
            return Err(root.err_here(
                "cannot specify `resolver` field in both `[workspace]` and `[package]`",
            ));
        }
        return parse(text, "package.resolver".into());
    }
    if let Some(text) = from_workspace {
        return parse(text, "workspace.resolver".into());
    }
    let by_edition = |edition: Edition| match edition {
        Edition::E2015 | Edition::E2018 => Resolver::V1,
        Edition::E2021 => Resolver::V2,
        Edition::E2024 => Resolver::V3,
    };
    match root_package {
        Some(package) => Ok(by_edition(package.edition)),
        None => {
            // A virtual workspace has no edition to go by.
            if let Some(newest) = members.iter().map(|p| p.edition).max()
                && by_edition(newest) != Resolver::V1
            {
                let edition = newest.as_str();
                let implied = if by_edition(newest) == Resolver::V2 {
                    2
                } else {
                    3
                };
                diag.warn(
                    Stage::Notice,
                    format!(
                        "virtual workspace defaulting to `resolver = \"1\"` despite one or more \
                         workspace members being on edition {edition} which implies `resolver = \
                         \"{implied}\"`\n  |\n  = note: to keep the current resolver, specify \
                         `workspace.resolver = \"1\"` in the workspace root's manifest\n  = note: \
                         to use the edition {edition} resolver, specify `workspace.resolver = \
                         \"{implied}\"` in the workspace root's manifest\n  = note: for more \
                         details see https://doc.rust-lang.org/cargo/reference/resolver.html\
                         #resolver-versions"
                    ),
                );
            }
            Ok(Resolver::V1)
        }
    }
}
