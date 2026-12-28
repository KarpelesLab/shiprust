//! The commands that only need the resolved dependency graph: `tree`,
//! `metadata`, `generate-lockfile`, `fetch`, `pkgid` and `locate-project`.
//!
//! None compiles anything. Each loads the workspace and resolves it as a
//! build would ([`load`]): the lock file is used, and written when it is
//! missing or out of date (an error with `--locked`), with cargo's lines
//! saying so. `generate-lockfile` alone forgets the lock file and resolves
//! anew, as `ship update` does.
//!
//! [`super::tree`] and [`super::metadata`] have the two large ones.

use super::spec::{self, Candidate};
use super::{Failure, Outcome, Session, select};
use crate::cfgexpr::CfgSet;
use crate::cli::{DepsCommand, FetchArgs, LocateArgs, LockfileArgs, PkgidArgs};
use crate::lock::PackageId;
use crate::manifest::{self, Workspace};
use crate::registry::{self, Registry};
use crate::resolve::{
    self, ALL_PLATFORMS, Location, LockStatus, PackageSet, Resolve, ResolveOptions,
    RustVersionPolicy, TargetCfg, Unlock,
};
use crate::{json, rustc, toolchain};
use std::cell::RefCell;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

/// Runs a command about the dependency graph.
pub fn run(session: &mut Session, command: DepsCommand) -> Outcome {
    match command {
        DepsCommand::Tree(args) => super::tree::tree(session, &args),
        DepsCommand::Metadata(args) => super::metadata::metadata(session, &args),
        DepsCommand::GenerateLockfile(args) => generate_lockfile(session, &args),
        DepsCommand::Fetch(args) => fetch(session, &args),
        DepsCommand::Pkgid(args) => pkgid(session, &args),
        DepsCommand::LocateProject(args) => locate_project(session, &args),
    }
}

/// A workspace and its resolved graph.
pub struct Graph {
    /// The workspace.
    pub ws: Workspace,
    /// Its dependency graph.
    pub resolved: Resolve,
    /// The registry client, for what is to download.
    pub registry: Registry,
}

/// Loads the workspace without resolving it, with its warnings said and
/// what it asks for that is not supported refused.
pub fn workspace(
    session: &mut Session,
    manifest_path: Option<&Path>,
) -> Result<Workspace, Failure> {
    let ws = Workspace::load(&session.ctx.cwd, manifest_path).map_err(Failure::new)?;
    for warning in ws.warnings() {
        session.shell.warning(warning);
    }
    let unsupported = ws.unsupported();
    if !unsupported.is_empty() {
        let lines: Vec<String> = unsupported.iter().map(|u| u.to_string()).collect();
        return Err(Failure::new(lines.join("\n")));
    }
    Ok(ws)
}

/// Loads and resolves the workspace as a build does, and writes the lock
/// file if it changed. `anew` forgets the lock file there is
/// (`generate-lockfile`); `ignore_rust_version` is the flag of that name.
pub fn load(
    session: &mut Session,
    manifest_path: Option<&Path>,
    anew: bool,
    ignore_rust_version: bool,
) -> Result<Graph, Failure> {
    let ws = workspace(session, manifest_path)?;
    let cfg = &session.ctx.cfg;
    let mut options = registry::Options::from_config(cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let offline = options.offline;
    let registry = Registry::with_options(options);
    let resolve_options = ResolveOptions {
        unlock: if anew {
            Unlock::Everything
        } else {
            Unlock::Nothing
        },
        find_latest: anew,
        locked: session.global.is_locked(),
        rust_version_policy: if ignore_rust_version {
            Some(RustVersionPolicy::Allow)
        } else {
            RustVersionPolicy::from_config(cfg)
        },
        toolchain: super::update::rustc_version(session),
    };
    let lock_path = ws.root_dir.join("Cargo.lock");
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
    let shell = &mut session.shell;
    let shared = RefCell::new(&mut *shell);
    let mut sources = super::compile::sources(&registry, &shared);
    let mut announced = offline;
    let resolved = resolve::resolve(
        &ws,
        previous.as_deref(),
        &mut sources,
        &resolve_options,
        &mut |_| {
            if !std::mem::replace(&mut announced, true) {
                shared.borrow_mut().status("Updating", "crates.io index");
            }
        },
    )
    .map_err(Failure::new)?;
    drop(sources);
    for warning in resolved.warnings() {
        shell.warning(warning);
    }

    // What changed in the lock file, as cargo says it.
    let listed = |id: &&PackageId| resolved.get(id).is_some_and(|package| !package.member);
    let shown = |id: &PackageId| match resolved.get(id) {
        Some(package) if package.summary.is_local() => package.summary.describe(),
        _ => super::update::shown(id),
    };
    if anew || resolved.lock_status() == LockStatus::Created {
        let count = resolved.packages().iter().filter(|p| !p.member).count();
        if count > 0 {
            super::update::locking(shell, count);
        }
        // Of a new lock file cargo names what is behind the newest version.
        for package in resolved.packages() {
            if let Some(latest) = resolved.latest(&package.id) {
                shell.status(
                    "Adding",
                    format_args!("{} (available: v{latest})", shown(&package.id)),
                );
            }
        }
    } else if resolved.lock_status() == LockStatus::Updated {
        let (added, _) = resolved.lock_changes();
        let count = added.iter().filter(listed).count();
        if count > 0 {
            super::update::locking(shell, count);
        }
        for id in added.iter().filter(listed) {
            shell.status("Adding", shown(id));
        }
    }
    resolved.write_lock().map_err(|e| {
        Failure::new(format!(
            "failed to write {}: {e}",
            resolved.lock_path().display()
        ))
    })?;
    Ok(Graph {
        ws,
        resolved,
        registry,
    })
}

/// A platform: its triple and what the compiler says of it.
pub struct Platform {
    /// The target triple.
    pub triple: String,
    /// `rustc --print cfg` for it.
    pub cfg: CfgSet,
}

impl Platform {
    /// Every platform at once: see [`ALL_PLATFORMS`].
    pub fn all() -> Platform {
        Platform {
            triple: ALL_PLATFORMS.to_string(),
            cfg: CfgSet::default(),
        }
    }

    /// The platform as the resolver takes it.
    pub fn target_cfg(&self) -> TargetCfg<'_> {
        TargetCfg {
            triple: &self.triple,
            cfg: &self.cfg,
        }
    }
}

/// Asks the selected compiler about the host and about each of `targets`.
pub fn platforms(
    session: &Session,
    targets: &[String],
) -> Result<(Platform, Vec<Platform>), Failure> {
    let selected = toolchain::select(&session.ctx)?;
    let mut cache = rustc::cache::Cache::disabled();
    let version =
        rustc::version::Version::query(&selected.rustc, &mut cache).map_err(Failure::new)?;
    let mut query = |target: Option<&str>| -> Result<Platform, Failure> {
        let info = rustc::target::TargetInfo::query(
            &selected.rustc,
            &version.host,
            target,
            &[],
            &mut cache,
        )
        .map_err(Failure::new)?;
        let cfg = CfgSet::from_rustc(&info.cfg_lines.join("\n"))
            .map_err(|e| Failure::new(format!("cannot read the compiler's cfg values: {e}")))?;
        Ok(Platform {
            triple: target.unwrap_or(&version.host).to_string(),
            cfg,
        })
    };
    let host = query(None)?;
    let mut out = Vec::new();
    for target in targets {
        out.push(query(Some(target))?);
    }
    Ok((host, out))
}

/// Has the code of `ids` on disk and their manifests read, saying what
/// is downloaded as a build does.
pub fn load_packages(
    session: &mut Session,
    graph: &Graph,
    ids: &[PackageId],
) -> Result<PackageSet, Failure> {
    let shell = &mut session.shell;
    let shared = RefCell::new(&mut *shell);
    let mut sources = super::compile::sources(&graph.registry, &shared);
    let before = graph.registry.stats();
    let started = Instant::now();
    let mut announced = false;
    let loaded = resolve::load_packages(&graph.resolved, ids, &mut sources, &mut |progress| {
        let mut shell = shared.borrow_mut();
        if progress.bytes > 0 && !std::mem::replace(&mut announced, true) {
            shell.status("Downloading", "crates ...");
        }
        if announced {
            shell.download_progress(progress.done, progress.total, progress.bytes);
        }
    });
    drop(sources);
    shell.finish_progress();
    let packages = loaded.map_err(Failure::new)?;
    let after = graph.registry.stats();
    let downloaded = after.crate_downloads - before.crate_downloads;
    if downloaded > 0 {
        shell.downloaded(
            usize::try_from(downloaded).unwrap_or(usize::MAX),
            after.crate_bytes - before.crate_bytes,
            started.elapsed(),
        );
    }
    Ok(packages)
}

/// `ship generate-lockfile`.
fn generate_lockfile(session: &mut Session, args: &LockfileArgs) -> Outcome {
    load(
        session,
        args.manifest_path.as_deref(),
        true,
        args.ignore_rust_version,
    )?;
    Ok(ExitCode::SUCCESS)
}

/// `ship fetch`: everything the workspace depends on, or what the
/// platforms of `--target` need of it.
fn fetch(session: &mut Session, args: &FetchArgs) -> Outcome {
    let graph = load(session, args.manifest_path.as_deref(), false, false)?;
    let members: Vec<PackageId> = graph.resolved.members().map(|p| p.id.clone()).collect();
    let ids = if args.targets.is_empty() {
        let all = Platform::all();
        graph
            .resolved
            .reachable(&members, true, &[all.target_cfg()])
    } else {
        let (host, targets) = platforms(session, &args.targets)?;
        let mut cfgs: Vec<TargetCfg<'_>> = targets.iter().map(Platform::target_cfg).collect();
        cfgs.push(host.target_cfg());
        graph.resolved.reachable(&members, true, &cfgs)
    };
    load_packages(session, &graph, &ids)?;
    Ok(ExitCode::SUCCESS)
}

/// A package as cargo's package id specifications name it:
/// `path+file:///dir#name@1.0.0`, `registry+URL#name@1.0.0`,
/// `git+URL?branch=b#name@1.0.0`; `#1.0.0` alone when the name is the last
/// part of the URL.
pub fn package_spec(resolved: &Resolve, id: &PackageId) -> String {
    match resolved.get(id) {
        Some(package) => package_spec_of(&package.summary.location, id),
        None => id.to_string(),
    }
}

/// [`package_spec`] of the package `id` that is at `location`.
pub fn package_spec_of(location: &Location, id: &PackageId) -> String {
    let url = match location {
        Location::Path(dir) => format!("path+{}", file_url(dir)),
        Location::Remote(source) => {
            // Without the commit: the fragment is the package.
            let text = source.without_precise().to_string();
            text.split('#').next().unwrap_or(&text).to_string()
        }
    };
    let last = url
        .split(['?', '#'])
        .next()
        .unwrap_or(&url)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if last == id.name {
        format!("{url}#{}", id.version)
    } else {
        format!("{url}#{}@{}", id.name, id.version)
    }
}

/// The `file://` URL of an absolute path, as cargo writes it.
pub fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    if !text.starts_with('/') {
        url.push('/');
    }
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'/'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b':'
            | b'@'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'=' => url.push(byte as char),
            other => url.push_str(&format!("%{other:02X}")),
        }
    }
    url
}

/// `ship pkgid`: the specification of the package named, or of the
/// current one.
fn pkgid(session: &mut Session, args: &PkgidArgs) -> Outcome {
    let graph = load(session, args.manifest_path.as_deref(), false, false)?;
    let resolved = &graph.resolved;
    let id = match &args.spec {
        Some(text) => {
            let candidates: Vec<Candidate<'_>> = select::candidates(resolved);
            spec::find(text, &candidates)?.clone()
        }
        None => match resolved.current() {
            Some(index) => resolved.packages()[index].id.clone(),
            None => {
                return Err(Failure::new(format!(
                    "manifest path `{}` is a virtual manifest, but this command requires \
                     running against an actual package in this workspace",
                    graph.ws.root_manifest.display()
                )));
            }
        },
    };
    println!("{}", package_spec(resolved, &id));
    Ok(ExitCode::SUCCESS)
}

/// `ship locate-project`: where the manifest is.
fn locate_project(session: &mut Session, args: &LocateArgs) -> Outcome {
    let cwd = &session.ctx.cwd;
    let manifest = match &args.manifest_path {
        Some(path) => {
            let path = cwd.join(path);
            if path.file_name() != Some(std::ffi::OsStr::new("Cargo.toml")) {
                return Err(Failure::new(
                    "the manifest-path must be a path to a Cargo.toml file",
                ));
            }
            if !path.is_file() {
                return Err(Failure::new(format!(
                    "manifest path `{}` does not exist",
                    path.display()
                )));
            }
            path
        }
        None => manifest::find_manifest(cwd).ok_or_else(|| {
            Failure::new(format!(
                "could not find `Cargo.toml` in `{}` or any parent directory",
                cwd.display()
            ))
        })?,
    };
    let manifest = if args.workspace {
        Workspace::load(cwd, args.manifest_path.as_deref())
            .map_err(Failure::new)?
            .root_manifest
    } else {
        manifest
    };
    if args.plain {
        println!("{}", manifest.display());
    } else {
        let mut out = String::from("{\"root\":");
        json::write_string(&mut out, &manifest.to_string_lossy());
        out.push('}');
        println!("{out}");
    }
    Ok(ExitCode::SUCCESS)
}
