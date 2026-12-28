//! Picks the toolchain to build with, including `ship +toolchain ...`.
//!
//! Two entry points live here while `ship` moves from running cargo to
//! running the compiler itself: [`select`] picks the toolchain and returns
//! its `rustc` and `rustdoc` with no cargo involved (see "Selecting a
//! compiler" below), and [`command`] is the older one that returns the real
//! cargo to run (everything up to that section describes it).
//!
//! `ship` understands rustup's `+toolchain` syntax by itself: neither the
//! `rustup` binary nor its `cargo`/`rustc` proxies have to be installed, only
//! the toolchains, in `$RUSTUP_HOME/toolchains` (default
//! `~/.rustup/toolchains`).
//!
//! # `ship +<spec> ...`
//!
//! `<spec>` is matched against the names of the installed toolchains. The
//! first rule that matches wins:
//!
//! 1. The exact name: `+stable-x86_64-unknown-linux-gnu`, or a custom
//!    toolchain made with `rustup toolchain link` such as `+mytoolchain`.
//! 2. `<channel>[-<date>][-<triple>]`, where the channel is `stable`, `beta`,
//!    `nightly` or a version (`1.95`, `1.95.0`, `1.96.0-beta.2`) and the date
//!    is `YYYY-MM-DD`, as in `+nightly`, `+nightly-2026-01-01` or `+1.95`:
//!    - Without a triple, the toolchain for the host is used: the triple
//!      `ship` was built for (a musl build of `ship` also accepts the gnu
//!      toolchains).
//!    - The triple may be partial, as with rustup: `+stable-msvc`,
//!      `+nightly-i686`, `+stable-x86_64-gnu`. Its parts must appear in this
//!      order in the triple of the toolchain; when several toolchains
//!      qualify, the one closest to the host wins.
//!    - A two-part version such as `+1.95` selects the toolchain installed
//!      under that name (`1.95-<host>`) if there is one, and otherwise the
//!      highest installed patch release (`1.95.2-<host>` over
//!      `1.95.0-<host>`). A full version such as `+1.95.0` only matches
//!      itself.
//!
//! If the toolchain is not installed, `ship` downloads and installs it
//! itself from the Rust distribution server, into `$RUSTUP_HOME/toolchains`
//! under the name rustup would give it (see the `install` module, and
//! `[ship] auto-install`). When that is turned off, or the name is not one
//! the server knows (a custom toolchain), `ship` hands over to rustup if it
//! is there: to a rustup `cargo` proxy (`cargo +<spec> ...`, the one on
//! `PATH` or in `$CARGO_HOME/bin`), otherwise to
//! `rustup run --install <spec> cargo ...`. Without rustup, `ship` fails and
//! lists the installed toolchains.
//!
//! # Without `+<spec>`
//!
//! 1. `[ship] cargo = "/path/to/cargo"` (or `SHIP_CARGO`) is run as it is.
//! 2. Otherwise the default cargo is the first `cargo` on `PATH` that is not
//!    `ship` itself (so `ship` can be installed or aliased as `cargo`).
//! 3. If that cargo is a rustup proxy, it is run as it is: rustup applies
//!    its own rules (`RUSTUP_TOOLCHAIN`, `rustup override`,
//!    `rust-toolchain.toml`, the default toolchain) and can install missing
//!    toolchains and components.
//! 4. Otherwise (a plain cargo, such as a distribution package, or none)
//!    `ship` applies rustup's rules itself, in rustup's order:
//!    - the `RUSTUP_TOOLCHAIN` environment variable (a name as after `+`, or
//!      an absolute path to a toolchain);
//!    - walking up from the current directory, in each directory: a
//!      `rustup override` set for it (`settings.toml` in `$RUSTUP_HOME`),
//!      then a `rust-toolchain` file (a toolchain name alone, or TOML), then
//!      a `rust-toolchain.toml` file (`[toolchain]` with `channel = "..."`
//!      or `path = "..."`). The `components`, `targets` and `profile` keys
//!      are ignored, and nothing is installed for a toolchain requested
//!      this way: only `+<spec>` installs.
//!
//!    The toolchain found is run as with `+<spec>`. If it is not installed
//!    or the file cannot be read, `ship` warns and runs the default cargo,
//!    as that cargo alone would have done. The warning is omitted when no
//!    rustup toolchain is installed at all, unless `RUSTUP_TOOLCHAIN` asked
//!    for one. `ship` does not install toolchains for these implicit
//!    requests.
//! 5. With no toolchain requested, the default cargo is run. If there is no
//!    cargo on `PATH`, rustup's default toolchain (`default_toolchain` in
//!    `settings.toml`) is used.
//!
//! # How a toolchain is run
//!
//! `ship` runs `<toolchain>/bin/cargo` directly, with the part of the
//! environment a rustup proxy would set that keeps the whole build on that
//! toolchain:
//!
//! - `RUSTUP_TOOLCHAIN=<name>` (the path, for a toolchain given by path):
//!   rustup proxies started by cargo or by build scripts (`rustc`, `rustdoc`,
//!   `cargo-clippy`, a nested `cargo`, ...) then select the same toolchain,
//!   and so does a nested `ship`.
//! - `<toolchain>/lib` is put first in `LD_LIBRARY_PATH`
//!   (`DYLD_FALLBACK_LIBRARY_PATH` on macOS; nothing on Windows).
//! - If the `rustc` on `PATH` is not a rustup proxy (or there is none),
//!   `<toolchain>/bin` is put first in `PATH`, so that cargo finds the
//!   `rustc`, `rustdoc`, `cargo-clippy` and `cargo-fmt` of the toolchain.
//!   When it is a proxy, `PATH` is left alone, as rustup does, so that
//!   `cargo +other` keeps working in build scripts.
//!
//! A custom toolchain without a cargo of its own (a linked compiler build)
//! borrows the cargo of the installed `nightly`, `beta` or `stable`
//! toolchain, in that order, as rustup does.
//!
//! # Selecting a compiler
//!
//! [`select`] answers "which `rustc` builds this?" for the build engine. The
//! first rule that applies wins:
//!
//! 1. `ship +<spec>`, matched against the installed toolchains as above.
//! 2. `[ship] rustc = "/path/to/rustc"` (or `SHIP_RUSTC`): that compiler as
//!    it is, with the `rustdoc` next to it. It must not be a rustup proxy.
//! 3. The `RUSTUP_TOOLCHAIN` environment variable (a name, or an absolute
//!    path to a toolchain).
//! 4. Walking up from the current directory: a `rustup override`, then a
//!    `rust-toolchain` file, then a `rust-toolchain.toml` file, as above.
//! 5. rustup's default toolchain (`default_toolchain` in `settings.toml`).
//! 6. The first `rustc` on `PATH`, if it is not a rustup proxy (a
//!    distribution's compiler). A proxy there is never run: with rules 3 to
//!    5 applied, what it would select has been selected already.
//! 7. The `stable` toolchain for the host.
//!
//! A toolchain that rules 1, 3, 4, 5 or 7 name and that is not installed is
//! downloaded and installed by `ship` (the `install` module), unless
//! `[ship] auto-install` is `false` or the name is not one the distribution
//! server has (a custom toolchain): then selection fails, saying what asked
//! for the toolchain. Nothing falls back to another compiler than the one
//! asked for. The `components`, `targets` and `profile` (`minimal` or
//! `default`) of a toolchain file are passed to that installation; when the
//! toolchain is already installed, they are not added to it, and a target of
//! the file without a standard library there is reported in
//! [`Selected::warnings`].
//!
//! The compiler returned is always a real one, never a rustup proxy: what is
//! known about a compiler is cached by the path, size and modification time
//! of its binary. [`Selected::env`] is the environment that keeps compiler,
//! build script and test processes on the same toolchain, as described under
//! "How a toolchain is run"; it is empty for a compiler found by rules 2
//! and 6.

use crate::Ctx;
use std::env::consts::EXE_SUFFIX;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The command for the real cargo, for the toolchain this invocation asks for.
pub fn command(ctx: &Ctx) -> Result<Command, String> {
    let env = Env::from_process(ctx);
    if let Some(spec) = ctx.toolchain.as_deref() {
        install_missing(ctx, &env, spec)?;
    }
    let (plan, warning) = plan(&env, ctx.toolchain.as_deref())?;
    if let Some(warning) = warning {
        eprintln!("ship: warning: {warning}");
    }
    Ok(plan.into_command(&env))
}

/// Downloads and installs the toolchain `ship +spec` asks for when it is not
/// installed, so that planning then finds it. Does nothing when it is already
/// there, when `[ship] auto-install` is off, or when `spec` is not something
/// the distribution server has (a custom toolchain name): planning then falls
/// back to rustup, or reports the toolchain as missing.
fn install_missing(ctx: &Ctx, env: &Env, spec: &str) -> Result<(), String> {
    let installed = env.installed();
    if env
        .locate(&Request::Name(spec.to_string()), &installed)
        .is_some()
    {
        return Ok(());
    }
    let (Some(home), Some(host)) = (&env.rustup_home, env.hosts.first()) else {
        return Ok(());
    };
    if parse_name(spec).is_none() {
        return Ok(());
    }
    if ctx.cfg.ship_bool("auto-install") == Some(false) {
        return Ok(());
    }
    crate::install::install(&ctx.cfg, spec, host, home).map(drop)
}

/// What the choice of cargo depends on, besides the `+toolchain` argument.
#[derive(Debug, Default, Clone)]
struct Env {
    /// The host triple of the toolchains to prefer, then acceptable
    /// alternatives.
    hosts: Vec<String>,
    /// `$RUSTUP_HOME`, or `~/.rustup`.
    rustup_home: Option<PathBuf>,
    /// `$CARGO_HOME`, or `~/.cargo`.
    cargo_home: Option<PathBuf>,
    /// `$PATH`.
    path: Option<OsString>,
    /// The canonical path of this executable, never to be run as cargo.
    self_exe: Option<PathBuf>,
    /// The directory `ship` was started in.
    cwd: PathBuf,
    /// `$RUSTUP_TOOLCHAIN`.
    env_toolchain: Option<String>,
    /// `[ship] cargo`.
    cargo_override: Option<PathBuf>,
    /// `[ship] rustc`.
    rustc_override: Option<PathBuf>,
}

/// The host triples for a `ship` built for `target`. A musl `ship` usually
/// runs on a system whose rustup toolchains are the gnu ones.
fn host_triples(target: &str) -> Vec<String> {
    let mut hosts = vec![target.to_string()];
    if target.contains("-linux-musl") {
        hosts.push(target.replace("-linux-musl", "-linux-gnu"));
    }
    hosts
}

/// The host triple: the target `ship` was built for. Toolchains installed
/// for it are named `<channel>-<host triple>`.
pub fn host_triple() -> &'static str {
    env!("SHIP_HOST")
}

/// `$RUSTUP_HOME`, or `~/.rustup`: where rustup keeps its toolchains (in
/// `toolchains/<name>`) and its `settings.toml`.
pub fn rustup_home() -> Option<PathBuf> {
    match std::env::var_os("RUSTUP_HOME") {
        Some(home) if !home.is_empty() => Some(PathBuf::from(home)),
        _ => Some(std::env::home_dir()?.join(".rustup")),
    }
}

impl Env {
    fn from_process(ctx: &Ctx) -> Env {
        Env {
            hosts: host_triples(host_triple()),
            rustup_home: rustup_home(),
            cargo_home: crate::config::cargo_home(),
            path: std::env::var_os("PATH"),
            self_exe: std::env::current_exe()
                .ok()
                .map(|exe| exe.canonicalize().unwrap_or(exe)),
            cwd: ctx.cwd.clone(),
            env_toolchain: std::env::var("RUSTUP_TOOLCHAIN")
                .ok()
                .filter(|v| !v.is_empty()),
            cargo_override: ctx
                .cfg
                .ship_str("cargo")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            rustc_override: ctx
                .cfg
                .ship_str("rustc")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
        }
    }

    fn toolchains_dir(&self) -> Option<PathBuf> {
        Some(self.rustup_home.as_ref()?.join("toolchains"))
    }

    /// The names of the installed toolchains, sorted.
    fn installed(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .toolchains_dir()
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    /// rustup's `settings.toml`, if it exists and parses.
    fn settings(&self) -> Option<toml::Table> {
        let file = self.rustup_home.as_ref()?.join("settings.toml");
        std::fs::read_to_string(file).ok()?.parse().ok()
    }

    fn is_self(&self, file: &Path) -> bool {
        match (&self.self_exe, file.canonicalize()) {
            (Some(exe), Ok(file)) => *exe == file,
            _ => false,
        }
    }

    /// The first executable `name` on `PATH` that is not `ship` itself.
    fn find_on_path(&self, name: &str) -> Option<PathBuf> {
        let file_name = format!("{name}{EXE_SUFFIX}");
        std::env::split_paths(self.path.as_ref()?)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join(&file_name))
            .find(|file| is_executable(file) && !self.is_self(file))
    }

    /// `name` in `$CARGO_HOME/bin`, if it is an executable other than `ship`.
    fn in_cargo_home(&self, name: &str) -> Option<PathBuf> {
        let file = self
            .cargo_home
            .as_ref()?
            .join("bin")
            .join(format!("{name}{EXE_SUFFIX}"));
        (is_executable(&file) && !self.is_self(&file)).then_some(file)
    }

    /// Finds an installed toolchain.
    fn locate(&self, request: &Request, installed: &[String]) -> Option<Toolchain> {
        match request {
            Request::Name(spec) => {
                let name = resolve(spec, installed, &self.hosts)?;
                Some(Toolchain {
                    name: name.to_string(),
                    dir: self.toolchains_dir()?.join(name),
                })
            }
            Request::Path(dir) => dir.is_dir().then(|| Toolchain {
                name: dir.to_string_lossy().into_owned(),
                dir: dir.clone(),
            }),
        }
    }

    /// The plan to run the cargo of an installed toolchain directly.
    fn direct(&self, toolchain: Toolchain, installed: &[String]) -> Result<Plan, String> {
        let cargo = toolchain.cargo().or_else(|| {
            // As rustup does for custom toolchains without cargo.
            ["nightly", "beta", "stable"].iter().find_map(|channel| {
                self.locate(&Request::Name(channel.to_string()), installed)?
                    .cargo()
            })
        });
        let Some(cargo) = cargo else {
            return Err(format!(
                "toolchain '{}' has no cargo, and no nightly, beta or stable toolchain is installed to borrow one from",
                toolchain.name
            ));
        };
        Ok(Plan::Direct {
            cargo,
            toolchain,
            path_bin: !self.rustc_is_proxied(),
        })
    }

    /// Whether the `rustc` on `PATH` is a rustup proxy: it then follows
    /// `RUSTUP_TOOLCHAIN`, and `PATH` is left alone.
    fn rustc_is_proxied(&self) -> bool {
        self.find_on_path("rustc")
            .is_some_and(|rustc| is_rustup_proxy(&rustc))
    }

    /// The environment that keeps a process and its children on `toolchain`:
    /// `RUSTUP_TOOLCHAIN`, the library search path and, with `path_bin`,
    /// `PATH` (see "How a toolchain is run" in the module documentation).
    fn toolchain_env(&self, toolchain: &Toolchain, path_bin: bool) -> Vec<(OsString, OsString)> {
        let mut vars = vec![("RUSTUP_TOOLCHAIN".into(), OsString::from(&toolchain.name))];
        if let Some((var, fallback)) = LIBRARY_PATH {
            let current = std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .or_else(|| fallback.map(OsString::from));
            let lib = toolchain.dir.join("lib");
            if let Some(value) = prepend_path(&lib, current.as_deref()) {
                vars.push((var.into(), value));
            }
        }
        if path_bin
            && let Some(value) = prepend_path(&toolchain.dir.join("bin"), self.path.as_deref())
        {
            vars.push(("PATH".into(), value));
        }
        vars
    }

    /// The message for a toolchain (`what`) that is not installed.
    fn not_installed(&self, what: &str, installed: &[String]) -> String {
        let dir = self
            .toolchains_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| "an unknown rustup home".to_string());
        if installed.is_empty() {
            format!("{what} is not installed (no toolchains in {dir})")
        } else {
            format!(
                "{what} is not installed; installed toolchains (in {dir}): {}",
                installed.join(", ")
            )
        }
    }
}

/// A toolchain asked for.
#[derive(Debug, Clone, PartialEq)]
enum Request {
    /// A name, as given after `+`.
    Name(String),
    /// The directory of a toolchain.
    Path(PathBuf),
}

/// An installed toolchain.
#[derive(Debug, Clone, PartialEq)]
struct Toolchain {
    /// The value for `RUSTUP_TOOLCHAIN`: the name of the toolchain, or its
    /// path if it is not in the rustup home.
    name: String,
    dir: PathBuf,
}

impl Toolchain {
    fn cargo(&self) -> Option<PathBuf> {
        let cargo = self.dir.join("bin").join(format!("cargo{EXE_SUFFIX}"));
        is_executable(&cargo).then_some(cargo)
    }
}

/// How to run cargo.
#[derive(Debug, Clone, PartialEq)]
enum Plan {
    /// Run this cargo as it is.
    Plain(PathBuf),
    /// Run the cargo of an installed toolchain (or a borrowed one), with the
    /// environment set for that toolchain.
    Direct {
        cargo: PathBuf,
        toolchain: Toolchain,
        /// Whether to put the `bin` directory of the toolchain on `PATH`.
        path_bin: bool,
    },
    /// Run a rustup cargo proxy as `cargo +spec`.
    Proxy { cargo: PathBuf, spec: String },
    /// Run `rustup run --install spec cargo`.
    RustupRun { rustup: PathBuf, spec: String },
}

/// Decides how to run cargo; `plus` is the `+toolchain` argument. Also
/// returns a warning to show, if any.
fn plan(env: &Env, plus: Option<&str>) -> Result<(Plan, Option<String>), String> {
    if let Some(spec) = plus {
        return explicit(env, spec).map(|plan| (plan, None));
    }
    if let Some(cargo) = &env.cargo_override {
        if env.is_self(cargo) {
            return Err(format!(
                "[ship] cargo = {} is ship itself; point it at the real cargo",
                cargo.display()
            ));
        }
        return Ok((Plan::Plain(cargo.clone()), None));
    }
    let default = env.find_on_path("cargo");
    if let Some(cargo) = &default
        && is_rustup_proxy(cargo)
    {
        return Ok((Plan::Plain(cargo.clone()), None));
    }
    match (implicit(env), default) {
        (Ok(Some(plan)), _) => Ok((plan, None)),
        (Ok(None), Some(cargo)) => Ok((Plan::Plain(cargo), None)),
        (Ok(None), None) => Err("no cargo found on PATH, and no rustup toolchain to use \
             instead; install one or set [ship] cargo"
            .to_string()),
        (Err(problem), Some(cargo)) => {
            let warning = problem
                .warn
                .then(|| format!("{}; using {}", problem.message, cargo.display()));
            Ok((Plan::Plain(cargo), warning))
        }
        (Err(problem), None) => Err(problem.message),
    }
}

/// The plan for `ship +spec`.
fn explicit(env: &Env, spec: &str) -> Result<Plan, String> {
    if spec.is_empty() {
        return Err("no toolchain name after '+'".to_string());
    }
    let installed = env.installed();
    if let Some(toolchain) = env.locate(&Request::Name(spec.to_string()), &installed) {
        return env.direct(toolchain, &installed);
    }
    missing(env, spec, &installed)
}

/// The plan for `ship +spec` when no installed toolchain matches `spec`:
/// rustup can install it, if it is there. This is the only place that deals
/// with a missing toolchain asked for explicitly.
fn missing(env: &Env, spec: &str, installed: &[String]) -> Result<Plan, String> {
    let proxy = [env.find_on_path("cargo"), env.in_cargo_home("cargo")]
        .into_iter()
        .flatten()
        .find(|cargo| is_rustup_proxy(cargo));
    if let Some(cargo) = proxy {
        return Ok(Plan::Proxy {
            cargo,
            spec: spec.to_string(),
        });
    }
    if let Some(rustup) = env
        .find_on_path("rustup")
        .or_else(|| env.in_cargo_home("rustup"))
    {
        return Ok(Plan::RustupRun {
            rustup,
            spec: spec.to_string(),
        });
    }
    Err(format!(
        "{}, and there is no rustup to install it",
        env.not_installed(&format!("toolchain '{spec}'"), installed)
    ))
}

/// Why a toolchain requested implicitly cannot be used.
#[derive(Debug)]
struct Problem {
    message: String,
    /// Whether it is worth a warning when there is a default cargo to run.
    warn: bool,
}

/// The plan for the toolchain requested by `RUSTUP_TOOLCHAIN`, a directory
/// override, a toolchain file or, when `PATH` has no cargo, rustup's default
/// toolchain. `Ok(None)` if nothing asks for a toolchain.
fn implicit(env: &Env) -> Result<Option<Plan>, Problem> {
    let settings = env.settings();
    let found = match &env.env_toolchain {
        Some(value) => {
            let request = if Path::new(value).is_absolute() {
                Request::Path(PathBuf::from(value))
            } else {
                Request::Name(value.clone())
            };
            Some((request, "RUSTUP_TOOLCHAIN".to_string()))
        }
        None => find_override(&env.cwd, settings.as_ref())
            .map_err(|message| Problem {
                message,
                warn: true,
            })?
            .map(|(request, source, _)| (request, source)),
    };
    let from_env = env.env_toolchain.is_some();
    let (request, source) = match found {
        Some(found) => found,
        // Only when there is no cargo on PATH: a plain cargo there is the
        // default.
        None if env.find_on_path("cargo").is_none() => {
            let default = settings
                .as_ref()
                .and_then(|s| s.get("default_toolchain")?.as_str())
                .filter(|name| !name.is_empty());
            match default {
                Some(name) => (
                    Request::Name(name.to_string()),
                    "the rustup default".to_string(),
                ),
                None => return Ok(None),
            }
        }
        None => return Ok(None),
    };
    let installed = env.installed();
    let Some(toolchain) = env.locate(&request, &installed) else {
        let what = match &request {
            Request::Name(name) => format!("toolchain '{name}' ({source})"),
            Request::Path(dir) => format!("toolchain {} ({source})", dir.display()),
        };
        return Err(Problem {
            message: env.not_installed(&what, &installed),
            warn: from_env || !installed.is_empty(),
        });
    };
    env.direct(toolchain, &installed)
        .map(Some)
        .map_err(|message| Problem {
            message,
            warn: true,
        })
}

/// What a toolchain file asks for besides the toolchain itself.
#[derive(Debug, Clone, Default, PartialEq)]
struct Extras {
    /// `components`: to install besides the profile's.
    components: Vec<String>,
    /// `targets`: to install the standard library for.
    targets: Vec<String>,
    /// `profile`.
    profile: Option<String>,
}

/// Finds the toolchain rustup would select for `cwd` from its directory
/// overrides and toolchain files, with a description of where it comes from
/// and what else a toolchain file asks for.
fn find_override(
    cwd: &Path,
    settings: Option<&toml::Table>,
) -> Result<Option<(Request, String, Extras)>, String> {
    let overrides = settings
        .and_then(|s| s.get("overrides")?.as_table())
        .filter(|table| !table.is_empty());
    // rustup keys its overrides by canonical path.
    let canonical = overrides.and_then(|_| cwd.canonicalize().ok());
    let canonical_dirs = canonical.iter().flat_map(|dir| dir.ancestors());
    let mut canonical_dirs = canonical_dirs.map(Some).chain(std::iter::repeat(None));
    for dir in cwd.ancestors() {
        let canonical_dir = canonical_dirs.next().flatten();
        if let Some(overrides) = overrides {
            let name = [Some(dir), canonical_dir]
                .into_iter()
                .flatten()
                .filter_map(|d| overrides.get(d.to_str()?)?.as_str())
                .next();
            if let Some(name) = name {
                let source = format!("rustup override for {}", dir.display());
                return Ok(Some((
                    Request::Name(name.to_string()),
                    source,
                    Extras::default(),
                )));
            }
        }
        // rustup prefers the legacy file when both exist.
        for (file_name, legacy) in [("rust-toolchain", true), ("rust-toolchain.toml", false)] {
            let file = dir.join(file_name);
            if !file.is_file() {
                continue;
            }
            let text = std::fs::read_to_string(&file)
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            let (request, extras) = parse_toolchain_file_full(&text, legacy, dir)
                .map_err(|e| format!("cannot use {}: {e}", file.display()))?;
            return Ok(Some((request, format!("from {}", file.display()), extras)));
        }
    }
    Ok(None)
}

/// Parses a `rust-toolchain.toml`, or a legacy `rust-toolchain` which may
/// also hold just a toolchain name. `dir` is the directory of the file.
fn parse_toolchain_file(text: &str, legacy: bool, dir: &Path) -> Result<Request, String> {
    parse_toolchain_file_full(text, legacy, dir).map(|(request, _)| request)
}

/// [`parse_toolchain_file`], with the `components`, `targets` and `profile`
/// of the file.
fn parse_toolchain_file_full(
    text: &str,
    legacy: bool,
    dir: &Path,
) -> Result<(Request, Extras), String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("the file is empty".to_string());
    }
    if legacy && trimmed.lines().count() == 1 && !trimmed.contains('=') && !trimmed.contains('[') {
        return Ok((Request::Name(trimmed.to_string()), Extras::default()));
    }
    let table: toml::Table = text.parse().map_err(|e| format!("{e}"))?;
    let toolchain = table
        .get("toolchain")
        .and_then(|t| t.as_table())
        .ok_or("it has no [toolchain] table")?;
    let string = |key: &str| toolchain.get(key).and_then(|v| v.as_str());
    let list = |key: &str| -> Vec<String> {
        let values = toolchain.get(key).and_then(|v| v.as_array());
        let strings = values.into_iter().flatten().filter_map(|v| v.as_str());
        strings.map(str::to_string).collect()
    };
    let request = match (string("channel"), string("path")) {
        (Some(channel), None) if !channel.is_empty() => Request::Name(channel.to_string()),
        (None, Some(path)) if !path.is_empty() => Request::Path(dir.join(path)),
        (Some(_), Some(_)) => return Err("[toolchain] has both channel and path".to_string()),
        _ => return Err("[toolchain] has neither channel nor path".to_string()),
    };
    let extras = Extras {
        components: list("components"),
        targets: list("targets"),
        profile: string("profile").map(str::to_string),
    };
    Ok((request, extras))
}

/// The toolchain to build with: what [`select`] returns.
#[derive(Debug, Clone, PartialEq)]
pub struct Selected {
    /// The name of the toolchain, to show and to tell compilers apart: the
    /// name of its directory under `toolchains` (`stable-<host>`), the path
    /// of a toolchain given by path, or the path of `rustc` for a compiler
    /// that belongs to no rustup toolchain.
    pub name: String,
    /// The directory of the toolchain (holding `bin` and `lib`); `None` for
    /// a compiler that belongs to no rustup toolchain.
    pub dir: Option<PathBuf>,
    /// The compiler: a real `rustc`, never a rustup proxy.
    pub rustc: PathBuf,
    /// The `rustdoc` next to the compiler, if there is one.
    pub rustdoc: Option<PathBuf>,
    /// The variables to set on compiler, build script and test processes so
    /// that the tools they look up (a `rustc` or `cargo` proxy, the
    /// toolchain's shared libraries) are those of this toolchain: see
    /// [`Selected::apply_env`]. Empty when [`Selected::dir`] is `None`.
    pub env: Vec<(OsString, OsString)>,
    /// What made this the toolchain: `+1.95`, `RUSTUP_TOOLCHAIN`,
    /// `from /proj/rust-toolchain.toml`, `the rustup default`, ...
    pub source: String,
    /// What to tell the user: a target the toolchain file lists and the
    /// installed toolchain has no standard library for.
    pub warnings: Vec<String>,
}

impl Selected {
    /// Sets [`Selected::env`] on `cmd`.
    pub fn apply_env(&self, cmd: &mut Command) {
        cmd.envs(self.env.iter().map(|(key, value)| (key, value)));
    }
}

/// Selects the toolchain this invocation builds with, installing it when it
/// is asked for and missing (see "Selecting a compiler" in the module
/// documentation). No cargo is looked for or run.
pub fn select(ctx: &Ctx) -> Result<Selected, String> {
    let env = Env::from_process(ctx);
    let mut install = |want: &Install<'_>| {
        let mut options = crate::install::Options::from_config(&ctx.cfg)?;
        // rustup has profiles ship does not (`complete`): the configured one
        // is kept for those.
        if let Some(profile) = want.extras.profile.as_deref()
            && let Ok(profile) = crate::install::manifest::Profile::parse(profile)
        {
            options.profile = profile;
        }
        options
            .components
            .extend(want.extras.components.iter().cloned());
        options.targets.extend(want.extras.targets.iter().cloned());
        crate::install::install_with(&options, want.spec, want.host, want.rustup_home)
    };
    select_with(&env, ctx.toolchain.as_deref(), &mut install)
}

/// A toolchain to install: what [`select_with`] asks of its installer, which
/// returns the directory of the installed toolchain.
#[derive(Debug)]
struct Install<'a> {
    /// The toolchain, as after `+`.
    spec: &'a str,
    /// The host triple to install it for, unless `spec` names one.
    host: &'a str,
    rustup_home: &'a Path,
    /// What the toolchain file asks for besides.
    extras: &'a Extras,
}

type Installer<'a> = dyn FnMut(&Install<'_>) -> Result<PathBuf, String> + 'a;

/// [`select`] for an explicit environment and installer; `plus` is the
/// `+toolchain` argument.
fn select_with(
    env: &Env,
    plus: Option<&str>,
    install: &mut Installer<'_>,
) -> Result<Selected, String> {
    let none = Extras::default();
    if let Some(spec) = plus {
        if spec.is_empty() {
            return Err("no toolchain name after '+'".to_string());
        }
        let request = Request::Name(spec.to_string());
        return env.obtain(&request, format!("+{spec}"), &none, install);
    }
    if let Some(rustc) = &env.rustc_override {
        if !is_executable(rustc) {
            return Err(format!(
                "[ship] rustc = {} is not an executable file",
                rustc.display()
            ));
        }
        if is_rustup_proxy(rustc) {
            return Err(format!(
                "[ship] rustc = {} is a rustup proxy; point it at the rustc of a toolchain",
                rustc.display()
            ));
        }
        return Ok(plain_compiler(rustc.clone(), "[ship] rustc".to_string()));
    }
    if let Some(value) = &env.env_toolchain {
        let request = if Path::new(value).is_absolute() {
            Request::Path(PathBuf::from(value))
        } else {
            Request::Name(value.clone())
        };
        return env.obtain(&request, "RUSTUP_TOOLCHAIN".to_string(), &none, install);
    }
    let settings = env.settings();
    if let Some((request, source, extras)) = find_override(&env.cwd, settings.as_ref())? {
        return env.obtain(&request, source, &extras, install);
    }
    let default = settings
        .as_ref()
        .and_then(|s| s.get("default_toolchain")?.as_str())
        .filter(|name| !name.is_empty());
    if let Some(name) = default {
        let request = Request::Name(name.to_string());
        return env.obtain(&request, "the rustup default".to_string(), &none, install);
    }
    if let Some(rustc) = env.find_on_path("rustc")
        && !is_rustup_proxy(&rustc)
    {
        return Ok(plain_compiler(rustc, "PATH".to_string()));
    }
    let request = Request::Name("stable".to_string());
    let source = "nothing selects a toolchain, and PATH has no compiler to use".to_string();
    env.obtain(&request, source, &none, install)
}

/// A compiler that belongs to no rustup toolchain, run as it is.
fn plain_compiler(rustc: PathBuf, source: String) -> Selected {
    let rustdoc = rustc.with_file_name(format!("rustdoc{EXE_SUFFIX}"));
    Selected {
        name: rustc.to_string_lossy().into_owned(),
        dir: None,
        rustdoc: (is_executable(&rustdoc) && !is_rustup_proxy(&rustdoc)).then_some(rustdoc),
        rustc,
        env: Vec::new(),
        source,
        warnings: Vec::new(),
    }
}

impl Env {
    /// The toolchain `request` names (`source` says what asked for it),
    /// installed first if it is missing and can be.
    fn obtain(
        &self,
        request: &Request,
        source: String,
        extras: &Extras,
        install: &mut Installer<'_>,
    ) -> Result<Selected, String> {
        let installed = self.installed();
        let toolchain = match (self.locate(request, &installed), request) {
            (Some(toolchain), _) => toolchain,
            (None, Request::Path(dir)) => {
                return Err(format!(
                    "toolchain {} ({source}) is not a directory",
                    dir.display()
                ));
            }
            (None, Request::Name(spec)) => {
                let what = format!("toolchain '{spec}' ({source})");
                let (Some(home), Some(host)) = (&self.rustup_home, self.hosts.first()) else {
                    return Err(self.not_installed(&what, &installed));
                };
                // Not a name the distribution server has: a custom toolchain.
                if parse_name(spec).is_none() {
                    return Err(self.not_installed(&what, &installed));
                }
                let dir = install(&Install {
                    spec,
                    host,
                    rustup_home: home,
                    extras,
                })
                .map_err(|e| format!("{e} ({what} is needed)"))?;
                let installed = self.installed();
                self.locate(request, &installed).unwrap_or_else(|| {
                    let name = dir.file_name().unwrap_or(dir.as_os_str());
                    Toolchain {
                        name: name.to_string_lossy().into_owned(),
                        dir: dir.clone(),
                    }
                })
            }
        };
        let tool = |name: &str| {
            let file = toolchain
                .dir
                .join("bin")
                .join(format!("{name}{EXE_SUFFIX}"));
            is_executable(&file).then_some(file)
        };
        let Some(rustc) = tool("rustc") else {
            return Err(format!(
                "toolchain '{}' ({source}) has no rustc in {}",
                toolchain.name,
                toolchain.dir.join("bin").display()
            ));
        };
        let warnings = extras
            .targets
            .iter()
            .filter(|target| !toolchain.dir.join("lib/rustlib").join(target).is_dir())
            .map(|target| {
                format!(
                    "toolchain '{}' has no standard library for the target {target} that the \
                     toolchain file asks for ({source})",
                    toolchain.name
                )
            })
            .collect();
        Ok(Selected {
            env: self.toolchain_env(&toolchain, !self.rustc_is_proxied()),
            rustdoc: tool("rustdoc"),
            rustc,
            name: toolchain.name,
            dir: Some(toolchain.dir),
            source,
            warnings,
        })
    }
}

impl Plan {
    fn into_command(self, env: &Env) -> Command {
        match self {
            Plan::Plain(cargo) => Command::new(cargo),
            Plan::Proxy { cargo, spec } => {
                let mut cmd = Command::new(cargo);
                cmd.arg(format!("+{spec}"));
                cmd
            }
            Plan::RustupRun { rustup, spec } => {
                let mut cmd = Command::new(rustup);
                cmd.args(["run", "--install", &spec, "cargo"]);
                cmd
            }
            Plan::Direct {
                cargo,
                toolchain,
                path_bin,
            } => {
                let mut cmd = Command::new(cargo);
                cmd.envs(env.toolchain_env(&toolchain, path_bin));
                cmd
            }
        }
    }
}

/// The variable holding the search path for shared libraries, and the value
/// to assume when it is not set (the loader's default, which setting the
/// variable would otherwise replace).
const LIBRARY_PATH: Option<(&str, Option<&str>)> = if cfg!(windows) {
    None
} else if cfg!(target_os = "macos") {
    Some((
        "DYLD_FALLBACK_LIBRARY_PATH",
        Some("/usr/local/lib:/usr/lib"),
    ))
} else {
    Some(("LD_LIBRARY_PATH", None))
};

/// `dir` followed by the entries of the path list `current`. `None` if they
/// cannot be joined (a directory name containing the separator).
fn prepend_path(dir: &Path, current: Option<&OsStr>) -> Option<OsString> {
    let rest = current.map(std::env::split_paths).into_iter().flatten();
    let dirs = std::iter::once(dir.to_path_buf()).chain(rest.filter(|d| d != dir));
    std::env::join_paths(dirs).ok()
}

fn is_executable(file: &Path) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Whether `file` is a rustup proxy: a link to a `rustup` binary, or the
/// same file as (a hard link or copy of) the `rustup` next to it.
fn is_rustup_proxy(file: &Path) -> bool {
    let is_rustup = |p: &Path| p.file_stem().is_some_and(|stem| stem == "rustup");
    if is_rustup(file) {
        return false;
    }
    if file.canonicalize().is_ok_and(|real| is_rustup(&real)) {
        return true;
    }
    let Some(dir) = file.parent() else {
        return false;
    };
    let sibling = dir.join(format!("rustup{EXE_SUFFIX}"));
    let (Ok(a), Ok(b)) = (file.metadata(), sibling.metadata()) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        // No stable file identity here: rustup's proxies are hard links or
        // copies of rustup, so they have its size.
        a.is_file() && b.is_file() && a.len() == b.len() && a.len() > 0
    }
}

/// A toolchain name split as rustup does: `<channel>[-<date>][-<triple>]`.
#[derive(Debug, PartialEq)]
struct Name<'a> {
    /// `stable`, `beta`, `nightly` or a version.
    channel: &'a str,
    /// `YYYY-MM-DD`.
    date: Option<&'a str>,
    /// The target triple, possibly partial; empty if there is none.
    triple: &'a str,
}

/// The length of the run of ASCII digits at the start of `s`, if not zero.
fn digits(s: &str) -> Option<usize> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then_some(n)
}

/// The length of the channel at the start of a toolchain name.
fn channel_len(s: &str) -> Option<usize> {
    for channel in ["nightly", "beta", "stable"] {
        if s.starts_with(channel) {
            return Some(channel.len());
        }
    }
    // `\d+\.\d+(\.\d+)?(-beta(\.\d+)?)?`
    let mut n = digits(s)?;
    n += 1 + digits(s[n..].strip_prefix('.')?)?;
    if let Some(patch) = s[n..].strip_prefix('.').and_then(digits) {
        n += 1 + patch;
    }
    if let Some(rest) = s[n..].strip_prefix("-beta")
        && (rest.is_empty() || rest.starts_with(['-', '.']))
    {
        n += "-beta".len();
        if let Some(pre) = rest.strip_prefix('.').and_then(digits) {
            n += 1 + pre;
        }
    }
    Some(n)
}

fn is_date(s: &str) -> bool {
    s.len() == 10
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn parse_name(s: &str) -> Option<Name<'_>> {
    let (channel, mut rest) = s.split_at(channel_len(s)?);
    let mut date = None;
    if let Some(after) = rest.strip_prefix('-')
        && let Some(candidate) = after.get(..10)
        && is_date(candidate)
        && (after.len() == 10 || after[10..].starts_with('-'))
    {
        date = Some(candidate);
        rest = &after[10..];
    }
    let triple = match rest {
        "" => "",
        _ => rest.strip_prefix('-').filter(|t| !t.is_empty())?,
    };
    Some(Name {
        channel,
        date,
        triple,
    })
}

/// How well the channel of an installed toolchain satisfies the channel
/// asked for: `(exact, patch)`, higher is better.
fn channel_score(spec: &str, installed: &str) -> Option<(bool, u64)> {
    if spec == installed {
        return Some((true, 0));
    }
    // `1.95` also stands for the installed `1.95.x`.
    let is_minor = spec.split('.').count() == 2
        && spec.split('.').all(|part| digits(part) == Some(part.len()));
    if !is_minor {
        return None;
    }
    let patch = installed.strip_prefix(spec)?.strip_prefix('.')?;
    Some((false, patch.parse().ok()?))
}

/// How well the triple of an installed toolchain satisfies the (possibly
/// partial or empty) triple asked for; higher is better.
fn triple_score(spec: &str, installed: &str, hosts: &[String]) -> Option<usize> {
    const BEST: usize = usize::MAX;
    if spec.is_empty() {
        return hosts.iter().position(|h| h == installed).map(|i| BEST - i);
    }
    if spec == installed {
        return Some(BEST);
    }
    let mut parts = installed.split('-');
    if !spec.split('-').all(|want| parts.any(|have| have == want)) {
        return None;
    }
    let host = hosts.first().map(String::as_str).unwrap_or("");
    Some(
        installed
            .split('-')
            .filter(|part| host.split('-').any(|h| h == *part))
            .count(),
    )
}

/// Resolves a toolchain specifier, as given after `+`, to the name of one of
/// the `installed` toolchains. `hosts` are the acceptable host triples, the
/// preferred one first. See the module documentation for the rules.
fn resolve<'a>(spec: &str, installed: &'a [String], hosts: &[String]) -> Option<&'a str> {
    if spec.is_empty() {
        return None;
    }
    if let Some(name) = installed.iter().find(|name| *name == spec) {
        return Some(name);
    }
    let want = parse_name(spec)?;
    let mut best: Option<((bool, u64, usize), &str)> = None;
    for name in installed {
        let Some(have) = parse_name(name) else {
            continue;
        };
        if have.date != want.date {
            continue;
        }
        let Some((exact, patch)) = channel_score(want.channel, have.channel) else {
            continue;
        };
        let Some(triple) = triple_score(want.triple, have.triple, hosts) else {
            continue;
        };
        let score = (exact, patch, triple);
        // On a tie, the name that sorts first.
        let better = match best {
            None => true,
            Some((s, n)) => score > s || (score == s && name.as_str() < n),
        };
        if better {
            best = Some((score, name));
        }
    }
    best.map(|(_, name)| name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    const HOST: &str = "x86_64-unknown-linux-gnu";

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn res<'a>(spec: &str, installed: &'a [String]) -> Option<&'a str> {
        resolve(spec, installed, &names(&[HOST]))
    }

    #[test]
    fn parses_names() {
        let name = |channel, date, triple| {
            Some(Name {
                channel,
                date,
                triple,
            })
        };
        assert_eq!(parse_name("stable"), name("stable", None, ""));
        assert_eq!(parse_name("1.95"), name("1.95", None, ""));
        assert_eq!(parse_name("1.95.1"), name("1.95.1", None, ""));
        assert_eq!(
            parse_name("nightly-2026-01-01"),
            name("nightly", Some("2026-01-01"), "")
        );
        assert_eq!(
            parse_name("nightly-2026-01-01-x86_64-unknown-linux-gnu"),
            name("nightly", Some("2026-01-01"), HOST)
        );
        assert_eq!(
            parse_name("1.95.0-x86_64-pc-windows-msvc"),
            name("1.95.0", None, "x86_64-pc-windows-msvc")
        );
        assert_eq!(parse_name("stable-msvc"), name("stable", None, "msvc"));
        assert_eq!(
            parse_name("1.96.0-beta.2-aarch64-apple-darwin"),
            name("1.96.0-beta.2", None, "aarch64-apple-darwin")
        );
        assert_eq!(parse_name("1.96.0-beta"), name("1.96.0-beta", None, ""));
        assert_eq!(
            parse_name("beta-2026-01-01"),
            name("beta", Some("2026-01-01"), "")
        );
        // Not a date: part of the triple.
        assert_eq!(
            parse_name("nightly-2026-01-0x"),
            name("nightly", None, "2026-01-0x")
        );
        for bad in ["", "esp", "1", "1.", "1.x", "stablex", "stable-", "v1.95"] {
            assert_eq!(parse_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn resolves_exact_names() {
        let installed = names(&[
            "1.89.0-sbpf-solana-v1.52",
            "1.89.0-x86_64-unknown-linux-gnu",
            "esp",
            "fullrust-1.88",
            "nightly-x86_64-unknown-linux-gnu",
            "stable",
            "stable-x86_64-unknown-linux-gnu",
        ]);
        for name in &installed {
            assert_eq!(res(name, &installed), Some(name.as_str()));
        }
        // A custom toolchain named like a channel wins over the channel.
        assert_eq!(res("stable", &installed), Some("stable"));
        assert_eq!(res("es", &installed), None);
        assert_eq!(res("fullrust", &installed), None);
        assert_eq!(res("fullrust-1.8", &installed), None);
        assert_eq!(res("", &installed), None);
        assert_eq!(res("stable", &[]), None);
    }

    #[test]
    fn resolves_channels_for_the_host() {
        let installed = names(&[
            "beta-x86_64-unknown-linux-gnu",
            "nightly-2022-07-10-x86_64-unknown-linux-gnu",
            "nightly-2026-01-01-aarch64-unknown-linux-gnu",
            "nightly-x86_64-unknown-linux-gnu",
            "stable-aarch64-unknown-linux-gnu",
            "stable-x86_64-unknown-linux-gnu",
        ]);
        assert_eq!(
            res("stable", &installed),
            Some("stable-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            res("beta", &installed),
            Some("beta-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            res("nightly", &installed),
            Some("nightly-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            res("nightly-2022-07-10", &installed),
            Some("nightly-2022-07-10-x86_64-unknown-linux-gnu")
        );
        // A dated toolchain never stands for the undated channel or another
        // date, and a toolchain for another host is not picked silently.
        assert_eq!(res("nightly-2022-07-11", &installed), None);
        assert_eq!(res("nightly-2026-01-01", &installed), None);
        assert_eq!(res("beta-2022-07-10", &installed), None);
        assert_eq!(
            res("nightly-2026-01-01-aarch64-unknown-linux-gnu", &installed),
            Some("nightly-2026-01-01-aarch64-unknown-linux-gnu")
        );
        let dated_only = names(&["nightly-2022-07-10-x86_64-unknown-linux-gnu"]);
        assert_eq!(res("nightly", &dated_only), None);
    }

    #[test]
    fn resolves_versions() {
        let installed = names(&[
            "1.100-x86_64-unknown-linux-gnu",
            "1.100.0-x86_64-unknown-linux-gnu",
            "1.100.1-x86_64-unknown-linux-gnu",
            "1.70.0-x86_64-unknown-linux-gnu",
            "1.89.0-sbpf-solana-v1.52",
            "1.95.0-x86_64-unknown-linux-gnu",
            "1.95.2-aarch64-unknown-linux-gnu",
            "1.95.2-x86_64-unknown-linux-gnu",
            "1.95.10-x86_64-unknown-linux-gnu",
            "1.96.0-beta.2-x86_64-unknown-linux-gnu",
        ]);
        // The toolchain installed under the partial version itself.
        assert_eq!(
            res("1.100", &installed),
            Some("1.100-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            res("1.100.0", &installed),
            Some("1.100.0-x86_64-unknown-linux-gnu")
        );
        // Otherwise the highest patch release, compared as a number.
        assert_eq!(
            res("1.95", &installed),
            Some("1.95.10-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            res("1.70", &installed),
            Some("1.70.0-x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            res("1.95-aarch64", &installed),
            Some("1.95.2-aarch64-unknown-linux-gnu")
        );
        // A version is not a prefix match.
        assert_eq!(res("1.10", &installed), None);
        assert_eq!(res("1.7", &installed), None);
        assert_eq!(res("1", &installed), None);
        assert_eq!(res("1.95.1", &installed), None);
        assert_eq!(res("1.100.2", &installed), None);
        // A full version does not select the partial one, nor a beta.
        assert_eq!(res("1.96", &installed), None);
        assert_eq!(res("1.96.0", &installed), None);
        assert_eq!(
            res("1.96.0-beta.2", &installed),
            Some("1.96.0-beta.2-x86_64-unknown-linux-gnu")
        );
        // Only for the host, unless spelled out.
        assert_eq!(res("1.89", &installed), None);
        assert_eq!(res("1.89.0", &installed), None);
        assert_eq!(
            res("1.89.0-sbpf-solana-v1.52", &installed),
            Some("1.89.0-sbpf-solana-v1.52")
        );
    }

    #[test]
    fn resolves_partial_triples() {
        let host = names(&["x86_64-pc-windows-msvc"]);
        let installed = names(&[
            "stable-aarch64-pc-windows-msvc",
            "stable-i686-pc-windows-gnu",
            "stable-i686-pc-windows-msvc",
            "stable-x86_64-pc-windows-gnu",
            "stable-x86_64-pc-windows-msvc",
        ]);
        let r = |spec| resolve(spec, &installed, &host);
        assert_eq!(r("stable"), Some("stable-x86_64-pc-windows-msvc"));
        assert_eq!(r("stable-msvc"), Some("stable-x86_64-pc-windows-msvc"));
        assert_eq!(r("stable-gnu"), Some("stable-x86_64-pc-windows-gnu"));
        assert_eq!(r("stable-i686"), Some("stable-i686-pc-windows-msvc"));
        assert_eq!(r("stable-i686-gnu"), Some("stable-i686-pc-windows-gnu"));
        assert_eq!(
            r("stable-pc-windows-gnu"),
            Some("stable-x86_64-pc-windows-gnu")
        );
        assert_eq!(r("stable-aarch64"), Some("stable-aarch64-pc-windows-msvc"));
        assert_eq!(r("stable-musl"), None);
        // The parts must be in order.
        assert_eq!(r("stable-msvc-x86_64"), None);
        assert_eq!(r("nightly-msvc"), None);
    }

    #[test]
    fn musl_ship_accepts_gnu_toolchains() {
        let hosts = host_triples("x86_64-unknown-linux-musl");
        assert_eq!(hosts.len(), 2);
        let gnu = names(&["stable-x86_64-unknown-linux-gnu"]);
        assert_eq!(resolve("stable", &gnu, &hosts), Some(gnu[0].as_str()));
        let both = names(&[
            "stable-x86_64-unknown-linux-gnu",
            "stable-x86_64-unknown-linux-musl",
        ]);
        assert_eq!(resolve("stable", &both, &hosts), Some(both[1].as_str()));
        assert_eq!(
            host_triples("armv7-unknown-linux-musleabihf")[1],
            "armv7-unknown-linux-gnueabihf"
        );
        assert_eq!(host_triples(HOST), names(&[HOST]));
    }

    #[test]
    fn toolchain_files() {
        let dir = Path::new("/proj");
        let name = |s: &str| Ok(Request::Name(s.to_string()));
        assert_eq!(
            parse_toolchain_file("nightly\n", true, dir),
            name("nightly")
        );
        assert_eq!(
            parse_toolchain_file("[toolchain]\nchannel = \"1.95\"\n", true, dir),
            name("1.95")
        );
        assert_eq!(
            parse_toolchain_file(
                "[toolchain]\nchannel = \"1.95\"\ncomponents = [\"clippy\"]\n",
                false,
                dir
            ),
            name("1.95")
        );
        assert_eq!(
            parse_toolchain_file("[toolchain]\npath = \"tc\"\n", false, dir),
            Ok(Request::Path(PathBuf::from("/proj/tc")))
        );
        // The bare form is for the legacy file only.
        assert!(parse_toolchain_file("nightly\n", false, dir).is_err());
        assert!(parse_toolchain_file("  \n", true, dir).is_err());
        assert!(parse_toolchain_file("[toolchain]\n", false, dir).is_err());
        assert!(
            parse_toolchain_file("[toolchain]\nchannel = \"a\"\npath = \"b\"\n", false, dir)
                .is_err()
        );
    }

    /// A scratch directory, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "shiprust-toolchain-{}-{}-{tag}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir.canonicalize().unwrap())
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        /// Creates an executable file, with `EXE_SUFFIX` added.
        fn exe(&self, rel: &str) -> PathBuf {
            let file = self.path(&format!("{rel}{EXE_SUFFIX}"));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            // Distinct contents, so that no two look like copies.
            fs::write(&file, format!("#!/bin/sh\n# {rel}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            }
            file
        }

        fn write(&self, rel: &str, text: &str) {
            let file = self.path(rel);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        /// A fake toolchain with a cargo and a rustc.
        fn toolchain(&self, name: &str) {
            self.exe(&format!("rustup/toolchains/{name}/bin/cargo"));
            self.exe(&format!("rustup/toolchains/{name}/bin/rustc"));
        }

        fn toolchain_cargo(&self, name: &str) -> PathBuf {
            self.path(&format!("rustup/toolchains/{name}/bin/cargo{EXE_SUFFIX}"))
        }

        /// An environment with `rustup/` as the rustup home, `cargo/` as the
        /// cargo home, `proj/` as the current directory and the given
        /// directories on `PATH`.
        fn env(&self, path: &[&str]) -> Env {
            fs::create_dir_all(self.path("proj")).unwrap();
            Env {
                hosts: names(&[HOST]),
                rustup_home: Some(self.path("rustup")),
                cargo_home: Some(self.path("cargo")),
                path: Some(std::env::join_paths(path.iter().map(|p| self.path(p))).unwrap()),
                self_exe: None,
                cwd: self.path("proj"),
                env_toolchain: None,
                cargo_override: None,
                rustc_override: None,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn direct(s: &Scratch, name: &str, path_bin: bool) -> Plan {
        Plan::Direct {
            cargo: s.toolchain_cargo(name),
            toolchain: Toolchain {
                name: name.to_string(),
                dir: s.path(&format!("rustup/toolchains/{name}")),
            },
            path_bin,
        }
    }

    const STABLE: &str = "stable-x86_64-unknown-linux-gnu";
    const V195: &str = "1.95.0-x86_64-unknown-linux-gnu";

    #[test]
    fn default_cargo_is_first_on_path() {
        let s = Scratch::new("default");
        s.exe("a/other");
        let cargo = s.exe("b/cargo");
        s.exe("c/cargo");
        s.toolchain(STABLE);
        s.write(
            "proj/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95\"\n",
        );
        let env = s.env(&["missing", "a", "b", "c"]);
        // No toolchain is asked for by the file's absence of a match being
        // silent only when nothing is installed: here it warns.
        let (plan, warning) = plan(&env, None).unwrap();
        assert_eq!(plan, Plan::Plain(cargo.clone()));
        let warning = warning.unwrap();
        assert!(warning.contains("'1.95'"), "{warning}");
        assert!(warning.contains(STABLE), "{warning}");

        fs::remove_file(s.path("proj/rust-toolchain.toml")).unwrap();
        assert_eq!(super::plan(&env, None), Ok((Plan::Plain(cargo), None)));
    }

    #[test]
    fn never_runs_itself() {
        let s = Scratch::new("self");
        let me = s.exe("a/cargo");
        let real = s.exe("b/cargo");
        let mut env = s.env(&["a", "b"]);
        env.self_exe = Some(me.clone());
        assert_eq!(plan(&env, None), Ok((Plan::Plain(real), None)));

        env.cargo_override = Some(me);
        assert!(plan(&env, None).unwrap_err().contains("ship itself"));

        let mut env = s.env(&["a"]);
        env.self_exe = Some(s.path(&format!("a/cargo{EXE_SUFFIX}")));
        assert!(plan(&env, None).unwrap_err().contains("no cargo found"));
    }

    #[test]
    fn config_override_is_run_as_is() {
        let s = Scratch::new("override");
        s.exe("a/cargo");
        s.toolchain(STABLE);
        let mut env = s.env(&["a"]);
        env.cargo_override = Some(PathBuf::from("/opt/cargo"));
        env.env_toolchain = Some("stable".to_string());
        assert_eq!(
            plan(&env, None),
            Ok((Plan::Plain(PathBuf::from("/opt/cargo")), None))
        );
        // An explicit toolchain still wins.
        assert_eq!(
            plan(&env, Some("stable")),
            Ok((direct(&s, STABLE, true), None))
        );
    }

    #[test]
    fn explicit_spec_runs_the_toolchain() {
        let s = Scratch::new("explicit");
        s.exe("a/cargo");
        s.exe("a/rustc");
        s.toolchain(STABLE);
        s.toolchain(V195);
        let env = s.env(&["a"]);
        // The rustc on PATH is not a proxy: the toolchain goes on PATH.
        assert_eq!(plan(&env, Some("1.95")), Ok((direct(&s, V195, true), None)));
        assert_eq!(
            plan(&env, Some(STABLE)),
            Ok((direct(&s, STABLE, true), None))
        );

        let err = plan(&env, Some("nightly")).unwrap_err();
        assert!(err.contains("'nightly' is not installed"), "{err}");
        assert!(err.contains(V195) && err.contains(STABLE), "{err}");
        assert!(plan(&env, Some("")).is_err());
    }

    #[test]
    fn missing_toolchain_goes_to_rustup_run() {
        let s = Scratch::new("rustuprun");
        s.exe("a/cargo");
        let rustup = s.exe("cargo/bin/rustup");
        s.toolchain(STABLE);
        let env = s.env(&["a"]);
        assert_eq!(
            plan(&env, Some("nightly")),
            Ok((
                Plan::RustupRun {
                    rustup: rustup.clone(),
                    spec: "nightly".to_string()
                },
                None
            ))
        );
        let cmd = Plan::RustupRun {
            rustup,
            spec: "nightly".to_string(),
        }
        .into_command(&env);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["run", "--install", "nightly", "cargo"]);
    }

    #[test]
    fn custom_toolchain_borrows_cargo() {
        let s = Scratch::new("borrow");
        s.exe("rustup/toolchains/mine/bin/rustc");
        let env = s.env(&[]);
        assert!(plan(&env, Some("mine")).unwrap_err().contains("no cargo"));
        s.toolchain(STABLE);
        s.toolchain("nightly-x86_64-unknown-linux-gnu");
        assert_eq!(
            plan(&env, Some("mine")),
            Ok((
                Plan::Direct {
                    cargo: s.toolchain_cargo("nightly-x86_64-unknown-linux-gnu"),
                    toolchain: Toolchain {
                        name: "mine".to_string(),
                        dir: s.path("rustup/toolchains/mine"),
                    },
                    path_bin: true,
                },
                None
            ))
        );
    }

    #[test]
    fn implicit_requests_with_a_plain_cargo() {
        let s = Scratch::new("implicit");
        let cargo = s.exe("a/cargo");
        s.toolchain(STABLE);
        s.toolchain(V195);
        let mut env = s.env(&["a"]);
        env.cwd = s.path("proj/sub/dir");
        fs::create_dir_all(&env.cwd).unwrap();
        assert_eq!(plan(&env, None), Ok((Plan::Plain(cargo.clone()), None)));

        // A toolchain file in a parent directory.
        s.write(
            "proj/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95\"\n",
        );
        assert_eq!(plan(&env, None), Ok((direct(&s, V195, true), None)));
        // The legacy file wins in the same directory; a nearer file wins.
        s.write("proj/rust-toolchain", "stable\n");
        assert_eq!(plan(&env, None), Ok((direct(&s, STABLE, true), None)));
        s.write(
            "proj/sub/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95.0\"\n",
        );
        assert_eq!(plan(&env, None), Ok((direct(&s, V195, true), None)));
        // A directory override beats the file of the same directory.
        let settings = format!(
            "version = \"12\"\n[overrides]\n{:?} = \"stable-x86_64-unknown-linux-gnu\"\n",
            s.path("proj/sub").to_str().unwrap()
        );
        s.write("rustup/settings.toml", &settings);
        assert_eq!(plan(&env, None), Ok((direct(&s, STABLE, true), None)));
        // RUSTUP_TOOLCHAIN beats them all.
        env.env_toolchain = Some("1.95".to_string());
        assert_eq!(plan(&env, None), Ok((direct(&s, V195, true), None)));
        // And +spec beats that.
        assert_eq!(
            plan(&env, Some("stable")),
            Ok((direct(&s, STABLE, true), None))
        );

        // By path.
        let dir = s.path(&format!("rustup/toolchains/{STABLE}"));
        env.env_toolchain = Some(dir.to_str().unwrap().to_string());
        let (by_path, _) = plan(&env, None).unwrap();
        assert_eq!(
            by_path,
            Plan::Direct {
                cargo: s.toolchain_cargo(STABLE),
                toolchain: Toolchain {
                    name: dir.to_str().unwrap().to_string(),
                    dir,
                },
                path_bin: true,
            }
        );

        // Not installed: the default cargo, with a warning.
        env.env_toolchain = Some("nightly".to_string());
        let (fallback, warning) = plan(&env, None).unwrap();
        assert_eq!(fallback, Plan::Plain(cargo));
        assert!(warning.unwrap().contains("RUSTUP_TOOLCHAIN"));
    }

    #[test]
    fn broken_toolchain_file_falls_back() {
        let s = Scratch::new("broken");
        let cargo = s.exe("a/cargo");
        s.write("proj/rust-toolchain.toml", "[toolchain\n");
        let env = s.env(&["a"]);
        let (fallback, warning) = plan(&env, None).unwrap();
        assert_eq!(fallback, Plan::Plain(cargo));
        assert!(warning.unwrap().contains("rust-toolchain.toml"));
        // Without a cargo to fall back to, it is an error.
        assert!(plan(&s.env(&[]), None).is_err());
    }

    #[test]
    fn toolchain_file_is_ignored_quietly_without_rustup() {
        let s = Scratch::new("norustup");
        let cargo = s.exe("a/cargo");
        s.write(
            "proj/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95\"\n",
        );
        let env = s.env(&["a"]);
        assert_eq!(plan(&env, None), Ok((Plan::Plain(cargo), None)));
    }

    #[test]
    fn no_cargo_on_path_uses_rustup_default() {
        let s = Scratch::new("nodefault");
        s.toolchain(STABLE);
        s.toolchain(V195);
        let env = s.env(&[]);
        assert!(plan(&env, None).is_err());
        s.write(
            "rustup/settings.toml",
            "default_toolchain = \"stable-x86_64-unknown-linux-gnu\"\n",
        );
        assert_eq!(plan(&env, None), Ok((direct(&s, STABLE, true), None)));
        // A toolchain file still wins over the default.
        s.write("proj/rust-toolchain", "1.95");
        assert_eq!(plan(&env, None), Ok((direct(&s, V195, true), None)));
    }

    #[cfg(unix)]
    #[test]
    fn rustup_proxies() {
        use std::os::unix::fs::symlink;
        let s = Scratch::new("proxy");
        let rustup = s.exe("cargo/bin/rustup");
        let proxy = s.path("cargo/bin/cargo");
        symlink("rustup", &proxy).unwrap();
        fs::hard_link(&rustup, s.path("cargo/bin/rustc")).unwrap();
        let plain = s.exe("a/cargo");
        s.exe("a/rustc");
        assert!(is_rustup_proxy(&proxy));
        assert!(is_rustup_proxy(&s.path("cargo/bin/rustc")));
        assert!(!is_rustup_proxy(&rustup));
        assert!(!is_rustup_proxy(&plain));
        assert!(!is_rustup_proxy(&s.path("missing")));

        s.toolchain(STABLE);
        s.write("proj/rust-toolchain", "stable");
        // A proxy as the default cargo is left to apply rustup's rules.
        let mut env = s.env(&["cargo/bin", "a"]);
        env.env_toolchain = Some("stable".to_string());
        assert_eq!(plan(&env, None), Ok((Plan::Plain(proxy.clone()), None)));
        // An installed toolchain is run directly; PATH is left alone since
        // the rustc proxy follows RUSTUP_TOOLCHAIN.
        assert_eq!(
            plan(&env, Some("stable")),
            Ok((direct(&s, STABLE, false), None))
        );
        // A missing one goes through the proxy, even when it is not the
        // default cargo.
        let via_proxy = Plan::Proxy {
            cargo: proxy,
            spec: "nightly".to_string(),
        };
        assert_eq!(plan(&env, Some("nightly")), Ok((via_proxy.clone(), None)));
        let env = s.env(&["a", "cargo/bin"]);
        assert_eq!(plan(&env, Some("nightly")), Ok((via_proxy.clone(), None)));
        assert_eq!(
            plan(&s.env(&["a"]), Some("nightly")),
            Ok((via_proxy.clone(), None))
        );
        let cmd = via_proxy.into_command(&env);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["+nightly"]);
        // The plain cargo comes first: ship handles the toolchain file.
        assert_eq!(plan(&env, None), Ok((direct(&s, STABLE, true), None)));
    }

    #[test]
    fn direct_command_environment() {
        let s = Scratch::new("command");
        s.toolchain(STABLE);
        s.exe("a/cargo");
        let env = s.env(&["a"]);
        let get = |cmd: &Command, key: &str| {
            cmd.get_envs()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.unwrap().to_os_string())
        };
        let cmd = direct(&s, STABLE, true).into_command(&env);
        assert_eq!(cmd.get_program(), s.toolchain_cargo(STABLE));
        assert_eq!(get(&cmd, "RUSTUP_TOOLCHAIN"), Some(STABLE.into()));
        let path: Vec<_> = std::env::split_paths(&get(&cmd, "PATH").unwrap()).collect();
        let bin = s.path(&format!("rustup/toolchains/{STABLE}/bin"));
        assert_eq!(path, [bin, s.path("a")]);
        if let Some((var, _)) = LIBRARY_PATH {
            let value = get(&cmd, var).unwrap();
            let first = std::env::split_paths(&value).next().unwrap();
            assert_eq!(first, s.path(&format!("rustup/toolchains/{STABLE}/lib")));
        }
        let cmd = direct(&s, STABLE, false).into_command(&env);
        assert_eq!(get(&cmd, "PATH"), None);
    }

    // ---- select: the compiler, without cargo ----

    /// An installer that must not be called.
    fn no_install(want: &Install<'_>) -> Result<PathBuf, String> {
        panic!("unexpected installation of {}", want.spec)
    }

    fn sel(env: &Env, plus: Option<&str>) -> Result<Selected, String> {
        select_with(env, plus, &mut no_install)
    }

    fn tool(s: &Scratch, name: &str, tool: &str) -> PathBuf {
        s.path(&format!("rustup/toolchains/{name}/bin/{tool}{EXE_SUFFIX}"))
    }

    fn var(selected: &Selected, key: &str) -> Option<OsString> {
        let found = selected.env.iter().find(|(k, _)| k == key);
        found.map(|(_, value)| value.clone())
    }

    #[test]
    fn select_plus_spec() {
        let s = Scratch::new("sel-plus");
        s.exe("a/rustc");
        s.toolchain(STABLE);
        s.toolchain(V195);
        s.exe(&format!("rustup/toolchains/{V195}/bin/rustdoc"));
        let mut env = s.env(&["a"]);
        // Everything else loses to `+spec`.
        env.rustc_override = Some(s.path("a/rustc"));
        env.env_toolchain = Some("stable".to_string());
        let got = sel(&env, Some("1.95")).unwrap();
        assert_eq!(got.name, V195);
        assert_eq!(got.dir, Some(s.path(&format!("rustup/toolchains/{V195}"))));
        assert_eq!(got.rustc, tool(&s, V195, "rustc"));
        assert_eq!(got.rustdoc, Some(tool(&s, V195, "rustdoc")));
        assert_eq!(got.source, "+1.95");
        assert!(got.warnings.is_empty());
        // The environment of a direct run.
        assert_eq!(var(&got, "RUSTUP_TOOLCHAIN"), Some(V195.into()));
        let path: Vec<_> = std::env::split_paths(&var(&got, "PATH").unwrap()).collect();
        let dir = s.path(&format!("rustup/toolchains/{V195}"));
        assert_eq!(path, [dir.join("bin"), s.path("a")]);
        if let Some((name, _)) = LIBRARY_PATH {
            let value = var(&got, name).unwrap();
            assert_eq!(std::env::split_paths(&value).next(), Some(dir.join("lib")));
        }
        let mut cmd = Command::new("x");
        got.apply_env(&mut cmd);
        assert_eq!(cmd.get_envs().count(), got.env.len());

        // No rustdoc in that one.
        assert_eq!(sel(&env, Some("stable")).unwrap().rustdoc, None);
        assert!(sel(&env, Some("")).is_err());
    }

    #[test]
    fn select_installs_a_missing_toolchain() {
        let s = Scratch::new("sel-install");
        s.toolchain(STABLE);
        let env = s.env(&[]);
        let mut asked = Vec::new();
        let mut install = |want: &Install<'_>| {
            asked.push((want.spec.to_string(), want.host.to_string()));
            assert_eq!(want.rustup_home, s.path("rustup"));
            assert_eq!(*want.extras, Extras::default());
            s.toolchain("nightly-x86_64-unknown-linux-gnu");
            Ok(s.path("rustup/toolchains/nightly-x86_64-unknown-linux-gnu"))
        };
        let got = select_with(&env, Some("nightly"), &mut install).unwrap();
        assert_eq!(got.name, "nightly-x86_64-unknown-linux-gnu");
        assert_eq!(
            got.rustc,
            tool(&s, "nightly-x86_64-unknown-linux-gnu", "rustc")
        );
        assert_eq!(asked, [("nightly".to_string(), HOST.to_string())]);

        // The installer's refusal (auto-install off, no network) is the
        // error, with what asked for the toolchain.
        let mut refuse = |_: &Install<'_>| Err("told not to install".to_string());
        let err = select_with(&env, Some("beta"), &mut refuse).unwrap_err();
        assert!(err.contains("told not to install"), "{err}");
        assert!(err.contains("'beta' (+beta)"), "{err}");

        // A custom name cannot be installed: the installer is not asked.
        let err = sel(&env, Some("mine")).unwrap_err();
        assert!(err.contains("'mine' (+mine) is not installed"), "{err}");
        assert!(err.contains(STABLE), "{err}");

        // A toolchain without a compiler is no toolchain to build with.
        fs::create_dir_all(s.path("rustup/toolchains/empty/bin")).unwrap();
        let err = sel(&env, Some("empty")).unwrap_err();
        assert!(err.contains("has no rustc"), "{err}");
    }

    #[test]
    fn select_config_override() {
        let s = Scratch::new("sel-override");
        let rustc = s.exe("opt/bin/rustc");
        let rustdoc = s.exe("opt/bin/rustdoc");
        s.toolchain(STABLE);
        s.write("proj/rust-toolchain", "stable");
        let mut env = s.env(&[]);
        env.env_toolchain = Some("stable".to_string());
        env.rustc_override = Some(rustc.clone());
        let got = sel(&env, None).unwrap();
        assert_eq!(got.rustc, rustc);
        assert_eq!(got.rustdoc, Some(rustdoc));
        assert_eq!(got.dir, None);
        assert_eq!(got.name, rustc.to_str().unwrap());
        assert!(got.env.is_empty());
        assert_eq!(got.source, "[ship] rustc");

        env.rustc_override = Some(s.path("opt/bin/missing"));
        assert!(sel(&env, None).unwrap_err().contains("not an executable"));
    }

    #[test]
    fn select_implicit_requests_in_rustup_order() {
        let s = Scratch::new("sel-implicit");
        s.exe("a/rustc");
        s.toolchain(STABLE);
        s.toolchain(V195);
        let beta = "beta-x86_64-unknown-linux-gnu";
        s.toolchain(beta);
        let mut env = s.env(&["a"]);
        env.cwd = s.path("proj/sub/dir");
        fs::create_dir_all(&env.cwd).unwrap();
        let name = |env: &Env| sel(env, None).map(|got| got.name);

        // Nothing asks for a toolchain: the compiler on PATH.
        let got = sel(&env, None).unwrap();
        assert_eq!(got.rustc, s.path(&format!("a/rustc{EXE_SUFFIX}")));
        assert_eq!(
            (got.dir, got.rustdoc, got.source.as_str()),
            (None, None, "PATH")
        );
        assert!(got.env.is_empty());

        // rustup's default beats it.
        s.write(
            "rustup/settings.toml",
            "default_toolchain = \"beta-x86_64-unknown-linux-gnu\"\n",
        );
        assert_eq!(name(&env).unwrap(), beta);
        assert_eq!(sel(&env, None).unwrap().source, "the rustup default");
        // A toolchain file beats the default; a nearer one wins.
        s.write(
            "proj/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95\"\n",
        );
        assert_eq!(name(&env).unwrap(), V195);
        s.write("proj/sub/rust-toolchain", "stable\n");
        let got = sel(&env, None).unwrap();
        assert_eq!(got.name, STABLE);
        assert!(got.source.contains("rust-toolchain"), "{}", got.source);
        // A directory override beats the files.
        let settings = format!(
            "default_toolchain = \"{beta}\"\n[overrides]\n{:?} = \"{V195}\"\n",
            s.path("proj/sub").to_str().unwrap()
        );
        s.write("rustup/settings.toml", &settings);
        assert_eq!(name(&env).unwrap(), V195);
        // RUSTUP_TOOLCHAIN beats them all, by name or by path.
        env.env_toolchain = Some("beta".to_string());
        assert_eq!(name(&env).unwrap(), beta);
        let dir = s.path(&format!("rustup/toolchains/{STABLE}"));
        env.env_toolchain = Some(dir.to_str().unwrap().to_string());
        let got = sel(&env, None).unwrap();
        assert_eq!(got.name, dir.to_str().unwrap());
        assert_eq!(got.rustc, tool(&s, STABLE, "rustc"));
        assert_eq!(var(&got, "RUSTUP_TOOLCHAIN"), Some(dir.into()));
        env.env_toolchain = Some(s.path("nowhere").to_str().unwrap().to_string());
        assert!(sel(&env, None).unwrap_err().contains("is not a directory"));

        // A broken toolchain file is an error: nothing else is built with.
        env.env_toolchain = None;
        s.write("proj/sub/dir/rust-toolchain.toml", "[toolchain\n");
        let err = sel(&env, None).unwrap_err();
        assert!(err.contains("rust-toolchain.toml"), "{err}");
    }

    #[test]
    fn select_toolchain_file_installs_with_its_extras() {
        let s = Scratch::new("sel-file");
        s.exe("a/rustc");
        s.write(
            "proj/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95.0\"\nprofile = \"minimal\"\n\
             components = [\"rust-src\", \"llvm-tools\"]\n\
             targets = [\"wasm32-unknown-unknown\"]\n",
        );
        let env = s.env(&["a"]);
        let mut asked = None;
        let mut install = |want: &Install<'_>| {
            asked = Some((want.spec.to_string(), want.extras.clone()));
            s.toolchain(V195);
            fs::create_dir_all(s.path(&format!(
                "rustup/toolchains/{V195}/lib/rustlib/wasm32-unknown-unknown"
            )))
            .unwrap();
            Ok(s.path(&format!("rustup/toolchains/{V195}")))
        };
        // Not the compiler on PATH: the file's toolchain, installed.
        let got = select_with(&env, None, &mut install).unwrap();
        assert_eq!(got.rustc, tool(&s, V195, "rustc"));
        assert!(got.warnings.is_empty(), "{:?}", got.warnings);
        let (spec, extras) = asked.unwrap();
        assert_eq!(spec, "1.95.0");
        assert_eq!(extras.components, ["rust-src", "llvm-tools"]);
        assert_eq!(extras.targets, ["wasm32-unknown-unknown"]);
        assert_eq!(extras.profile.as_deref(), Some("minimal"));

        // Installed already, without a target the file lists: a warning.
        s.write(
            "proj/rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.95.0\"\ntargets = [\"thumbv7em-none-eabi\"]\n",
        );
        let got = sel(&env, None).unwrap();
        assert_eq!(got.warnings.len(), 1);
        assert!(got.warnings[0].contains("thumbv7em-none-eabi"));
    }

    #[test]
    fn select_falls_back_to_stable() {
        let s = Scratch::new("sel-stable");
        let env = s.env(&[]);
        // Nothing at all: stable is installed.
        let mut asked = Vec::new();
        let mut install = |want: &Install<'_>| {
            asked.push(want.spec.to_string());
            s.toolchain(STABLE);
            Ok(s.path(&format!("rustup/toolchains/{STABLE}")))
        };
        let got = select_with(&env, None, &mut install).unwrap();
        assert_eq!(got.rustc, tool(&s, STABLE, "rustc"));
        assert_eq!(asked, ["stable"]);
        // Installed toolchains but nothing selecting one: the stable one.
        s.toolchain(V195);
        assert_eq!(sel(&env, None).unwrap().name, STABLE);
    }

    #[test]
    fn select_with_the_real_installer_and_auto_install_off() {
        // `select` itself, for a toolchain that is missing: with
        // auto-install off it fails before any download.
        let s = Scratch::new("sel-real");
        let env = s.env(&[]);
        let cfg = crate::config::Config::from_toml("[ship]\nauto-install = false\n").unwrap();
        if std::env::var_os("SHIP_AUTO_INSTALL").is_some() {
            return; // The environment would win over this configuration.
        }
        let mut install = |want: &Install<'_>| {
            let options = crate::install::Options::from_config(&cfg)?;
            crate::install::install_with(&options, want.spec, want.host, want.rustup_home)
        };
        let err = select_with(&env, None, &mut install).unwrap_err();
        assert!(err.contains("told not to install"), "{err}");
        assert!(err.contains("nothing selects a toolchain"), "{err}");
        assert!(!s.path("rustup/toolchains").exists());
    }

    #[cfg(unix)]
    #[test]
    fn select_never_returns_a_rustup_proxy() {
        use std::os::unix::fs::symlink;
        let s = Scratch::new("sel-proxy");
        s.exe("cargo/bin/rustup");
        symlink("rustup", s.path("cargo/bin/rustc")).unwrap();
        symlink("rustup", s.path("cargo/bin/rustdoc")).unwrap();
        s.toolchain(STABLE);
        s.toolchain(V195);
        let mut env = s.env(&["cargo/bin"]);
        // The proxy would run the default toolchain: so does ship, and it
        // leaves PATH alone, since the proxy follows RUSTUP_TOOLCHAIN.
        s.write(
            "rustup/settings.toml",
            "default_toolchain = \"1.95.0-x86_64-unknown-linux-gnu\"\n",
        );
        let got = sel(&env, None).unwrap();
        assert_eq!(got.rustc, tool(&s, V195, "rustc"));
        assert_eq!(var(&got, "RUSTUP_TOOLCHAIN"), Some(V195.into()));
        assert_eq!(var(&got, "PATH"), None);
        // No default: the proxy is still not the compiler.
        fs::remove_file(s.path("rustup/settings.toml")).unwrap();
        assert_eq!(sel(&env, None).unwrap().rustc, tool(&s, STABLE, "rustc"));
        // Nor as the configured compiler.
        env.rustc_override = Some(s.path("cargo/bin/rustc"));
        assert!(sel(&env, None).unwrap_err().contains("rustup proxy"));
        // A plain rustc next to a rustdoc proxy: no rustdoc.
        let rustc = s.exe("mixed/rustc");
        symlink(s.path("cargo/bin/rustup"), s.path("mixed/rustdoc")).unwrap();
        env.rustc_override = Some(rustc);
        assert_eq!(sel(&env, None).unwrap().rustdoc, None);
    }

    /// The toolchains of this machine, read-only: selects among them and
    /// runs the compilers selected. Only `toolchains` of the rustup home is
    /// looked at (through a link in a scratch rustup home, which has no
    /// settings), and `PATH` is an empty directory. Run by hand:
    /// `cargo test --bin ship toolchain::tests::select_on_this_machine -- --ignored --nocapture`
    #[cfg(unix)]
    #[test]
    #[ignore = "runs the rustup toolchains of this machine"]
    fn select_on_this_machine() {
        let s = Scratch::new("sel-machine");
        let real = rustup_home().unwrap().join("toolchains");
        fs::create_dir_all(s.path("rustup")).unwrap();
        fs::create_dir_all(s.path("empty")).unwrap();
        std::os::unix::fs::symlink(&real, s.path("rustup/toolchains")).unwrap();
        let mut env = s.env(&["empty"]);
        env.hosts = host_triples(host_triple());
        let run = |got: &Selected, tool: &Path| {
            let mut cmd = Command::new(tool);
            got.apply_env(&mut cmd);
            let out = cmd.arg("-vV").output().unwrap();
            out.status
                .success()
                .then(|| String::from_utf8(out.stdout).unwrap())
        };
        let installed = env.installed();
        println!("{} toolchains in {}", installed.len(), real.display());

        // No default, no rustc on PATH: the stable toolchain.
        let got = sel(&env, None).unwrap();
        println!("nothing selected: {} ({})", got.name, got.rustc.display());
        assert!(got.name.starts_with("stable-"), "{}", got.name);
        assert!(!is_rustup_proxy(&got.rustc));
        let text = run(&got, &got.rustc).unwrap();
        assert!(text.starts_with("rustc "), "{text}");
        let rustdoc = got.rustdoc.clone().unwrap();
        assert!(run(&got, &rustdoc).unwrap().starts_with("rustdoc "));

        // Each installed toolchain, by its full name and through a
        // toolchain file.
        let mut ran = 0;
        for name in &installed {
            let got = match sel(&env, Some(name)) {
                Ok(got) => got,
                Err(e) => {
                    println!("+{name}: {e}");
                    continue;
                }
            };
            assert_eq!(got.name, *name);
            assert_eq!(got.dir, Some(s.path("rustup/toolchains").join(name)));
            let Some(text) = run(&got, &got.rustc) else {
                println!("+{name}: its rustc does not run");
                assert!(parse_name(name).is_none(), "{name}");
                continue;
            };
            println!("+{name}: {}", text.lines().next().unwrap_or(""));
            assert!(text.starts_with("rustc "), "{text}");
            // A lookup through the environment stays on the toolchain.
            let mut nested = Command::new("rustc");
            got.apply_env(&mut nested);
            let nested = nested.arg("-vV").output().unwrap();
            assert_eq!(String::from_utf8(nested.stdout).unwrap(), text);

            s.write("proj/rust-toolchain", name);
            let by_file = sel(&env, None).unwrap();
            assert_eq!((by_file.rustc, by_file.env), (got.rustc, got.env));
            fs::remove_file(s.path("proj/rust-toolchain")).unwrap();
            ran += 1;
        }
        assert!(ran > 0);
        // Short names, as after `+` and in RUSTUP_TOOLCHAIN.
        env.env_toolchain = Some("stable".to_string());
        assert!(sel(&env, None).unwrap().name.starts_with("stable-"));
        if let Ok(got) = sel(&env, Some("nightly")) {
            let text = run(&got, &got.rustc).unwrap();
            assert!(text.contains("-nightly"), "{text}");
        }
    }

    #[test]
    fn prepends_paths() {
        let joined = |dirs: &[&str]| std::env::join_paths(dirs).unwrap();
        assert_eq!(prepend_path(Path::new("x"), None), Some("x".into()));
        assert_eq!(
            prepend_path(Path::new("x"), Some(&joined(&["a", "b"]))),
            Some(joined(&["x", "a", "b"]))
        );
        // Not twice.
        assert_eq!(
            prepend_path(Path::new("x"), Some(&joined(&["a", "x"]))),
            Some(joined(&["x", "a"]))
        );
    }
}
