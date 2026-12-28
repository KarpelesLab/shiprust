//! A directory of unpacked packages standing for a registry: what
//! `[source.<name>] directory = "<dir>"` names and `cargo vendor` makes.
//!
//! Each package is a directory of `<dir>` (named `<name>` or
//! `<name>-<version>`; the name is not relied on beyond finding it fast)
//! with its `Cargo.toml` and a `.cargo-checksum.json`:
//!
//! ```json
//! {"package":"<sha-256 of the crate file, or null>","files":{"src/lib.rs":"<sha-256>", ...}}
//! ```
//!
//! `package` is the checksum the lock file records. The packages are built
//! where they are; before one is used every listed file is hashed and
//! compared, as cargo does: a vendored package is not to be edited.
//!
//! The directory can also stand for a git repository (`cargo vendor` of a
//! git dependency; `package` is then `null`). Its packages are then those
//! of the commit the lock file has for the repository, which the source
//! is told ([`Source::pin`]): without a lock file there is no telling
//! which commit was vendored, and the source refuses, as cargo does.
//!
//! Nothing is ever requested, and nothing is cached.

use super::ResolveError;
use super::source::Source;
use super::summary::{Location, Summary};
use crate::json;
use crate::lock::{PackageId, SourceId};
use crate::manifest;
use crate::registry::{self, Progress};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The packages of a directory, answering for the source it replaces.
pub struct DirectorySource {
    dir: PathBuf,
    /// The source replaced, without a locked commit.
    id: SourceId,
    /// For a git repository, the commit the lock file has for it: the
    /// packages are those of that commit, as far as anyone can tell.
    pinned: Option<String>,
    /// The packages read so far, by directory name; `None` for a directory
    /// that is not a package.
    loaded: HashMap<String, Option<Summary>>,
    /// The directory names, read once.
    names: Option<Vec<String>>,
}

impl DirectorySource {
    /// The packages of `dir`, as those of the source `id`.
    pub fn new(dir: PathBuf, id: SourceId) -> DirectorySource {
        DirectorySource {
            dir,
            id: id.without_precise(),
            pinned: None,
            loaded: HashMap::new(),
            names: None,
        }
    }

    /// The directories of the source.
    fn names(&mut self) -> Result<&[String], ResolveError> {
        if self.names.is_none() {
            let entries = std::fs::read_dir(&self.dir).map_err(|e| {
                ResolveError::Graph(format!(
                    "failed to read root of directory source: {}: {e}",
                    self.dir.display()
                ))
            })?;
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                // As cargo: hidden entries are not packages.
                .filter(|name| !name.starts_with('.'))
                .collect();
            names.sort();
            self.names = Some(names);
        }
        Ok(self.names.as_deref().unwrap_or_default())
    }

    /// The package in the directory `name`, if it is one.
    fn load(&mut self, name: &str) -> Result<Option<Summary>, ResolveError> {
        if let Some(known) = self.loaded.get(name) {
            return Ok(known.clone());
        }
        let dir = self.dir.join(name);
        let manifest_path = dir.join("Cargo.toml");
        let summary = if manifest_path.is_file() {
            let package = manifest::Package::load(&manifest_path)?;
            let checksums = Checksums::read(&dir)?;
            let mut summary = Summary::from_manifest(&package).map_err(ResolveError::Graph)?;
            let mut locked = self.id.clone();
            locked.precise.clone_from(&self.pinned);
            summary.id.source = Some(locked);
            summary.location = Location::Remote(self.id.clone());
            summary.checksum = checksums.package;
            // What was published has no path of its own: a path that
            // stayed is of the same source.
            for dep in &mut summary.deps {
                if dep.location.is_path() {
                    dep.location = Location::Remote(self.id.clone());
                }
            }
            Some(summary)
        } else {
            None
        };
        self.loaded.insert(name.to_string(), summary.clone());
        Ok(summary)
    }

    /// Every version of the package `name`.
    fn versions(&mut self, name: &str) -> Result<Vec<Summary>, ResolveError> {
        if self.id.is_git() && self.pinned.is_none() {
            // Which commit the directory holds is only known to the lock
            // file: cargo's refusal, in its words.
            return Err(ResolveError::Graph(format!(
                "the source {} requires a lock file to be present first before it can be\n\
                 used against vendored source code\n\n\
                 remove the source replacement configuration, generate a lock file, and then\n\
                 restore the source replacement configuration to continue the build",
                self.id
            )));
        }
        let prefix = format!("{name}-");
        let dirs: Vec<String> = self
            .names()?
            .iter()
            .filter(|dir| *dir == name || dir.starts_with(&prefix))
            .cloned()
            .collect();
        let mut found = Vec::new();
        for dir in dirs {
            if let Some(summary) = self.load(&dir)?
                && summary.id.name == name
            {
                found.push(summary);
            }
        }
        Ok(found)
    }

    /// The directory of the package `id`.
    fn dir_of(&mut self, id: &PackageId) -> Option<PathBuf> {
        for name in [format!("{}-{}", id.name, id.version), id.name.clone()] {
            if let Ok(Some(summary)) = self.load(&name)
                && summary.id == *id
            {
                return Some(self.dir.join(name));
            }
        }
        // Under some other name.
        let names = self.names().ok()?.to_vec();
        names.into_iter().find_map(|name| match self.load(&name) {
            Ok(Some(summary)) if summary.id == *id => Some(self.dir.join(name)),
            _ => None,
        })
    }
}

impl Source for DirectorySource {
    fn id(&self) -> &SourceId {
        &self.id
    }

    fn query(
        &mut self,
        names: &[&str],
        _progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<Vec<Summary>, ResolveError>> {
        names.iter().map(|name| self.versions(name)).collect()
    }

    fn cached(&mut self, id: &PackageId, checksum: Option<&str>) -> Option<Summary> {
        // A locked package says which commit the directory stands for.
        if let Some(source) = &id.source {
            self.pin(source);
        }
        let found = self
            .versions(&id.name)
            .ok()?
            .into_iter()
            .find(|summary| summary.id == *id)?;
        match checksum {
            Some(checksum) if found.checksum.as_deref() != Some(checksum) => None,
            _ => Some(found),
        }
    }

    fn remember(&mut self, _selected: &[&Summary]) {}

    fn pin(&mut self, id: &SourceId) {
        if self.id.is_git() && self.pinned.is_none() && id.precise.is_some() {
            self.pinned.clone_from(&id.precise);
            self.loaded.clear();
        }
    }

    fn download(
        &mut self,
        packages: &[&Summary],
        _progress: &mut dyn FnMut(Progress<'_>),
    ) -> Vec<Result<PathBuf, ResolveError>> {
        packages
            .iter()
            .map(|summary| {
                if let Some(source) = &summary.id.source {
                    self.pin(source);
                }
                let dir = self.dir_of(&summary.id).ok_or_else(|| {
                    ResolveError::Graph(format!(
                        "package `{} v{}` is not in the directory source {}",
                        summary.id.name,
                        summary.id.version,
                        self.dir.display()
                    ))
                })?;
                Checksums::read(&dir)?.verify(&dir)?;
                Ok(dir)
            })
            .collect()
    }
}

/// The `.cargo-checksum.json` of a package.
struct Checksums {
    /// The checksum of the crate file the package was unpacked from.
    package: Option<String>,
    /// The checksum of each file, by its path in the package.
    files: Vec<(String, String)>,
}

impl Checksums {
    fn read(dir: &Path) -> Result<Checksums, ResolveError> {
        let file = dir.join(".cargo-checksum.json");
        let fail = |why: String| {
            ResolveError::Graph(format!(
                "failed to load checksum `.cargo-checksum.json` of {}: {why}",
                dir.display()
            ))
        };
        let text = std::fs::read_to_string(&file).map_err(|e| fail(e.to_string()))?;
        let value = json::parse(&text).map_err(|e| fail(e.to_string()))?;
        let files = value
            .get("files")
            .and_then(json::Value::as_object)
            .ok_or_else(|| fail("no `files`".to_string()))?
            .iter()
            .filter_map(|(path, sum)| Some((path.clone(), sum.as_str()?.to_string())))
            .collect();
        Ok(Checksums {
            package: value.str("package").map(str::to_string),
            files,
        })
    }

    /// Checks every listed file against its checksum.
    fn verify(&self, dir: &Path) -> Result<(), ResolveError> {
        for (path, expected) in &self.files {
            // A path of the list stays in the package.
            let inside = !path.is_empty()
                && Path::new(path)
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)));
            if !inside {
                return Err(ResolveError::Graph(format!(
                    "{}: `.cargo-checksum.json` lists `{path}`, which is not a path in the package",
                    dir.display()
                )));
            }
            let file = dir.join(path);
            let actual = registry::source::hash_file(&file).map_err(|e| {
                ResolveError::Graph(format!(
                    "failed to calculate checksum of: {}: {e}",
                    file.display()
                ))
            })?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(ResolveError::Graph(format!(
                    "the listed checksum of `{}` has changed:\nexpected: {expected}\nactual:   \
                     {actual}\n\ndirectory sources are not intended to be edited, if \
                     modifications are required then it is recommended that `[patch]` is used \
                     with a forked copy of the source",
                    file.display()
                )));
            }
        }
        Ok(())
    }
}
