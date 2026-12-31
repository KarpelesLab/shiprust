//! From a command line to a finished build: the pipeline `build`, `check`,
//! `run` and `test` share.
//!
//! [`prepare`] does what does not depend on the targets: it selects the
//! toolchain, loads the workspace, settles the target directory, asks the
//! compiler who it is, resolves the dependencies (writing `Cargo.lock`
//! when it changed) and works out the packages the command is about.
//! [`build`] then takes the targets to build ([`super::select::targets`],
//! or the one binary of `ship run`), downloads what they need, resolves
//! the features, and runs the build.
//!
//! # Settings
//!
//! Each is read where cargo reads it, the first that is set:
//!
//! | what | from |
//! |------|------|
//! | target directory | `--target-dir`, `CARGO_TARGET_DIR`, `build.target-dir` (`CARGO_BUILD_TARGET_DIR`), then `ship`'s per-project directory ([`crate::target`]) |
//! | jobs | `-j`, `build.jobs` (`CARGO_BUILD_JOBS`), the number of processors |
//! | target | `--target`, `build.target` (`CARGO_BUILD_TARGET`) |
//! | extra compiler flags | `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, `target.<triple>.rustflags`, `target.<cfg>.rustflags`, `build.rustflags` |
//! | extra `rustdoc` flags | `CARGO_ENCODED_RUSTDOCFLAGS`, `RUSTDOCFLAGS`, `target.<triple>.rustdocflags`, `target.<cfg>.rustdocflags`, `build.rustdocflags` |
//! | runner ([`runner`]) | `target.<triple>.runner` (`CARGO_TARGET_<TRIPLE>_RUNNER`), `target.<cfg>.runner` |
//! | linker | `target.<triple>.linker` (`CARGO_TARGET_<TRIPLE>_LINKER`), `target.<cfg>.linker` |
//! | incremental | `CARGO_INCREMENTAL`, `build.incremental`, the profile |
//! | compiler wrappers | `RUSTC_WRAPPER`, `build.rustc-wrapper`; `RUSTC_WORKSPACE_WRAPPER`, `build.rustc-workspace-wrapper` |
//! | profiles | `Cargo.toml`, then the configuration, then `CARGO_PROFILE_<NAME>_<KEY>` ([`super::profile`]) |
//! | offline | `--offline`, `--frozen`, `net.offline` |
//!
//! # What differs from cargo
//!
//! - A relative `build.target-dir` is taken from the current directory
//!   (cargo: from the directory of the file that sets it).
//! - `--artifact-dir` and `--future-incompat-report` are refused as not
//!   supported yet, like what the command line parser refuses.
//! - The line ``Locking N packages to highest compatible versions`` is not
//!   followed by cargo's notes on versions that are behind the latest.

use super::report::ShellReporter;
use super::select::{self, Packages, Roots};
use super::{Failure, Outcome, Session};
use crate::build::{self, Intent, Mode};
use crate::cfgexpr::{CfgSet, Platform};
use crate::cli::{BuildArgs, Jobs, MessageFormat, Targets};
use crate::config::Config;
use crate::lock::PackageId;
use crate::manifest::{self, Edition, TargetKind, Workspace};
use crate::prio::Priority;
use crate::registry::{self, Registry};
use crate::resolve::{
    self, CliFeatures, Context, FeatureRequest, Location, Resolve, ResolveOptions, RustVersion,
    RustVersionPolicy, Sources, TargetCfg,
};
use crate::rustc::flags::{self, Tool};
use crate::ui::{self, Verbosity};
use crate::{gc, sched, target, toolchain};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use toml::Value;

/// What a command is about, before its targets are chosen.
pub struct Prepared {
    /// The workspace.
    pub ws: Workspace,
    /// Its resolved dependency graph.
    pub resolved: Resolve,
    /// The registry client, for the downloads.
    registry: Registry,
    /// The members the command line selects.
    pub packages: Packages,
    /// The toolchain.
    pub toolchain: toolchain::Selected,
    /// The compiler and the platforms of the build.
    compiler: build::Compiler,
    /// The target directory.
    target_dir: PathBuf,
    /// The build directory: the target directory unless `build.build-dir`
    /// names another.
    build_dir: PathBuf,
    /// The profile's name.
    profile: String,
    /// `--target`.
    target: Option<String>,
    /// The extra compiler flags.
    rustflags: Vec<String>,
    /// The extra arguments of `rustdoc`.
    rustdocflags: Vec<String>,
    /// What `ship doc` asks of the documentation.
    pub doc: build::DocOptions,
    /// What the documentation tests of `ship test` are run with.
    pub doctest: build::DoctestOptions,
    /// The program to compile the workspace members through, when the
    /// command brings its own (`ship clippy`).
    workspace_wrapper: Option<PathBuf>,
    /// The arguments for the compiler, or `rustdoc`, of the targets the
    /// command builds (`ship rustc`, `ship rustdoc`).
    pub extra_args: Vec<std::ffi::OsString>,
    /// The arguments for every compiler run of the selected packages
    /// (`ship fix --edition`).
    pub primary_args: BTreeMap<Edition, Vec<String>>,
    /// `ship rustc --crate-type`: the crate types of the one target the
    /// command builds, in place of the manifest's. Empty leaves them.
    pub crate_types: Vec<String>,
    /// Whether the command is about every library and binary of the packages
    /// although it selects its targets itself (`ship install` without
    /// `--bin` and the like): see [`build::Request::exhaustive`].
    pub exhaustive: bool,
    /// For a package that is built where its source keeps it and is not
    /// the user's to change (`ship install` from a registry or from git):
    /// the source its members are of, as package ids write it. They are
    /// then built as the packages of that source they are, not as local
    /// ones.
    foreign: Option<String>,
}

/// Where the JSON messages of a build go when a command reads them itself
/// instead of printing them (`ship fix`). Such a build shows no
/// diagnostic, warning or error, and does not say that it finished: the
/// command does, once it knows.
#[derive(Debug, Default)]
pub struct Capture {
    /// The messages, one line each, in the order they came.
    pub lines: std::sync::Mutex<Vec<String>>,
    /// Whether the build says what it compiles (`Checking foo v0.1.0`).
    pub announce: bool,
}

/// Whose priority to lower for a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lower {
    /// The whole of `ship`, and so what it starts after the build too
    /// (tests).
    Everything,
    /// The build alone, where that can be done: `ship run` goes on to
    /// become the program it built, which keeps the priority `ship` was
    /// started with.
    BuildOnly,
}

/// A value of the cargo configuration as text, whatever its type.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A list of arguments from the configuration: an array of strings, or one
/// string split at spaces.
fn arg_list(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().map(text).collect(),
        Value::String(text) => flags::split_flags(text),
        _ => Vec::new(),
    }
}

/// `target.<triple>.<key>`, then the first `target.<cfg(..)>.<key>` whose
/// expression holds for the platform.
fn target_setting(cfg: &Config, triple: &str, cfgs: Option<&CfgSet>, key: &str) -> Option<Value> {
    // The triple of the variable's name: upper case, `-` and `.` as `_`.
    if let Some(value) = cfg.cargo(&format!("target.{triple}.{key}")) {
        return Some(value);
    }
    let cfgs = cfgs?;
    let table = cfg.get("target")?.as_table()?;
    table
        .iter()
        .filter(|(name, _)| name.starts_with("cfg("))
        .filter(|(name, _)| Platform::parse(name).is_ok_and(|p| p.matches(triple, cfgs)))
        .find_map(|(_, value)| value.as_table()?.get(key).cloned())
}

impl Prepared {
    /// Makes this a build for clippy: the workspace members are compiled
    /// through `driver`. The build keeps what a workspace wrapper made of
    /// a member apart from what the compiler made of it (the wrapper is
    /// part of the unit's identity), and shares everything else.
    pub fn for_clippy(&mut self, driver: PathBuf) {
        self.workspace_wrapper = Some(driver);
    }
}

/// The program that runs what `prepared` builds for its target platform,
/// with the arguments that come before the executable: cargo's
/// `target.<triple>.runner` (`CARGO_TARGET_<TRIPLE>_RUNNER`), then the
/// first `target.'cfg(..)'.runner` that holds for the platform. `None`
/// when there is none, and the executable is run as it is.
///
/// The value is a list of strings or one string split at spaces. A program
/// written with a directory (`tools/run.sh`) and not from the root is, as
/// for cargo, from the directory that holds the `.cargo` of the file that
/// names it, or from the current directory when the command line or the
/// environment names it; a bare name is looked for in `PATH`.
pub(crate) fn runner(
    cfg: &Config,
    prepared: &Prepared,
) -> Result<Option<(PathBuf, Vec<String>)>, Failure> {
    let cfgs = cfg_set(&prepared.compiler.target)?;
    let triple = prepared.compiler.target.triple.as_str();
    let Some(value) = target_setting(cfg, triple, Some(&cfgs), "runner") else {
        return Ok(None);
    };
    let mut words = arg_list(&value).into_iter();
    let Some(program) = words.next() else {
        return Ok(None);
    };
    let mut program = PathBuf::from(program);
    if program.is_relative() && program.components().count() > 1 {
        // Where it was said: the triple's table, else the `cfg(..)` table
        // that was taken.
        let own = cfg.cargo(&format!("target.{triple}.runner")).is_some();
        let table = match own {
            true => Some(triple.to_string()),
            false => cfg
                .get("target")
                .and_then(Value::as_table)
                .and_then(|tables| {
                    let mut names = tables.iter().filter(|(name, table)| {
                        name.starts_with("cfg(")
                            && Platform::parse(name).is_ok_and(|p| p.matches(triple, &cfgs))
                            && table.get("runner").is_some()
                    });
                    names.next().map(|(name, _)| name.clone())
                }),
        };
        if let Some(table) = table {
            program = cfg.base_dir(&["target", &table, "runner"]).join(program);
        }
    }
    Ok(Some((program, words.collect())))
}

/// The colour choice in force as `rustdoc --test` takes it (`auto`,
/// `always` or `never`): `--color`, else the environment, else
/// `term.color`. `auto` leaves it to `rustdoc`, whose output is its own.
pub fn color_word(session: &Session) -> &'static str {
    use crate::rustc::color::{COLOR_ENV, ColorChoice};
    let named = |name: Option<String>| ColorChoice::from_name(name?.trim());
    session
        .global
        .color
        .or_else(|| {
            COLOR_ENV
                .iter()
                .find_map(|name| named(std::env::var(name).ok()))
        })
        .or_else(|| {
            let word = session.ctx.cfg.get("term.color")?.as_str()?;
            named(Some(word.to_string()))
        })
        .unwrap_or(ColorChoice::Auto)
        .as_str()
}

/// Whether the configuration has a `[target.'cfg(..)']` table at all.
fn has_cfg_tables(cfg: &Config) -> bool {
    cfg.get("target")
        .and_then(Value::as_table)
        .is_some_and(|table| table.keys().any(|name| name.starts_with("cfg(")))
}

fn cfg_set(info: &crate::rustc::target::TargetInfo) -> Result<CfgSet, Failure> {
    CfgSet::from_rustc(&info.cfg_lines.join("\n"))
        .map_err(|e| Failure::new(format!("cannot read the compiler's cfg values: {e}")))
}

/// The number of jobs: `-j`, else `build.jobs`, else one per processor.
fn job_count(cfg: &Config, flag: Option<Jobs>) -> Result<usize, Failure> {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    if let Some(jobs) = flag {
        return Ok(jobs.resolve(cpus));
    }
    let Some(value) = cfg.cargo("build.jobs") else {
        return Ok(cpus);
    };
    let invalid = || Failure::new(format!("invalid value for `build.jobs`: {}", text(&value)));
    let number = match &value {
        Value::Integer(n) => *n,
        Value::String(word) if word == "default" => return Ok(cpus),
        Value::String(number) => number.trim().parse().map_err(|_| invalid())?,
        _ => return Err(invalid()),
    };
    let jobs = match number {
        0 => return Err(Failure::new("jobs may not be 0")),
        n if n > 0 => Jobs::Count(u32::try_from(n).map_err(|_| invalid())?),
        n => Jobs::FewerThanCpus(u32::try_from(n.unsigned_abs()).map_err(|_| invalid())?),
    };
    Ok(jobs.resolve(cpus))
}

/// A boolean of cargo's configuration or environment.
fn flag_value(value: &Value) -> Option<bool> {
    match value {
        Value::Boolean(b) => Some(*b),
        Value::Integer(i) => Some(*i != 0),
        Value::String(s) => match s.as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A program named by the environment variable `var` or the configuration
/// key `key`; empty is none.
fn program(cfg: &Config, var: &str, key: &str) -> Option<PathBuf> {
    let value = match std::env::var_os(var) {
        Some(value) => value,
        None => cfg.cargo_str(key)?.into(),
    };
    (!value.is_empty()).then(|| PathBuf::from(value))
}

/// Where packages come from: crates.io through `registry`, and git
/// repositories through ship's git cache, whose fetches are said on
/// `shell` as cargo says them.
pub fn sources<'a>(registry: &'a Registry, shell: &'a RefCell<&mut ui::Shell>) -> Sources<'a> {
    let mut sources = Sources::with_registry(registry);
    let options = crate::git::Options {
        offline: registry.options().offline,
        quiet: true,
    };
    sources.enable_git(None, options);
    sources.on_git_fetch(Box::new(move |url| {
        shell
            .borrow_mut()
            .status("Updating", format_args!("git repository `{url}`"));
    }));
    sources.on_status(Box::new(move |verb, text| {
        shell.borrow_mut().status(verb, text);
    }));
    sources
}

/// The target directory the command line, the environment or the
/// configuration names (`--target-dir`, `CARGO_TARGET_DIR`,
/// `build.target-dir`); `None` leaves it to [`crate::target`].
pub fn configured_target_dir(cfg: &Config, cwd: &Path, flag: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = flag {
        return Some(cwd.join(dir));
    }
    let env = std::env::var_os("CARGO_TARGET_DIR").filter(|dir| !dir.is_empty());
    env.map(PathBuf::from)
        .or_else(|| cfg.cargo_str("build.target-dir").map(PathBuf::from))
        .map(|dir| cwd.join(dir))
}

/// The directory `build.build-dir` of the configuration names for the
/// workspace in `root`, as cargo works it out: relative to the directory
/// that holds the `.cargo` of the file that sets it (to the current
/// directory for the environment and `--config`), with `{workspace-root}`
/// and `{cargo-cache-home}` filled in. `None` without the key: the build
/// directory is then the target directory.
pub fn configured_build_dir(cfg: &Config, root: &Path) -> Result<Option<PathBuf>, Failure> {
    let Some(text) = cfg
        .cargo_str("build.build-dir")
        .filter(|dir| !dir.is_empty())
    else {
        return Ok(None);
    };
    if text.contains("{workspace-path-hash}") {
        return Err(Failure::new(
            "`{workspace-path-hash}` in `build.build-dir` is not supported yet",
        ));
    }
    let home = crate::config::cargo_home().unwrap_or_default();
    let known = "available template variables are `{workspace-root}`, `{cargo-cache-home}`";
    let filled = text
        .replace("{workspace-root}", &root.display().to_string())
        .replace("{cargo-cache-home}", &home.display().to_string());
    if let Some(open) = filled.find('{') {
        let name = filled[open..].split('}').next().unwrap_or_default();
        return Err(Failure::new(format!(
            "unexpected variable `{}` in build.build-dir path `{text}`\n\nhelp: {known}",
            name.trim_start_matches('{')
        )));
    }
    Ok(Some(cfg.base_dir(&["build", "build-dir"]).join(filled)))
}

/// Selects the toolchain, loads and resolves the workspace, and works out
/// which packages the command line is about.
pub fn prepare(
    session: &mut Session,
    args: &BuildArgs,
    intent: Intent,
) -> Result<Prepared, Failure> {
    prepare_from(session, args, intent, None)
}

/// [`prepare`] for a package of the source `source` (a registry, a git
/// commit) built from where that source keeps it, as `cargo install` builds
/// one: nothing is written there. The dependencies are resolved in memory,
/// from the package's own `Cargo.lock` with `--locked` and afresh
/// otherwise, and the package is built as a package of its source: its
/// status lines name the source, its lints are capped, its files are not
/// watched.
pub fn prepare_foreign(
    session: &mut Session,
    args: &BuildArgs,
    intent: Intent,
    source: &str,
) -> Result<Prepared, Failure> {
    prepare_from(session, args, intent, Some(source))
}

fn prepare_from(
    session: &mut Session,
    args: &BuildArgs,
    intent: Intent,
    foreign: Option<&str>,
) -> Result<Prepared, Failure> {
    let cfg = &session.ctx.cfg;
    let shell = &mut session.shell;
    if args.artifact_dir.is_some() {
        return Err(Failure::new("`--artifact-dir` is not supported yet"));
    }
    if args.future_incompat_report {
        return Err(Failure::new(
            "`--future-incompat-report` is not supported yet",
        ));
    }

    let toolchain = toolchain::select(&session.ctx)?;
    for warning in &toolchain.warnings {
        shell.warning(warning);
    }
    // What keeps every process of the build on the toolchain, the
    // programs `ship run` and `ship test` start included.
    for (name, value) in &toolchain.env {
        // SAFETY: `ship` has started no thread yet: the registry client,
        // the scheduler and the build thread all come later.
        unsafe { std::env::set_var(name, value) };
    }

    let mut ws =
        Workspace::load(&session.ctx.cwd, args.manifest_path.as_deref()).map_err(Failure::new)?;
    // What a crate of a registry says in its manifest is for its author,
    // as in cargo; a git repository is treated like the user's own files.
    if !foreign.is_some_and(|source| !source.starts_with("git+")) {
        super::deps::warn(shell, &ws, true);
    }
    let unsupported = ws.unsupported();
    if !unsupported.is_empty() {
        let lines: Vec<String> = unsupported.iter().map(|u| u.to_string()).collect();
        return Err(Failure::new(lines.join("\n")));
    }

    let profile = match args.profile_name() {
        Some(name) => name.to_string(),
        None if intent == Intent::Test => "test".to_string(),
        None if intent == Intent::Bench => "bench".to_string(),
        None => "dev".to_string(),
    };
    super::profile::apply(cfg, &mut ws, &profile, shell)?;

    let target_dir = match configured_target_dir(cfg, &session.ctx.cwd, args.target_dir.as_deref())
    {
        Some(dir) => dir,
        None => target::default_dir(cfg, &ws.root_dir)?,
    };
    let build_dir = configured_build_dir(cfg, &ws.root_dir)?.unwrap_or_else(|| target_dir.clone());

    let target = match &args.target {
        Some(target) => Some(target.clone()),
        None => match cfg.cargo("build.target") {
            None => None,
            Some(Value::String(target)) => Some(target),
            Some(Value::Array(list)) => match list.as_slice() {
                [] => None,
                [one] => Some(text(one)),
                _ => {
                    return Err(Failure::new(
                        "building for several targets at once (`build.target`) is not \
                         supported yet",
                    ));
                }
            },
            Some(other) => {
                return Err(Failure::new(format!(
                    "invalid value for `build.target`: {other}"
                )));
            }
        },
    };

    // Who the compiler is, then the flags (which may depend on its
    // platform), then what the platforms look like with them.
    let rustc = &toolchain.rustc;
    let plain =
        build::exec::query_compiler_in(&build_dir, rustc, None, &[]).map_err(Failure::new)?;
    let host_triple = plain.version.host.clone();
    let triple = target.clone().unwrap_or_else(|| host_triple.clone());
    let cfg_tables = has_cfg_tables(cfg);
    let probe = if cfg_tables && target.is_some() {
        Some(
            build::exec::query_compiler_in(&build_dir, rustc, target.as_deref(), &[])
                .map_err(Failure::new)?,
        )
    } else {
        None
    };
    let probed_cfg = match (&probe, cfg_tables) {
        (Some(compiler), _) => Some(cfg_set(&compiler.target)?),
        (None, true) => Some(cfg_set(&plain.host)?),
        (None, false) => None,
    };
    let rustflags = match flags::env_flags(Tool::Rustc, |name| std::env::var(name).ok()) {
        Some(flags) => flags,
        None => target_setting(cfg, &triple, probed_cfg.as_ref(), "rustflags")
            .or_else(|| cfg.cargo("build.rustflags"))
            .map(|value| arg_list(&value))
            .unwrap_or_default(),
    };
    // `rustdoc`'s own: `CARGO_ENCODED_RUSTDOCFLAGS`, `RUSTDOCFLAGS`,
    // `target.<triple>.rustdocflags`, `build.rustdocflags`.
    let rustdocflags = match flags::env_flags(Tool::Rustdoc, |name| std::env::var(name).ok()) {
        Some(flags) => flags,
        None => target_setting(cfg, &triple, probed_cfg.as_ref(), "rustdocflags")
            .or_else(|| cfg.cargo("build.rustdocflags"))
            .map(|value| arg_list(&value))
            .unwrap_or_default(),
    };
    let compiler = if rustflags.is_empty() && target.is_none() {
        plain
    } else {
        build::exec::query_compiler_in(&build_dir, rustc, target.as_deref(), &rustflags)
            .map_err(Failure::new)?
    };

    if foreign.is_none() && build::unused::supported(&compiler.version) {
        unused_build_dependencies(shell, &ws)?;
    }

    let mut options = registry::Options::from_config(cfg).map_err(Failure::new)?;
    options.offline |= session.global.is_offline();
    let registry = Registry::with_options(options);
    let version = &compiler.version;
    let lock_path = ws.root_dir.join("Cargo.lock");
    let previous = match std::fs::read_to_string(&lock_path) {
        // Not the user's lock file: only `--locked` asks for it.
        Ok(_) if foreign.is_some() && !session.global.is_locked() => None,
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Failure::new(format!(
                "failed to read {}: {e}",
                lock_path.display()
            )));
        }
    };
    if foreign.is_some() && session.global.is_locked() && previous.is_none() {
        let package = ws.current.map(|index| &ws.members[index]);
        let shown = match package {
            Some(package) => format!("{} v{}", package.name, package.version),
            None => ws.root_dir.display().to_string(),
        };
        shell.warning(format_args!("no Cargo.lock file published in {shown}"));
    }
    let resolve_options = ResolveOptions {
        // Without a lock file to hold to, `--locked` has nothing to say
        // of a package that is not the user's.
        locked: session.global.is_locked() && (foreign.is_none() || previous.is_some()),
        rust_version_policy: RustVersionPolicy::from_config(cfg),
        toolchain: Some(RustVersion {
            major: version.major,
            minor: version.minor,
            patch: version.patch,
        }),
        ..ResolveOptions::default()
    };
    let shared = RefCell::new(&mut *shell);
    let mut sources = sources(&registry, &shared);
    let resolved = resolve::resolve(
        &ws,
        previous.as_deref(),
        &mut sources,
        &resolve_options,
        &mut |_| {},
    )
    .map_err(Failure::new)?;
    drop(sources);
    // What the resolution warns about (unused `[patch]` entries) comes
    // before the lock is reported, as in cargo.
    for warning in resolved.warnings() {
        shell.warning(warning);
    }
    report_lock(shell, &resolved);
    if foreign.is_none() {
        resolved.write_lock().map_err(|e| {
            Failure::new(format!(
                "failed to write {}: {e}",
                resolved.lock_path().display()
            ))
        })?;
    }

    let (ids, scope) = select::packages(&resolved, &ws.root_dir, args, shell)?;
    // The manifest of a selected package that is not local comes with its
    // sources.
    let remote: Vec<PackageId> = ids
        .iter()
        .filter(|id| resolved.get(id).is_some_and(|p| p.manifest.is_none()))
        .cloned()
        .collect();
    let fetched = if remote.is_empty() {
        None
    } else {
        let shared = RefCell::new(&mut *shell);
        let mut sources = self::sources(&registry, &shared);
        let loaded = resolve::load_packages(&resolved, &remote, &mut sources, &mut |_| {});
        Some(loaded.map_err(Failure::new)?)
    };
    let mut members = Vec::with_capacity(ids.len());
    for id in ids {
        let manifest = resolved
            .get(&id)
            .and_then(|package| package.manifest.clone())
            .or_else(|| fetched.as_ref().and_then(|set| set.get(&id).cloned()))
            .ok_or_else(|| Failure::new(format!("package `{id}` has no manifest")))?;
        members.push(select::Member { id, manifest });
    }
    let packages = Packages { members, scope };
    Ok(Prepared {
        ws,
        resolved,
        registry,
        packages,
        toolchain,
        compiler,
        target_dir,
        build_dir,
        profile,
        target,
        rustflags,
        rustdocflags,
        doc: build::DocOptions::default(),
        doctest: build::DoctestOptions::default(),
        workspace_wrapper: None,
        extra_args: Vec::new(),
        primary_args: BTreeMap::new(),
        crate_types: Vec::new(),
        exhaustive: false,
        foreign: foreign.map(str::to_string),
    })
}

/// Says which members have build-dependencies and no build script to use
/// them: an error when their lints deny it. All the members, whichever the
/// command selects, as cargo does.
fn unused_build_dependencies(shell: &mut ui::Shell, ws: &Workspace) -> Result<(), Failure> {
    let width = ui::terminal_width();
    let mut denied = false;
    for package in &ws.members {
        let shown = build::unused::without_script(package, &ws.root_dir, shell.color(), width);
        let Some(shown) = shown else {
            continue;
        };
        shell.diagnostics(&shown.text);
        if shown.error {
            shell.error(shown.summary);
            denied = true;
        } else {
            shell.warning(shown.summary);
        }
    }
    if denied {
        return Err(Failure::silent(101));
    }
    Ok(())
}

/// Whether the target options select every library and binary, as far as
/// cargo looks: it does not count the programs named one by one.
fn exhaustive(targets: &Targets) -> bool {
    targets.is_default() || targets.all_targets || (targets.lib && targets.bins)
}

/// Says what changed in the lock file, as cargo does.
fn report_lock(shell: &mut ui::Shell, resolved: &Resolve) {
    super::update::report_sync(shell, resolved, false);
}

/// The identifier the build engine knows a package by.
fn build_id(prepared: &Prepared, id: &PackageId) -> build::PackageId {
    let package = prepared.resolved.get(id);
    let source = match package.map(|package| &package.summary.location) {
        // The package that is built from its source, and what it takes
        // by path from there (the other packages of a git repository).
        Some(Location::Path(_)) if prepared.foreign.is_some() => {
            prepared.foreign.clone().unwrap_or_default()
        }
        Some(Location::Path(dir)) => format!("path+{}", dir.display()),
        _ => match &id.source {
            Some(source) => source.to_string(),
            None => "path".to_string(),
        },
    };
    build::PackageId::new(id.name.clone(), id.version.to_string(), source)
}

fn build_dep_kind(kind: manifest::DepKind) -> build::DepKind {
    match kind {
        manifest::DepKind::Normal => build::DepKind::Normal,
        manifest::DepKind::Dev => build::DepKind::Dev,
        manifest::DepKind::Build => build::DepKind::Build,
    }
}

/// Whether building `roots` takes the dev-dependencies of their packages:
/// tests, examples and benchmarks do.
fn needs_dev(roots: &Roots) -> bool {
    roots.iter().flat_map(|(_, targets)| targets).any(|target| {
        matches!(target.mode, Mode::Test | Mode::CheckTest | Mode::Doctest)
            || matches!(
                target.kind,
                TargetKind::Example | TargetKind::Test | TargetKind::Bench
            )
    })
}

/// Builds `roots`: downloads what they need, resolves the features, and
/// runs the compilers. `Ok` holds what the build came to, failed or not;
/// `Err` is for a build that could not be started.
pub fn build(
    session: &mut Session,
    prepared: &Prepared,
    args: &BuildArgs,
    roots: Roots,
    lower: Lower,
) -> Result<build::Outcome, Failure> {
    let outcome = build_captured(session, prepared, args, roots, lower, None)?;
    if args.timings {
        super::timings::write(session, prepared, &outcome)?;
    }
    Ok(outcome)
}

/// The identifiers of the selected packages as the JSON messages of a
/// build name them (`package_id`).
pub fn message_ids(prepared: &Prepared) -> Vec<String> {
    prepared
        .packages
        .members
        .iter()
        .map(|member| build::message::package_id(&build_id(prepared, &member.id)))
        .collect()
}

/// The name of the profile of the build.
pub fn profile_name(prepared: &Prepared) -> String {
    prepared.profile.clone()
}

/// The target directory of the build.
pub fn target_dir(prepared: &Prepared) -> &Path {
    &prepared.target_dir
}

/// [`build`], with the JSON messages of the build kept in `capture` when
/// there is one, whatever `--message-format` says.
pub fn build_captured(
    session: &mut Session,
    prepared: &Prepared,
    args: &BuildArgs,
    roots: Roots,
    lower: Lower,
    capture: Option<&Capture>,
) -> Result<build::Outcome, Failure> {
    let cfg = &session.ctx.cfg;
    let shell = &mut session.shell;
    let resolved = &prepared.resolved;
    let compiler = &prepared.compiler;
    let dev = needs_dev(&roots);
    let selected: Vec<PackageId> = prepared
        .packages
        .members
        .iter()
        .map(|member| member.id.clone())
        .collect();
    // Features are resolved from workspace members: a selected package
    // that is not one gets what they give it.
    let is_member = |id: &PackageId| resolved.get(id).is_some_and(|package| package.member);
    let mut members: Vec<PackageId> = selected
        .iter()
        .filter(|id| is_member(id))
        .cloned()
        .collect();
    if members.is_empty() {
        members = resolved.default_members();
    }

    let host_cfg = cfg_set(&compiler.host)?;
    let target_cfg = cfg_set(&compiler.target)?;
    let host = TargetCfg {
        triple: &compiler.version.host,
        cfg: &host_cfg,
    };
    let target = TargetCfg {
        triple: prepared.target.as_deref().unwrap_or(&compiler.version.host),
        cfg: &target_cfg,
    };

    // The sources.
    let mut from: Vec<PackageId> = members.clone();
    from.extend(selected.iter().filter(|id| !is_member(id)).cloned());
    let needed = resolved.reachable(&from, dev, &[target, host]);
    let packages = super::deps::fetch_sources(shell, resolved, &prepared.registry, &needed)?;

    // The features.
    let cli = CliFeatures::parse(&args.features, args.all_features, args.no_default_features)
        .map_err(Failure::new)?;
    let request = FeatureRequest {
        members: &members,
        cli: &cli,
        dev,
        target,
        host,
    };
    let activation =
        resolve::resolve_features(resolved, &packages, &request).map_err(Failure::new)?;

    // The packages of the build.
    let mut inputs: Vec<build::PackageInput> = Vec::new();
    for active in activation.packages() {
        let side = build::Activation {
            features: active.features.clone(),
            deps: active
                .deps
                .iter()
                .map(|dep| build::Dep {
                    extern_name: dep.extern_name.clone(),
                    package: build_id(prepared, &dep.id),
                    kind: build_dep_kind(dep.kind),
                })
                .collect(),
        };
        let id = build_id(prepared, &active.id);
        let index = match inputs.iter().position(|input| input.id == id) {
            Some(index) => index,
            None => {
                let package = resolved.get(&active.id).ok_or_else(|| {
                    Failure::new(format!("package `{}` is not in the graph", active.id))
                })?;
                let manifest = packages.get(&active.id).ok_or_else(|| {
                    Failure::new(format!("package `{}` was not loaded", active.id))
                })?;
                let local = package.summary.location.is_path();
                let kind = if local && prepared.foreign.is_some() {
                    build::PackageKind::Registry
                } else if package.member {
                    build::PackageKind::Member
                } else if local {
                    build::PackageKind::Path
                } else {
                    build::PackageKind::Registry
                };
                let mut manifest = (**manifest).clone();
                // `ship rustc --crate-type`: the one target built.
                if !prepared.crate_types.is_empty()
                    && let Some((_, [only])) = roots
                        .iter()
                        .find(|(root, _)| *root == active.id)
                        .map(|(root, targets)| (root, targets.as_slice()))
                    && let Some(target) = manifest
                        .targets
                        .iter_mut()
                        .find(|target| target.kind == only.kind && target.name == only.name)
                {
                    target.crate_types.clone_from(&prepared.crate_types);
                }
                inputs.push(build::PackageInput {
                    id,
                    manifest,
                    kind,
                    registry: resolved.registry_name(&active.id),
                    target: None,
                    host: None,
                });
                inputs.len() - 1
            }
        };
        match active.context {
            Context::Target => inputs[index].target = Some(side),
            Context::Host => inputs[index].host = Some(side),
        }
    }
    for id in selected.iter().filter(|id| !is_member(id)) {
        let built = build_id(prepared, id);
        if !inputs.iter().any(|input| input.id == built) {
            return Err(Failure::new(format!(
                "package `{}` is not used by the workspace with these features on this platform: building it alone is not supported yet",
                id.name
            )));
        }
    }
    if !args.ignore_rust_version {
        check_rust_version(&inputs, &compiler.version)?;
    }

    let jobs = job_count(cfg, args.jobs)?;
    let mut sched_options = sched::Options::from_config(cfg);
    sched_options.jobs = jobs;
    sched_options.keep_going = args.keep_going;
    let priority = Priority::from_config(cfg);
    // The variable is `CARGO_INCREMENTAL`, without `BUILD`, and wins.
    let incremental = std::env::var("CARGO_INCREMENTAL")
        .ok()
        .map(Value::String)
        .or_else(|| cfg.cargo("build.incremental"));
    let host_triple = compiler.version.host.as_str();
    let linker_for = |triple: &str, cfgs: &CfgSet| {
        target_setting(cfg, triple, Some(cfgs), "linker").map(|value| PathBuf::from(text(&value)))
    };
    let request = build::Request {
        packages: inputs,
        roots: roots
            .into_iter()
            .map(|(id, targets)| build::Root {
                package: build_id(prepared, &id),
                targets,
            })
            .collect(),
        profile: prepared.profile.clone(),
        profiles: prepared.ws.profiles.clone(),
        target: prepared.target.clone(),
        target_dir: prepared.target_dir.clone(),
        build_dir: prepared.build_dir.clone(),
        workspace_root: prepared.ws.root_dir.clone(),
        sched: sched_options,
        verbosity: match shell.verbosity() {
            Verbosity::Quiet => build::Verbosity::Quiet,
            Verbosity::Normal => build::Verbosity::Normal,
            Verbosity::Verbose => build::Verbosity::Verbose,
            Verbosity::VeryVerbose => build::Verbosity::VeryVerbose,
        },
        color: shell.color(),
        short_messages: matches!(
            args.message_format,
            MessageFormat::Short | MessageFormat::Json { short: true, .. }
        ),
        json: match args.message_format {
            _ if capture.is_some() => Some(build::JsonOptions::default()),
            MessageFormat::Json {
                render_diagnostics,
                ansi,
                ..
            } => Some(build::JsonOptions {
                render_diagnostics,
                ansi,
            }),
            _ => None,
        },
        rustflags: prepared.rustflags.clone(),
        rustdocflags: prepared.rustdocflags.clone(),
        doc: prepared.doc.clone(),
        doctest: prepared.doctest.clone(),
        linker: linker_for(target.triple, &target_cfg),
        host_linker: prepared
            .target
            .as_ref()
            .and_then(|_| linker_for(host_triple, &host_cfg)),
        incremental: incremental.as_ref().and_then(flag_value),
        extra_args: prepared.extra_args.clone(),
        primary_args: prepared.primary_args.clone(),
        exhaustive: prepared.exhaustive || exhaustive(&args.targets),
        toolchain: build::Toolchain {
            rustc: prepared.toolchain.rustc.clone(),
            rustdoc: prepared.toolchain.rustdoc.clone().unwrap_or_else(|| {
                let name = format!("rustdoc{}", std::env::consts::EXE_SUFFIX);
                prepared.toolchain.rustc.with_file_name(name)
            }),
            wrapper: program(cfg, "RUSTC_WRAPPER", "build.rustc-wrapper"),
            workspace_wrapper: prepared.workspace_wrapper.clone().or_else(|| {
                program(
                    cfg,
                    "RUSTC_WORKSPACE_WRAPPER",
                    "build.rustc-workspace-wrapper",
                )
            }),
        },
        cargo_exe: None,
        priority,
    };

    // The build is about to start compilers: clean up behind older ones.
    gc::auto(&session.ctx);
    let mut reporter = ShellReporter::new(shell).capture(capture);
    let result = match lower {
        Lower::Everything => {
            priority.lower_self();
            build::build(&request, &mut reporter)
        }
        // Priorities belong to threads here: the build gets one of its
        // own, and this one keeps its priority for the program to run.
        Lower::BuildOnly if cfg!(target_os = "linux") => std::thread::scope(|scope| {
            let build = scope.spawn(|| {
                priority.lower_self();
                build::build(&request, &mut reporter)
            });
            build
                .join()
                .unwrap_or_else(|_| Err(build::Error::new("the build stopped unexpectedly")))
        }),
        // Elsewhere each compiler is given its priority as it is started,
        // and what cannot be given that way is lowered for the build.
        Lower::BuildOnly => {
            let _lowered = priority.lower_for_build();
            build::build(&request, &mut reporter)
        }
    };
    session.shell.finish_progress();
    result.map_err(Failure::new)
}

/// Refuses packages that need a newer compiler than the one in use, as
/// cargo does.
fn check_rust_version(
    packages: &[build::PackageInput],
    version: &crate::rustc::version::Version,
) -> Result<(), Failure> {
    let have = RustVersion {
        major: version.major,
        minor: version.minor,
        patch: version.patch,
    };
    let mut newer = Vec::new();
    for package in packages {
        let Some(text) = &package.manifest.rust_version else {
            continue;
        };
        if let Some(wanted) = RustVersion::parse(text)
            && !wanted.is_compatible_with(&have)
        {
            newer.push(format!(
                "  {}@{} requires rustc {text}",
                package.id.name, package.id.version
            ));
        }
    }
    if newer.is_empty() {
        return Ok(());
    }
    let noun = if newer.len() == 1 {
        "package"
    } else {
        "packages"
    };
    Err(Failure::new(format!(
        "rustc {} is not supported by the following {noun}:\n{}\n\
         Pass `--ignore-rust-version` to build anyway.",
        version.release,
        newer.join("\n")
    )))
}

/// What a build that did not succeed ends the command with.
pub fn failed(outcome: &build::Outcome) -> Failure {
    Failure::silent(u8::try_from(outcome.exit_code).unwrap_or(101))
}

/// `ship build` and `ship check`.
pub fn build_command(session: &mut Session, args: &BuildArgs, check: bool) -> Outcome {
    let intent = if check { Intent::Check } else { Intent::Build };
    let prepared = prepare(session, args, intent)?;
    let roots = select::targets(&prepared.packages, &args.targets, intent)?;
    let outcome = build(session, &prepared, args, roots, Lower::Everything)?;
    match outcome.status {
        build::Status::Success => Ok(ExitCode::SUCCESS),
        _ => Err(failed(&outcome)),
    }
}
