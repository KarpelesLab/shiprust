//! `ship toolchain`, `ship component` and `ship target`: what is installed
//! in `$RUSTUP_HOME/toolchains`, and changing it, as the commands of the
//! same names do in rustup. Also gives a command the part of its toolchain
//! that is missing ([`provide`]).
//!
//! ```text
//! ship toolchain list
//! ship toolchain install <toolchain>... [--profile minimal|default] [-c <component>]... [-t <target>]...
//! ship toolchain uninstall <toolchain>...
//! ship component list [--installed] [--toolchain <toolchain>]
//! ship component add|remove <component>... [--target <triple>] [--toolchain <toolchain>]
//! ship target list [--installed] [--toolchain <toolchain>]
//! ship target add|remove <triple>... [--toolchain <toolchain>]
//! ```
//!
//! Without `--toolchain`, `component` and `target` are about the toolchain
//! a build in the current directory would use (`+toolchain`, a toolchain
//! file, the default: see [`crate::toolchain`]). Lists go to standard
//! output, in rustup's format; what is done is said on standard error as
//! rustup says it (`info: ...`).
//!
//! These commands work on toolchains installed from a channel of Rust's
//! distribution server, by rustup or by `ship` ([`crate::install`]). The
//! rustup program is never run, and nothing here needs it.
//!
//! # What differs from rustup
//!
//! - There is no `update`, `link`, `default` or `override`: a toolchain is
//!   installed once and stays as it is; a channel such as `stable` is not
//!   moved to a newer release.
//! - `toolchain install` of a toolchain that is installed adds what `-c`
//!   and `-t` ask for and changes nothing else.
//! - `--profile complete` does not exist.
//! - Without `--toolchain`, a toolchain that is selected and missing is
//!   installed first, as for a build.

use super::{Failure, Outcome, Session};
use crate::cli::{Action, BuildArgs, Command, RustupArgs};
use crate::install::component::{self, Managed};
use crate::install::manifest::Profile;
use crate::install::{self, Options};
use crate::toolchain;
use std::process::ExitCode;

/// `println!`, for lists: a reader that stops reading (`| head`) ends the
/// list, not `ship` with a panic.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

/// The build options of a command that compiles.
fn build_args(command: &Command) -> Option<&BuildArgs> {
    match command {
        Command::Build(args) | Command::Check(args) => Some(args),
        Command::Run(args) => Some(&args.build),
        Command::Test(args) | Command::Bench(args) => Some(&args.build),
        Command::Clippy(args) => Some(&args.build),
        Command::Fix(args) => Some(&args.build),
        Command::Rustc(args) => Some(&args.build),
        Command::Rustdoc(args) => Some(&args.build),
        _ => None,
    }
}

/// Before a command that compiles: adds to the selected toolchain what the
/// command needs and the toolchain lacks, the standard library of the
/// `--target` (or `build.target`) and, for `ship clippy`, clippy. Other
/// commands need nothing.
pub fn provide(session: &mut Session, command: &Command) -> Result<(), Failure> {
    let Some(args) = build_args(command) else {
        return Ok(());
    };
    let clippy = matches!(command, Command::Clippy(_));
    let target = match &args.target {
        Some(target) => Some(target.clone()),
        None => match session.ctx.cfg.cargo("build.target") {
            Some(toml::Value::String(target)) => Some(target),
            Some(toml::Value::Array(list)) => match list.as_slice() {
                [toml::Value::String(target)] => Some(target.clone()),
                _ => None,
            },
            _ => None,
        },
    };
    if target.is_none() && !clippy {
        return Ok(());
    }
    // A toolchain that cannot be selected is for the command to report.
    let Ok(selected) = toolchain::select(&session.ctx) else {
        return Ok(());
    };
    if let Some(target) = &target {
        toolchain::provide_target(&session.ctx, &selected, target)?;
    }
    if clippy {
        toolchain::provide_component(&session.ctx, &selected, "clippy-driver", "clippy")?;
    }
    Ok(())
}

/// The options of an installation asked for by name: the configuration's,
/// but allowed whatever `auto-install` says, which is about what `ship`
/// does unasked.
fn options(session: &Session) -> Result<Options, Failure> {
    let mut options = Options::from_config(&session.ctx.cfg)?;
    options.auto_install = true;
    options.quiet = session.global.quiet;
    Ok(options)
}

/// The rustup home, which these commands cannot do without.
fn rustup_home() -> Result<std::path::PathBuf, Failure> {
    toolchain::rustup_home()
        .ok_or_else(|| Failure::new("cannot find the rustup home: set RUSTUP_HOME"))
}

/// What the compiler of a toolchain is, from its channel manifest:
/// `rustc 1.95.0 (59807616e 2026-04-14)`.
fn describe(toolchain: &Managed) -> String {
    match toolchain.manifest.rustc_version() {
        Some(version) => format!("rustc {version}"),
        None => "rustc".to_string(),
    }
}

/// `ship toolchain`.
pub fn toolchain(session: &mut Session, args: &RustupArgs) -> Outcome {
    let home = rustup_home()?;
    match args.action {
        Action::List => {
            let names = toolchain::installed();
            if names.is_empty() {
                say!("no installed toolchains");
                return Ok(ExitCode::SUCCESS);
            }
            let active = toolchain::active(&session.ctx).map(|selected| selected.name);
            let default = toolchain::default_name().map(|name| toolchain::full_name(&name));
            for name in names {
                let mut notes = Vec::new();
                if active.as_deref() == Some(&name) {
                    notes.push("active");
                }
                if default.as_deref() == Some(&name) {
                    notes.push("default");
                }
                if notes.is_empty() {
                    say!("{name}");
                } else {
                    say!("{name} ({})", notes.join(", "));
                }
            }
        }
        Action::Add => {
            let mut options = options(session)?;
            if let Some(profile) = &args.profile {
                options.profile = Profile::parse(profile).map_err(|_| {
                    Failure::new(format!(
                        "invalid value '{profile}' for '--profile <PROFILE>'\n  \
                         [possible values: minimal, default]"
                    ))
                })?;
                // The profile asked for here wins over the configured list.
                options.only = None;
            }
            options.components.extend(args.components.iter().cloned());
            options.targets.extend(args.targets.iter().cloned());
            for spec in &args.names {
                let name = match toolchain::find_installed(spec) {
                    Some(name) => {
                        // Installed: only what is asked on top is added.
                        let managed = Managed::open(&home, &name);
                        if !args.components.is_empty() || !args.targets.is_empty() {
                            let managed = managed.clone()?;
                            let mut packages = Vec::new();
                            for component in &args.components {
                                packages.push(managed.package(component, None)?);
                            }
                            for target in &args.targets {
                                packages.push(managed.package("rust-std", Some(target))?);
                            }
                            component::add(&options, &managed, &packages, true)?;
                        }
                        let what = managed.as_ref().map_or("rustc".to_string(), describe);
                        session.shell.finish_progress();
                        say!("\n  {name} unchanged - {what}\n");
                        continue;
                    }
                    None => name_of(spec),
                };
                session
                    .shell
                    .info(format_args!("installing toolchain '{name}'"));
                let dir = install::install_with(&options, spec, toolchain::host_triple(), &home)?;
                let name = dir
                    .file_name()
                    .map_or(name, |name| name.to_string_lossy().into_owned());
                let what =
                    Managed::open(&home, &name).map_or("rustc".to_string(), |t| describe(&t));
                say!("\n  {name} installed - {what}\n");
            }
        }
        Action::Remove => {
            for spec in &args.names {
                // An exact name, or a channel's name for the host: nothing
                // is guessed about what to delete.
                let name = name_of(spec);
                session
                    .shell
                    .info(format_args!("uninstalling toolchain '{name}'"));
                if component::uninstall(&home, &name, session.global.quiet)? {
                    session
                        .shell
                        .info(format_args!("toolchain '{name}' uninstalled"));
                } else {
                    session
                        .shell
                        .info(format_args!("no toolchain installed for '{name}'"));
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The name of the directory of the toolchain `spec`: itself when it is
/// installed under that name, else the name rustup would give it.
fn name_of(spec: &str) -> String {
    if toolchain::installed().iter().any(|name| name == spec) {
        spec.to_string()
    } else {
        toolchain::full_name(spec)
    }
}

/// The toolchain `component` and `target` are about: `--toolchain`, or the
/// one selected here.
fn subject(session: &mut Session, args: &RustupArgs) -> Result<Managed, Failure> {
    let home = rustup_home()?;
    let name = match &args.toolchain {
        Some(spec) => toolchain::find_installed(spec)
            .ok_or_else(|| Failure::new(format!("toolchain '{spec}' is not installed")))?,
        None => {
            let selected = toolchain::select(&session.ctx)?;
            if selected.dir.is_none() {
                return Err(Failure::new(format!(
                    "the compiler selected here, {} ({}), belongs to no toolchain ship can \
                     change; name one with --toolchain",
                    selected.name, selected.source
                )));
            }
            selected.name
        }
    };
    Ok(Managed::open(&home, &name)?)
}

/// `ship component`.
pub fn component(session: &mut Session, args: &RustupArgs) -> Outcome {
    let toolchain = subject(session, args)?;
    let target = args.targets.first().map(String::as_str);
    match args.action {
        Action::List => {
            for (package, installed) in toolchain.offered() {
                let name = component::shown(&package);
                match (installed, args.installed) {
                    (true, true) => say!("{name}"),
                    (true, false) => say!("{name} (installed)"),
                    (false, true) => {}
                    (false, false) => say!("{name}"),
                }
            }
        }
        Action::Add => {
            let options = options(session)?;
            for name in &args.names {
                let package = toolchain.package(name, target)?;
                change(session, &toolchain, &package, Some(&options))?;
            }
        }
        Action::Remove => {
            for name in &args.names {
                let package = toolchain.package(name, target)?;
                change(session, &toolchain, &package, None)?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `ship target`.
pub fn target(session: &mut Session, args: &RustupArgs) -> Outcome {
    let toolchain = subject(session, args)?;
    match args.action {
        Action::List => {
            let mut rows: Vec<(String, bool)> = toolchain
                .offered()
                .into_iter()
                .filter(|(package, _)| package.pkg == "rust-std" && package.target != "*")
                .map(|(package, installed)| (package.target, installed))
                .collect();
            rows.sort();
            for (triple, installed) in rows {
                match (installed, args.installed) {
                    (true, true) => say!("{triple}"),
                    (true, false) => say!("{triple} (installed)"),
                    (false, true) => {}
                    (false, false) => say!("{triple}"),
                }
            }
        }
        Action::Add => {
            let options = options(session)?;
            for triple in &args.names {
                let package = toolchain.package("rust-std", Some(triple)).map_err(|_| {
                    Failure::new(format!(
                        "toolchain '{}' does not support target '{triple}'\n\
                         note: `ship target list` shows the targets it can have a standard \
                         library for",
                        toolchain.name
                    ))
                })?;
                change(session, &toolchain, &package, Some(&options))?;
            }
        }
        Action::Remove => {
            for triple in &args.names {
                let package = toolchain.package("rust-std", Some(triple))?;
                change(session, &toolchain, &package, None)?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Adds (with `options`) or removes one component, saying it as rustup
/// does.
fn change(
    session: &mut Session,
    toolchain: &Managed,
    package: &install::manifest::Package,
    add: Option<&Options>,
) -> Result<(), Failure> {
    let short = package.pkg.strip_suffix("-preview").unwrap_or(&package.pkg);
    let target = if package.target == "*" {
        &toolchain.host
    } else {
        &package.target
    };
    // rustup names the target of what is not for the host.
    let shown = if *target == toolchain.host {
        format!("'{short}'")
    } else {
        format!("'{short}' for '{target}'")
    };
    match add {
        Some(options) => {
            if toolchain.installed().contains(&package.component_name()) {
                session.shell.info(format_args!(
                    "component '{short}' for target '{target}' is up to date"
                ));
                return Ok(());
            }
            session
                .shell
                .info(format_args!("installing component {shown}"));
            component::add(options, toolchain, std::slice::from_ref(package), false)?;
        }
        None => {
            session
                .shell
                .info(format_args!("removing component {shown}"));
            component::remove(
                session.global.quiet,
                toolchain,
                std::slice::from_ref(package),
            )?;
        }
    }
    Ok(())
}
