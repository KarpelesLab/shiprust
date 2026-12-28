//! `ship vendor`: copies the registry packages a workspace depends on
//! into a directory, in the layout of a cargo `directory` source.
//!
//! `ship vendor [path]` (`vendor` by default) resolves the workspace (and
//! those of `-s`/`--sync <manifest>`), downloads what the lock file
//! names, for every platform, and writes each package to
//! `<path>/<name>`: the files of its `.crate` file, but `.gitattributes`,
//! `.gitignore`, `.git` and the marker of the cache, and a
//! `.cargo-checksum.json` with the SHA-256 of each file and of the
//! `.crate` file. Of several versions of one package, the newest has the
//! plain name and the others `<name>-<version>`; `--versioned-dirs` names
//! them all so.
//!
//! What was in the directory and is not part of the result is removed,
//! except what starts with a `.`; `--no-delete` removes nothing.
//!
//! The configuration that makes cargo (and `ship`) use the directory is
//! printed on standard output, as cargo prints it.
//!
//! A package of a git repository is copied as cargo copies it: the files
//! `cargo package` would list (not the packages below it), with its
//! `Cargo.toml` rewritten ([`super::package::vendored`]), and a checksum
//! file whose `package` is `null`. The configuration printed then has the
//! repository replaced too (`[source."git+URL?tag=v1"]`), which `ship`
//! builds from as cargo does: with a lock file that says which commit it
//! was.
//!
//! The packages are read from where they really are, whatever the
//! `[source]` tables of the configuration replace (they usually name the
//! very directory that is being written); `--respect-source-config` reads
//! them from the configured sources.
//!
//! # What differs from cargo
//!
//! The files are written now: cargo keeps the modification times of the
//! `.crate` file.

use super::{Failure, Outcome, Session, deps};
use crate::cli::VendorArgs;
use crate::install::download::hex;
use crate::lock::{GitReference, PackageId, SourceId, SourceKind};
use crate::registry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The names that are never copied.
const LEFT_OUT: [&str; 5] = [
    ".gitattributes",
    ".gitignore",
    ".git",
    ".cargo-ok",
    registry::source::MARKER,
];

/// A package to vendor.
struct Wanted {
    id: PackageId,
    /// Where its unpacked code is.
    dir: PathBuf,
    /// The checksum of its `.crate` file.
    checksum: Option<String>,
    /// Its manifest, when it is of a git repository: it is then copied as
    /// `cargo package` would list it.
    git: Option<std::sync::Arc<crate::manifest::Package>>,
}

/// The source of a package as cargo names it in messages; nothing for
/// crates.io.
fn source_shown(source: &SourceId, options: &registry::Options) -> String {
    if source.url == SourceId::CRATES_IO {
        return String::new();
    }
    if source.is_git() {
        let text = source.without_precise().to_string();
        let place = text.strip_prefix("git+").unwrap_or(&text);
        let commit: String = source
            .precise
            .as_deref()
            .unwrap_or_default()
            .chars()
            .take(8)
            .collect();
        return format!(" ({place}#{commit})");
    }
    match options.registry_name(&source.url) {
        Some(name) => format!(" (registry `{name}`)"),
        None => format!(" (registry `{}`)", source.url),
    }
}

/// Copies the files under `from` to `to`, and records the SHA-256 of
/// each under its path from the root, `/`-separated.
fn copy_tree(
    from: &Path,
    to: &Path,
    prefix: &str,
    sums: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let failed =
        |path: &Path, e: std::io::Error| format!("failed to copy `{}`: {e}", path.display());
    std::fs::create_dir_all(to).map_err(|e| failed(to, e))?;
    for entry in std::fs::read_dir(from).map_err(|e| failed(from, e))? {
        let entry = entry.map_err(|e| failed(from, e))?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            return Err(format!("`{}` is not a UTF-8 file name", path.display()));
        };
        if LEFT_OUT.contains(&name.as_str()) {
            continue;
        }
        // No link is followed: an unpacked crate has none.
        let kind = entry.file_type().map_err(|e| failed(&path, e))?;
        let rel = format!("{prefix}{name}");
        if kind.is_dir() {
            copy_tree(&path, &to.join(&name), &format!("{rel}/"), sums)?;
        } else if kind.is_file() {
            let data = std::fs::read(&path).map_err(|e| failed(&path, e))?;
            // (`fs::copy` keeps the permissions: scripts stay executable.)
            std::fs::copy(&path, to.join(&name)).map_err(|e| failed(&path, e))?;
            sums.insert(rel, hex(&purecrypto::hash::sha256(&data)));
        }
    }
    Ok(())
}

/// Copies the package `package` of a git checkout to `to`: its files as
/// `cargo package` lists them, less git's own, and its manifest
/// rewritten. Records the SHA-256 of each.
fn copy_checkout(
    package: &crate::manifest::Package,
    to: &Path,
    sums: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let failed =
        |path: &Path, e: std::io::Error| format!("failed to copy `{}`: {e}", path.display());
    let (files, manifest) = super::package::vendored(package)?;
    std::fs::create_dir_all(to).map_err(|e| failed(to, e))?;
    for file in files {
        let name = file.rel.rsplit('/').next().unwrap_or(&file.rel);
        if LEFT_OUT.contains(&name) {
            continue;
        }
        let dest = to.join(&file.rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| failed(parent, e))?;
        }
        let data = if file.rel == "Cargo.toml" {
            std::fs::write(&dest, &manifest).map_err(|e| failed(&dest, e))?;
            manifest.clone().into_bytes()
        } else {
            let data = std::fs::read(&file.path).map_err(|e| failed(&file.path, e))?;
            std::fs::copy(&file.path, &dest).map_err(|e| failed(&file.path, e))?;
            data
        };
        sums.insert(file.rel, hex(&purecrypto::hash::sha256(&data)));
    }
    Ok(())
}

/// `.cargo-checksum.json`, as cargo writes it.
fn checksum_file(sums: &BTreeMap<String, String>, package: Option<&str>) -> String {
    let mut out = String::from(
        "{\"$comment\":\"This file only protects against accidental modifications. It is not a \
         security mechanism and does not protect against malicious changes.\",\"files\":{",
    );
    for (at, (path, sum)) in sums.iter().enumerate() {
        if at > 0 {
            out.push(',');
        }
        crate::json::write_string(&mut out, path);
        out.push_str(&format!(":\"{sum}\""));
    }
    out.push_str("},\"package\":");
    match package {
        Some(sum) => out.push_str(&format!("\"{sum}\"")),
        None => out.push_str("null"),
    }
    out.push('}');
    out
}

/// The configuration that replaces `sources` with the directory `dir`.
fn config_text(sources: &BTreeSet<SourceId>, dir: &str) -> String {
    // Each table: its name, and the lines that say what it is.
    let quoted = |text: &str| toml::Value::String(text.to_string()).to_string();
    let mut tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for source in sources {
        if source.url == SourceId::CRATES_IO {
            tables.insert("crates-io".to_string(), Vec::new());
            continue;
        }
        match &source.kind {
            SourceKind::Git(reference) => {
                let mut lines = vec![format!("git = {}", quoted(&source.url))];
                match reference {
                    GitReference::Branch(name) => lines.push(format!("branch = {}", quoted(name))),
                    GitReference::Tag(name) => lines.push(format!("tag = {}", quoted(name))),
                    GitReference::Rev(name) => lines.push(format!("rev = {}", quoted(name))),
                    GitReference::DefaultBranch => {}
                }
                tables.insert(source.without_precise().to_string(), lines);
            }
            SourceKind::SparseRegistry => {
                let url = format!("sparse+{}", source.url);
                let line = format!("registry = {}", quoted(&url));
                tables.insert(url, vec![line]);
            }
            SourceKind::Registry => {
                let key = format!("registry+{}", source.url);
                tables.insert(key, vec![format!("registry = {}", quoted(&source.url))]);
            }
        }
    }
    let mut out = String::new();
    for (key, lines) in &tables {
        match key.as_str() {
            "crates-io" => out.push_str("[source.crates-io]\n"),
            key => out.push_str(&format!("[source.{}]\n", quoted(key))),
        }
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("replace-with = \"vendored-sources\"\n\n");
    }
    out.push_str(&format!(
        "[source.vendored-sources]\ndirectory = {}\n",
        quoted(&dir.replace('\\', "/"))
    ));
    out
}

/// `ship vendor`.
pub fn vendor(session: &mut Session, args: &VendorArgs) -> Outcome {
    let given = args.path.clone().unwrap_or_else(|| PathBuf::from("vendor"));
    let dest = session.ctx.cwd.join(&given);
    // As cargo shows it: whole when it is there already.
    let shown = std::fs::canonicalize(&dest).unwrap_or_else(|_| given.clone());

    let mut manifests = vec![args.manifest_path.clone()];
    manifests.extend(args.sync.iter().cloned().map(Some));
    let mut wanted: BTreeMap<(String, String), Wanted> = BTreeMap::new();
    let mut shown_sources = BTreeMap::new();
    for manifest in &manifests {
        let graph = deps::load_from(
            session,
            manifest.as_deref(),
            false,
            false,
            args.respect_source_config,
        )?;
        let remote: Vec<PackageId> = graph
            .resolved
            .packages()
            .iter()
            .filter(|package| package.manifest.is_none())
            .map(|package| package.id.clone())
            .collect();
        let loaded = deps::load_packages(session, &graph, &remote)?;
        for id in remote {
            let (Some(package), Some(resolved), Some(source)) =
                (loaded.get(&id), graph.resolved.get(&id), id.source.clone())
            else {
                continue;
            };
            let key = (id.name.clone(), id.version.to_string());
            shown_sources.insert(
                source.clone(),
                source_shown(&source, graph.registry.options()),
            );
            if let Some(other) = wanted.get(&key)
                && other.id.source != id.source
            {
                let name = |source: &Option<SourceId>| {
                    let shown = source.as_ref().and_then(|source| shown_sources.get(source));
                    match shown.map(|shown| shown.trim().trim_matches(['(', ')'])) {
                        Some("") | None => "registry `crates-io`".to_string(),
                        Some(shown) => shown.to_string(),
                    }
                };
                return Err(Failure::new(format!(
                    "failed to sync\n\nCaused by:\n  found duplicate version of package `{} \
                     v{}` vendored from two sources:\n\n  \tsource 1: {}\n  \tsource 2: {}",
                    id.name,
                    id.version,
                    name(&other.id.source),
                    name(&id.source)
                )));
            }
            let git = source.is_git().then(|| package.clone());
            wanted.insert(
                key,
                Wanted {
                    dir: package.dir.clone(),
                    checksum: resolved.summary.checksum.clone(),
                    git,
                    id,
                },
            );
        }
    }

    let failed = |e: std::io::Error| format!("failed to write under `{}`: {e}", dest.display());
    std::fs::create_dir_all(&dest).map_err(failed)?;
    let mut stale: BTreeSet<PathBuf> = BTreeSet::new();
    if !args.no_delete {
        for entry in std::fs::read_dir(&dest).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            if !entry.file_name().to_string_lossy().starts_with('.') {
                stale.insert(entry.path());
            }
        }
    }

    // The newest version of each name has the plain name.
    let mut newest: BTreeMap<&str, &PackageId> = BTreeMap::new();
    for one in wanted.values() {
        let slot = newest.entry(one.id.name.as_str()).or_insert(&one.id);
        if one.id.version > slot.version {
            *slot = &one.id;
        }
    }
    let mut sources = BTreeSet::new();
    for one in wanted.values() {
        let plain = !args.versioned_dirs && newest.get(one.id.name.as_str()) == Some(&&one.id);
        let name = if plain {
            one.id.name.clone()
        } else {
            format!("{}-{}", one.id.name, one.id.version)
        };
        let to = dest.join(&name);
        let source = one.id.source.clone();
        let from = source
            .as_ref()
            .and_then(|source| shown_sources.get(source))
            .map_or("", String::as_str);
        session.shell.status(
            "Vendoring",
            format_args!(
                "{} v{}{from} ({}) to {}",
                one.id.name,
                one.id.version,
                one.dir.display(),
                shown.join(&name).display()
            ),
        );
        sources.extend(source);
        stale.remove(&to);
        // With `--respect-source-config` and a configuration that names
        // this very directory, the package is read from where it is to
        // go: it is there already, and must not be removed to be copied.
        if let (Ok(from), Ok(there)) = (std::fs::canonicalize(&one.dir), std::fs::canonicalize(&to))
            && from == there
        {
            continue;
        }
        if to.exists() {
            std::fs::remove_dir_all(&to).map_err(failed)?;
        }
        let mut sums = BTreeMap::new();
        match &one.git {
            Some(package) => copy_checkout(package, &to, &mut sums)?,
            None => copy_tree(&one.dir, &to, "", &mut sums)?,
        }
        std::fs::write(
            to.join(".cargo-checksum.json"),
            checksum_file(&sums, one.checksum.as_deref()),
        )
        .map_err(failed)?;
    }
    for path in stale {
        let removed = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        removed.map_err(failed)?;
    }

    if !sources.is_empty() {
        eprintln!(
            "To use vendored sources, add this to your .cargo/config.toml for this project:\n"
        );
        print!("{}", config_text(&sources, &given.to_string_lossy()));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checksum_file_and_the_configuration_are_cargos() {
        let mut sums = BTreeMap::new();
        sums.insert("src/lib.rs".to_string(), "22".to_string());
        sums.insert("Cargo.toml".to_string(), "11".to_string());
        let text = checksum_file(&sums, Some("33"));
        assert!(text.starts_with("{\"$comment\":\"This file only protects"));
        assert!(text.ends_with(
            "\"files\":{\"Cargo.toml\":\"11\",\"src/lib.rs\":\"22\"},\"package\":\"33\"}"
        ));
        assert!(checksum_file(&sums, None).ends_with("\"package\":null}"));

        let sources: BTreeSet<SourceId> = [
            SourceId::sparse("http://127.0.0.1:18765/"),
            SourceId::crates_io(),
            SourceId::git(
                "file:///r/gdep",
                GitReference::Tag("v1".to_string()),
                Some("6e68ae64956d9046dabe1c1d9b8602e668dbbc60"),
            ),
        ]
        .into();
        // The order and the text `cargo vendor` 1.101 printed.
        assert_eq!(
            config_text(&sources, "out\\v2"),
            "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
             [source.\"git+file:///r/gdep?tag=v1\"]\ngit = \"file:///r/gdep\"\n\
             tag = \"v1\"\nreplace-with = \"vendored-sources\"\n\n\
             [source.\"sparse+http://127.0.0.1:18765/\"]\n\
             registry = \"sparse+http://127.0.0.1:18765/\"\n\
             replace-with = \"vendored-sources\"\n\n\
             [source.vendored-sources]\ndirectory = \"out/v2\"\n"
        );
    }
}
