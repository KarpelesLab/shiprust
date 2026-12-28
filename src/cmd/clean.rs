//! `ship clean`: removes what builds left in the target directory.
//!
//! - No option: the whole target directory of the project, and the build
//!   directory when `build.build-dir` names another.
//! - `--release`, `--profile`: the directory of that profile.
//! - `--doc`: the `doc` directory.
//! - `-p <spec>` (or `--workspace`): what was built of those packages, in
//!   every profile or the one given, for the host and with `--target` for
//!   that platform too: the package's unit directories
//!   (`<profile-dir>/build/<package>/`, see [`crate::build`]) and the
//!   files copied to the profile directory and its `examples`.
//!
//! It ends with cargo's line, `Removed 12 files, 3.4MiB total`; `-v`
//! lists what goes, `--dry-run` removes nothing.
//!
//! # Safety
//!
//! Everything is removed through [`crate::gc::Held`]: the directory is
//! held open, must look like a target directory (as for `ship gc`: a
//! `.ship-project`, a cargo `CACHEDIR.TAG` or a `.rustc_info.json`, and no
//! `Cargo.toml`, `src` or `.git`; not the home directory or above), and
//! what is in it is reached from that handle through no symbolic link and
//! no mount point. A link in it is removed, never followed. The build
//! lock of the directory is taken first, so that no build is running in
//! what goes.
//!
//! # What differs from cargo
//!
//! - A directory that does not look like a target directory is refused;
//!   cargo removes whatever `--target-dir` names.
//! - The packages `-p` may name are those of `Cargo.lock` and the
//!   workspace: nothing is resolved or downloaded to clean.
//! - For a package that is not local, the files copied to the profile
//!   directory are found by the package's name (its library is taken to be
//!   named after it).
//! - Without `--target`, only the host's directories are cleaned of a
//!   package (as cargo); with it, the platform's and the host's.

use super::spec::{self, Candidate, Spec};
use super::{Failure, Outcome, Session, compile, profile};
use crate::cli::CleanArgs;
use crate::gc::{Held, Removed};
use crate::lock::{Lockfile, PackageId};
use crate::manifest::{TargetKind, Workspace};
use crate::rustc::target::target_name;
use crate::ui::Verbosity;
use std::path::Path;
use std::process::ExitCode;

use crate::build::LOCK_FILE;

/// What follows the stem in the name of a file a build copies to the
/// profile directory.
const SUFFIXES: &[&str] = &[
    "", ".exe", ".d", ".pdb", ".dSYM", ".dwp", ".wasm", ".rlib", ".rmeta", ".so", ".dylib", ".dll",
    ".lib", ".a", ".dll.lib", ".dll.exp", ".dll.a", ".exp",
];

/// What to remove of one package.
struct Target {
    /// The package's name: its directory under `build`.
    package: String,
    /// The stems of its files in the profile directory.
    stems: Vec<String>,
    /// The stems of its files in `examples`.
    examples: Vec<String>,
}

/// Cargo's size: `3B`, `1.4KiB`, `4.5MiB`.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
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

/// Cargo's last line: `Removed 12 files, 3.4MiB total`.
fn summary(removed: &Removed) -> String {
    let files = match removed.files {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
    };
    if removed.bytes == 0 {
        files
    } else {
        format!("{files}, {} total", size(removed.bytes))
    }
}

/// The stems a library named `name` and a program named `name` have.
fn stems_of(kind: TargetKind, name: &str) -> Vec<String> {
    let crate_name = name.replace('-', "_");
    match kind {
        TargetKind::Lib => vec![format!("lib{crate_name}"), crate_name],
        _ if crate_name == name => vec![crate_name],
        _ => vec![name.to_string(), crate_name],
    }
}

/// Whether the file `name` is one a target with these `stems` leaves.
fn is_artifact(name: &[u8], stems: &[String]) -> bool {
    let Ok(name) = std::str::from_utf8(name) else {
        return false;
    };
    stems.iter().any(|stem| {
        name.strip_prefix(stem.as_str())
            .is_some_and(|rest| SUFFIXES.contains(&rest))
    })
}

/// The packages `-p` and `--workspace` name, with what each leaves.
fn targets(
    ws: &Workspace,
    args: &CleanArgs,
    session: &mut Session,
) -> Result<Vec<Target>, Failure> {
    let lock_path = ws.root_dir.join("Cargo.lock");
    let locked: Vec<PackageId> = match std::fs::read_to_string(&lock_path) {
        Ok(text) => Lockfile::parse(&text)
            .map_err(|e| Failure::new(format!("failed to parse {}: {e}", lock_path.display())))?
            .packages
            .iter()
            .map(|package| package.id())
            .collect(),
        Err(_) => Vec::new(),
    };
    let member_ids: Vec<PackageId> = ws
        .members
        .iter()
        .filter_map(|member| {
            let version = member.version.to_string().parse().ok()?;
            Some(PackageId::new(member.name.clone(), version, None))
        })
        .collect();
    let mut candidates: Vec<Candidate<'_>> = member_ids
        .iter()
        .zip(&ws.members)
        .map(|(id, member)| Candidate {
            id,
            dir: Some(member.dir.as_path()),
        })
        .collect();
    for id in &locked {
        if !(id.source.is_none() && member_ids.contains(id)) {
            candidates.push(Candidate { id, dir: None });
        }
    }

    let mut names: Vec<String> = Vec::new();
    if args.workspace {
        names.extend(ws.members.iter().map(|member| member.name.clone()));
    }
    for text in &args.packages {
        let parsed = Spec::parse(text);
        let name = match &parsed {
            // Cargo cleans by name: every version of it goes.
            Ok(spec) if spec.version().is_some() && !text.contains("://") => {
                let name = spec.name().unwrap_or(text).to_string();
                session.shell.warning(format_args!(
                    "version qualifier in `-p {text}` is ignored, cleaning all versions of \
                     `{name}` found"
                ));
                if !candidates.iter().any(|c| c.id.name == name) {
                    // The error of the name alone.
                    spec::find(&name, &candidates)?;
                }
                name
            }
            Ok(spec) if !text.contains("://") => {
                let name = spec.name().unwrap_or(text).to_string();
                if !candidates.iter().any(|c| c.id.name == name) {
                    spec::find(text, &candidates)?;
                }
                name
            }
            _ => spec::find(text, &candidates)?.name.clone(),
        };
        names.push(name);
    }
    names.sort();
    names.dedup();

    Ok(names
        .into_iter()
        .map(|package| {
            let mut stems = Vec::new();
            let mut examples = Vec::new();
            let members: Vec<_> = ws.members.iter().filter(|m| m.name == package).collect();
            for member in &members {
                for target in &member.targets {
                    match target.kind {
                        TargetKind::Lib | TargetKind::Bin => {
                            stems.extend(stems_of(target.kind, &target.name));
                        }
                        TargetKind::Example => {
                            examples.extend(stems_of(TargetKind::Bin, &target.name));
                            examples.extend(stems_of(TargetKind::Lib, &target.name));
                        }
                        _ => {}
                    }
                }
            }
            if members.is_empty() {
                stems.extend(stems_of(TargetKind::Lib, &package));
            }
            Target {
                package,
                stems,
                examples,
            }
        })
        .collect())
}

/// `rel/name`.
fn join(rel: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = rel.to_vec();
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// What to remove of `targets` in the profile directory `base`.
fn in_profile_dir(held: &Held, base: &[u8], targets: &[Target]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let build = join(base, b"build");
    for (name, is_dir) in held.entries(&build) {
        if is_dir && targets.iter().any(|t| t.package.as_bytes() == name) {
            out.push(join(&build, &name));
        }
    }
    for (name, _) in held.entries(base) {
        if targets.iter().any(|t| is_artifact(&name, &t.stems)) {
            out.push(join(base, &name));
        }
    }
    let examples = join(base, b"examples");
    for (name, _) in held.entries(&examples) {
        if targets.iter().any(|t| is_artifact(&name, &t.examples)) {
            out.push(join(&examples, &name));
        }
    }
    out
}

/// The profile directories in `rel`: `profile` if given and there, else
/// every directory with a `build` directory in it.
fn profile_dirs(held: &Held, rel: &[u8], profile: Option<&str>) -> Vec<Vec<u8>> {
    held.entries(rel)
        .into_iter()
        .filter(|(name, is_dir)| {
            *is_dir
                && profile.is_none_or(|profile| profile.as_bytes() == name)
                && held
                    .entries(&join(rel, name))
                    .iter()
                    .any(|(inner, is_dir)| *is_dir && inner == b"build")
        })
        .map(|(name, _)| join(rel, &name))
        .collect()
}

/// Cleans one directory, the target directory or the build directory,
/// of what `args` name. `profiles` are the profile directories found so
/// far, to which this directory's are added: the files of a package are
/// looked for in all of them.
fn clean_held(
    session: &mut Session,
    held: Held,
    args: &CleanArgs,
    ws: &Workspace,
    profile_dir: Option<&str>,
    profiles: &mut Vec<Vec<u8>>,
) -> Result<Removed, Failure> {
    let dry_run = args.dry_run;
    let verbose = session.shell.verbosity() >= Verbosity::Verbose;
    let mut total = Removed::default();
    // No build may be running in what goes.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .open(held.path().join(LOCK_FILE))
        .ok();
    if let Some(file) = &lock
        && matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    {
        session
            .shell
            .status("Blocking", "waiting for file lock on build directory");
        file.lock()
            .map_err(|e| Failure::new(format!("cannot lock the build directory: {e}")))?;
    }

    let by_package = args.workspace || !args.packages.is_empty();
    let rels: Option<Vec<Vec<u8>>> = if args.doc {
        // Where `ship doc` writes: `doc`, and `<triple>/doc` for the
        // targets named.
        let mut rels = vec![b"doc".to_vec()];
        for triple in &args.targets {
            rels.push(join(target_name(triple).as_bytes(), b"doc"));
        }
        Some(rels)
    } else if by_package {
        let targets = targets(ws, args, session)?;
        // The host's directories.
        let mut places: Vec<Vec<u8>> = vec![Vec::new()];
        places.extend(
            args.targets
                .iter()
                .map(|triple| target_name(triple).as_bytes().to_vec()),
        );
        let mut rels = Vec::new();
        for place in places {
            for base in profile_dirs(&held, &place, profile_dir) {
                if !profiles.contains(&base) {
                    profiles.push(base);
                }
            }
        }
        for base in profiles.iter() {
            rels.extend(in_profile_dir(&held, base, &targets));
        }
        Some(rels)
    } else {
        profile_dir.map(|dir| vec![dir.as_bytes().to_vec()])
    };

    // With `-v`, what goes: each file of a dry run (as cargo lists
    // them), else what is removed as a whole.
    let mut seen = |path: &Path| {
        if verbose && dry_run {
            println!("{}", path.display());
        }
    };
    let shell = &mut session.shell;
    match rels {
        Some(rels) => {
            for rel in rels {
                if verbose && !dry_run {
                    let path = held.path().join(String::from_utf8_lossy(&rel).as_ref());
                    shell.status("Removing", path.display());
                }
                let removed = held.remove(&rel, dry_run, &mut seen);
                total.files += removed.files;
                total.bytes += removed.bytes;
                total.errors += removed.errors;
            }
        }
        None => {
            if verbose && !dry_run {
                shell.status("Removing", held.path().display());
            }
            total = held.remove_all(LOCK_FILE, lock, dry_run, &mut seen);
        }
    }
    Ok(total)
}

/// `ship clean`.
pub fn clean(session: &mut Session, args: &CleanArgs) -> Outcome {
    if args.doc && !args.packages.is_empty() {
        return Err(Failure::new("--doc cannot be used with -p"));
    }
    let cfg = &session.ctx.cfg;
    let mut ws =
        Workspace::load(&session.ctx.cwd, args.manifest_path.as_deref()).map_err(Failure::new)?;
    let profile_dir = match args.profile_name() {
        Some(name) => {
            profile::apply(cfg, &mut ws, name, &mut session.shell)?;
            Some(ws.profiles.dir_name(name).to_string())
        }
        None => None,
    };
    let dir = compile::configured_target_dir(cfg, &session.ctx.cwd, args.target_dir.as_deref());
    let held = match dir {
        Some(dir) => Held::open(&dir)?,
        None if cfg.ship_bool("target-dir") == Some(false) => {
            Held::open(&ws.root_dir.join("target"))?
        }
        None => Held::of_project(cfg, &ws.root_dir)?,
    };
    // The build directory first, when `build.build-dir` names another
    // than the target directory: cargo cleans both.
    let build = match compile::configured_build_dir(cfg, &ws.root_dir)? {
        Some(dir) if held.as_ref().is_none_or(|held| held.path() != dir) => Held::open(&dir)?,
        _ => None,
    };
    let dry_run = args.dry_run;
    let mut total = Removed::default();
    if build.is_none() && held.is_none() && (args.workspace || !args.packages.is_empty()) {
        // Nothing to clean, but a package that does not exist is still an
        // error.
        targets(&ws, args, session)?;
    }
    // The profile directories the build directory has: the target
    // directory's have no `build` to be known by.
    let mut profiles: Vec<Vec<u8>> = Vec::new();
    for held in build.into_iter().chain(held) {
        let removed = clean_held(
            session,
            held,
            args,
            &ws,
            profile_dir.as_deref(),
            &mut profiles,
        )?;
        total.files += removed.files;
        total.bytes += removed.bytes;
        total.errors += removed.errors;
    }

    let shell = &mut session.shell;
    if dry_run {
        shell.status("Summary", summary(&total));
        shell.warning("no files deleted due to --dry-run");
    } else {
        shell.status("Removed", summary(&total));
    }
    if total.errors > 0 {
        return Err(Failure::new(format!(
            "{} could not be removed",
            crate::ui::plural(usize::try_from(total.errors).unwrap_or(usize::MAX), "entry")
                .replace("entrys", "entries")
        )));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_summaries() {
        let removed = |files, bytes| Removed {
            files,
            bytes,
            errors: 0,
        };
        assert_eq!(summary(&removed(0, 0)), "0 files");
        assert_eq!(summary(&removed(1, 3)), "1 file, 3B total");
        assert_eq!(summary(&removed(5, 1434)), "5 files, 1.4KiB total");
        assert_eq!(summary(&removed(23, 4_718_592)), "23 files, 4.5MiB total");
    }

    #[test]
    fn artifacts_by_name() {
        let lib = stems_of(TargetKind::Lib, "my-lib");
        assert!(is_artifact(b"libmy_lib.rlib", &lib));
        assert!(is_artifact(b"libmy_lib.so", &lib));
        assert!(is_artifact(b"my_lib.dll", &lib));
        assert!(is_artifact(b"my_lib.dll.lib", &lib));
        assert!(!is_artifact(b"libmy_lib2.rlib", &lib));
        assert!(!is_artifact(b"libmy_lib.rlib.keep", &lib));
        let bin = stems_of(TargetKind::Bin, "my-app");
        assert!(is_artifact(b"my-app", &bin));
        assert!(is_artifact(b"my-app.exe", &bin));
        assert!(is_artifact(b"my_app.pdb", &bin));
        assert!(is_artifact(b"my-app.d", &bin));
        assert!(!is_artifact(b"my-apple", &bin));
        assert!(!is_artifact(b"build", &bin));
    }
}
