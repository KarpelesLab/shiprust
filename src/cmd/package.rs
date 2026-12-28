//! `ship package`: assembles a package into the `.crate` file a registry
//! takes, and builds it from that file to check that it is complete.
//!
//! The file is what cargo makes of the same sources, entry for entry:
//!
//! - the files of [`files`] (git's, or the directory's; `include` and
//!   `exclude` applied), each with mode `0644` or `0755`;
//! - `Cargo.toml` rewritten ([`manifest`]) and the original as
//!   `Cargo.toml.orig`;
//! - `Cargo.lock`, resolved for the package alone: the versions of the
//!   workspace's lock file where they still fit;
//! - `.cargo_vcs_info.json` in a git repository: the commit, the path of
//!   the package in the repository, and `"dirty": true` for
//!   `--allow-dirty` over uncommitted changes;
//! - a readme or a license file from outside the package directory (the
//!   workspace's), copied to the root.
//!
//! The entries are sorted by path, in the tar layout of [`tarball`]. The
//! file is written to `<target dir>/package/<name>-<version>.crate`, where
//! the target directory is the workspace's (`ship`'s own unless
//! configured).
//!
//! Without `--allow-dirty`, a file of the package that is not as git's
//! last commit has it is cargo's error; so are the workspace's manifest
//! when the package inherits from it, and a readme or a license file
//! outside the package. (cargo misses those last ones when it is not run
//! from a directory above them; `ship` does not.)
//!
//! # Verification
//!
//! Unless `--no-verify`, the file is unpacked (with the reader registry
//! crates are unpacked with) into `<target dir>/package/<name>-<version>`
//! and built there by `ship`'s engine as `ship build` would, with the
//! features, `--target`, `-j` and `--keep-going` given.
//!
//! # Several packages
//!
//! With `--workspace` or several `-p`, the packages are assembled in the
//! order of their dependencies. One that depends on another of them
//! (`path` and `version`) is resolved as if that one were published
//! already: its lock file names the registry and the checksum of the file
//! just made. It is verified against the unpacked copy of that file.
//!
//! # What differs from cargo
//!
//! - `--message-format` (unstable in cargo) does not exist.
//! - The compressed bytes are those of another gzip encoder: the archive
//!   inside is identical, the `.crate` file and so its checksum are not.
//! - cargo checks that the build did not change the unpacked sources;
//!   `ship` does not.
//! - See [`files`] for what is not read of git's ignore rules.

pub(super) mod files;
pub(super) mod manifest;
pub(super) mod tarball;

use super::compile::{self, Lower};
use super::{Failure, Outcome, Session, select};
use crate::build::{self, Intent};
use crate::cli::{BuildArgs, PackageArgs};
use crate::install::download::hex;
use crate::install::unpack;
use crate::json::Value as Json;
use crate::lock::{PackageId, SourceId};
use crate::manifest::{DepKind, DepSource, Package, Workspace};
use crate::registry::auth::{self, Target};
use crate::registry::{self, Progress, Registry, api};
use crate::resolve::{self, ResolveError, ResolveOptions, RustVersionPolicy, Source, Summary};
use manifest::{Item, Normalized, PublishedDep};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tarball::Entry;
use toml::{Table, Value};

/// A package assembled into a `.crate` file.
pub struct Assembled {
    /// The package, as its manifest in the workspace has it.
    pub package: Package,
    /// Its manifest as the archive has it.
    pub normalized: Normalized,
    /// The `.crate` file.
    pub path: PathBuf,
    /// The bytes of that file.
    pub bytes: Vec<u8>,
    /// Their SHA-256, in hexadecimal.
    pub checksum: String,
    /// The readme of the archive: its path there, and its text.
    pub readme: Option<(String, String)>,
    /// Where the archive is unpacked to be verified.
    pub stage: PathBuf,
}

impl Assembled {
    /// `<name> v<version> (<directory>)`, as the status lines show it.
    pub fn shown(&self) -> String {
        shown(&self.package)
    }

    /// The index line a registry would have for this package once
    /// published to `target`.
    pub fn index_line(&self, target: &Target) -> String {
        let deps = self
            .normalized
            .deps
            .iter()
            .map(|dep| {
                let mut members = vec![
                    ("name".to_string(), Json::String(dep.key.clone())),
                    ("req".to_string(), Json::String(dep.version_req.clone())),
                    ("features".to_string(), strings(&dep.features)),
                    ("optional".to_string(), Json::Bool(dep.optional)),
                    (
                        "default_features".to_string(),
                        Json::Bool(dep.default_features),
                    ),
                    ("target".to_string(), optional(dep.target.as_deref())),
                    ("kind".to_string(), Json::String(dep.kind.to_string())),
                    (
                        "registry".to_string(),
                        optional(dep_registry(dep, target).as_deref()),
                    ),
                ];
                if let Some(package) = &dep.package {
                    members.push(("package".to_string(), Json::String(package.clone())));
                }
                Json::Object(members)
            })
            .collect();
        let line = Json::Object(vec![
            ("name".to_string(), Json::String(self.package.name.clone())),
            (
                "vers".to_string(),
                Json::String(self.package.version.clone()),
            ),
            ("deps".to_string(), Json::Array(deps)),
            ("cksum".to_string(), Json::String(self.checksum.clone())),
            ("features".to_string(), features(&self.normalized)),
            ("yanked".to_string(), Json::Bool(false)),
            ("links".to_string(), optional(self.package.links.as_deref())),
        ]);
        let mut out = String::new();
        api::write_json(&mut out, &line);
        out
    }
}

/// An array of strings.
pub(super) fn strings(list: &[String]) -> Json {
    Json::Array(list.iter().cloned().map(Json::String).collect())
}

/// A string, or `null`.
pub(super) fn optional(text: Option<&str>) -> Json {
    text.map_or(Json::Null, |text| Json::String(text.to_string()))
}

/// The `[features]` table of a rewritten manifest, as JSON.
pub(super) fn features(normalized: &Normalized) -> Json {
    let table = normalized.doc.iter().find(|(name, _)| name == "features");
    let members = match table {
        Some((_, Item::Table(entries))) => entries
            .iter()
            .map(|(name, values)| (name.clone(), strings(&values.strings())))
            .collect(),
        _ => Vec::new(),
    };
    Json::Object(members)
}

/// The registry of a dependency, as a registry is told about it: nothing
/// when it is the registry `target` itself, its index otherwise.
pub(super) fn dep_registry(dep: &PublishedDep, target: &Target) -> Option<String> {
    let same = |a: &str, b: &str| a.trim_end_matches('/') == b.trim_end_matches('/');
    match &dep.registry_index {
        None if target.is_crates_io() => None,
        None => Some(SourceId::CRATES_IO.to_string()),
        Some(index) if same(index, &target.index) => None,
        Some(index) => Some(index.clone()),
    }
}

fn shown(package: &Package) -> String {
    format!(
        "{} v{} ({})",
        package.name,
        package.version,
        package.dir.display()
    )
}

/// A size as cargo writes it: `928B`, `1.1KiB`.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1}{}", UNITS[unit])
}

/// The members the command line selects: `--workspace` less `--exclude`,
/// those `-p` names, or the package of the current directory (the default
/// members of a workspace without one).
fn select_members<'a>(ws: &'a Workspace, args: &BuildArgs) -> Result<Vec<&'a Package>, String> {
    let names = |spec: &str, package: &Package| {
        spec == package.name || spec == format!("{}@{}", package.name, package.version)
    };
    if args.workspace {
        return Ok(ws
            .members
            .iter()
            .filter(|package| !args.exclude.iter().any(|spec| names(spec, package)))
            .collect());
    }
    if args.packages.is_empty() {
        return Ok(match ws.current {
            Some(current) => vec![&ws.members[current]],
            None => ws.default_packages(),
        });
    }
    let missing: Vec<&str> = args
        .packages
        .iter()
        .filter(|spec| !ws.members.iter().any(|package| names(spec, package)))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "package(s) `{}` not found in workspace `{}`",
            missing.join(", "),
            ws.root_dir.display()
        ));
    }
    Ok(ws
        .members
        .iter()
        .filter(|package| args.packages.iter().any(|spec| names(spec, package)))
        .collect())
}

/// The selected members a package depends on by path, with a version: what
/// the registry will be asked for once the package is published.
fn siblings<'a>(package: &Package, selected: &[&'a Package]) -> Vec<&'a Package> {
    selected
        .iter()
        .copied()
        .filter(|other| {
            package.dependencies.iter().any(|dep| {
                matches!(&dep.source, DepSource::Path(dir) if *dir == other.dir)
                    && (dep.kind != DepKind::Dev || dep.version_req.is_some())
            })
        })
        .collect()
}

/// `selected` with every package after the selected ones it depends on.
fn in_dependency_order<'a>(selected: &[&'a Package]) -> Vec<&'a Package> {
    fn visit<'a>(
        package: &'a Package,
        selected: &[&'a Package],
        seen: &mut Vec<PathBuf>,
        out: &mut Vec<&'a Package>,
    ) {
        if seen.contains(&package.dir) {
            return;
        }
        seen.push(package.dir.clone());
        for sibling in siblings(package, selected) {
            visit(sibling, selected, seen, out);
        }
        out.push(package);
    }
    let (mut seen, mut out) = (Vec::new(), Vec::new());
    for package in selected {
        visit(package, selected, &mut seen, &mut out);
    }
    out
}

/// The strings of the array `key` of `[package]`, the workspace's when
/// inherited.
fn package_strings(raw: &Table, root: Option<&Table>, key: &str) -> Vec<String> {
    let own = raw.get("package").and_then(|package| package.get(key));
    let value = match own {
        Some(value) if value.get("workspace").and_then(Value::as_bool) == Some(true) => root
            .and_then(|root| root.get("workspace"))
            .and_then(|workspace| workspace.get("package"))
            .and_then(|package| package.get(key)),
        other => other,
    };
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// A package of a git checkout as `cargo vendor` copies it: the files
/// `cargo package` would list, and the text of its rewritten `Cargo.toml`
/// ([`manifest::normalize_for_vendor`]).
pub(super) fn vendored(package: &Package) -> Result<(Vec<files::Listed>, String), String> {
    let read = |path: &Path| {
        std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read `{}`: {e}", path.display()))
    };
    let parse = |path: &Path, text: &str| -> Result<Table, String> {
        text.parse()
            .map_err(|e| format!("failed to parse manifest at `{}`: {e}", path.display()))
    };
    let original = read(&package.manifest_path)?;
    let raw = parse(&package.manifest_path, &original)?;
    // The workspace root, for what is inherited: the package's own
    // manifest when nothing above claims it.
    let root_path = crate::manifest::find_root(&package.manifest_path)
        .unwrap_or_else(|_| package.manifest_path.clone());
    let root = if root_path == package.manifest_path {
        raw.clone()
    } else {
        parse(&root_path, &read(&root_path)?)?
    };
    let root_dir = root_path.parent().unwrap_or(&package.dir);
    let include = package_strings(&raw, Some(&root), "include");
    let exclude = package_strings(&raw, Some(&root), "exclude");
    let listed = files::list_checkout(&package.dir, &include, &exclude)?;
    let on_disk: BTreeSet<String> = listed.iter().map(|file| file.rel.clone()).collect();
    let normalized =
        manifest::normalize_for_vendor(package, &original, Some(&root), root_dir, &on_disk)?;
    Ok((listed, normalized.text))
}

/// Whether anything in `value` is `workspace = true`.
fn inherits_anything(value: &Value) -> bool {
    match value {
        Value::Table(table) => {
            table.get("workspace").and_then(Value::as_bool) == Some(true)
                || table.values().any(inherits_anything)
        }
        _ => false,
    }
}

/// cargo's warning about a manifest that says too little of the package.
fn metadata_warning(package: &Package) -> Option<String> {
    let mut missing = Vec::new();
    if package.description.is_none() {
        missing.push("description");
    }
    if package.license.is_none() && package.license_file.is_none() {
        missing.extend(["license", "license-file"]);
    }
    if package.documentation.is_none() && package.homepage.is_none() && package.repository.is_none()
    {
        missing.extend(["documentation", "homepage", "repository"]);
    }
    let (last, rest) = missing.split_last()?;
    let list = if rest.is_empty() {
        last.to_string()
    } else {
        format!("{} or {last}", rest.join(", "))
    };
    Some(format!(
        "manifest has no {list}\n  |\n  = note: see \
         https://doc.rust-lang.org/cargo/reference/manifest.html#package-metadata for more info"
    ))
}

/// `.cargo_vcs_info.json`, as cargo writes it.
fn vcs_info(sha1: &str, dirty: bool, path_in_vcs: &str) -> String {
    let mut path = String::new();
    crate::json::write_string(&mut path, path_in_vcs);
    let dirty = if dirty { ",\n    \"dirty\": true" } else { "" };
    format!(
        "{{\n  \"git\": {{\n    \"sha1\": \"{sha1}\"{dirty}\n  }},\n  \"path_in_vcs\": {path}\n}}"
    )
}

/// The packages of this run that are assembled already, standing for
/// their registry until they are published: the resolver finds them there
/// with the checksum of their new `.crate` file.
struct Overlay<'a> {
    id: SourceId,
    registry: &'a Registry,
    local: Vec<Summary>,
}

impl Source for Overlay<'_> {
    fn id(&self) -> &SourceId {
        &self.id
    }

    fn query(
        &mut self,
        names: &[&str],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Summary>, ResolveError>> {
        // What is only here is not asked of the registry, which may not
        // know the name at all.
        let remote: Vec<&str> = names
            .iter()
            .copied()
            .filter(|name| !self.local.iter().any(|summary| summary.id.name == *name))
            .collect();
        let mut lookups = self.registry.query_many(&remote, progress).into_iter();
        names
            .iter()
            .map(|name| {
                let local: Vec<Summary> = self
                    .local
                    .iter()
                    .filter(|summary| summary.id.name == *name)
                    .cloned()
                    .collect();
                if !local.is_empty() {
                    return Ok(local);
                }
                match lookups.next() {
                    Some(Ok(registry::Lookup::Found(file))) => Ok(file
                        .entries
                        .iter()
                        .filter(|entry| entry.name == *name)
                        .filter_map(|entry| Summary::from_index(entry, &self.id).ok())
                        .collect()),
                    Some(Ok(registry::Lookup::NotFound)) | None => Ok(Vec::new()),
                    Some(Err(error)) => Err(ResolveError::from(error)),
                }
            })
            .collect()
    }

    fn cached(&mut self, id: &PackageId, _: Option<&str>) -> Option<Summary> {
        self.local.iter().find(|summary| summary.id == *id).cloned()
    }

    fn remember(&mut self, _: &[&Summary]) {}

    fn download(
        &mut self,
        packages: &[&Summary],
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>> {
        let crates: Vec<registry::CrateRef> = packages
            .iter()
            .map(|summary| registry::CrateRef {
                name: summary.id.name.clone(),
                version: summary.id.version.to_string(),
                checksum: summary.checksum.clone().unwrap_or_default(),
            })
            .collect();
        let downloaded = self.registry.download_many(&crates, progress);
        downloaded
            .into_iter()
            .map(|result| result.map_err(ResolveError::from))
            .collect()
    }
}

/// What one run of `ship package` works with.
struct Packager<'a> {
    ws: &'a Workspace,
    /// The manifest of the workspace root, parsed.
    root: Option<Table>,
    args: &'a PackageArgs,
    options: registry::Options,
    /// The registry the packages are meant for.
    target: Target,
    target_dir: PathBuf,
    /// Whether another selected package depends on one of them.
    overlay: bool,
}

impl Packager<'_> {
    /// Assembles `package`; `None` for `--list`, which only prints.
    fn assemble(
        &self,
        session: &mut Session,
        package: &Package,
        done: &[Assembled],
    ) -> Result<Option<Assembled>, Failure> {
        let args = self.args;
        if !args.no_metadata
            && let Some(warning) = metadata_warning(package)
        {
            session.shell.warning(warning);
        }
        let read = |path: &Path| {
            std::fs::read(path).map_err(|e| format!("failed to read `{}`: {e}", path.display()))
        };
        let original = read(&package.manifest_path)?;
        let original_text = String::from_utf8_lossy(&original).into_owned();
        let raw: Table = original_text.parse().map_err(|e| {
            format!(
                "failed to parse manifest at `{}`: {e}",
                package.manifest_path.display()
            )
        })?;
        let include = package_strings(&raw, self.root.as_ref(), "include");
        let exclude = package_strings(&raw, self.root.as_ref(), "exclude");
        let (listed, vcs) = files::list(&package.dir, &include, &exclude)?;
        for reserved in ["Cargo.toml.orig", ".cargo_vcs_info.json"] {
            if listed.iter().any(|file| file.rel == reserved) {
                return Err(Failure::new(format!(
                    "invalid inclusion of reserved file name {reserved} in package source"
                )));
            }
        }
        let on_disk: BTreeSet<String> = listed.iter().map(|file| file.rel.clone()).collect();
        let registry_index =
            |name: &str| auth::named(&self.options, name).map(|target| target.index);
        let normalized = manifest::normalize(
            package,
            &original_text,
            self.root.as_ref(),
            &on_disk,
            &registry_index,
        )?;

        // What is not committed, among what goes into the archive.
        let mut dirty: Vec<PathBuf> = Vec::new();
        if let Some(vcs) = &vcs {
            for file in &listed {
                if vcs.is_dirty(&file.rel) {
                    dirty.push(file.path.clone());
                }
            }
            let mut outside: Vec<PathBuf> = normalized
                .extra
                .iter()
                .map(|(_, path)| path.clone())
                .collect();
            if self.ws.root_manifest != package.manifest_path
                && inherits_anything(&Value::Table(raw.clone()))
            {
                outside.push(self.ws.root_manifest.clone());
            }
            for path in outside {
                let path = std::fs::canonicalize(&path).unwrap_or(path);
                if let Ok(rest) = path.strip_prefix(&vcs.work_tree) {
                    let rel: Vec<String> = rest
                        .iter()
                        .map(|part| part.to_string_lossy().into_owned())
                        .collect();
                    if vcs.is_dirty_in_repo(&rel.join("/")) {
                        dirty.push(path);
                    }
                }
            }
        }
        if !dirty.is_empty() && !args.allow_dirty {
            let cwd = std::fs::canonicalize(&session.ctx.cwd).unwrap_or(session.ctx.cwd.clone());
            let mut names: Vec<String> = dirty
                .iter()
                .map(|path| {
                    path.strip_prefix(&cwd)
                        .unwrap_or(path)
                        .display()
                        .to_string()
                })
                .collect();
            names.sort();
            names.dedup();
            return Err(Failure::new(format!(
                "{} files in the working directory contain changes that were not yet committed \
                 into git:\n\n{}\n\nto proceed despite this and include the uncommitted \
                 changes, pass the `--allow-dirty` flag",
                names.len(),
                names.join("\n")
            )));
        }

        if !args.list {
            session.shell.status("Packaging", shown(package));
        }
        for warning in &normalized.warnings {
            session.shell.warning(warning);
        }

        // The entries, but for the lock file.
        let mut entries: Vec<Entry> = Vec::new();
        let generated = |path: &str, data: Vec<u8>| Entry {
            path: path.to_string(),
            executable: false,
            on_disk: false,
            data,
        };
        let copied = |path: &str, data: Vec<u8>| Entry {
            path: path.to_string(),
            executable: false,
            on_disk: true,
            data,
        };
        if let Some(vcs) = &vcs
            && let Some(sha1) = &vcs.sha1
        {
            let info = vcs_info(sha1, !dirty.is_empty(), &vcs.path_in_vcs);
            entries.push(generated(".cargo_vcs_info.json", info.into_bytes()));
        }
        entries.push(generated(
            "Cargo.toml",
            normalized.text.clone().into_bytes(),
        ));
        entries.push(copied("Cargo.toml.orig", original));
        for (name, path) in &normalized.extra {
            entries.push(copied(name, read(path)?));
        }
        for file in &listed {
            if file.rel == "Cargo.toml" || file.rel == "Cargo.lock" {
                continue;
            }
            entries.push(Entry {
                path: file.rel.clone(),
                executable: is_executable(&file.path),
                on_disk: true,
                data: read(&file.path)?,
            });
        }
        let with_lock = !args.exclude_lockfile;
        if args.list {
            let mut names: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
            if with_lock {
                names.push("Cargo.lock");
            }
            names.sort_by(|a, b| files::by_components(a, b));
            for name in names {
                println!("{name}");
            }
            return Ok(None);
        }

        let top = format!("{}-{}", package.name, package.version);
        let stage = self.target_dir.join("package").join(&top);
        if with_lock {
            let lock = self.lock(session, &stage, &entries, done)?;
            entries.push(generated("Cargo.lock", lock.into_bytes()));
        }
        entries.sort_by(|a, b| files::by_components(&a.path, &b.path));

        let tar = tarball::tar(&top, &entries);
        let name = format!("{top}.crate");
        let bytes = tarball::gzip(&name, &tar)?;
        let path = self.target_dir.join("package").join(&name);
        std::fs::create_dir_all(self.target_dir.join("package"))
            .and_then(|()| registry::cache::write_atomic(&path, &bytes))
            .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
        let size: u64 = entries.iter().map(|entry| entry.data.len() as u64).sum();
        session.shell.status(
            "Packaged",
            format_args!(
                "{} files, {} ({} compressed)",
                entries.len(),
                human_size(size),
                human_size(bytes.len() as u64)
            ),
        );
        let readme = normalized
            .package("readme")
            .and_then(Item::as_str)
            .and_then(|name| {
                let entry = entries.iter().find(|entry| entry.path == name)?;
                Some((
                    name.to_string(),
                    String::from_utf8_lossy(&entry.data).into_owned(),
                ))
            });
        Ok(Some(Assembled {
            package: package.clone(),
            normalized,
            path,
            checksum: hex(&purecrypto::hash::sha256(&bytes)),
            bytes,
            readme,
            stage,
        }))
    }

    /// The `Cargo.lock` of the archive: the package resolved on its own,
    /// from its rewritten manifest, keeping the versions the workspace
    /// has locked.
    fn lock(
        &self,
        session: &mut Session,
        stage: &Path,
        entries: &[Entry],
        done: &[Assembled],
    ) -> Result<String, Failure> {
        write_stage(stage, entries)?;
        let staged = Workspace::load(stage, Some(&stage.join("Cargo.toml")))
            .map_err(|e| Failure::new(format!("the rewritten manifest does not load: {e}")))?;
        let lock_path = self.ws.root_dir.join("Cargo.lock");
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
        let resolve_options = ResolveOptions {
            rust_version_policy: RustVersionPolicy::from_config(&session.ctx.cfg),
            toolchain: super::update::rustc_version(session),
            ..ResolveOptions::default()
        };
        let registry = Registry::with_options(self.options.clone());
        // The registry the siblings stand in: the session's for crates.io,
        // one of its own otherwise.
        let other = (self.overlay && !self.target.is_crates_io())
            .then(|| self.target.sparse_url())
            .transpose()
            .map_err(Failure::new)?
            .map(|url| Registry::with_options(self.options.for_index(&url)));
        let shell = &mut session.shell;
        let shared = RefCell::new(&mut *shell);
        let mut sources = compile::sources(&registry, &shared);
        if self.overlay {
            let id = self.target.source();
            let mut local = Vec::new();
            for sibling in done {
                let line = sibling.index_line(&self.target);
                let summary = registry::index::parse_line(&line)
                    .ok_or_else(|| "internal error: an index line does not parse".to_string())
                    .and_then(|entry| Summary::from_index(&entry, &id))
                    .map_err(Failure::new)?;
                local.push(summary);
            }
            sources.add(Box::new(Overlay {
                id,
                registry: other.as_ref().unwrap_or(&registry),
                local,
            }));
        }
        let mut announced = self.options.offline;
        let resolved = resolve::resolve(
            &staged,
            previous.as_deref(),
            &mut sources,
            &resolve_options,
            &mut |_| {
                if !std::mem::replace(&mut announced, true) {
                    shared
                        .borrow_mut()
                        .status("Updating", self.target.index_shown());
                }
            },
        )
        .map_err(Failure::new)?;
        drop(sources);
        for warning in resolved.warnings() {
            shell.warning(warning);
        }
        // The text is only to be had from the file (`Resolve::lock_text`
        // is for tests): written into the staging directory, which had
        // none; a resolution that is the workspace's lock file, unchanged,
        // writes nothing.
        resolved
            .write_lock()
            .map_err(|e| format!("failed to write {}: {e}", resolved.lock_path().display()))?;
        match std::fs::read_to_string(resolved.lock_path()) {
            Ok(text) => Ok(text),
            Err(e) => previous.ok_or_else(|| {
                Failure::new(format!(
                    "failed to read {}: {e}",
                    resolved.lock_path().display()
                ))
            }),
        }
    }

    /// Unpacks the `.crate` file of `one` and builds what it holds.
    fn verify(
        &self,
        session: &mut Session,
        one: &Assembled,
        done: &[Assembled],
    ) -> Result<(), Failure> {
        session.shell.status("Verifying", one.shown());
        let parent = self.target_dir.join("package");
        let top = format!("{}-{}", one.package.name, one.package.version);
        let dir = unpack::open_dir(&parent)?;
        if one.stage.exists() {
            unpack::remove_tree(&dir, &top)?;
        }
        registry::source::unpack_crate(&one.path, &top, &dir)?;

        let mut build = self.args.build.clone();
        build.manifest_path = Some(one.stage.join("Cargo.toml"));
        build.packages = Vec::new();
        build.workspace = false;
        build.exclude = Vec::new();
        build.target_dir = Some(self.target_dir.clone());

        // The siblings are not in their registry yet: their unpacked
        // archives stand for them. Only those the lock file of the
        // package names, when it has one: a patch nothing uses is warned
        // about.
        let lock = std::fs::read_to_string(one.stage.join("Cargo.lock")).ok();
        let siblings: Vec<&Assembled> = done
            .iter()
            .filter(|other| other.package.dir != one.package.dir && other.stage.is_dir())
            .filter(|other| {
                lock.as_ref().is_none_or(|lock| {
                    lock.contains(&format!("name = \"{}\"\n", other.package.name))
                })
            })
            .collect();
        let saved = session.ctx.cfg.clone();
        if self.overlay && !siblings.is_empty() {
            let mut deps = Table::new();
            for sibling in siblings {
                let mut dep = Table::new();
                dep.insert(
                    "path".into(),
                    Value::String(sibling.stage.to_string_lossy().into_owned()),
                );
                deps.insert(sibling.package.name.clone(), Value::Table(dep));
            }
            let key = if self.target.is_crates_io() {
                "crates-io".to_string()
            } else {
                self.target.index.clone()
            };
            let mut sources = Table::new();
            sources.insert(key, Value::Table(deps));
            let mut patch = Table::new();
            patch.insert("patch".into(), Value::Table(sources));
            session.ctx.cfg = saved.clone().with_cli(vec![patch]);
        }
        let built = (|| {
            let prepared = compile::prepare(session, &build, Intent::Build)?;
            let roots = select::targets(&prepared.packages, &build.targets, Intent::Build)?;
            compile::build(session, &prepared, &build, roots, Lower::Everything)
        })();
        session.ctx.cfg = saved;
        let outcome = built?;
        if outcome.status != build::Status::Success {
            session.shell.error("failed to verify package tarball");
            return Err(compile::failed(&outcome));
        }
        Ok(())
    }
}

/// Whether the file at `path` is executable (never on Windows).
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Writes `entries` under the new directory `stage`, replacing what was
/// there.
fn write_stage(stage: &Path, entries: &[Entry]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("failed to write under `{}`: {e}", stage.display());
    if stage.exists() {
        std::fs::remove_dir_all(stage).map_err(failed)?;
    }
    for entry in entries {
        let path = stage.join(&entry.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        std::fs::write(&path, &entry.data).map_err(failed)?;
    }
    Ok(())
}

/// What [`assemble`] asks before it starts: given the packages the command
/// line selects, the registry they are meant for and which of them to
/// leave out.
pub(super) type Plan<'a> = dyn FnMut(&mut Session, &registry::Options, &[&Package]) -> Result<(Target, Vec<PathBuf>), Failure>
    + 'a;

/// Assembles the packages the command line selects, in the order of their
/// dependencies, and verifies them unless told not to. `plan` says which
/// registry they are meant for, and the directories of the packages to
/// leave out.
pub(super) fn assemble(
    session: &mut Session,
    args: &PackageArgs,
    plan: &mut Plan<'_>,
) -> Result<Vec<Assembled>, Failure> {
    let ws = super::deps::workspace(session, args.build.manifest_path.as_deref())?;
    let mut selected = in_dependency_order(&select_members(&ws, &args.build)?);
    let mut options = registry::Options::from_config(&session.ctx.cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let (target, left_out) = plan(session, &options, &selected)?;
    selected.retain(|package| !left_out.contains(&package.dir));
    let flag = args.build.target_dir.as_deref();
    let target_dir = match compile::configured_target_dir(&session.ctx.cfg, &session.ctx.cwd, flag)
    {
        Some(dir) => dir,
        None => crate::target::default_dir(&session.ctx.cfg, &ws.root_dir)?,
    };
    let root = std::fs::read_to_string(&ws.root_manifest)
        .ok()
        .and_then(|text| text.parse::<Table>().ok());
    let overlay = selected
        .iter()
        .any(|package| !siblings(package, &selected).is_empty());
    let packager = Packager {
        ws: &ws,
        root,
        args,
        options,
        target,
        target_dir,
        overlay,
    };
    let mut done: Vec<Assembled> = Vec::new();
    for package in &selected {
        if let Some(one) = packager.assemble(session, package, &done)? {
            done.push(one);
        }
    }
    if !args.no_verify {
        for one in &done {
            packager.verify(session, one, &done)?;
        }
    }
    Ok(done)
}

/// The registry the packages are meant for: `--registry` or `--index`,
/// else the one registry a selected package may only be published to,
/// else the default.
pub(super) fn target_for(
    session: &Session,
    options: &registry::Options,
    args: &PackageArgs,
    selected: &[&Package],
) -> Result<Target, Failure> {
    let (registry, index) = (&args.registry.registry, &args.registry.index);
    if registry.is_none() && index.is_none() {
        for package in selected {
            if let crate::manifest::Publish::Registries(allowed) = &package.publish
                && let [only] = allowed.as_slice()
            {
                return auth::named(options, only).map_err(Failure::new);
            }
        }
    }
    auth::target(
        &session.ctx.cfg,
        options,
        registry.as_deref(),
        index.as_deref(),
    )
    .map_err(Failure::new)
}

/// `ship package`.
pub fn package(session: &mut Session, args: &PackageArgs) -> Outcome {
    assemble(session, args, &mut |session, options, selected| {
        Ok((target_for(session, options, args, selected)?, Vec::new()))
    })?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_the_vcs_file_are_cargos() {
        assert_eq!(human_size(928), "928B");
        assert_eq!(human_size(1126), "1.1KiB");
        assert_eq!(human_size(5 << 20), "5.0MiB");
        assert_eq!(
            vcs_info("abc", false, "app"),
            "{\n  \"git\": {\n    \"sha1\": \"abc\"\n  },\n  \"path_in_vcs\": \"app\"\n}"
        );
        assert_eq!(
            vcs_info("abc", true, ""),
            "{\n  \"git\": {\n    \"sha1\": \"abc\",\n    \"dirty\": true\n  },\n  \
             \"path_in_vcs\": \"\"\n}"
        );
    }
}
