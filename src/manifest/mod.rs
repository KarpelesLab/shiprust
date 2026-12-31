//! Reading `Cargo.toml`: packages, workspaces and their targets.
//!
//! This module turns manifests into typed data with cargo's semantics, for
//! the dependency resolver and the build planner. It reads files and nothing
//! else: no network, no compiler, no lock file.
//!
//! # Entry points
//!
//! - [`Workspace::load`] finds the manifest a command is about (from a start
//!   directory or a `--manifest-path`), then its workspace root, and loads
//!   every member: the root directory and manifest, the member [`Package`]s,
//!   the default members, the feature [`Resolver`] version and the
//!   [`Profiles`].
//! - [`Package::load`] reads one manifest: a path dependency outside the
//!   workspace, or the `Cargo.toml` of an unpacked registry crate. Workspace
//!   inheritance is followed when the manifest asks for it.
//!
//! # What a package holds
//!
//! A [`Package`] has its `[package]` fields with `field.workspace = true`
//! already replaced, its [`Target`]s (declared and auto-discovered, the build
//! script included), its [`Dependency`] list (all kinds and `[target.*]`
//! tables, `workspace = true` merged), its feature map as [`FeatureValue`]s
//! (implicit features of optional dependencies included) and its [`Lints`].
//!
//! Version requirements, versions and `[target.'<spec>']` keys stay strings:
//! the `semver` and `cfgexpr` modules parse them.
//!
//! # Diagnostics
//!
//! - An [`Error`] names the file and, where there is one, the key.
//! - A [`Warning`] is what cargo would print and carry on, such as
//!   `unused manifest key: package.foo`. Which command says which, and in
//!   what order, goes by its [`Stage`]: see [`Workspace::notices`],
//!   [`Workspace::manifest_warnings`] and [`Workspace::patch_warnings`].
//! - The underscore spellings of a few keys (`crate_type`,
//!   `dev_dependencies`, `default_features`, ...) and `[project]` are read
//!   with a warning up to the 2021 edition, and are errors from the 2024
//!   edition on.
//! - An [`Unsupported`] finding is something the manifest asks for that is
//!   read and modelled but that the engine cannot honour yet
//!   (`[replace]`, artifact dependencies, ...). A caller must turn
//!   these into an error rather than build something else than what was
//!   asked; see [`Workspace::unsupported`] and [`Package::unsupported`].

mod dependency;
mod features;
mod glob;
mod lints;
mod package;
mod profile;
mod table;
mod targets;
mod workspace;

#[cfg(test)]
mod tests;

pub use dependency::DepKind;
pub use features::FeatureValue;
pub use lints::LintLevel;
pub use package::Package;
pub use profile::{DebugInfo, Lto, Panic, ProfileQuery, ProfileSettings, Profiles, Strip};
pub use targets::{Target, TargetKind};
pub use workspace::{PatchTable, Resolver, Workspace, config_patches, find_root};
// The rest of the module's vocabulary, which its documentation and its
// tests name; nothing else needs it by name.
#[allow(unused_imports)]
pub use {
    dependency::{DepSource, Dependency, GitRef},
    lints::{Lint, Lints},
    package::{Edition, Publish},
    workspace::find_manifest,
};

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// A manifest that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// The manifest (or directory) the error is about.
    pub file: PathBuf,
    /// The dotted key the error is about, such as `dependencies.foo.version`.
    pub key: Option<String>,
    /// What is wrong.
    pub message: String,
}

impl Error {
    pub(crate) fn new(file: &Path, key: Option<String>, message: impl Into<String>) -> Error {
        Error {
            file: file.to_path_buf(),
            key,
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.file.display())?;
        if let Some(key) = &self.key {
            write!(f, "`{key}`: ")?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// What a [`Warning`] is about, in the order cargo prints them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// The workspace as a whole: every command that loads it says it,
    /// without naming a file. The other stages, but the last, are of one
    /// manifest and are for the commands that build.
    Notice,
    /// `[workspace.lints]`.
    WorkspaceLints,
    /// `[workspace.dependencies]`.
    WorkspaceDependencies,
    /// The target tables.
    Targets,
    /// The dependency tables.
    Dependencies,
    /// `[package]` itself.
    Package,
    /// What the targets are made of.
    Sources,
    /// Unknown keys of a dependency, and the platforms of `[target]`.
    DependencyKeys,
    /// The version requirements.
    Requirements,
    /// `[lints]`.
    Lints,
    /// `[profile]`.
    Profiles,
    /// Unknown keys anywhere else, by name.
    Keys,
    /// `[patch]`: said by every command that resolves.
    Patch,
}

/// Something cargo warns about and carries on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// The manifest the warning is about.
    pub file: PathBuf,
    /// The warning, without a `warning:` prefix.
    pub message: String,
    /// What it is about.
    pub stage: Stage,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.file.display(), self.message)
    }
}

/// Something a manifest asks for that the engine does not do yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported {
    /// The manifest asking for it.
    pub file: PathBuf,
    /// The dotted key asking for it.
    pub key: String,
    /// What is asked for, as a noun phrase: `artifact dependencies`.
    pub what: String,
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: `{}`: {} are not supported yet",
            self.file.display(),
            self.key,
            self.what
        )
    }
}

/// Resolves `.` and `..` components without looking at the filesystem, as
/// cargo does for manifest paths.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // `..` at the root stays at the root.
                if !out.pop() && !out.has_root() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// `path` as seen from the directory `base` (both absolute and normalized),
/// with `..` where needed. `path` itself when they share no prefix.
pub(crate) fn relative_to(path: &Path, base: &Path) -> PathBuf {
    let path_parts: Vec<Component<'_>> = path.components().collect();
    let base_parts: Vec<Component<'_>> = base.components().collect();
    let common = path_parts
        .iter()
        .zip(&base_parts)
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return path.to_path_buf();
    }
    let mut out = PathBuf::new();
    for _ in common..base_parts.len() {
        out.push("..");
    }
    for part in &path_parts[common..] {
        out.push(part);
    }
    out
}

/// Reads and parses a manifest.
pub(crate) fn read_table(manifest: &Path) -> Result<toml::Table, Error> {
    let text = std::fs::read_to_string(manifest)
        .map_err(|e| Error::new(manifest, None, format!("failed to read the manifest: {e}")))?;
    text.parse::<toml::Table>()
        .map_err(|e| Error::new(manifest, None, format!("failed to parse the manifest: {e}")))
}
