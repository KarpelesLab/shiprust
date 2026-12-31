//! Carries out a command line: the driver that joins the parts of `ship`.
//!
//! [`main`] parses the arguments ([`crate::cli`]) and runs the command:
//!
//! - `build`, `check`, `run`, `test`, `bench` and `clippy` go through
//!   [`compile`], the one pipeline from a command line to a finished
//!   build, then [`run`] and [`test`] start what was built;
//! - `doc` is [`doc`], which builds through [`compile`] too, as do
//!   `rustc` and `rustdoc` ([`rustc`]) and `fix` ([`fix`]);
//! - `clean`, `update` and `fmt` are [`clean`], [`update`] and [`fmt`];
//! - `tree`, `metadata`, `generate-lockfile`, `fetch`, `pkgid` and
//!   `locate-project`, which only need the resolved graph, are [`deps`]'s;
//! - `add` and `remove` are [`add`], which edits manifests in place;
//! - `gc` is [`crate::gc`]'s;
//! - `install` and `uninstall` are [`install`], `new` and `init` are
//!   [`new`], and `toolchain`, `component` and `target` are [`toolchains`],
//!   which also gives a build the component or the standard library its
//!   toolchain lacks;
//! - `--version`, `--list`, `help` and `--explain` are answered here;
//! - a cargo command `ship` does not have yet is refused by name.
//!
//! No command runs cargo.
//!
//! # Exit status
//!
//! As cargo's: 0 when the command succeeded, 101 when it failed (a build
//! error, a failing test, something not supported), 1 for a command line
//! that could not be read, and the status of the program for `ship run`.
//! A build that was interrupted ends with 128 plus the signal's number.

mod add;
mod clean;
mod clippy;
pub(crate) mod compile;
mod config;
mod deps;
mod doc;
mod fix;
mod fmt;
mod info;
mod install;
mod login;
mod metadata;
mod migrate;
mod new;
mod owner;
mod package;
mod profile;
mod publish;
mod report;
mod run;
mod rustc;
mod search;
mod select;
mod spec;
mod test;
mod timings;
// (`toolchain` is the crate's, used here.)
mod tomledit;
#[path = "toolchain.rs"]
mod toolchains;
mod tree;
mod update;
mod vendor;
mod yank;

use crate::cli::{self, Cli, Command, Global, ToolCommand};
use crate::config::Config;
use crate::ui::{Shell, Verbosity};
use crate::{Ctx, gc, toolchain};
use std::ffi::OsString;
use std::process::ExitCode;

/// Why a command did not succeed.
#[derive(Debug)]
pub struct Failure {
    /// What to print after `error: `; `None` when everything was said
    /// already (a build that reported its own errors).
    pub message: Option<String>,
    /// The exit status.
    pub code: u8,
}

impl Failure {
    /// A failure with cargo's usual status, 101.
    pub fn new(message: impl std::fmt::Display) -> Failure {
        Failure {
            message: Some(message.to_string()),
            code: 101,
        }
    }

    /// A failure that was reported already, ending with `code`.
    pub fn silent(code: u8) -> Failure {
        Failure {
            message: None,
            code,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Failure {
        Failure::new(message)
    }
}

/// What a command returns.
pub type Outcome = Result<ExitCode, Failure>;

/// What every command works with.
pub struct Session {
    /// The configuration, the directory and the `+toolchain`.
    pub ctx: Ctx,
    /// Where everything for people is printed.
    pub shell: Shell,
    /// The options every command has.
    pub global: Global,
}

/// What an `[alias]` entry of the configuration holds: a string, split
/// at spaces, or an array of arguments.
fn alias_of(cfg: &Config, name: &str) -> Option<Vec<String>> {
    match cfg.cargo(&format!("alias.{name}"))? {
        toml::Value::String(text) => Some(text.split_whitespace().map(str::to_string).collect()),
        toml::Value::Array(items) => Some(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
        ),
        _ => None,
    }
}

/// The configuration a command line runs with: the files seen from
/// `cwd`, with the `--config` arguments of `global` on top.
fn configuration(global: &Global, cwd: &std::path::Path) -> Result<Config, String> {
    let mut tables = Vec::new();
    for arg in &global.config {
        // As in cargo: a value that names a file is a file to load.
        let file = cwd.join(arg);
        let table = if file.is_file() {
            std::fs::read_to_string(&file)
                .map_err(|e| e.to_string())
                .and_then(|text| text.parse::<toml::Table>().map_err(|e| e.to_string()))
                .map_err(|e| format!("failed to load --config file `{}`: {e}", file.display()))
        } else {
            cli::config_inline(arg)
        };
        tables.push(table?);
    }
    Ok(Config::load(cwd).with_cli(tables))
}

/// `args` with the command replaced by what the `[alias]` table of the
/// configuration says it stands for, when the command is not one of
/// ship's by its full name: cargo's rule, where a command wins over an
/// alias of its name and an alias wins over a short name (`b`, `t`). An
/// alias may stand for another; one that comes back to itself is cargo's
/// error. `None` when the command is no alias.
///
/// The configuration is the one the command will run with: the files
/// seen from the directory of `-C`, the `--config` arguments written
/// before the command, and `CARGO_ALIAS_<NAME>`. (cargo reads its aliases
/// before it applies `--config`, and so does not see one given there.)
fn expand_alias(args: &[OsString]) -> Result<Option<Vec<OsString>>, String> {
    let name_at = |args: &[OsString]| {
        let position = cli::command_position(args)?;
        Some((position, args[position].to_string_lossy().into_owned()))
    };
    // Nothing to read for a command given by its name.
    match name_at(args) {
        Some((_, name)) if !cli::is_command_name(&name) => {}
        _ => return Ok(None),
    }
    let (Some(global), Ok(cwd)) = (cli::leading_global(args), std::env::current_dir()) else {
        return Ok(None);
    };
    let cwd = match &global.directory {
        Some(dir) => cwd.join(dir),
        None => cwd,
    };
    // A configuration that cannot be used is for the command to report.
    let Ok(cfg) = configuration(&global, &cwd) else {
        return Ok(None);
    };
    let mut args = args.to_vec();
    let mut seen: Vec<String> = Vec::new();
    loop {
        let Some((position, name)) = name_at(&args) else {
            return Ok((!seen.is_empty()).then_some(args));
        };
        if cli::is_command_name(&name) {
            return Ok((!seen.is_empty()).then_some(args));
        }
        let Some(expansion) = alias_of(&cfg, &name).filter(|words| !words.is_empty()) else {
            // No such command: said about what was typed, or about what
            // the alias led to.
            return Ok((!seen.is_empty()).then_some(args));
        };
        if seen.contains(&name) {
            seen.push(name.clone());
            return Err(format!(
                "alias {} has unresolvable recursive definition: {}",
                seen[0],
                seen.join(" -> ")
            ));
        }
        seen.push(name);
        args.splice(
            position..=position,
            expansion.into_iter().map(OsString::from),
        );
    }
}

/// Runs `ship` with `args` (the arguments after the program's name) and
/// gives the exit status of the process.
pub fn main(args: &[OsString]) -> ExitCode {
    let expanded = match expand_alias(args) {
        Ok(expanded) => expanded,
        Err(message) => {
            let mut shell = Shell::stderr(Verbosity::Normal, None, &Config::default());
            shell.error(message);
            return ExitCode::from(101);
        }
    };
    let args = expanded.as_deref().unwrap_or(args);
    let cli = match cli::parse(args) {
        Ok(cli) => cli,
        Err(error) => {
            let mut shell = Shell::stderr(Verbosity::Normal, None, &Config::default());
            shell.error(&error);
            return ExitCode::from(error.exit_code());
        }
    };
    let Cli {
        toolchain,
        global,
        command,
    } = cli;
    let mut session = match Session::new(toolchain, global) {
        Ok(session) => session,
        Err(failed) => {
            let (mut shell, message) = *failed;
            shell.error(message);
            return ExitCode::from(101);
        }
    };
    // As cargo: an alias named like a command is never used, and said so.
    if let Some(position) = cli::command_position(args) {
        let name = args[position].to_string_lossy();
        if cli::is_command_name(&name) && alias_of(&session.ctx.cfg, &name).is_some() {
            session.shell.warning(format_args!(
                "user-defined alias `{name}` is ignored, because it is shadowed by a built-in \
                 command"
            ));
        }
    }
    // What the toolchain lacks for this command, installed first.
    let provided = toolchains::provide(&mut session, &command);
    let result = match command {
        _ if provided.is_err() => provided.map(|()| ExitCode::SUCCESS),
        Command::Build(args) => compile::build_command(&mut session, &args, false),
        Command::Check(args) => compile::build_command(&mut session, &args, true),
        Command::Run(args) => run::run(&mut session, &args),
        Command::Test(args) => test::test(&mut session, &args),
        Command::Clean(args) => clean::clean(&mut session, &args),
        Command::Update(args) => update::update(&mut session, &args),
        Command::Deps(command) => deps::run(&mut session, command),
        Command::Add(args) => add::add(&mut session, &args),
        Command::Remove(args) => add::remove(&mut session, &args),
        Command::Publishing(command) => match command {
            cli::PubCommand::Package(args) => package::package(&mut session, &args),
            cli::PubCommand::Publish(args) => publish::publish(&mut session, &args),
            cli::PubCommand::Login(args) => login::login(&mut session, &args),
            cli::PubCommand::Logout(args) => login::logout(&mut session, &args),
            cli::PubCommand::Search(args) => search::search(&mut session, &args),
            cli::PubCommand::Info(args) => info::info(&mut session, &args),
            cli::PubCommand::Owner(args) => owner::owner(&mut session, &args),
            cli::PubCommand::Yank(args) => yank::yank(&mut session, &args),
            cli::PubCommand::Vendor(args) => vendor::vendor(&mut session, &args),
        },
        Command::Bench(args) => test::bench(&mut session, &args),
        Command::Clippy(args) => clippy::clippy(&mut session, &args),
        Command::Fix(args) => fix::fix(&mut session, &args),
        Command::Rustc(args) => rustc::rustc(&mut session, &args),
        Command::Rustdoc(args) => rustc::rustdoc(&mut session, &args),
        Command::Doc(args) => doc::doc(&mut session, &args),
        Command::Fmt(args) => fmt::fmt(&mut session, &args),
        Command::Gc(args) => gc::main(&session.ctx, &args).map_err(Failure::from),
        Command::Tool(ToolCommand::Install(args)) => install::install(&mut session, &args),
        Command::Tool(ToolCommand::Uninstall(args)) => install::uninstall(&mut session, &args),
        Command::Tool(ToolCommand::New(args)) => new::new(&mut session, &args, false),
        Command::Tool(ToolCommand::Init(args)) => new::new(&mut session, &args, true),
        Command::Tool(ToolCommand::Config(args)) => config::get(&mut session, &args),
        Command::Tool(ToolCommand::Toolchain(args)) => toolchains::toolchain(&mut session, &args),
        Command::Tool(ToolCommand::Component(args)) => toolchains::component(&mut session, &args),
        Command::Tool(ToolCommand::Target(args)) => toolchains::target(&mut session, &args),
        Command::Unsupported(name) => {
            // Not an `error:` line: the command is right, `ship` is behind.
            session
                .shell
                .diagnostics(&format!("ship: `{name}` is not supported yet"));
            Err(Failure::silent(101))
        }
        Command::NotProvided(why) => Err(Failure::new(why)),
        Command::Help(topic) => {
            print!("{}", cli::help(topic));
            Ok(ExitCode::SUCCESS)
        }
        Command::Version { verbose } => version(&session, verbose),
        Command::List => {
            print!("{}", cli::list());
            Ok(ExitCode::SUCCESS)
        }
        Command::Explain(code) => explain(&session, &code),
    };
    session.shell.finish_progress();
    match result {
        Ok(code) => code,
        Err(failure) => {
            if let Some(message) = failure.message {
                session.shell.error(message);
            }
            ExitCode::from(failure.code)
        }
    }
}

impl Session {
    /// Changes to the directory of `-C`, loads the configuration with the
    /// `--config` arguments on top, and opens the shell. On failure, a
    /// shell to say why with.
    fn new(toolchain: Option<String>, global: Global) -> Result<Session, Box<(Shell, String)>> {
        let verbosity = Verbosity::from_flags(global.verbose, global.quiet);
        let fail = |message: String| {
            let shell = Shell::stderr(verbosity, global.color, &Config::default());
            Err(Box::new((shell, message)))
        };
        if let Some(dir) = &global.directory
            && let Err(e) = std::env::set_current_dir(dir)
        {
            return fail(format!(
                "could not change to directory `{}`: {e}",
                dir.display()
            ));
        }
        let cwd = match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(e) => return fail(format!("cannot find the current directory: {e}")),
        };
        let cfg = match configuration(&global, &cwd) {
            Ok(cfg) => cfg,
            Err(message) => return fail(message),
        };
        if let Some(message) = cfg.broken().first() {
            return fail(message.clone());
        }
        let shell = Shell::stderr(verbosity, global.color, &cfg);
        Ok(Session {
            ctx: Ctx {
                cfg,
                cwd,
                toolchain,
            },
            shell,
            global,
        })
    }
}

/// `ship --version`: `ship 0.0.0`; with `-v`, also what `ship` was built
/// for and the compiler it would build with here.
fn version(session: &Session, verbose: bool) -> Outcome {
    let version = env!("CARGO_PKG_VERSION");
    println!("ship {version}");
    if verbose {
        println!("release: {version}");
        println!("host: {}", toolchain::host_triple());
        match toolchain::select(&session.ctx) {
            Ok(selected) => {
                let mut cache = crate::rustc::cache::Cache::disabled();
                match crate::rustc::version::Version::query(&selected.rustc, &mut cache) {
                    Ok(rustc) => println!("rustc: {} ({})", rustc.short, selected.rustc.display()),
                    Err(e) => println!("rustc: {} ({e})", selected.rustc.display()),
                }
                println!("toolchain: {} ({})", selected.name, selected.source);
            }
            Err(e) => println!("rustc: none ({e})"),
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `ship --explain CODE`: what the selected compiler says of an error
/// code.
fn explain(session: &Session, code: &str) -> Outcome {
    let selected = toolchain::select(&session.ctx)?;
    let mut cmd = std::process::Command::new(&selected.rustc);
    selected.apply_env(&mut cmd);
    let status = cmd
        .arg("--explain")
        .arg(code)
        .status()
        .map_err(|e| format!("could not run `{}`: {e}", selected.rustc.display()))?;
    Ok(exit_code_of(status))
}

/// The exit status to end with after a program `ship` ran ended with
/// `status`: its own, or 128 plus the signal that ended it.
pub fn exit_code_of(status: std::process::ExitStatus) -> ExitCode {
    if let Some(code) = status.code() {
        return ExitCode::from((code & 0xff) as u8);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ExitCode::from((128 + signal).clamp(0, 255) as u8);
        }
    }
    ExitCode::from(101)
}
