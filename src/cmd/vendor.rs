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
//! # Not supported yet
//!
//! - A dependency from a git repository: cargo rewrites its manifest and
//!   lists its files as `cargo package` would, which is not done here. It
//!   is refused.
//! - Ignoring the `[source]` replacements of the configuration, which is
//!   what cargo does without `--respect-source-config`: `ship` reads the
//!   sources as configured, so a configuration that replaces crates.io
//!   is refused unless the flag is given.
//!
//! # What differs from cargo
//!
//! The files are written now: cargo keeps the modification times of the
//! `.crate` file.

use super::{Failure, Outcome, Session, deps};
use crate::cli::VendorArgs;
use crate::install::download::hex;
use crate::lock::{PackageId, SourceId, SourceKind};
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
}

/// The source of a package as cargo names it in messages; nothing for
/// crates.io.
fn source_shown(source: &SourceId, options: &registry::Options) -> String {
    if source.url == SourceId::CRATES_IO {
        return String::new();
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
    let mut tables = BTreeMap::new();
    for source in sources {
        if source.url == SourceId::CRATES_IO {
            tables.insert("crates-io".to_string(), None);
        } else {
            let url = match source.kind {
                SourceKind::SparseRegistry => format!("sparse+{}", source.url),
                _ => source.url.clone(),
            };
            let key = match source.kind {
                SourceKind::SparseRegistry => url.clone(),
                _ => format!("registry+{url}"),
            };
            tables.insert(key, Some(url));
        }
    }
    let mut out = String::new();
    let quoted = |text: &str| toml::Value::String(text.to_string()).to_string();
    for (key, registry) in &tables {
        match registry {
            None => out.push_str(&format!("[source.{key}]\n")),
            Some(url) => out.push_str(&format!(
                "[source.{}]\nregistry = {}\n",
                quoted(key),
                quoted(url)
            )),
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
        let graph = deps::load(session, manifest.as_deref(), false, false)?;
        let options = graph.registry.options();
        let replaced = options.local.is_some()
            || options.replacement.is_some()
            || options.index_url.trim_end_matches('/') != registry::CRATES_IO_INDEX;
        if replaced && !args.respect_source_config {
            return Err(Failure::new(
                "the configuration replaces crates.io with another source, and vendoring from \
                 crates.io itself in spite of it is not supported yet; pass \
                 `--respect-source-config` to vendor from the configured source",
            ));
        }
        let remote: Vec<PackageId> = graph
            .resolved
            .packages()
            .iter()
            .filter(|package| package.manifest.is_none())
            .map(|package| package.id.clone())
            .collect();
        if let Some(git) = remote
            .iter()
            .find(|id| id.source.as_ref().is_some_and(SourceId::is_git))
        {
            return Err(Failure::new(format!(
                "vendoring a package from a git repository (`{} v{}`) is not supported yet",
                git.name, git.version
            )));
        }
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
            wanted.insert(
                key,
                Wanted {
                    dir: package.dir.clone(),
                    checksum: resolved.summary.checksum.clone(),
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
        if to.exists() {
            std::fs::remove_dir_all(&to).map_err(failed)?;
        }
        let mut sums = BTreeMap::new();
        copy_tree(&one.dir, &to, "", &mut sums)?;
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
        ]
        .into();
        assert_eq!(
            config_text(&sources, "out\\v2"),
            "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
             [source.\"sparse+http://127.0.0.1:18765/\"]\n\
             registry = \"sparse+http://127.0.0.1:18765/\"\n\
             replace-with = \"vendored-sources\"\n\n\
             [source.vendored-sources]\ndirectory = \"out/v2\"\n"
        );
    }
}
