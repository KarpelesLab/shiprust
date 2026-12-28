//! The command lines of the commands that do not build a workspace:
//! `install`, `uninstall`, `new`, `init` and `config` (cargo's), and `toolchain`,
//! `component` and `target` (rustup's, which `ship` has since it installs
//! toolchains itself).
//!
//! As for the build commands, each has one option table, which the parser
//! and the help text are both made from.
//!
//! # What differs from cargo and rustup
//!
//! - `--registry` and `--index` are refused: only crates.io is supported.
//! - `ship install --dry-run` (unstable in cargo) does not exist.
//! - `ship new --vcs` knows `git` and `none`; `hg`, `pijul` and `fossil`
//!   are refused as not supported yet.
//! - `toolchain`, `component` and `target` have rustup's actions `list`,
//!   `install`/`add` and `uninstall`/`remove` only.

use super::{
    BuildArgs, Cli, CliError, Command, Global, Heading, HelpTopic, Id, Mode, Opt, Parsed,
    Subcommand, build_args, common_options, finish, lock_options, merge_global, option_rows,
    options, parse_options, utf8,
};
use std::ffi::OsString;
use std::path::PathBuf;

/// The commands of this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// `install`.
    Install,
    /// `uninstall`.
    Uninstall,
    /// `new`.
    New,
    /// `init`.
    Init,
    /// `config`.
    Config,
    /// `toolchain`.
    Toolchain,
    /// `component`.
    Component,
    /// `target`.
    Target,
}

impl Tool {
    /// The name of the command.
    pub fn name(self) -> &'static str {
        match self {
            Tool::Install => "install",
            Tool::Uninstall => "uninstall",
            Tool::New => "new",
            Tool::Init => "init",
            Tool::Config => "config",
            Tool::Toolchain => "toolchain",
            Tool::Component => "component",
            Tool::Target => "target",
        }
    }

    /// The usage line of the command, without `Usage: `.
    pub fn usage(self) -> &'static str {
        match self {
            Tool::Install => "ship install [OPTIONS] [CRATE[@<VER>]]...",
            Tool::Uninstall => "ship uninstall [OPTIONS] [SPEC]...",
            Tool::New => "ship new [OPTIONS] <PATH>",
            Tool::Init => "ship init [OPTIONS] [PATH]",
            Tool::Config => "ship config get [OPTIONS] [KEY]",
            Tool::Toolchain => "ship toolchain [OPTIONS] <list|install|uninstall> [TOOLCHAIN]...",
            Tool::Component => "ship component [OPTIONS] <list|add|remove> [COMPONENT]...",
            Tool::Target => "ship target [OPTIONS] <list|add|remove> [TARGET]...",
        }
    }

    /// What the command does, for the help.
    fn about(self) -> &'static str {
        match self {
            Tool::Install => "Install a Rust binary",
            Tool::Uninstall => "Remove a Rust binary",
            Tool::New => "Create a new package at <path>",
            Tool::Init => "Create a new package in an existing directory",
            Tool::Config => "Inspect configuration values",
            Tool::Toolchain => "List, install or uninstall Rust toolchains",
            Tool::Component => "List, add or remove the components of a toolchain",
            Tool::Target => "List, add or remove the standard libraries of a toolchain",
        }
    }
}

/// A parsed command of this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCommand {
    /// `ship install`.
    Install(Box<InstallArgs>),
    /// `ship uninstall`.
    Uninstall(UninstallArgs),
    /// `ship new`.
    New(NewArgs),
    /// `ship init`.
    Init(NewArgs),
    /// `ship config get`.
    Config(ConfigArgs),
    /// `ship toolchain`.
    Toolchain(RustupArgs),
    /// `ship component`.
    Component(RustupArgs),
    /// `ship target`.
    Target(RustupArgs),
}

/// `ship install`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstallArgs {
    /// The crates to install, each `name` or `name@version`.
    pub crates: Vec<String>,
    /// `--version`.
    pub version: Option<String>,
    /// `--git`: the repository to install from.
    pub git: Option<String>,
    /// `--branch`.
    pub branch: Option<String>,
    /// `--tag`.
    pub tag: Option<String>,
    /// `--rev`.
    pub rev: Option<String>,
    /// `--path`: the directory of a local package to install.
    pub path: Option<PathBuf>,
    /// `--root`: where to install.
    pub root: Option<PathBuf>,
    /// `-f`: replace what is installed.
    pub force: bool,
    /// `--no-track`: keep no record of what is installed.
    pub no_track: bool,
    /// `--list`: print what is installed.
    pub list: bool,
    /// `--debug`: build with the `dev` profile.
    pub debug: bool,
    /// The options shared with `build`: targets, features, jobs, profile,
    /// target, target directory.
    pub build: BuildArgs,
}

/// `ship config get`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigArgs {
    /// The key to show, such as `build.jobs`; everything without one.
    pub key: Option<String>,
    /// `--format`.
    pub format: ConfigFormat,
    /// `--show-origin`: say where each value is set.
    pub show_origin: bool,
    /// `--merged no`: what each place sets, instead of the outcome.
    pub unmerged: bool,
}

/// What `ship config get --format` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfigFormat {
    /// `key = value` lines.
    #[default]
    Toml,
    /// One JSON object, from the root of the configuration.
    Json,
    /// The value alone, as JSON.
    JsonValue,
}

/// `ship uninstall`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UninstallArgs {
    /// The packages to remove (positional or `-p`).
    pub specs: Vec<String>,
    /// `--bin`: only these binaries.
    pub bins: Vec<String>,
    /// `--root`.
    pub root: Option<PathBuf>,
}

/// `ship new` and `ship init`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewArgs {
    /// The directory of the package; `init` defaults to the current one.
    pub path: Option<PathBuf>,
    /// `--vcs`.
    pub vcs: Option<String>,
    /// `--bin`.
    pub bin: bool,
    /// `--lib`.
    pub lib: bool,
    /// `--edition`.
    pub edition: Option<String>,
    /// `--name`.
    pub name: Option<String>,
}

/// What `toolchain`, `component` and `target` do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `list`.
    List,
    /// `install` or `add`.
    Add,
    /// `uninstall` or `remove`.
    Remove,
}

/// `ship toolchain`, `ship component` and `ship target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustupArgs {
    /// What to do.
    pub action: Action,
    /// The toolchains, components or targets it is about.
    pub names: Vec<String>,
    /// `--toolchain`: the toolchain to look at or change.
    pub toolchain: Option<String>,
    /// `--installed` (`list`): only what is installed.
    pub installed: bool,
    /// `--profile` (`toolchain install`).
    pub profile: Option<String>,
    /// `-c` (`toolchain install`): components to install as well.
    pub components: Vec<String>,
    /// `-t` (`toolchain install`): targets to install as well; `--target`
    /// (`component add`): the target of the component.
    pub targets: Vec<String>,
}

/// The option table of a command.
fn tool_options(tool: Tool) -> Vec<Opt> {
    let value = |id, long, name, help: &'static str| Opt::new(id, None, long, help).value(name);
    let common = common_options("Do not print ship log messages");
    let mut opts = Vec::new();
    match tool {
        Tool::Install => {
            opts.extend([
                value(
                    Id::Version,
                    "version",
                    "VERSION",
                    "Specify a version to install",
                ),
                Opt::new(
                    Id::Index,
                    None,
                    "index",
                    format!("Registry index to install from{}", super::NOT_YET),
                )
                .value("INDEX"),
                Opt::new(
                    Id::Registry,
                    None,
                    "registry",
                    format!("Registry to use{}", super::NOT_YET),
                )
                .value("REGISTRY"),
                value(
                    Id::Git,
                    "git",
                    "URL",
                    "Git URL to install the specified crate from",
                ),
                value(
                    Id::Branch,
                    "branch",
                    "BRANCH",
                    "Branch to use when installing from git",
                ),
                value(Id::Tag, "tag", "TAG", "Tag to use when installing from git"),
                value(
                    Id::Rev,
                    "rev",
                    "SHA",
                    "Specific commit to use when installing from git",
                ),
                value(
                    Id::Path,
                    "path",
                    "PATH",
                    "Filesystem path to local crate to install from",
                ),
                value(
                    Id::Root,
                    "root",
                    "DIR",
                    "Directory to install packages into",
                ),
                Opt::new(
                    Id::Force,
                    Some('f'),
                    "force",
                    "Force overwriting existing crates or binaries",
                ),
                Opt::new(
                    Id::NoTrack,
                    None,
                    "no-track",
                    "Do not save tracking information",
                ),
                Opt::new(
                    Id::List,
                    None,
                    "list",
                    "List all installed packages and their versions",
                ),
            ]);
            // What `build` has and `install` has too, with its own words.
            let build = options(Subcommand::Build);
            let take = |id: Id, help: &str| {
                let mut opt = build
                    .iter()
                    .find(|o| o.id == id)
                    .expect("an option of build")
                    .clone();
                if !help.is_empty() {
                    opt.help = help.to_string();
                }
                opt
            };
            opts.push(take(Id::MessageFormat, ""));
            opts.extend(common);
            opts.push(take(Id::IgnoreRustVersion, ""));
            opts.extend(lock_options(Heading::Manifest));
            opts.push(take(Id::Bin, "Install only the specified binary"));
            opts.push(take(Id::Bins, "Install all binaries"));
            opts.push(take(Id::Example, "Install only the specified example"));
            opts.push(take(Id::Examples, "Install all examples"));
            opts.push(take(Id::Features, ""));
            opts.push(take(Id::AllFeatures, ""));
            opts.push(take(Id::NoDefaultFeatures, ""));
            opts.push(take(Id::Jobs, ""));
            opts.push(take(Id::KeepGoing, ""));
            opts.push(
                Opt::new(
                    Id::Debug,
                    None,
                    "debug",
                    "Build in debug mode instead of release mode",
                )
                .under(Heading::Compilation),
            );
            opts.push(take(
                Id::Profile,
                "Install artifacts with the specified profile",
            ));
            opts.push(take(Id::Target, "Build for the target tuple"));
            opts.push(take(Id::TargetDir, ""));
            opts.push(take(Id::Timings, ""));
        }
        Tool::Uninstall => {
            opts.push(value(
                Id::Root,
                "root",
                "DIR",
                "Directory to uninstall packages from",
            ));
            opts.extend(common);
            opts.push(super::package_option("Package to uninstall"));
            opts.push(
                Opt::new(Id::Bin, None, "bin", "Only uninstall the binary NAME")
                    .value("NAME")
                    .multiple()
                    .under(Heading::Target),
            );
            opts.extend(lock_options(Heading::Manifest));
        }
        Tool::New | Tool::Init => {
            opts.extend([
                value(
                    Id::Vcs,
                    "vcs",
                    "VCS",
                    "Initialize a new repository for the given version control system, \
                     overriding a global configuration. [possible values: git, none] (hg, pijul, \
                     fossil: not supported yet)",
                ),
                Opt::new(
                    Id::Bin,
                    None,
                    "bin",
                    "Use a binary (application) template [default]",
                ),
                Opt::new(Id::Lib, None, "lib", "Use a library template"),
                value(
                    Id::Edition,
                    "edition",
                    "YEAR",
                    "Edition to set for the crate generated [possible values: 2015, 2018, 2021, \
                     2024]",
                ),
                value(
                    Id::Name,
                    "name",
                    "NAME",
                    "Set the resulting package name, defaults to the directory name",
                ),
                Opt::new(
                    Id::Registry,
                    None,
                    "registry",
                    format!("Registry to use{}", super::NOT_YET),
                )
                .value("REGISTRY"),
            ]);
            opts.extend(common);
            opts.extend(lock_options(Heading::Manifest));
        }
        Tool::Config => {
            opts.extend([
                value(
                    Id::Format,
                    "format",
                    "FORMAT",
                    "Display format [default: toml] [possible values: toml, json, json-value]",
                ),
                Opt::new(
                    Id::ShowOrigin,
                    None,
                    "show-origin",
                    "Display where the config value is defined",
                ),
                value(
                    Id::Merged,
                    "merged",
                    "MERGED",
                    "Whether or not to merge config values [default: yes] [possible values: \
                     yes, no]",
                ),
            ]);
            opts.extend(common);
            opts.extend(lock_options(Heading::Manifest));
        }
        Tool::Toolchain => {
            opts.extend([
                value(
                    Id::Profile,
                    "profile",
                    "PROFILE",
                    "With `install`: the components to install [possible values: minimal, default]",
                ),
                Opt::new(
                    Id::Component,
                    Some('c'),
                    "component",
                    "With `install`: a component to install as well",
                )
                .value("COMPONENT")
                .multiple(),
                Opt::new(
                    Id::Target,
                    Some('t'),
                    "target",
                    "With `install`: a target to install the standard library for as well",
                )
                .value("TARGET")
                .multiple(),
            ]);
            opts.extend(common);
        }
        Tool::Component | Tool::Target => {
            opts.push(value(
                Id::Toolchain,
                "toolchain",
                "TOOLCHAIN",
                "The toolchain to look at or change, instead of the one selected here",
            ));
            opts.push(Opt::new(
                Id::Installed,
                None,
                "installed",
                "With `list`: only what is installed",
            ));
            if tool == Tool::Component {
                opts.push(value(
                    Id::Target,
                    "target",
                    "TARGET",
                    "With `add` and `remove`: the target of the component, instead of the \
                     toolchain's host",
                ));
            }
            opts.extend(common);
        }
    }
    opts
}

/// Reads the arguments of a command of this module.
pub(super) fn parse(
    tool: Tool,
    args: &[OsString],
    mut global: Global,
    mut unstable: bool,
    cli: impl Fn(Global, Command) -> Cli,
) -> Result<Cli, CliError> {
    let usage = tool.usage();
    let parsed = parse_options(&tool_options(tool), args, Mode::Specs, usage)?;
    merge_global(&mut global, &mut unstable, &parsed, usage)?;
    if parsed.help {
        return Ok(cli(global, Command::Help(HelpTopic::Tool(tool))));
    }
    let mut words = Vec::new();
    for word in &parsed.positionals {
        words.push(utf8(word, usage)?);
    }
    let unsupported = |id: Id, what: &str| match parsed.has(id) {
        true => Err(CliError::Unsupported(format!("{} {what}", tool.name()))),
        false => Ok(()),
    };
    unsupported(Id::Registry, "--registry")?;
    unsupported(Id::Index, "--index")?;
    let path = |id: Id| parsed.os(id).map(PathBuf::from);
    let command = match tool {
        Tool::Install => install_args(&parsed, words, usage)?,
        Tool::Uninstall => {
            let mut specs = super::package_specs(&parsed, usage)?;
            specs.extend(words);
            ToolCommand::Uninstall(UninstallArgs {
                specs,
                bins: parsed.strings(Id::Bin, usage)?,
                root: path(Id::Root),
            })
        }
        Tool::New | Tool::Init => {
            let unexpected = |arg: &str| CliError::UnexpectedArgument {
                arg: arg.to_string(),
                tips: Vec::new(),
                usage,
            };
            if let Some(extra) = words.get(1) {
                return Err(unexpected(extra));
            }
            if tool == Tool::New && words.is_empty() {
                return Err(CliError::Invalid(format!(
                    "the following required arguments were not provided:\n  <PATH>\n\n\
                     Usage: {usage}\n\nFor more information, try '--help'."
                )));
            }
            if parsed.has(Id::Bin) && parsed.has(Id::Lib) {
                return Err(CliError::Invalid(
                    "can't specify both lib and binary outputs".into(),
                ));
            }
            let vcs = parsed.string(Id::Vcs, usage)?;
            match vcs.as_deref() {
                None | Some("git" | "none") => {}
                Some(other @ ("hg" | "pijul" | "fossil")) => {
                    return Err(CliError::Unsupported(format!("--vcs {other}")));
                }
                Some(other) => {
                    return Err(CliError::InvalidValue {
                        value: other.to_string(),
                        option: "--vcs <VCS>".into(),
                        possible: &["git", "hg", "pijul", "fossil", "none"],
                    });
                }
            }
            let edition = parsed.string(Id::Edition, usage)?;
            const EDITIONS: &[&str] = &["2015", "2018", "2021", "2024"];
            if let Some(edition) = &edition
                && !EDITIONS.contains(&edition.as_str())
            {
                return Err(CliError::InvalidValue {
                    value: edition.clone(),
                    option: "--edition <YEAR>".into(),
                    possible: EDITIONS,
                });
            }
            let args = NewArgs {
                path: parsed.positionals.first().map(PathBuf::from),
                vcs,
                bin: parsed.has(Id::Bin),
                lib: parsed.has(Id::Lib),
                edition,
                name: parsed.string(Id::Name, usage)?,
            };
            if tool == Tool::New {
                ToolCommand::New(args)
            } else {
                ToolCommand::Init(args)
            }
        }
        Tool::Config => {
            let unexpected = |arg: &str| CliError::UnexpectedArgument {
                arg: arg.to_string(),
                tips: Vec::new(),
                usage,
            };
            match words.first().map(String::as_str) {
                Some("get") => {}
                Some(other) => return Err(unexpected(other)),
                None => {
                    return Err(CliError::Invalid(format!(
                        "`ship config` needs to be told what to do\n\nUsage: {usage}\n\n\
                         For more information, try '--help'."
                    )));
                }
            }
            if let Some(extra) = words.get(2) {
                return Err(unexpected(extra));
            }
            let format = match parsed.string(Id::Format, usage)?.as_deref() {
                None | Some("toml") => ConfigFormat::Toml,
                Some("json") => ConfigFormat::Json,
                Some("json-value") => ConfigFormat::JsonValue,
                Some(other) => {
                    return Err(CliError::InvalidValue {
                        value: other.to_string(),
                        option: "--format <FORMAT>".into(),
                        possible: &["toml", "json", "json-value"],
                    });
                }
            };
            let unmerged = match parsed.string(Id::Merged, usage)?.as_deref() {
                None | Some("yes") => false,
                Some("no") => true,
                Some(other) => {
                    return Err(CliError::InvalidValue {
                        value: other.to_string(),
                        option: "--merged <MERGED>".into(),
                        possible: &["yes", "no"],
                    });
                }
            };
            ToolCommand::Config(ConfigArgs {
                key: words.get(1).cloned(),
                format,
                show_origin: parsed.has(Id::ShowOrigin),
                unmerged,
            })
        }
        Tool::Toolchain | Tool::Component | Tool::Target => {
            let mut words = words.into_iter();
            let action = match (words.next().as_deref(), tool) {
                (Some("list"), _) => Action::List,
                (Some("install" | "add"), Tool::Toolchain) | (Some("add"), _) => Action::Add,
                (Some("uninstall" | "remove"), Tool::Toolchain) | (Some("remove"), _) => {
                    Action::Remove
                }
                (Some(other), _) => {
                    return Err(CliError::UnexpectedArgument {
                        arg: other.to_string(),
                        tips: Vec::new(),
                        usage,
                    });
                }
                (None, _) => {
                    return Err(CliError::Invalid(format!(
                        "`ship {}` needs to be told what to do\n\nUsage: {usage}\n\n\
                         For more information, try '--help'.",
                        tool.name()
                    )));
                }
            };
            let names: Vec<String> = words.collect();
            let what = match tool {
                Tool::Toolchain => "<TOOLCHAIN>...",
                Tool::Component => "<COMPONENT>...",
                _ => "<TARGET>...",
            };
            if action == Action::List && !names.is_empty() {
                return Err(CliError::UnexpectedArgument {
                    arg: names[0].clone(),
                    tips: Vec::new(),
                    usage,
                });
            }
            if action != Action::List && names.is_empty() {
                return Err(CliError::Invalid(format!(
                    "the following required arguments were not provided:\n  {what}\n\n\
                     Usage: {usage}\n\nFor more information, try '--help'."
                )));
            }
            let args = RustupArgs {
                action,
                names,
                toolchain: parsed.string(Id::Toolchain, usage)?,
                installed: parsed.has(Id::Installed),
                profile: parsed.string(Id::Profile, usage)?,
                components: parsed.strings(Id::Component, usage)?,
                targets: parsed.strings(Id::Target, usage)?,
            };
            match tool {
                Tool::Toolchain => ToolCommand::Toolchain(args),
                Tool::Component => ToolCommand::Component(args),
                _ => ToolCommand::Target(args),
            }
        }
    };
    finish(global, unstable, Command::Tool(command), cli)
}

/// What `ship install` was given.
fn install_args(
    parsed: &Parsed,
    crates: Vec<String>,
    usage: &'static str,
) -> Result<ToolCommand, CliError> {
    let conflict = |a: Id, a_shown: &str, b: Id, b_shown: &str| {
        if parsed.has(a) && parsed.has(b) {
            Err(CliError::Conflict {
                option: a_shown.into(),
                other: b_shown.into(),
                usage,
            })
        } else {
            Ok(())
        }
    };
    conflict(
        Id::Debug,
        "--debug",
        Id::Profile,
        "--profile <PROFILE-NAME>",
    )?;
    conflict(Id::Git, "--git <URL>", Id::Path, "--path <PATH>")?;
    conflict(Id::Branch, "--branch <BRANCH>", Id::Tag, "--tag <TAG>")?;
    conflict(Id::Branch, "--branch <BRANCH>", Id::Rev, "--rev <SHA>")?;
    conflict(Id::Tag, "--tag <TAG>", Id::Rev, "--rev <SHA>")?;
    conflict(Id::NoTrack, "--no-track", Id::List, "--list")?;
    let mut build = build_args(parsed, usage)?;
    let debug = parsed.has(Id::Debug);
    // In release mode unless told otherwise.
    build.release = !debug && build.profile.is_none();
    if debug {
        build.profile = Some("dev".into());
    }
    let path = |id: Id| parsed.os(id).map(PathBuf::from);
    Ok(ToolCommand::Install(Box::new(InstallArgs {
        crates,
        version: parsed.string(Id::Version, usage)?,
        git: parsed.string(Id::Git, usage)?,
        branch: parsed.string(Id::Branch, usage)?,
        tag: parsed.string(Id::Tag, usage)?,
        rev: parsed.string(Id::Rev, usage)?,
        path: path(Id::Path),
        root: path(Id::Root),
        force: parsed.has(Id::Force),
        no_track: parsed.has(Id::NoTrack),
        list: parsed.has(Id::List),
        debug,
        build,
    })))
}

/// The help text of a command of this module, in cargo's layout.
pub(super) fn help(tool: Tool) -> String {
    let mut text = format!("{}\n\nUsage: {}\n", tool.about(), tool.usage());
    text.push_str(match tool {
        Tool::Install => {
            "\nArguments:\n  [CRATE[@<VER>]]...  Select the package from the given source\n"
        }
        Tool::Uninstall => "\nArguments:\n  [SPEC]...  Package to uninstall\n",
        Tool::New => "\nArguments:\n  <PATH>  The directory of the new package\n",
        Tool::Init => "\nArguments:\n  [PATH]  The directory of the package [default: .]\n",
        Tool::Config => {
            "\nArguments:\n  get [KEY]  Print the configuration, or what is under the key \
             (`build`, `build.jobs`)\n"
        }
        Tool::Toolchain => {
            "\nArguments:\n  list                       The installed toolchains\n  \
             install <TOOLCHAIN>...     Install toolchains (`stable`, `1.95`, \
             `nightly-2026-01-01`)\n  uninstall <TOOLCHAIN>...   Remove toolchains\n"
        }
        Tool::Component => {
            "\nArguments:\n  list                     The components of the toolchain\n  \
             add <COMPONENT>...       Install components (`clippy`, `rustfmt`, `rust-src`, \
             `rust-docs`)\n  remove <COMPONENT>...    Remove components\n"
        }
        Tool::Target => {
            "\nArguments:\n  list                  The targets the toolchain can have a standard \
             library for\n  add <TARGET>...       Install the standard library of targets\n  \
             remove <TARGET>...    Remove the standard library of targets\n"
        }
    });
    let opts = tool_options(tool);
    for heading in Heading::ALL {
        if opts.iter().any(|o| o.heading == heading && !o.hidden) {
            text.push_str(&format!("\n{}:\n", heading.title()));
            option_rows(&mut text, &opts, heading);
        }
    }
    text
}
