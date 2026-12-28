//! The command line of `ship`, compatible with cargo's.
//!
//! [`parse`] turns the arguments of the process into a [`Cli`]: what
//! `cargo build ...` accepts, `ship build ...` accepts, in every spelling
//! (`--opt value`, `--opt=value`, `-j4`, `-j 4`, `-j=4`, `-qr`, `-rj4`), and
//! what cargo rejects is rejected with cargo's message and exit status
//! ([`CliError`]). It is a pure function: it reads no file, no variable and
//! no terminal. The behaviour was compared with cargo 1.101 form by form.
//!
//! The options live in one table per command ([`options`]), which both the
//! parser and the help texts ([`help`]) are made from.
//!
//! # What differs from cargo
//!
//! - `-C <DIRECTORY>` needs no `-Z unstable-options`.
//! - `-Z <FLAG>` is parsed and then refused: `ship` has no unstable flags.
//! - Paths (`--manifest-path`, `--target-dir`, `--artifact-dir`, `-C`) may
//!   be other than UTF-8; cargo refuses those. Everything else that is text
//!   must be UTF-8, as in cargo, except the arguments handed on to the
//!   program of `run` and to the test binaries of `test`.
//! - `--artifact-dir` is accepted without `-Z unstable-options`.
//! - The usage line of an error is always the plain one of the command;
//!   cargo's sometimes shows the options that were given.
//! - What `ship` does not do yet is refused when asked for
//!   ([`CliError::Unsupported`]) and never silently ignored: `--timings`,
//!   `--unit-graph`, `--build-plan`, `--lockfile-path` and more than one
//!   `--target`.
//! - Messages that cargo completes from the workspace (the packages a bare
//!   `-p` could name, the binaries a bare `--bin` could name) stop before
//!   that list: the workspace is not known here.
//! - The other cargo commands (`fix`, `info`, ...) are known by
//!   name only ([`Command::Unsupported`]).
//! - `clippy` and `fmt` are commands of `ship` itself (in cargo they are
//!   `cargo-clippy` and `cargo-fmt`, with parsers of their own): `ship fmt
//!   -p` takes one package per `-p`, and both take the common options.
//! - External subcommands (`cargo foo` running `cargo-foo` from `PATH`) are
//!   not supported: a name that is not a command is "no such command",
//!   whatever is on `PATH`.

mod tools;

pub use tools::{
    Action, ConfigArgs, ConfigFormat, InstallArgs, NewArgs, RustupArgs, Tool, ToolCommand,
    UninstallArgs,
};
mod deps;
mod publish;

pub use publish::{
    InfoArgs, LoginArgs, OwnerArgs, PackageArgs, PubCommand, PubKind, PublishArgs, RegistryArgs,
    SearchArgs, VendorArgs, YankArgs,
};

pub use deps::{
    DepsCommand, DepsKind, FetchArgs, LocateArgs, LockfileArgs, MetadataArgs, PkgidArgs, TreeArgs,
};

use crate::rustc::color::ColorChoice;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;

/// A parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    /// The `+toolchain` given as the first argument, without the `+`.
    pub toolchain: Option<String>,
    /// The options every command has, wherever they were given.
    pub global: Global,
    /// What to do.
    pub command: Command,
}

/// The options every command has. Those given before the command and those
/// given after it are merged here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Global {
    /// How many `-v` were given: 1 is verbose, 2 and more very verbose.
    pub verbose: u8,
    /// `-q`: print nothing but errors.
    pub quiet: bool,
    /// `--color`; the one after the command wins over the one before.
    pub color: Option<ColorChoice>,
    /// `--locked`: `Cargo.lock` must not change.
    pub locked: bool,
    /// `--offline`: no network.
    pub offline: bool,
    /// `--frozen`: both `--locked` and `--offline`.
    pub frozen: bool,
    /// Every `--config` value in order, as given: `KEY=VALUE` or a path
    /// (see [`config_inline`]).
    pub config: Vec<String>,
    /// `-C`: the directory to change to before doing anything.
    pub directory: Option<PathBuf>,
}

impl Global {
    /// Whether `Cargo.lock` must stay as it is (`--locked` or `--frozen`).
    pub fn is_locked(&self) -> bool {
        self.locked || self.frozen
    }

    /// Whether the network is off limits (`--offline` or `--frozen`).
    pub fn is_offline(&self) -> bool {
        self.offline || self.frozen
    }
}

/// What a command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `ship build` (`b`).
    Build(BuildArgs),
    /// `ship check` (`c`).
    Check(BuildArgs),
    /// `ship run` (`r`).
    Run(RunArgs),
    /// `ship test` (`t`).
    Test(TestArgs),
    /// `ship bench`: the same arguments as `test`.
    Bench(TestArgs),
    /// `ship clippy`.
    Clippy(ClippyArgs),
    /// `ship fix`.
    Fix(FixArgs),
    /// `ship rustc`.
    Rustc(RustcArgs),
    /// `ship rustdoc`.
    Rustdoc(RustdocArgs),
    /// `ship doc` (`d`).
    Doc(DocArgs),
    /// `ship fmt`.
    Fmt(FmtArgs),
    /// `ship clean`.
    Clean(CleanArgs),
    /// `ship update`.
    Update(UpdateArgs),
    /// A command about the dependency graph: `tree`, `metadata`, ...
    Deps(DepsCommand),
    /// `ship add`.
    Add(AddArgs),
    /// `ship remove` (`rm`).
    Remove(RemoveArgs),
    /// A command about packaging or a registry: `package`, `publish`, ...
    Publishing(PubCommand),
    /// `ship gc`, with everything after `gc` untouched: it parses its own.
    Gc(Vec<OsString>),
    /// `ship install`, `uninstall`, `new`, `init`, `toolchain`, `component`
    /// and `target`.
    Tool(ToolCommand),
    /// A cargo command `ship` does not have yet, by its name (`doc` for
    /// `d`); its arguments were not looked at. To be answered with
    /// ``ship: `doc` is not supported yet``.
    Unsupported(String),
    /// A cargo command `ship` does not provide, whatever its arguments:
    /// to be answered with this error.
    NotProvided(&'static str),
    /// Print a help text ([`help`]) and succeed.
    Help(HelpTopic),
    /// `-V`, `--version` or `version`; `verbose` with `-v`.
    Version {
        /// Whether `-v` was given too (`-vV`).
        verbose: bool,
    },
    /// `--list`: print the commands ([`list`]).
    List,
    /// `--explain <CODE>`: what `rustc --explain` says of an error code.
    Explain(String),
}

/// The commands whose options are in a table ([`options`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subcommand {
    /// `build`.
    Build,
    /// `check`.
    Check,
    /// `run`.
    Run,
    /// `test`.
    Test,
    /// `bench`.
    Bench,
    /// `clippy`.
    Clippy,
    /// `fix`.
    Fix,
    /// `rustc`.
    Rustc,
    /// `rustdoc`.
    Rustdoc,
    /// `doc`.
    Doc,
    /// `fmt`.
    Fmt,
    /// `clean`.
    Clean,
    /// `update`.
    Update,
    /// A command about the dependency graph: `tree`, `metadata`, ...
    Deps(DepsKind),
    /// `add`.
    Add,
    /// `remove`.
    Remove,
    /// A command about packaging or a registry: `package`, `publish`, ...
    Publishing(PubKind),
}

impl Subcommand {
    /// The name of the command.
    pub fn name(self) -> &'static str {
        match self {
            Subcommand::Build => "build",
            Subcommand::Check => "check",
            Subcommand::Run => "run",
            Subcommand::Test => "test",
            Subcommand::Bench => "bench",
            Subcommand::Clippy => "clippy",
            Subcommand::Fix => "fix",
            Subcommand::Rustc => "rustc",
            Subcommand::Rustdoc => "rustdoc",
            Subcommand::Doc => "doc",
            Subcommand::Fmt => "fmt",
            Subcommand::Clean => "clean",
            Subcommand::Update => "update",
            Subcommand::Deps(kind) => kind.name(),
            Subcommand::Publishing(kind) => kind.name(),
            Subcommand::Add => "add",
            Subcommand::Remove => "remove",
        }
    }

    /// The usage line of the command, without `Usage: `.
    pub fn usage(self) -> &'static str {
        match self {
            Subcommand::Build => "ship build [OPTIONS]",
            Subcommand::Check => "ship check [OPTIONS]",
            Subcommand::Run => "ship run [OPTIONS] [ARGS]...",
            Subcommand::Test => "ship test [OPTIONS] [TESTNAME] [-- [ARGS]...]",
            Subcommand::Bench => "ship bench [OPTIONS] [BENCHNAME] [-- [ARGS]...]",
            Subcommand::Clippy => "ship clippy [OPTIONS] [-- [ARGS]...]",
            Subcommand::Fix => "ship fix [OPTIONS]",
            Subcommand::Rustc => "ship rustc [OPTIONS] [ARGS]...",
            Subcommand::Rustdoc => "ship rustdoc [OPTIONS] [ARGS]...",
            Subcommand::Doc => "ship doc [OPTIONS]",
            Subcommand::Fmt => "ship fmt [OPTIONS] [-- <rustfmt_options>...]",
            Subcommand::Clean => "ship clean [OPTIONS]",
            Subcommand::Update => "ship update [OPTIONS] [SPEC]...",
            Subcommand::Deps(kind) => kind.usage(),
            Subcommand::Publishing(kind) => kind.usage(),
            Subcommand::Add => {
                "ship add [OPTIONS] <DEP>[@<VERSION>] ...\n       \
                 ship add [OPTIONS] --path <PATH> ...\n       \
                 ship add [OPTIONS] --git <URL> ..."
            }
            Subcommand::Remove => "ship remove [OPTIONS] <DEP_ID>...",
        }
    }
}

/// Which help text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpTopic {
    /// `ship` itself.
    Ship,
    /// One of the build commands.
    Command(Subcommand),
    /// `ship gc`, which writes its own help (`ship gc --help`).
    Gc,
    /// One of the commands that do not build a workspace.
    Tool(Tool),
}

/// `-j`/`--jobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Jobs {
    /// `default`: as if the option were not given, whatever the
    /// configuration says.
    Default,
    /// That many jobs at once; never zero.
    Count(u32),
    /// A negative number: the number of processors less this many.
    FewerThanCpus(u32),
}

impl Jobs {
    /// The number of jobs on a machine of `cpus` processors; at least one.
    pub fn resolve(self, cpus: usize) -> usize {
        match self {
            Jobs::Default => cpus,
            Jobs::Count(n) => n as usize,
            Jobs::FewerThanCpus(n) => cpus.saturating_sub(n as usize),
        }
        .max(1)
    }
}

/// `--message-format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageFormat {
    /// The compiler's full rendering.
    #[default]
    Human,
    /// One line per diagnostic.
    Short,
    /// Cargo's JSON messages on standard output (`json`), as the
    /// `json-...` values change them.
    Json {
        /// `json-render-diagnostics`: diagnostics are shown as for people
        /// and left out of the JSON.
        render_diagnostics: bool,
        /// `json-diagnostic-short`: the `rendered` text is the short one.
        short: bool,
        /// `json-diagnostic-rendered-ansi`: the `rendered` text keeps its
        /// colours.
        ansi: bool,
    },
}

/// Target selection: which targets of the selected packages.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Targets {
    /// `--lib`.
    pub lib: bool,
    /// `--bin <NAME>`, each one given (glob patterns allowed, as in cargo).
    pub bin: Vec<String>,
    /// `--bins`.
    pub bins: bool,
    /// `--example <NAME>`, each one given.
    pub example: Vec<String>,
    /// `--examples`.
    pub examples: bool,
    /// `--test <NAME>`, each one given.
    pub test: Vec<String>,
    /// `--tests`.
    pub tests: bool,
    /// `--bench <NAME>`, each one given.
    pub bench: Vec<String>,
    /// `--benches`.
    pub benches: bool,
    /// `--all-targets`.
    pub all_targets: bool,
}

impl Targets {
    /// Whether no target option was given: the command's default targets.
    pub fn is_default(&self) -> bool {
        *self == Targets::default()
    }
}

/// The options the build commands share.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildArgs {
    /// `-p`/`--package`, each one given: a package spec or a glob pattern.
    pub packages: Vec<String>,
    /// `--workspace` (or `--all`).
    pub workspace: bool,
    /// `--exclude`, each one given; only with `workspace`.
    pub exclude: Vec<String>,
    /// Target selection.
    pub targets: Targets,
    /// `-F`/`--features`, split at commas and spaces, in order.
    pub features: Vec<String>,
    /// `--all-features`.
    pub all_features: bool,
    /// `--no-default-features`.
    pub no_default_features: bool,
    /// `-r`/`--release`.
    pub release: bool,
    /// `--profile <NAME>`; never together with `release`.
    pub profile: Option<String>,
    /// `-j`/`--jobs`.
    pub jobs: Option<Jobs>,
    /// `--keep-going` (`build`, `check` and `run`).
    pub keep_going: bool,
    /// `--target <TRIPLE>`; one at most for now.
    pub target: Option<String>,
    /// `--target-dir`.
    pub target_dir: Option<PathBuf>,
    /// `--artifact-dir` (`build` only).
    pub artifact_dir: Option<PathBuf>,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
    /// `--ignore-rust-version`.
    pub ignore_rust_version: bool,
    /// `--message-format`.
    pub message_format: MessageFormat,
    /// `--future-incompat-report` (not `run`).
    pub future_incompat_report: bool,
    /// `--timings`: write a report of when each unit was built.
    pub timings: bool,
}

impl BuildArgs {
    /// The name of the profile asked for: `release` for `--release`, the
    /// `--profile` name otherwise, `None` for the command's default.
    pub fn profile_name(&self) -> Option<&str> {
        if self.release {
            Some("release")
        } else {
            self.profile.as_deref()
        }
    }
}

/// `ship run [OPTIONS] [ARGS]...`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunArgs {
    /// The build options.
    pub build: BuildArgs,
    /// The arguments of the program: everything from the first argument
    /// that is not an option, or after `--`.
    pub args: Vec<OsString>,
}

/// `ship test [OPTIONS] [TESTNAME] [-- [ARGS]...]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestArgs {
    /// The build options.
    pub build: BuildArgs,
    /// `TESTNAME`: run only the tests whose name contains it.
    pub name: Option<String>,
    /// The arguments of the test binaries, after `--`.
    pub args: Vec<OsString>,
    /// `--no-run`: compile the tests and stop.
    pub no_run: bool,
    /// `--no-fail-fast`: run every test binary whatever fails.
    pub no_fail_fast: bool,
    /// `--doc`: only the documentation tests of the library.
    pub doc: bool,
}

/// `ship doc`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocArgs {
    /// The build options.
    pub build: BuildArgs,
    /// `--no-deps`: do not document the dependencies.
    pub no_deps: bool,
    /// `--document-private-items`.
    pub private_items: bool,
    /// `--open`: show the documentation in a browser afterwards.
    pub open: bool,
}

/// `ship clippy`: `ship check` with clippy's lints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClippyArgs {
    /// What `check` takes.
    pub build: BuildArgs,
    /// `--no-deps`: lint the selected packages only, not the other
    /// workspace members they depend on.
    pub no_deps: bool,
    /// The lint arguments after `--` (`-D warnings`, `-W clippy::pedantic`).
    pub args: Vec<OsString>,
    /// `--fix`: apply the suggestions, and how.
    pub fix: Option<FixOptions>,
}

/// What `ship fix` and `ship clippy --fix` are told about applying
/// suggestions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixOptions {
    /// `--allow-dirty`: fix even when the working directory has changes.
    pub allow_dirty: bool,
    /// `--allow-staged`: fix even when changes are staged.
    pub allow_staged: bool,
    /// `--allow-no-vcs`: fix even when there is no version control.
    pub allow_no_vcs: bool,
    /// `--broken-code`: fix code that does not compile, and keep fixes
    /// that leave it so.
    pub broken_code: bool,
    /// `--edition`: the lints that prepare the code for the next edition.
    pub edition: bool,
    /// `--edition-idioms`: the lints of the current edition's idioms.
    pub edition_idioms: bool,
}

/// `ship fix`: `ship check` that applies the compiler's suggestions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixArgs {
    /// What `check` takes.
    pub build: BuildArgs,
    /// What to fix and when.
    pub fix: FixOptions,
}

/// `ship rustc [OPTIONS] [ARGS]...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustcArgs {
    /// The build options.
    pub build: BuildArgs,
    /// The arguments for the compiler of the one target built.
    pub args: Vec<OsString>,
    /// `--crate-type`, split at commas; empty when not given.
    pub crate_types: Vec<String>,
}

/// `ship rustdoc [OPTIONS] [ARGS]...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustdocArgs {
    /// The build options.
    pub build: BuildArgs,
    /// The arguments for `rustdoc` of the one target documented.
    pub args: Vec<OsString>,
    /// `--open`: show the documentation in a browser afterwards.
    pub open: bool,
}

/// `ship fmt`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FmtArgs {
    /// `-p`: the packages to format.
    pub packages: Vec<String>,
    /// `--all`: every member, and their local path dependencies.
    pub all: bool,
    /// `--check`: change nothing, fail when something would change.
    pub check: bool,
    /// `--version`: print rustfmt's version.
    pub version: bool,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
    /// The arguments after `--`, for rustfmt.
    pub args: Vec<OsString>,
}

/// `ship clean`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanArgs {
    /// `-p`: the packages whose artifacts go.
    pub packages: Vec<String>,
    /// `--workspace`: the artifacts of the workspace members.
    pub workspace: bool,
    /// `--release`.
    pub release: bool,
    /// `--profile`.
    pub profile: Option<String>,
    /// `--target`, each once.
    pub targets: Vec<String>,
    /// `--target-dir`.
    pub target_dir: Option<PathBuf>,
    /// `--doc`: the documentation directory only.
    pub doc: bool,
    /// `-n`: say what would go and remove nothing.
    pub dry_run: bool,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

impl CleanArgs {
    /// The profile `--release` or `--profile` names.
    pub fn profile_name(&self) -> Option<&str> {
        match &self.profile {
            Some(name) => Some(name),
            None if self.release => Some("release"),
            None => None,
        }
    }
}

/// `ship update`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateArgs {
    /// The packages to update; none is all of them.
    pub specs: Vec<String>,
    /// `--recursive`: their dependencies too.
    pub recursive: bool,
    /// `--precise`: the version, or the git revision, to set.
    pub precise: Option<String>,
    /// `-n`: do not write the lock file.
    pub dry_run: bool,
    /// `-w`: only bring the workspace's own entries up to date.
    pub workspace: bool,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
    /// `--ignore-rust-version`.
    pub ignore_rust_version: bool,
}

/// `ship add`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddArgs {
    /// The packages to add: `name` or `name@requirement`.
    pub crates: Vec<String>,
    /// `-F`: the features to enable, as given (`feature` or
    /// `crate/feature`).
    pub features: Vec<String>,
    /// `--no-default-features` (`Some(false)`) or `--default-features`.
    pub default_features: Option<bool>,
    /// `--optional` (`Some(true)`) or `--no-optional`.
    pub optional: Option<bool>,
    /// `--rename`: the name of the dependency in the manifest.
    pub rename: Option<String>,
    /// `--path`: the directory of a local package.
    pub path: Option<PathBuf>,
    /// `--git`: the URL of a repository.
    pub git: Option<String>,
    /// `--branch`.
    pub branch: Option<String>,
    /// `--tag`.
    pub tag: Option<String>,
    /// `--rev`.
    pub rev: Option<String>,
    /// `--dev`: add to `[dev-dependencies]`.
    pub dev: bool,
    /// `--build`: add to `[build-dependencies]`.
    pub build: bool,
    /// `--target`: add to the tables of that platform.
    pub target: Option<String>,
    /// `-p`: the package to change.
    pub package: Option<String>,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
    /// `-n`: do not write the manifest.
    pub dry_run: bool,
    /// `--ignore-rust-version`.
    pub ignore_rust_version: bool,
}

/// `ship remove`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoveArgs {
    /// The dependencies to remove, by their key in the manifest.
    pub dependencies: Vec<String>,
    /// `--dev`: remove from `[dev-dependencies]`.
    pub dev: bool,
    /// `--build`: remove from `[build-dependencies]`.
    pub build: bool,
    /// `--target`: remove from the tables of that platform.
    pub target: Option<String>,
    /// `-p`: the package to change.
    pub package: Option<String>,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
    /// `-n`: do not write the manifest.
    pub dry_run: bool,
}

/// Why a command line was refused. `Display` gives cargo's message without
/// the leading `error: ` (print it with [`crate::ui::Shell::error`]), and
/// [`CliError::exit_code`] cargo's exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// An argument that the command does not have.
    UnexpectedArgument {
        /// The argument, as shown (`--foo`, `-x`, `extra`).
        arg: String,
        /// Lines of advice (`a similar argument exists: '--release'`).
        tips: Vec<String>,
        /// The usage line.
        usage: &'static str,
    },
    /// `--flag=value` for an option that takes none.
    UnexpectedValue {
        /// The value.
        value: String,
        /// The option, as shown (`--release`).
        option: String,
        /// The usage line.
        usage: &'static str,
    },
    /// An option that needs a value came last, or with an empty value.
    MissingValue {
        /// The option, as shown (`--color <WHEN>`).
        option: String,
        /// The values it takes, when they are a fixed set.
        possible: &'static [&'static str],
    },
    /// A value outside the fixed set of an option.
    InvalidValue {
        /// The value.
        value: String,
        /// The option, as shown.
        option: String,
        /// The values it takes.
        possible: &'static [&'static str],
    },
    /// An option given twice that may be given once.
    Repeated {
        /// The option, as shown.
        option: String,
        /// The usage line.
        usage: &'static str,
    },
    /// Two options that exclude each other.
    Conflict {
        /// The first, as shown.
        option: String,
        /// The second, as shown.
        other: String,
        /// The usage line.
        usage: &'static str,
    },
    /// An argument that must be text and is not UTF-8.
    InvalidUtf8 {
        /// The usage line.
        usage: &'static str,
    },
    /// A command line that reads well and asks for something that cannot
    /// be: cargo's message, whole.
    Invalid(String),
    /// Something cargo has and `ship` does not yet, as shown (`--timings`).
    Unsupported(String),
    /// A command that does not exist.
    NoSuchCommand {
        /// The name given.
        name: String,
        /// The nearest command, if one is near.
        suggestion: Option<&'static str>,
    },
}

impl CliError {
    /// The exit status cargo ends with for this error: 1 when the command
    /// line could not be read, 101 when what it asks for cannot be done.
    pub fn exit_code(&self) -> u8 {
        match self {
            CliError::Invalid(_) | CliError::Unsupported(_) | CliError::NoSuchCommand { .. } => 101,
            _ => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MORE: &str = "For more information, try '--help'.";
        let possible = |f: &mut fmt::Formatter<'_>, values: &[&str]| {
            if values.is_empty() {
                Ok(())
            } else {
                write!(f, "\n  [possible values: {}]", values.join(", "))
            }
        };
        match self {
            CliError::UnexpectedArgument { arg, tips, usage } => {
                write!(f, "unexpected argument '{arg}' found\n\n")?;
                for tip in tips {
                    writeln!(f, "  tip: {tip}")?;
                }
                if !tips.is_empty() {
                    writeln!(f)?;
                }
                write!(f, "Usage: {usage}\n\n{MORE}")
            }
            CliError::UnexpectedValue {
                value,
                option,
                usage,
            } => write!(
                f,
                "unexpected value '{value}' for '{option}' found; no more were expected\n\n\
                 Usage: {usage}\n\n{MORE}"
            ),
            CliError::MissingValue {
                option,
                possible: values,
            } => {
                write!(
                    f,
                    "a value is required for '{option}' but none was supplied"
                )?;
                possible(f, values)?;
                write!(f, "\n\n{MORE}")
            }
            CliError::InvalidValue {
                value,
                option,
                possible: values,
            } => {
                write!(f, "invalid value '{value}' for '{option}'")?;
                possible(f, values)?;
                write!(f, "\n\n{MORE}")
            }
            CliError::Repeated { option, usage } => write!(
                f,
                "the argument '{option}' cannot be used multiple times\n\nUsage: {usage}\n\n{MORE}"
            ),
            CliError::Conflict {
                option,
                other,
                usage,
            } => write!(
                f,
                "the argument '{option}' cannot be used with '{other}'\n\nUsage: {usage}\n\n{MORE}"
            ),
            CliError::InvalidUtf8 { usage } => write!(
                f,
                "invalid UTF-8 was detected in one or more arguments\n\nUsage: {usage}\n\n{MORE}"
            ),
            CliError::Invalid(message) => f.write_str(message),
            CliError::Unsupported(what) => write!(f, "`{what}` is not supported yet"),
            CliError::NoSuchCommand { name, suggestion } => {
                write!(f, "no such command: `{name}`\n\n")?;
                if let Some(similar) = suggestion {
                    write!(
                        f,
                        "help: a command with a similar name exists: `{similar}`\n\n"
                    )?;
                }
                f.write_str("help: view all commands with `ship --list`")
            }
        }
    }
}

impl std::error::Error for CliError {}

/// The usage line of `ship` itself.
const SHIP_USAGE: &str = "ship [+toolchain] [OPTIONS] [COMMAND]";

/// Reads the arguments of the process, without the program name.
pub fn parse(args: &[OsString]) -> Result<Cli, CliError> {
    let (toolchain, args) = match args.first().and_then(|a| a.to_str()) {
        Some(first) if first.starts_with('+') => (Some(first[1..].to_string()), &args[1..]),
        _ => (None, args),
    };
    let cli = |global, command| Cli {
        toolchain: toolchain.clone(),
        global,
        command,
    };

    let before = parse_options(&global_options(), args, Mode::Global, SHIP_USAGE)?;
    let mut global = Global::default();
    let mut unstable = false;
    merge_global(&mut global, &mut unstable, &before, SHIP_USAGE)?;
    if before.help {
        return Ok(cli(global, Command::Help(HelpTopic::Ship)));
    }
    if before.has(Id::Version) {
        let verbose = global.verbose > 0;
        return Ok(cli(global, Command::Version { verbose }));
    }
    if before.has(Id::List) {
        return Ok(cli(global, Command::List));
    }
    if let Some(code) = before.string(Id::Explain, SHIP_USAGE)? {
        return Ok(cli(global, Command::Explain(code)));
    }
    let Some(name) = args.get(before.rest) else {
        return Ok(cli(global, Command::Help(HelpTopic::Ship)));
    };
    let rest = &args[before.rest + 1..];

    let command = match find_command(name)?.kind {
        CommandKind::Help => match rest.first() {
            None => Command::Help(HelpTopic::Ship),
            Some(topic) => match find_command(topic)? {
                info @ CommandInfo {
                    kind: CommandKind::NotYet,
                    ..
                } => Command::Unsupported(info.name.to_string()),
                CommandInfo {
                    kind: CommandKind::NotProvided(why),
                    ..
                } => Command::NotProvided(why),
                info => match info.kind {
                    CommandKind::Build(sub) => Command::Help(HelpTopic::Command(sub)),
                    CommandKind::Gc => Command::Help(HelpTopic::Gc),
                    CommandKind::Tool(tool) => Command::Help(HelpTopic::Tool(tool)),
                    _ => Command::Help(HelpTopic::Ship),
                },
            },
        },
        CommandKind::Version => Command::Version {
            verbose: global.verbose > 0,
        },
        CommandKind::Gc => Command::Gc(rest.to_vec()),
        CommandKind::Tool(tool) => return tools::parse(tool, rest, global, unstable, cli),
        CommandKind::NotYet => {
            let info = find_command(name)?;
            Command::Unsupported(info.name.to_string())
        }
        CommandKind::NotProvided(why) => Command::NotProvided(why),
        CommandKind::Build(sub) => {
            let mode = match sub {
                Subcommand::Build
                | Subcommand::Check
                | Subcommand::Clean
                | Subcommand::Doc
                | Subcommand::Fix => Mode::NoPositional,
                Subcommand::Run | Subcommand::Rustc | Subcommand::Rustdoc => Mode::Run,
                Subcommand::Test | Subcommand::Bench => Mode::Test,
                Subcommand::Clippy | Subcommand::Fmt => Mode::DashDash,
                Subcommand::Update | Subcommand::Add | Subcommand::Remove => Mode::Specs,
                Subcommand::Deps(kind) => kind.mode(),
                Subcommand::Publishing(kind) => kind.mode(),
            };
            let usage = sub.usage();
            let spread;
            let rest = match sub {
                Subcommand::Fmt => {
                    spread = fmt_packages(rest);
                    spread.as_slice()
                }
                _ => rest,
            };
            let parsed = parse_options(&options(sub), rest, mode, usage)?;
            merge_global(&mut global, &mut unstable, &parsed, usage)?;
            if parsed.help {
                return Ok(cli(global, Command::Help(HelpTopic::Command(sub))));
            }
            match sub {
                Subcommand::Fmt => return finish(global, unstable, fmt_args(&parsed, usage)?, cli),
                Subcommand::Clean => {
                    return finish(global, unstable, clean_args(&parsed, usage)?, cli);
                }
                Subcommand::Update => {
                    return finish(global, unstable, update_args(&parsed, usage)?, cli);
                }
                Subcommand::Deps(kind) => {
                    return finish(global, unstable, deps::args(kind, &parsed, usage)?, cli);
                }
                Subcommand::Publishing(kind) => {
                    return finish(global, unstable, publish::args(kind, &parsed, usage)?, cli);
                }
                Subcommand::Add => {
                    return finish(global, unstable, add_args(&parsed, usage)?, cli);
                }
                Subcommand::Remove => {
                    return finish(global, unstable, remove_args(&parsed, usage)?, cli);
                }
                _ => {}
            }
            let build = build_args(&parsed, usage)?;
            match sub {
                Subcommand::Fmt
                | Subcommand::Clean
                | Subcommand::Update
                | Subcommand::Add
                | Subcommand::Remove
                | Subcommand::Publishing(_)
                | Subcommand::Deps(_) => {
                    unreachable!("handled above")
                }
                Subcommand::Clippy => Command::Clippy(ClippyArgs {
                    build,
                    no_deps: parsed.has(Id::NoDeps),
                    fix: parsed.has(Id::Fix).then(|| fix_options(&parsed)),
                    args: parsed.trailing,
                }),
                Subcommand::Fix => Command::Fix(FixArgs {
                    build,
                    fix: fix_options(&parsed),
                }),
                Subcommand::Rustc => {
                    if parsed.has(Id::Print) {
                        // Unstable in cargo too (`-Zunstable-options`).
                        return Err(CliError::Unsupported("rustc --print".into()));
                    }
                    Command::Rustc(RustcArgs {
                        build,
                        crate_types: parsed
                            .strings(Id::CrateType, usage)?
                            .iter()
                            .flat_map(|list| list.split(','))
                            .filter(|ty| !ty.is_empty())
                            .map(str::to_string)
                            .collect(),
                        args: parsed.trailing,
                    })
                }
                Subcommand::Rustdoc => Command::Rustdoc(RustdocArgs {
                    build,
                    open: parsed.has(Id::Open),
                    args: parsed.trailing,
                }),
                Subcommand::Build => Command::Build(build),
                Subcommand::Check => Command::Check(build),
                Subcommand::Doc => Command::Doc(DocArgs {
                    build,
                    no_deps: parsed.has(Id::NoDeps),
                    private_items: parsed.has(Id::DocumentPrivateItems),
                    open: parsed.has(Id::Open),
                }),
                Subcommand::Run => Command::Run(RunArgs {
                    build,
                    args: parsed.trailing,
                }),
                Subcommand::Test | Subcommand::Bench => {
                    let name = match &parsed.positional {
                        None => None,
                        Some(name) => Some(utf8(name, usage)?),
                    };
                    let args = TestArgs {
                        build,
                        name,
                        no_run: parsed.has(Id::NoRun),
                        no_fail_fast: parsed.has(Id::NoFailFast),
                        doc: parsed.has(Id::Doc),
                        args: parsed.trailing,
                    };
                    if sub == Subcommand::Bench {
                        Command::Bench(args)
                    } else {
                        Command::Test(args)
                    }
                }
            }
        }
    };
    finish(global, unstable, command, cli)
}

/// The last checks, common to every command.
fn finish(
    global: Global,
    unstable: bool,
    command: Command,
    cli: impl Fn(Global, Command) -> Cli,
) -> Result<Cli, CliError> {
    if global.verbose > 0 && global.quiet {
        return Err(CliError::Invalid(
            "cannot set both --verbose and --quiet".into(),
        ));
    }
    if unstable {
        return Err(CliError::Unsupported("-Z".into()));
    }
    Ok(cli(global, command))
}

/// Reads an inline `--config` value, `KEY=VALUE` where the key may be
/// dotted and the value is TOML (`build.jobs=2`, `net.offline=true`), into
/// the table it stands for.
///
/// As in cargo, a `--config` value that names an existing file is a
/// configuration file to load and is not for this function: whoever applies
/// [`Global::config`] looks at the file system first. The error is the
/// message to show.
pub fn config_inline(arg: &str) -> Result<toml::Table, String> {
    let fail = |why: &dyn fmt::Display| {
        format!(
            "failed to parse value from --config argument `{arg}` as a dotted key expression\n\nCaused by:\n  {why}"
        )
    };
    let table = arg.parse::<toml::Table>().map_err(|e| fail(&e))?;
    // One key, tables all the way down to one value: no `a=1\nb=2`.
    let mut level = &table;
    loop {
        if level.len() != 1 {
            return Err(fail(
                &"--config argument must be a single dotted key expression",
            ));
        }
        match level.values().next() {
            Some(toml::Value::Table(inner)) if !inner.is_empty() => level = inner,
            _ => return Ok(table),
        }
    }
}

// ---------------------------------------------------------------------------
// The commands.

/// What a command name stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandKind {
    /// A command with an option table.
    Build(Subcommand),
    /// `ship`'s own `gc`.
    Gc,
    /// A command that does not build a workspace.
    Tool(Tool),
    /// `help`.
    Help,
    /// `version`.
    Version,
    /// A cargo command not written yet.
    NotYet,
    /// A cargo command `ship` does not provide, with why: the whole of
    /// the error it is answered with.
    NotProvided(&'static str),
}

/// A command: its name, its alias and what `--list` says of it.
#[derive(Debug, Clone, Copy)]
struct CommandInfo {
    name: &'static str,
    alias: Option<&'static str>,
    kind: CommandKind,
    about: &'static str,
}

const fn command(
    name: &'static str,
    alias: Option<&'static str>,
    kind: CommandKind,
    about: &'static str,
) -> CommandInfo {
    CommandInfo {
        name,
        alias,
        kind,
        about,
    }
}

/// Why there is no `ship miri`.
const NO_MIRI: &str = "`ship miri` is not supported: Miri is the `miri` component of a nightly \
                       toolchain, which stands in for the compiler and builds a standard library \
                       of its own, and `ship` does not drive it";
/// Why there is no `ship read-manifest`.
const NO_READ_MANIFEST: &str = "`read-manifest` is deprecated in cargo and `ship` does not \
                                provide it: `ship metadata --no-deps` prints the manifests as JSON";
/// Why there is no `ship verify-project`.
const NO_VERIFY_PROJECT: &str = "`verify-project` is deprecated in cargo and `ship` does not \
                                 provide it: `ship metadata --no-deps` fails with the reason when \
                                 a manifest is wrong";

/// Every command `ship` knows the name of.
#[rustfmt::skip]
const COMMANDS: &[CommandInfo] = {
    use CommandKind::{Build, Gc, Help, NotProvided, NotYet, Version};
    // `doc` is with the commands that work, after `clippy`.
    use Subcommand as S;
    use CommandKind::Tool as T;
    use DepsKind as D;
    use PubKind as P;
    &[
        command("build", Some("b"), Build(S::Build), "Compile a local package and all of its dependencies"),
        command("check", Some("c"), Build(S::Check), "Check a local package and all of its dependencies for errors"),
        command("run", Some("r"), Build(S::Run), "Run a binary or example of the local package"),
        command("test", Some("t"), Build(S::Test), "Execute all unit and integration tests and build examples of a local package"),
        command("bench", None, Build(S::Bench), "Execute all benchmarks of a local package"),
        command("clean", None, Build(S::Clean), "Remove artifacts that ship has generated in the past"),
        command("clippy", None, Build(S::Clippy), "Checks a package to catch common mistakes and improve your Rust code"),
        command("doc", Some("d"), Build(S::Doc), "Build a package's documentation"),
        command("fmt", None, Build(S::Fmt), "Formats all bin and lib files of the current crate using rustfmt"),
        command("update", None, Build(S::Update), "Update dependencies as recorded in the local lock file"),
        command("tree", None, Build(S::Deps(D::Tree)), "Display a tree visualization of a dependency graph"),
        command("metadata", None, Build(S::Deps(D::Metadata)), "Output the resolved dependencies of a package"),
        command("generate-lockfile", None, Build(S::Deps(D::GenerateLockfile)), "Generate the lockfile for a package"),
        command("fetch", None, Build(S::Deps(D::Fetch)), "Fetch dependencies of a package from the network"),
        command("pkgid", None, Build(S::Deps(D::Pkgid)), "Print a fully qualified package specification"),
        command("locate-project", None, Build(S::Deps(D::LocateProject)), "Print the location of a Cargo.toml file"),
        command("add", None, Build(S::Add), "Add dependencies to a Cargo.toml manifest file"),
        command("remove", Some("rm"), Build(S::Remove), "Remove dependencies from a Cargo.toml manifest file"),
        command("package", None, Build(S::Publishing(P::Package)), "Assemble the local package into a distributable tarball"),
        command("publish", None, Build(S::Publishing(P::Publish)), "Upload a package to the registry"),
        command("login", None, Build(S::Publishing(P::Login)), "Log in to a registry"),
        command("logout", None, Build(S::Publishing(P::Logout)), "Remove an API token from the registry locally"),
        command("search", None, Build(S::Publishing(P::Search)), "Search packages in the registry. Default registry is crates.io"),
        command("owner", None, Build(S::Publishing(P::Owner)), "Manage the owners of a crate on the registry"),
        command("yank", None, Build(S::Publishing(P::Yank)), "Remove a pushed crate from the index"),
        command("vendor", None, Build(S::Publishing(P::Vendor)), "Vendor all dependencies for a project locally"),
        command("gc", None, Gc, "Remove old build artifacts"),
        command("install", None, T(Tool::Install), "Install a Rust binary"),
        command("uninstall", None, T(Tool::Uninstall), "Remove a Rust binary"),
        command("new", None, T(Tool::New), "Create a new package"),
        command("init", None, T(Tool::Init), "Create a new package in an existing directory"),
        command("toolchain", None, T(Tool::Toolchain), "List, install or uninstall Rust toolchains"),
        command("component", None, T(Tool::Component), "List, add or remove the components of a toolchain"),
        command("target", None, T(Tool::Target), "List, add or remove the standard libraries of a toolchain"),
        command("help", None, Help, "Displays help for a ship command"),
        command("version", None, Version, "Show version information"),
        command("config", None, T(Tool::Config), "Inspect configuration values"),
        command("fix", None, Build(S::Fix), "Automatically fix lint warnings reported by rustc"),
        command("info", None, Build(S::Publishing(P::Info)), "Display information about a package"),
        command("miri", None, NotProvided(NO_MIRI), "Not provided: run a package under the Miri interpreter"),
        command("read-manifest", None, NotProvided(NO_READ_MANIFEST), "Not provided (deprecated in cargo): print a Cargo.toml manifest as JSON"),
        command("report", None, NotYet, "Generate and display various kinds of reports"),
        command("rustc", None, Build(S::Rustc), "Compile a package, and pass extra options to the compiler"),
        command("rustdoc", None, Build(S::Rustdoc), "Build a package's documentation, using specified custom flags"),
        command("verify-project", None, NotProvided(NO_VERIFY_PROJECT), "Not provided (deprecated in cargo): check correctness of crate manifest"),
    ]
};

/// Where the name of the command is in `args`, after the toolchain and
/// the global options: what an `[alias]` of the configuration replaces.
pub fn command_position(args: &[OsString]) -> Option<usize> {
    let skipped = usize::from(
        args.first()
            .and_then(|a| a.to_str())
            .is_some_and(|first| first.starts_with('+')),
    );
    let before = parse_options(
        &global_options(),
        &args[skipped..],
        Mode::Global,
        SHIP_USAGE,
    )
    .ok()?;
    let position = skipped + before.rest;
    (position < args.len()).then_some(position)
}

/// The global options written before the command (`-C`, `--config`):
/// what is known before the command is, which an `[alias]` may yet
/// replace. `None` when they do not parse.
pub fn leading_global(args: &[OsString]) -> Option<Global> {
    let skipped = usize::from(
        args.first()
            .and_then(|a| a.to_str())
            .is_some_and(|first| first.starts_with('+')),
    );
    let before = parse_options(
        &global_options(),
        &args[skipped..],
        Mode::Global,
        SHIP_USAGE,
    )
    .ok()?;
    let mut global = Global::default();
    let mut unstable = false;
    merge_global(&mut global, &mut unstable, &before, SHIP_USAGE).ok()?;
    Some(global)
}

/// Whether `name` is a command by its full name: one an `[alias]` of the
/// configuration cannot replace. The short names (`b`, `t`, `rm`) can be,
/// as in cargo.
pub fn is_command_name(name: &str) -> bool {
    COMMANDS.iter().any(|c| c.name == name)
}

/// The command of that name or alias, or cargo's "no such command" with
/// the nearest name.
fn find_command(name: &OsStr) -> Result<CommandInfo, CliError> {
    let shown = name.to_string_lossy();
    COMMANDS
        .iter()
        .find(|c| name == c.name || c.alias.is_some_and(|a| name == a))
        .copied()
        .ok_or_else(|| CliError::NoSuchCommand {
            suggestion: closest_command(&shown),
            name: shown.into_owned(),
        })
}

/// The command name or alias nearest to `name`: within three edits, the
/// first in alphabetical order among the nearest, as cargo chooses.
fn closest_command(name: &str) -> Option<&'static str> {
    let mut names: Vec<&'static str> = COMMANDS
        .iter()
        .flat_map(|c| std::iter::once(c.name).chain(c.alias))
        .collect();
    names.sort_unstable();
    names
        .into_iter()
        .filter_map(|candidate| Some((edit_distance(name, candidate, 3)?, candidate)))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// The number of insertions, deletions, substitutions and swaps of two
/// neighbours that turn `a` into `b`; `None` when more than `limit`.
pub(crate) fn edit_distance(a: &str, b: &str, limit: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > limit {
        return None;
    }
    let mut before = vec![0; b.len() + 1];
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        current[0] = i;
        for j in 1..=b.len() {
            let substitution = previous[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut best = substitution.min(previous[j] + 1).min(current[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(before[j - 2] + 1);
            }
            current[j] = best;
        }
        std::mem::swap(&mut before, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }
    Some(previous[b.len()]).filter(|d| *d <= limit)
}

// ---------------------------------------------------------------------------
// The option tables.

/// An option, whatever command has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Id {
    Verbose,
    Quiet,
    Color,
    Config,
    Unstable,
    Help,
    Version,
    List,
    Explain,
    Directory,
    Locked,
    Offline,
    Frozen,
    Package,
    Workspace,
    All,
    Exclude,
    Lib,
    Bins,
    Bin,
    Examples,
    Example,
    Tests,
    Test,
    Benches,
    Bench,
    AllTargets,
    Doc,
    Features,
    AllFeatures,
    NoDefaultFeatures,
    Release,
    Profile,
    Jobs,
    KeepGoing,
    Target,
    TargetDir,
    ArtifactDir,
    UnitGraph,
    Timings,
    BuildPlan,
    ManifestPath,
    LockfilePath,
    IgnoreRustVersion,
    MessageFormat,
    FutureIncompatReport,
    NoRun,
    NoFailFast,
    DryRun,
    Recursive,
    Precise,
    Breaking,
    Fix,
    AllowDirty,
    AllowStaged,
    AllowNoVcs,
    BrokenCode,
    EditionIdioms,
    Print,
    CrateType,
    NoDeps,
    Open,
    DocumentPrivateItems,
    FmtCheck,
    FmtAll,
    FmtVersion,
    Git,
    Branch,
    Tag,
    Rev,
    Path,
    Root,
    Force,
    NoTrack,
    Debug,
    Registry,
    Index,
    Vcs,
    Edition,
    Name,
    Toolchain,
    Installed,
    Component,
    Edges,
    Invert,
    Prune,
    Depth,
    Prefix,
    NoDedupe,
    Duplicates,
    Charset,
    Format,
    FilterPlatform,
    FormatVersion,
    LocateFormat,
    DefaultFeatures,
    Optional,
    NoOptional,
    Rename,
    Dev,
    BuildDep,
    NoVerify,
    NoMetadata,
    ExcludeLockfile,
    Token,
    Limit,
    ShowOrigin,
    Merged,
    OwnerAdd,
    OwnerRemove,
    YankVersion,
    Undo,
    NoDelete,
    Sync,
    RespectSourceConfig,
    VersionedDirs,
}

/// What follows an option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    /// Nothing.
    Flag,
    /// Nothing, and the option counts how often it is given (`-vv`).
    Count,
    /// A value: the rest of the argument, or the next argument whatever it
    /// looks like (`-j -1`).
    Value,
    /// A value unless the next argument is an option (`-p --release`
    /// leaves `-p` without one, which cargo answers with a list).
    Optional,
}

/// The heading an option is listed under in a help text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heading {
    Options,
    Package,
    Target,
    Feature,
    Compilation,
    Manifest,
    Source,
    Section,
}

impl Heading {
    const ALL: [Heading; 8] = [
        Heading::Options,
        Heading::Package,
        Heading::Target,
        Heading::Feature,
        Heading::Compilation,
        Heading::Manifest,
        Heading::Source,
        Heading::Section,
    ];

    fn title(self) -> &'static str {
        match self {
            Heading::Options => "Options",
            Heading::Package => "Package Selection",
            Heading::Target => "Target Selection",
            Heading::Feature => "Feature Selection",
            Heading::Compilation => "Compilation Options",
            Heading::Manifest => "Manifest Options",
            Heading::Source => "Source",
            Heading::Section => "Section",
        }
    }
}

/// One option of a command: how it is written and what the help says.
#[derive(Debug, Clone)]
struct Opt {
    id: Id,
    short: Option<char>,
    long: Option<&'static str>,
    arity: Arity,
    /// The name of the value in the help (`WHEN`).
    value: &'static str,
    /// Whether it may be given more than once.
    multiple: bool,
    heading: Heading,
    help: String,
    /// Parsed and left out of the help.
    hidden: bool,
}

impl Opt {
    fn new(id: Id, short: Option<char>, long: &'static str, help: impl Into<String>) -> Opt {
        Opt {
            id,
            short,
            long: (!long.is_empty()).then_some(long),
            arity: Arity::Flag,
            value: "",
            multiple: false,
            heading: Heading::Options,
            help: help.into(),
            hidden: false,
        }
    }

    fn value(mut self, name: &'static str) -> Opt {
        self.arity = Arity::Value;
        self.value = name;
        self
    }

    fn optional(mut self, name: &'static str) -> Opt {
        self.arity = Arity::Optional;
        self.value = name;
        self
    }

    fn count(mut self) -> Opt {
        self.arity = Arity::Count;
        self.multiple = true;
        self
    }

    fn multiple(mut self) -> Opt {
        self.multiple = true;
        self
    }

    fn hidden(mut self) -> Opt {
        self.hidden = true;
        self
    }

    fn under(mut self, heading: Heading) -> Opt {
        self.heading = heading;
        self
    }

    /// The option as error messages show it: `--color <WHEN>`,
    /// `--package [<SPEC>]`, `--verbose...`, `-C <DIRECTORY>`.
    fn shown(&self) -> String {
        let mut text = match (self.long, self.short) {
            (Some(long), _) => format!("--{long}"),
            (None, Some(short)) => format!("-{short}"),
            (None, None) => String::new(),
        };
        match self.arity {
            Arity::Flag => {}
            Arity::Count => text.push_str("..."),
            Arity::Value => text.push_str(&format!(" <{}>", self.value)),
            Arity::Optional => text.push_str(&format!(" [<{}>]", self.value)),
        }
        text
    }

    /// The values the option takes, when they are a fixed set.
    fn possible(&self) -> &'static [&'static str] {
        match self.id {
            Id::Color => &["auto", "always", "never"],
            Id::MessageFormat => &[
                "human",
                "short",
                "json",
                "json-diagnostic-short",
                "json-diagnostic-rendered-ansi",
                "json-render-diagnostics",
            ],
            _ => &[],
        }
    }
}

const NOT_YET: &str = " (not supported yet)";

/// The options every command has, in the order of cargo's help.
fn common_options(quiet_help: &'static str) -> Vec<Opt> {
    vec![
        Opt::new(
            Id::Verbose,
            Some('v'),
            "verbose",
            "Use verbose output (-vv very verbose/build.rs output)",
        )
        .count(),
        Opt::new(Id::Quiet, Some('q'), "quiet", quiet_help),
        Opt::new(
            Id::Color,
            None,
            "color",
            "Coloring [possible values: auto, always, never]",
        )
        .value("WHEN"),
        Opt::new(Id::Config, None, "config", "Override a configuration value")
            .value("KEY=VALUE|PATH")
            .multiple(),
        Opt::new(
            Id::Unstable,
            Some('Z'),
            "",
            "Unstable flags of cargo: ship has none and refuses them",
        )
        .value("FLAG")
        .multiple(),
        Opt::new(Id::Help, Some('h'), "help", "Print help"),
    ]
}

/// `--locked`, `--offline` and `--frozen`.
fn lock_options(heading: Heading) -> Vec<Opt> {
    vec![
        Opt::new(
            Id::Locked,
            None,
            "locked",
            "Assert that `Cargo.lock` will remain unchanged",
        )
        .under(heading),
        Opt::new(
            Id::Offline,
            None,
            "offline",
            "Run without accessing the network",
        )
        .under(heading),
        Opt::new(
            Id::Frozen,
            None,
            "frozen",
            "Equivalent to specifying both --locked and --offline",
        )
        .under(heading),
    ]
}

/// The options of `ship` itself, before the command.
fn global_options() -> Vec<Opt> {
    let mut common = common_options("Do not print ship log messages");
    let help = common.pop();
    let unstable = common.pop();
    let config = common.pop();
    let mut opts = vec![
        Opt::new(
            Id::Version,
            Some('V'),
            "version",
            "Print version info and exit",
        ),
        Opt::new(Id::List, None, "list", "List commands"),
        Opt::new(
            Id::Explain,
            None,
            "explain",
            "Provide a detailed explanation of a rustc error message",
        )
        .value("CODE"),
    ];
    opts.extend(common);
    opts.push(
        Opt::new(
            Id::Directory,
            Some('C'),
            "",
            "Change to DIRECTORY before doing anything",
        )
        .value("DIRECTORY"),
    );
    opts.extend(lock_options(Heading::Options));
    opts.extend(config);
    opts.extend(unstable);
    opts.extend(help);
    opts
}

/// The options of a build command, in the order of cargo's help: the one
/// table the parser reads and the help is printed from.
fn options(sub: Subcommand) -> Vec<Opt> {
    use Subcommand::{Bench, Build, Check, Clean, Clippy, Doc, Fmt, Run, Test, Update};
    match sub {
        Fmt => return fmt_options(),
        Clean => return clean_options(),
        Update => return update_options(),
        Subcommand::Deps(kind) => return deps::options(kind),
        Subcommand::Publishing(kind) => return publish::options(kind),
        Subcommand::Add => return add_options(),
        Subcommand::Remove => return remove_options(),
        _ => {}
    }
    // `clippy` has the options of `check`, and two of its own; `fix` those
    // of `check` too, `rustc` those of `build`, `rustdoc` those of `doc`.
    let clippy = sub == Clippy;
    let bench = sub == Bench;
    let fix = sub == Subcommand::Fix;
    let rustc = sub == Subcommand::Rustc;
    let rustdoc = sub == Subcommand::Rustdoc;
    // The commands about one package.
    let single = rustc || rustdoc;
    let sub = match sub {
        Clippy | Subcommand::Fix => Check,
        Bench => Test,
        Subcommand::Rustc => Build,
        Subcommand::Rustdoc => Doc,
        other => other,
    };
    // The word cargo's help uses for what the command does to a target.
    let doc = sub == Doc;
    let verb = match sub {
        _ if fix => "Fix",
        Build | Run => "Build",
        Doc if rustdoc => "Build",
        Doc => "Document",
        Check => "Check",
        _ if bench => "Benchmark",
        _ => "Test",
    };
    let noun = match sub {
        _ if bench => "bench",
        Doc => "build",
        other => other.name(),
    };
    let mut opts = Vec::new();

    if clippy {
        opts.push(Opt::new(
            Id::NoDeps,
            None,
            "no-deps",
            "Run Clippy only on the given crate, without linting the dependencies",
        ));
        opts.push(Opt::new(
            Id::Fix,
            None,
            "fix",
            "Automatically apply lint suggestions",
        ));
    }
    if fix {
        opts.push(Opt::new(
            Id::Edition,
            None,
            "edition",
            "Fix in preparation for the next edition",
        ));
        opts.push(Opt::new(
            Id::EditionIdioms,
            None,
            "edition-idioms",
            "Fix warnings to migrate to the idioms of an edition",
        ));
    }
    if fix || clippy {
        opts.push(Opt::new(
            Id::BrokenCode,
            None,
            "broken-code",
            "Fix code even if it already has compiler errors",
        ));
        opts.push(Opt::new(
            Id::AllowNoVcs,
            None,
            "allow-no-vcs",
            "Fix code even if a VCS was not detected",
        ));
        opts.push(Opt::new(
            Id::AllowDirty,
            None,
            "allow-dirty",
            "Fix code even if the working directory is dirty or has staged changes",
        ));
        opts.push(Opt::new(
            Id::AllowStaged,
            None,
            "allow-staged",
            "Fix code even if the working directory has staged changes",
        ));
    }
    if rustc {
        opts.push(
            Opt::new(
                Id::Print,
                None,
                "print",
                format!("Output compiler information without compiling{NOT_YET}"),
            )
            .value("INFO"),
        );
        opts.push(
            Opt::new(
                Id::CrateType,
                None,
                "crate-type",
                "Comma separated list of types of crates for the compiler to emit",
            )
            .value("CRATE-TYPE")
            .multiple(),
        );
    }
    if doc {
        opts.push(Opt::new(
            Id::Open,
            None,
            "open",
            "Opens the docs in a browser after the operation",
        ));
    }
    if doc && !rustdoc {
        opts.push(Opt::new(
            Id::NoDeps,
            None,
            "no-deps",
            "Don't build documentation for dependencies",
        ));
        opts.push(Opt::new(
            Id::DocumentPrivateItems,
            None,
            "document-private-items",
            "Document private items",
        ));
    }
    if sub == Test {
        opts.push(Opt::new(
            Id::NoRun,
            None,
            "no-run",
            if bench {
                "Compile, but don't run benchmarks"
            } else {
                "Compile, but don't run tests"
            },
        ));
        opts.push(Opt::new(
            Id::NoFailFast,
            None,
            "no-fail-fast",
            if bench {
                "Run all benchmarks regardless of failure"
            } else {
                "Run all tests regardless of failure"
            },
        ));
    }
    if sub != Run && !doc {
        opts.push(Opt::new(
            Id::FutureIncompatReport,
            None,
            "future-incompat-report",
            "Outputs a future incompatibility report at the end of the build",
        ));
    }
    opts.push(
        Opt::new(
            Id::MessageFormat,
            None,
            "message-format",
            "Error format [possible values: human, short, json, json-diagnostic-short, \
             json-diagnostic-rendered-ansi, json-render-diagnostics]",
        )
        .value("FMT")
        .multiple(),
    );
    let mut common = common_options(if sub == Test && !bench {
        "Display one character per test instead of one line"
    } else {
        "Do not print ship log messages"
    });
    if sub == Test && !bench {
        common.swap(0, 1);
    }
    opts.extend(common);

    let package = match sub {
        _ if fix => "Package(s) to fix",
        Build => "Package to build",
        Check => "Package(s) to check",
        Run => "Package with the target to run",
        Doc => "Package to document",
        _ if bench => "Package to run benchmarks for",
        _ => "Package to run tests for",
    };
    opts.push(
        Opt::new(
            Id::Package,
            Some('p'),
            "package",
            format!("{package} (a package spec or a glob pattern)"),
        )
        .optional("SPEC")
        .multiple()
        .under(Heading::Package),
    );
    if sub != Run && !single {
        opts.push(
            Opt::new(
                Id::Workspace,
                None,
                "workspace",
                format!("{verb} all packages in the workspace"),
            )
            .under(Heading::Package),
        );
        opts.push(
            Opt::new(
                Id::Exclude,
                None,
                "exclude",
                format!("Exclude packages from the {noun}"),
            )
            .value("SPEC")
            .multiple()
            .under(Heading::Package),
        );
        opts.push(
            Opt::new(Id::All, None, "all", "Alias for --workspace (deprecated)")
                .under(Heading::Package),
        );
    }

    let named = |id, long, help: String| {
        Opt::new(id, None, long, help)
            .optional("NAME")
            .multiple()
            .under(Heading::Target)
    };
    let all = |id, long, help: String| Opt::new(id, None, long, help).under(Heading::Target);
    if sub == Run {
        opts.push(named(
            Id::Bin,
            "bin",
            "Name of the bin target to run".into(),
        ));
        opts.push(named(
            Id::Example,
            "example",
            "Name of the example target to run".into(),
        ));
    } else {
        opts.push(all(
            Id::Lib,
            "lib",
            format!("{verb} only this package's library"),
        ));
        opts.push(all(Id::Bins, "bins", format!("{verb} all binaries")));
        opts.push(named(
            Id::Bin,
            "bin",
            format!("{verb} only the specified binary"),
        ));
        opts.push(all(
            Id::Examples,
            "examples",
            format!("{verb} all examples"),
        ));
        opts.push(named(
            Id::Example,
            "example",
            format!("{verb} only the specified example"),
        ));
    }
    if sub != Run && (!doc || rustdoc) {
        opts.push(all(
            Id::Tests,
            "tests",
            format!("{verb} all targets that have `test = true` set"),
        ));
        opts.push(named(
            Id::Test,
            "test",
            format!("{verb} only the specified test target"),
        ));
        opts.push(all(
            Id::Benches,
            "benches",
            format!("{verb} all targets that have `bench = true` set"),
        ));
        opts.push(named(
            Id::Bench,
            "bench",
            format!("{verb} only the specified bench target"),
        ));
        opts.push(all(
            Id::AllTargets,
            "all-targets",
            if sub == Test && !bench {
                "Test all targets (does not include doctests)".into()
            } else {
                format!("{verb} all targets")
            },
        ));
        if sub == Test && !bench {
            opts.push(all(
                Id::Doc,
                "doc",
                "Test only this library's documentation".to_string(),
            ));
        }
    }

    opts.push(
        Opt::new(
            Id::Features,
            Some('F'),
            "features",
            "Space or comma separated list of features to activate",
        )
        .value("FEATURES")
        .multiple()
        .under(Heading::Feature),
    );
    opts.push(
        Opt::new(
            Id::AllFeatures,
            None,
            "all-features",
            "Activate all available features",
        )
        .under(Heading::Feature),
    );
    opts.push(
        Opt::new(
            Id::NoDefaultFeatures,
            None,
            "no-default-features",
            "Do not activate the `default` feature",
        )
        .under(Heading::Feature),
    );

    // `check` says "Check artifacts"; `run` and `test` build theirs.
    let mode = if sub == Check { "Check" } else { "Build" };
    let release = [
        Opt::new(
            Id::Release,
            Some('r'),
            "release",
            format!("{mode} artifacts in release mode, with optimizations"),
        ),
        Opt::new(
            Id::Profile,
            None,
            "profile",
            format!("{mode} artifacts with the specified profile"),
        )
        .value("PROFILE-NAME"),
    ];
    let mut jobs = vec![
        Opt::new(
            Id::Jobs,
            Some('j'),
            "jobs",
            "Number of parallel jobs, defaults to # of CPUs.",
        )
        .value("N"),
    ];
    if sub != Test {
        jobs.push(Opt::new(
            Id::KeepGoing,
            None,
            "keep-going",
            "Do not abort the build as soon as there is an error",
        ));
    }
    // cargo lists `--release` first for `build` and `--jobs` first elsewhere.
    let mut compilation = Vec::new();
    if sub == Build {
        compilation.extend(release);
        compilation.extend(jobs);
    } else {
        compilation.extend(jobs);
        compilation.extend(release);
    }
    compilation.push(
        Opt::new(
            Id::Target,
            None,
            "target",
            format!("{mode} for the target tuple"),
        )
        .optional("TUPLE")
        .multiple(),
    );
    compilation.push(
        Opt::new(
            Id::TargetDir,
            None,
            "target-dir",
            "Directory for all generated artifacts",
        )
        .value("DIRECTORY"),
    );
    if sub == Build {
        compilation.push(
            Opt::new(
                Id::ArtifactDir,
                None,
                "artifact-dir",
                "Copy final artifacts to this directory",
            )
            .value("PATH"),
        );
        compilation.push(Opt::new(Id::BuildPlan, None, "build-plan", "").hidden());
    }
    compilation.push(Opt::new(
        Id::UnitGraph,
        None,
        "unit-graph",
        format!("Output build graph in JSON{NOT_YET}"),
    ));
    compilation.push(Opt::new(
        Id::Timings,
        None,
        "timings",
        "Output a build timing report at the end of the build",
    ));
    opts.extend(
        compilation
            .into_iter()
            .map(|o| o.under(Heading::Compilation)),
    );

    opts.push(
        Opt::new(
            Id::ManifestPath,
            Some('m'),
            "manifest-path",
            "Path to Cargo.toml",
        )
        .value("PATH")
        .under(Heading::Manifest),
    );
    opts.push(
        Opt::new(Id::LockfilePath, None, "lockfile-path", "")
            .value("PATH")
            .hidden()
            .under(Heading::Manifest),
    );
    opts.push(
        Opt::new(
            Id::IgnoreRustVersion,
            None,
            "ignore-rust-version",
            "Ignore `rust-version` specification in packages",
        )
        .under(Heading::Manifest),
    );
    opts.extend(lock_options(Heading::Manifest));
    opts
}

/// `-p`, as the commands that do not build have it.
fn package_option(help: &'static str) -> Opt {
    Opt::new(Id::Package, Some('p'), "package", help)
        .optional("SPEC")
        .multiple()
        .under(Heading::Package)
}

/// `--manifest-path`.
fn manifest_path_option(heading: Heading) -> Opt {
    Opt::new(
        Id::ManifestPath,
        Some('m'),
        "manifest-path",
        "Path to Cargo.toml",
    )
    .value("PATH")
    .under(heading)
}

/// The options of `ship clean`.
fn clean_options() -> Vec<Opt> {
    let mut opts = vec![
        Opt::new(
            Id::Doc,
            None,
            "doc",
            "Clean only the documentation directory",
        ),
        Opt::new(
            Id::DryRun,
            Some('n'),
            "dry-run",
            "Display what would be deleted without deleting anything",
        ),
    ];
    opts.extend(common_options("Do not print ship log messages"));
    opts.push(package_option("Package to clean artifacts for"));
    opts.push(
        Opt::new(
            Id::Workspace,
            None,
            "workspace",
            "Clean artifacts of the workspace members",
        )
        .under(Heading::Package),
    );
    let compilation = [
        Opt::new(
            Id::Release,
            Some('r'),
            "release",
            "Clean only release artifacts",
        ),
        Opt::new(
            Id::Profile,
            None,
            "profile",
            "Clean only artifacts of the specified profile",
        )
        .value("PROFILE-NAME"),
        Opt::new(
            Id::Target,
            None,
            "target",
            "Target tuple to clean output for",
        )
        .optional("TUPLE")
        .multiple(),
        Opt::new(
            Id::TargetDir,
            None,
            "target-dir",
            "Directory for all generated artifacts",
        )
        .value("DIRECTORY"),
    ];
    opts.extend(
        compilation
            .into_iter()
            .map(|o| o.under(Heading::Compilation)),
    );
    opts.push(manifest_path_option(Heading::Manifest));
    opts.extend(lock_options(Heading::Manifest));
    opts
}

/// The options of `ship update`.
fn update_options() -> Vec<Opt> {
    let mut opts = vec![
        Opt::new(
            Id::DryRun,
            Some('n'),
            "dry-run",
            "Don't actually write the lockfile",
        ),
        Opt::new(
            Id::Recursive,
            None,
            "recursive",
            "Force updating all dependencies of [SPEC]... as well",
        ),
        Opt::new(
            Id::Precise,
            None,
            "precise",
            "Update [SPEC] to exactly PRECISE",
        )
        .value("PRECISE"),
        Opt::new(Id::Breaking, Some('b'), "breaking", "").hidden(),
    ];
    opts.extend(common_options("Do not print ship log messages"));
    opts.push(
        Opt::new(
            Id::Workspace,
            Some('w'),
            "workspace",
            "Only update the workspace packages",
        )
        .under(Heading::Package),
    );
    // cargo's older spelling of `[SPEC]...`.
    opts.push(package_option("").hidden());
    opts.push(manifest_path_option(Heading::Manifest));
    opts.push(
        Opt::new(
            Id::IgnoreRustVersion,
            None,
            "ignore-rust-version",
            "Ignore `rust-version` specification in packages",
        )
        .under(Heading::Manifest),
    );
    opts.extend(lock_options(Heading::Manifest));
    opts
}

/// `--dev`, `--build` and `--target` of `ship add` and `ship remove`.
fn section_options(dev: &'static str, build: &'static str, target: &'static str) -> Vec<Opt> {
    vec![
        Opt::new(Id::Dev, None, "dev", dev).under(Heading::Section),
        Opt::new(Id::BuildDep, None, "build", build).under(Heading::Section),
        Opt::new(Id::Target, None, "target", target)
            .value("TARGET")
            .under(Heading::Section),
    ]
}

/// The options of `ship add`.
fn add_options() -> Vec<Opt> {
    let mut opts = vec![
        Opt::new(
            Id::NoDefaultFeatures,
            None,
            "no-default-features",
            "Disable the default features",
        ),
        Opt::new(
            Id::DefaultFeatures,
            None,
            "default-features",
            "Re-enable the default features",
        ),
        Opt::new(
            Id::Features,
            Some('F'),
            "features",
            "Space or comma separated list of features to activate",
        )
        .value("FEATURES")
        .multiple(),
        Opt::new(
            Id::Optional,
            None,
            "optional",
            "Mark the dependency as optional",
        ),
        Opt::new(
            Id::NoOptional,
            None,
            "no-optional",
            "Mark the dependency as required",
        ),
        Opt::new(Id::Rename, None, "rename", "Rename the dependency").value("NAME"),
        Opt::new(
            Id::DryRun,
            Some('n'),
            "dry-run",
            "Don't actually write the manifest",
        ),
    ];
    opts.extend(common_options("Do not print ship log messages"));
    opts.push(package_option("Package to modify"));
    opts.push(manifest_path_option(Heading::Manifest));
    opts.push(
        Opt::new(
            Id::IgnoreRustVersion,
            None,
            "ignore-rust-version",
            "Ignore `rust-version` specification in packages",
        )
        .under(Heading::Manifest),
    );
    opts.extend(lock_options(Heading::Manifest));
    opts.extend([
        Opt::new(
            Id::Path,
            None,
            "path",
            "Filesystem path to local crate to add",
        )
        .value("PATH")
        .under(Heading::Source),
        Opt::new(Id::Git, None, "git", "Git repository location")
            .value("URI")
            .under(Heading::Source),
        Opt::new(
            Id::Branch,
            None,
            "branch",
            "Git branch to download the crate from",
        )
        .value("BRANCH")
        .under(Heading::Source),
        Opt::new(Id::Tag, None, "tag", "Git tag to download the crate from")
            .value("TAG")
            .under(Heading::Source),
        Opt::new(
            Id::Rev,
            None,
            "rev",
            "Git reference to download the crate from",
        )
        .value("REV")
        .under(Heading::Source),
        Opt::new(
            Id::Registry,
            None,
            "registry",
            format!("Package registry for this dependency{NOT_YET}"),
        )
        .value("NAME")
        .under(Heading::Source),
    ]);
    opts.extend(section_options(
        "Add as development dependency",
        "Add as build dependency",
        "Add as dependency to the given target platform",
    ));
    opts
}

/// The options of `ship remove`.
fn remove_options() -> Vec<Opt> {
    let mut opts = vec![Opt::new(
        Id::DryRun,
        Some('n'),
        "dry-run",
        "Don't actually write the manifest",
    )];
    opts.extend(common_options("Do not print ship log messages"));
    opts.push(package_option("Package to remove from"));
    opts.push(manifest_path_option(Heading::Manifest));
    opts.extend(lock_options(Heading::Manifest));
    opts.extend(section_options(
        "Remove from dev-dependencies",
        "Remove from build-dependencies",
        "Remove from target-dependencies",
    ));
    opts
}

/// The options of `ship fmt`.
fn fmt_options() -> Vec<Opt> {
    let mut common = common_options("No output printed to stdout");
    let mut opts: Vec<Opt> = common.drain(..2).collect();
    opts.extend([
        Opt::new(
            Id::FmtVersion,
            None,
            "version",
            "Print rustfmt version and exit",
        ),
        Opt::new(
            Id::Package,
            Some('p'),
            "package",
            "Specify package to format",
        )
        .value("SPEC")
        .multiple(),
        Opt::new(
            Id::ManifestPath,
            Some('m'),
            "manifest-path",
            "Specify path to Cargo.toml",
        )
        .value("PATH"),
        Opt::new(
            Id::MessageFormat,
            None,
            "message-format",
            format!("Specify message-format: short|human{NOT_YET}"),
        )
        .value("FMT"),
        Opt::new(
            Id::FmtAll,
            None,
            "all",
            "Format all packages, and also their local path-based dependencies",
        ),
        Opt::new(Id::FmtCheck, None, "check", "Run rustfmt in check mode"),
    ]);
    opts.extend(common);
    opts
}

// ---------------------------------------------------------------------------
// The parser.

/// What a command does with arguments that are not options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Before the command: the first one is the command, and parsing stops.
    Global,
    /// `build`, `check`: there are none.
    NoPositional,
    /// `run`: the first one, or `--`, starts the program's arguments.
    Run,
    /// `test`: one test name; `--` starts the test binaries' arguments.
    Test,
    /// `clippy`, `fmt`: none; `--` starts the arguments to hand on.
    DashDash,
    /// `update`: any number of package specifications.
    Specs,
}

/// What [`parse_options`] found.
#[derive(Debug, Default)]
struct Parsed {
    /// Every option in order, with its value if it has one.
    found: Vec<(Id, Option<OsString>)>,
    /// `-h` or `--help` was met: nothing after it was read.
    help: bool,
    /// The test name.
    positional: Option<OsString>,
    /// The package specifications of `update`.
    positionals: Vec<OsString>,
    /// The arguments to hand on.
    trailing: Vec<OsString>,
    /// In [`Mode::Global`], the index of the command.
    rest: usize,
}

impl Parsed {
    fn has(&self, id: Id) -> bool {
        self.found.iter().any(|(found, _)| *found == id)
    }

    fn count(&self, id: Id) -> usize {
        self.found.iter().filter(|(found, _)| *found == id).count()
    }

    /// The values of an option, in order (`None` for an occurrence of an
    /// [`Arity::Optional`] option without one).
    fn values(&self, id: Id) -> impl Iterator<Item = Option<&OsString>> {
        self.found
            .iter()
            .filter(move |(found, _)| *found == id)
            .map(|(_, value)| value.as_ref())
    }

    /// The value of an option given once, which may be anything.
    fn os(&self, id: Id) -> Option<OsString> {
        self.values(id).next().flatten().cloned()
    }

    /// The value of an option given once, which must be text.
    fn string(&self, id: Id, usage: &'static str) -> Result<Option<String>, CliError> {
        self.os(id).map(|value| utf8(&value, usage)).transpose()
    }

    /// The values of an option that may be repeated, which must be text.
    fn strings(&self, id: Id, usage: &'static str) -> Result<Vec<String>, CliError> {
        self.values(id)
            .flatten()
            .map(|value| utf8(value, usage))
            .collect()
    }
}

/// An argument that must be UTF-8.
fn utf8(value: &OsStr, usage: &'static str) -> Result<String, CliError> {
    value
        .to_str()
        .map(str::to_string)
        .ok_or(CliError::InvalidUtf8 { usage })
}

/// The part of `arg` from byte `from` on.
///
/// `from` must be just after bytes of `arg` that are valid UTF-8 (every
/// caller has matched them as ASCII or checked them).
fn os_tail(arg: &OsStr, from: usize) -> OsString {
    let bytes = &arg.as_encoded_bytes()[from..];
    // SAFETY: the bytes come from an `OsStr` and were cut right after a
    // non-empty valid UTF-8 substring (the `-` or `--` at least), which is
    // where `from_encoded_bytes_unchecked` allows a cut.
    unsafe { OsStr::from_encoded_bytes_unchecked(bytes) }.to_os_string()
}

/// Reads the options of one command in `args` as cargo's parser does.
fn parse_options(
    opts: &[Opt],
    args: &[OsString],
    mode: Mode,
    usage: &'static str,
) -> Result<Parsed, CliError> {
    let mut parsed = Parsed {
        rest: args.len(),
        ..Parsed::default()
    };
    let unexpected = |arg: String| CliError::UnexpectedArgument {
        tips: tips(opts, &arg, mode),
        arg,
        usage,
    };
    let mut next = 0;
    while next < args.len() {
        let arg = &args[next];
        next += 1;
        let bytes = arg.as_encoded_bytes();
        if bytes == b"--" {
            match mode {
                Mode::Global => return Err(unexpected("--".into())),
                Mode::NoPositional => match args.get(next) {
                    Some(extra) => return Err(unexpected(extra.to_string_lossy().into_owned())),
                    None => break,
                },
                Mode::Specs => {
                    parsed.positionals.extend(args[next..].iter().cloned());
                    break;
                }
                Mode::Run | Mode::Test | Mode::DashDash => {
                    parsed.trailing = args[next..].to_vec();
                    break;
                }
            }
        } else if let Some(body) = bytes.strip_prefix(b"--") {
            let end = body.iter().position(|b| *b == b'=');
            let name = &body[..end.unwrap_or(body.len())];
            let opt = std::str::from_utf8(name)
                .ok()
                .and_then(|name| opts.iter().find(|o| o.long == Some(name)));
            let Some(opt) = opt else {
                return Err(unexpected(format!("--{}", String::from_utf8_lossy(name))));
            };
            let inline = end.map(|end| os_tail(arg, 2 + end + 1));
            record(&mut parsed, opt, inline, args, &mut next, usage)?;
        } else if bytes.len() > 1 && bytes[0] == b'-' {
            // A cluster of short options: `-vv`, `-qr`, `-rj4`, `-j=4`.
            let mut at = 1;
            while at < bytes.len() {
                let byte = bytes[at];
                let opt = opts
                    .iter()
                    .find(|o| byte.is_ascii() && o.short == Some(byte as char));
                let Some(opt) = opt else {
                    return Err(unexpected(if byte.is_ascii() {
                        format!("-{}", byte as char)
                    } else {
                        arg.to_string_lossy().into_owned()
                    }));
                };
                at += 1;
                if matches!(opt.arity, Arity::Flag | Arity::Count) {
                    record(&mut parsed, opt, None, args, &mut next, usage)?;
                    continue;
                }
                let inline = (at < bytes.len())
                    .then(|| os_tail(arg, if bytes[at] == b'=' { at + 1 } else { at }));
                record(&mut parsed, opt, inline, args, &mut next, usage)?;
                break;
            }
        } else {
            match mode {
                Mode::Global => {
                    parsed.rest = next - 1;
                    break;
                }
                Mode::NoPositional | Mode::DashDash => {
                    return Err(unexpected(arg.to_string_lossy().into_owned()));
                }
                Mode::Specs => parsed.positionals.push(arg.clone()),
                Mode::Run => {
                    parsed.trailing = args[next - 1..].to_vec();
                    break;
                }
                Mode::Test if parsed.positional.is_some() => {
                    return Err(unexpected(arg.to_string_lossy().into_owned()));
                }
                Mode::Test => parsed.positional = Some(arg.clone()),
            }
        }
        if parsed.help {
            break;
        }
    }
    Ok(parsed)
}

/// Notes one occurrence of `opt`, taking its value from `inline` or from
/// the next argument.
fn record(
    parsed: &mut Parsed,
    opt: &Opt,
    inline: Option<OsString>,
    args: &[OsString],
    next: &mut usize,
    usage: &'static str,
) -> Result<(), CliError> {
    if !opt.multiple && parsed.has(opt.id) {
        return Err(CliError::Repeated {
            option: opt.shown(),
            usage,
        });
    }
    let value = match opt.arity {
        Arity::Flag | Arity::Count => {
            if let Some(value) = inline {
                return Err(CliError::UnexpectedValue {
                    value: value.to_string_lossy().into_owned(),
                    option: opt.shown(),
                    usage,
                });
            }
            None
        }
        Arity::Value => {
            let value = inline.or_else(|| {
                let value = args.get(*next).cloned();
                *next += usize::from(value.is_some());
                value
            });
            match value {
                Some(value) if !(value.is_empty() && !opt.possible().is_empty()) => Some(value),
                _ => {
                    return Err(CliError::MissingValue {
                        option: opt.shown(),
                        possible: opt.possible(),
                    });
                }
            }
        }
        Arity::Optional => inline.or_else(|| {
            let value = args
                .get(*next)
                .filter(|v| !v.as_encoded_bytes().starts_with(b"-"))
                .cloned();
            *next += usize::from(value.is_some());
            value
        }),
    };
    parsed.help |= opt.id == Id::Help;
    parsed.found.push((opt.id, value));
    Ok(())
}

/// The advice that goes with an unexpected argument.
fn tips(opts: &[Opt], arg: &str, mode: Mode) -> Vec<String> {
    let mut tips = Vec::new();
    if !arg.starts_with('-') {
        return tips;
    }
    if mode == Mode::Test && arg == "--keep-going" {
        tips.push(
            "use `--no-fail-fast` to run as many tests as possible regardless of failure".into(),
        );
        return tips;
    }
    // The nearest long option, when one is near enough.
    let name = arg.trim_start_matches('-');
    let similar = opts
        .iter()
        .filter(|o| !o.hidden)
        .filter_map(|o| o.long)
        .map(|long| (jaro(name, long), long))
        .filter(|(score, _)| *score > 0.7)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    if let Some((_, long)) = similar {
        tips.push(format!("a similar argument exists: '--{long}'"));
    }
    if matches!(mode, Mode::Run | Mode::Test | Mode::DashDash) {
        tips.push(format!("to pass '{arg}' as a value, use '-- {arg}'"));
    }
    tips
}

/// The Jaro similarity of two strings, from 0 (nothing in common) to 1
/// (equal): what cargo's parser ranks "a similar argument exists" with.
fn jaro(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() || b.is_empty() {
        return if a.is_empty() && b.is_empty() {
            1.0
        } else {
            0.0
        };
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    let mut b_used = vec![false; b.len()];
    let mut a_matches = Vec::new();
    for (i, ch) in a.iter().enumerate() {
        let from = i.saturating_sub(window);
        let to = (i + window + 1).min(b.len());
        if let Some(j) = (from..to).find(|&j| !b_used[j] && b[j] == *ch) {
            b_used[j] = true;
            a_matches.push(*ch);
        }
    }
    if a_matches.is_empty() {
        return 0.0;
    }
    let b_matches = b.iter().zip(&b_used).filter(|(_, used)| **used);
    let swapped = a_matches
        .iter()
        .zip(b_matches)
        .filter(|(x, (y, _))| x != y)
        .count();
    let m = a_matches.len() as f64;
    (m / a.len() as f64 + m / b.len() as f64 + (m - swapped as f64 / 2.0) / m) / 3.0
}

/// Adds the common options found in `parsed` to `global`.
fn merge_global(
    global: &mut Global,
    unstable: &mut bool,
    parsed: &Parsed,
    usage: &'static str,
) -> Result<(), CliError> {
    let verbose = parsed.count(Id::Verbose);
    global.verbose = global
        .verbose
        .saturating_add(u8::try_from(verbose).unwrap_or(u8::MAX));
    global.quiet |= parsed.has(Id::Quiet);
    if let Some(when) = parsed.string(Id::Color, usage)? {
        let choice = ColorChoice::from_name(&when).ok_or(CliError::InvalidValue {
            value: when,
            option: "--color <WHEN>".into(),
            possible: &["auto", "always", "never"],
        })?;
        global.color = Some(choice);
    }
    global.locked |= parsed.has(Id::Locked);
    global.offline |= parsed.has(Id::Offline);
    global.frozen |= parsed.has(Id::Frozen);
    global.config.extend(parsed.strings(Id::Config, usage)?);
    if let Some(directory) = parsed.os(Id::Directory) {
        global.directory = Some(directory.into());
    }
    *unstable |= parsed.has(Id::Unstable);
    Ok(())
}

/// The options the build commands share, out of what was found.
fn build_args(parsed: &Parsed, usage: &'static str) -> Result<BuildArgs, CliError> {
    for (id, name) in [
        (Id::UnitGraph, "--unit-graph"),
        (Id::BuildPlan, "--build-plan"),
        (Id::LockfilePath, "--lockfile-path"),
    ] {
        if parsed.has(id) {
            return Err(CliError::Unsupported(name.into()));
        }
    }
    if parsed.has(Id::Release) && parsed.has(Id::Profile) {
        return Err(CliError::Conflict {
            option: "--release".into(),
            other: "--profile <PROFILE-NAME>".into(),
            usage,
        });
    }

    // An option whose value is optional must still have one.
    let named = |id: Id, without: &str| -> Result<Vec<String>, CliError> {
        if parsed.values(id).any(|value| value.is_none()) {
            return Err(CliError::Invalid(without.into()));
        }
        parsed.strings(id, usage)
    };
    let packages = named(
        Id::Package,
        "\"--package <SPEC>\" requires a SPEC format value, which can be any package ID \
         specifier in the dependency graph.",
    )?;
    let targets = Targets {
        lib: parsed.has(Id::Lib),
        bin: named(Id::Bin, "\"--bin\" takes one argument.")?,
        bins: parsed.has(Id::Bins),
        example: named(Id::Example, "\"--example\" takes one argument.")?,
        examples: parsed.has(Id::Examples),
        test: named(Id::Test, "\"--test\" takes one argument.")?,
        tests: parsed.has(Id::Tests),
        bench: named(Id::Bench, "\"--bench\" takes one argument.")?,
        benches: parsed.has(Id::Benches),
        all_targets: parsed.has(Id::AllTargets),
    };

    let mut target = named(
        Id::Target,
        "\"--target\" takes a target architecture as an argument.",
    )?;
    if target.iter().any(String::is_empty) {
        return Err(CliError::Invalid("target was empty".into()));
    }
    // cargo takes the same target twice as once.
    target.sort_unstable();
    target.dedup();
    if target.len() > 1 {
        return Err(CliError::Unsupported("--target (more than one)".into()));
    }

    let workspace = parsed.has(Id::Workspace) || parsed.has(Id::All);
    let exclude = parsed.strings(Id::Exclude, usage)?;
    if !exclude.is_empty() && !workspace {
        return Err(CliError::Invalid(
            "--exclude can only be used together with --workspace".into(),
        ));
    }

    let jobs = match parsed.string(Id::Jobs, usage)? {
        None => None,
        Some(text) if text == "default" => Some(Jobs::Default),
        Some(text) => Some(match text.parse::<i32>() {
            Ok(0) => return Err(CliError::Invalid("jobs may not be 0".into())),
            Ok(n) if n > 0 => Jobs::Count(n.unsigned_abs()),
            Ok(n) => Jobs::FewerThanCpus(n.unsigned_abs()),
            Err(_) => {
                return Err(CliError::Invalid(format!(
                    "could not parse `{text}`. Number of parallel jobs should be `default` or a \
                     number."
                )));
            }
        }),
    };

    Ok(BuildArgs {
        packages,
        workspace,
        exclude,
        targets,
        features: parsed
            .strings(Id::Features, usage)?
            .iter()
            .flat_map(|list| list.split(|c: char| c == ',' || c.is_whitespace()))
            .filter(|feature| !feature.is_empty())
            .map(str::to_string)
            .collect(),
        all_features: parsed.has(Id::AllFeatures),
        no_default_features: parsed.has(Id::NoDefaultFeatures),
        release: parsed.has(Id::Release),
        profile: parsed.string(Id::Profile, usage)?,
        jobs,
        keep_going: parsed.has(Id::KeepGoing),
        target: target.pop(),
        target_dir: parsed.os(Id::TargetDir).map(PathBuf::from),
        artifact_dir: parsed.os(Id::ArtifactDir).map(PathBuf::from),
        manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
        ignore_rust_version: parsed.has(Id::IgnoreRustVersion),
        message_format: message_format(&parsed.strings(Id::MessageFormat, usage)?)?,
        future_incompat_report: parsed.has(Id::FutureIncompatReport),
        timings: parsed.has(Id::Timings),
    })
}

/// The options of `ship fix`, which `ship clippy --fix` has too.
fn fix_options(parsed: &Parsed) -> FixOptions {
    FixOptions {
        allow_dirty: parsed.has(Id::AllowDirty),
        allow_staged: parsed.has(Id::AllowStaged),
        allow_no_vcs: parsed.has(Id::AllowNoVcs),
        broken_code: parsed.has(Id::BrokenCode),
        edition: parsed.has(Id::Edition),
        edition_idioms: parsed.has(Id::EditionIdioms),
    }
}

/// `-p` values, each of which must be there.
fn package_specs(parsed: &Parsed, usage: &'static str) -> Result<Vec<String>, CliError> {
    if parsed.values(Id::Package).any(|value| value.is_none()) {
        return Err(CliError::Invalid(
            "\"--package <SPEC>\" requires a SPEC format value, which can be any package ID \
             specifier in the dependency graph."
                .into(),
        ));
    }
    parsed.strings(Id::Package, usage)
}

/// What `ship clean` was given.
fn clean_args(parsed: &Parsed, usage: &'static str) -> Result<Command, CliError> {
    if parsed.has(Id::Release) && parsed.has(Id::Profile) {
        return Err(CliError::Conflict {
            option: "--release".into(),
            other: "--profile <PROFILE-NAME>".into(),
            usage,
        });
    }
    if parsed.values(Id::Target).any(|value| value.is_none()) {
        return Err(CliError::Invalid(
            "\"--target\" takes a target architecture as an argument.".into(),
        ));
    }
    let mut targets = parsed.strings(Id::Target, usage)?;
    if targets.iter().any(String::is_empty) {
        return Err(CliError::Invalid("target was empty".into()));
    }
    targets.sort_unstable();
    targets.dedup();
    Ok(Command::Clean(CleanArgs {
        packages: package_specs(parsed, usage)?,
        workspace: parsed.has(Id::Workspace),
        release: parsed.has(Id::Release),
        profile: parsed.string(Id::Profile, usage)?,
        targets,
        target_dir: parsed.os(Id::TargetDir).map(PathBuf::from),
        doc: parsed.has(Id::Doc),
        dry_run: parsed.has(Id::DryRun),
        manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
    }))
}

/// What `ship update` was given.
fn update_args(parsed: &Parsed, usage: &'static str) -> Result<Command, CliError> {
    if parsed.has(Id::Breaking) {
        return Err(CliError::Unsupported("update --breaking".into()));
    }
    if parsed.has(Id::Recursive) && parsed.has(Id::Precise) {
        return Err(CliError::Conflict {
            option: "--recursive".into(),
            other: "--precise <PRECISE>".into(),
            usage,
        });
    }
    let mut specs = package_specs(parsed, usage)?;
    for spec in &parsed.positionals {
        specs.push(utf8(spec, usage)?);
    }
    Ok(Command::Update(UpdateArgs {
        specs,
        recursive: parsed.has(Id::Recursive),
        precise: parsed.string(Id::Precise, usage)?,
        dry_run: parsed.has(Id::DryRun),
        workspace: parsed.has(Id::Workspace),
        manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
        ignore_rust_version: parsed.has(Id::IgnoreRustVersion),
    }))
}

/// Two options of which only one may be given.
fn exclusive(
    parsed: &Parsed,
    opts: &[Opt],
    a: Id,
    b: Id,
    usage: &'static str,
) -> Result<(), CliError> {
    if parsed.has(a) && parsed.has(b) {
        let shown = |id: Id| {
            opts.iter()
                .find(|o| o.id == id)
                .map(Opt::shown)
                .unwrap_or_default()
        };
        return Err(CliError::Conflict {
            option: shown(a),
            other: shown(b),
            usage,
        });
    }
    Ok(())
}

/// The one `-p` of `ship add` and `ship remove`.
fn one_package(parsed: &Parsed, usage: &'static str) -> Result<Option<String>, CliError> {
    let mut packages = package_specs(parsed, usage)?;
    if packages.len() > 1 {
        return Err(CliError::Repeated {
            option: "--package [<SPEC>]".into(),
            usage,
        });
    }
    Ok(packages.pop())
}

/// What `ship add` was given.
fn add_args(parsed: &Parsed, usage: &'static str) -> Result<Command, CliError> {
    if parsed.has(Id::Registry) {
        return Err(CliError::Unsupported("add --registry".into()));
    }
    let opts = add_options();
    for (a, b) in [
        (Id::Dev, Id::BuildDep),
        (Id::Dev, Id::Optional),
        (Id::Dev, Id::NoOptional),
        (Id::Optional, Id::NoOptional),
        (Id::DefaultFeatures, Id::NoDefaultFeatures),
        (Id::Path, Id::Git),
        (Id::Branch, Id::Tag),
        (Id::Branch, Id::Rev),
        (Id::Tag, Id::Rev),
    ] {
        exclusive(parsed, &opts, a, b, usage)?;
    }
    for id in [Id::Branch, Id::Tag, Id::Rev] {
        if parsed.has(id) && !parsed.has(Id::Git) {
            return Err(CliError::Invalid(format!(
                "the following required arguments were not provided:\n  --git <URI>\n\n\
                 Usage: {usage}\n\nFor more information, try '--help'."
            )));
        }
    }
    let mut crates = Vec::new();
    for spec in &parsed.positionals {
        crates.push(utf8(spec, usage)?);
    }
    if crates.is_empty() && !parsed.has(Id::Path) && !parsed.has(Id::Git) {
        return Err(CliError::Invalid(format!(
            "the following required arguments were not provided:\n  <DEP_ID>...\n\n\
             Usage: {usage}\n\nFor more information, try '--help'."
        )));
    }
    let flag = |yes: Id, no: Id| match (parsed.has(yes), parsed.has(no)) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    Ok(Command::Add(AddArgs {
        crates,
        features: parsed
            .strings(Id::Features, usage)?
            .iter()
            .flat_map(|list| list.split(|c: char| c == ',' || c.is_whitespace()))
            .filter(|feature| !feature.is_empty())
            .map(str::to_string)
            .collect(),
        default_features: flag(Id::DefaultFeatures, Id::NoDefaultFeatures),
        optional: flag(Id::Optional, Id::NoOptional),
        rename: parsed.string(Id::Rename, usage)?,
        path: parsed.os(Id::Path).map(PathBuf::from),
        git: parsed.string(Id::Git, usage)?,
        branch: parsed.string(Id::Branch, usage)?,
        tag: parsed.string(Id::Tag, usage)?,
        rev: parsed.string(Id::Rev, usage)?,
        dev: parsed.has(Id::Dev),
        build: parsed.has(Id::BuildDep),
        target: parsed.string(Id::Target, usage)?,
        package: one_package(parsed, usage)?,
        manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
        dry_run: parsed.has(Id::DryRun),
        ignore_rust_version: parsed.has(Id::IgnoreRustVersion),
    }))
}

/// What `ship remove` was given.
fn remove_args(parsed: &Parsed, usage: &'static str) -> Result<Command, CliError> {
    exclusive(parsed, &remove_options(), Id::Dev, Id::BuildDep, usage)?;
    let mut dependencies = Vec::new();
    for name in &parsed.positionals {
        dependencies.push(utf8(name, usage)?);
    }
    if dependencies.is_empty() {
        return Err(CliError::Invalid(format!(
            "the following required arguments were not provided:\n  <DEP_ID>...\n\n\
             Usage: {usage}\n\nFor more information, try '--help'."
        )));
    }
    Ok(Command::Remove(RemoveArgs {
        dependencies,
        dev: parsed.has(Id::Dev),
        build: parsed.has(Id::BuildDep),
        target: parsed.string(Id::Target, usage)?,
        package: one_package(parsed, usage)?,
        manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
        dry_run: parsed.has(Id::DryRun),
    }))
}

/// What `ship fmt` was given.
/// The arguments of `ship fmt` with one `-p` per package: cargo-fmt takes
/// several packages after one `-p` (`-p a b`).
fn fmt_packages(args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        out.push(arg.clone());
        let text = arg.to_string_lossy();
        if text == "--" {
            out.extend(args.cloned());
            break;
        }
        let names = if text == "-p" || text == "--package" {
            // Its own value first.
            out.extend(args.next().cloned());
            true
        } else {
            text.starts_with("--package=") || (text.starts_with("-p") && !text.starts_with("--"))
        };
        while names
            && let Some(next) = args.next_if(|next| !next.to_string_lossy().starts_with('-'))
        {
            out.push("-p".into());
            out.push(next.clone());
        }
    }
    out
}

fn fmt_args(parsed: &Parsed, usage: &'static str) -> Result<Command, CliError> {
    if parsed.has(Id::MessageFormat) {
        return Err(CliError::Unsupported("fmt --message-format".into()));
    }
    Ok(Command::Fmt(FmtArgs {
        packages: parsed.strings(Id::Package, usage)?,
        all: parsed.has(Id::FmtAll),
        check: parsed.has(Id::FmtCheck),
        version: parsed.has(Id::FmtVersion),
        manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
        args: parsed.trailing.clone(),
    }))
}

/// Reads the `--message-format` values as cargo does: each may be a comma
/// separated list, in any case; one kind at most (`human`, `short` or
/// JSON), the `json-...` ones adding to JSON.
fn message_format(values: &[String]) -> Result<MessageFormat, CliError> {
    const POSSIBLE: &[&str] = &[
        "human",
        "short",
        "json",
        "json-diagnostic-short",
        "json-diagnostic-rendered-ansi",
        "json-render-diagnostics",
    ];
    let mut kind = None;
    let (mut render_diagnostics, mut short, mut ansi) = (false, false, false);
    let mut json = false;
    for value in values {
        for word in value.split(',') {
            let word = word.to_ascii_lowercase();
            let new = match word.as_str() {
                "human" => Some(MessageFormat::Human),
                "short" => Some(MessageFormat::Short),
                "json" => None,
                "json-render-diagnostics" => {
                    (json, render_diagnostics) = (true, true);
                    continue;
                }
                "json-diagnostic-short" => {
                    (json, short) = (true, true);
                    continue;
                }
                "json-diagnostic-rendered-ansi" => {
                    (json, ansi) = (true, true);
                    continue;
                }
                _ => {
                    return Err(CliError::InvalidValue {
                        value: value.clone(),
                        option: "--message-format <FMT>".into(),
                        possible: POSSIBLE,
                    });
                }
            };
            if kind.is_some() {
                return Err(CliError::Invalid(
                    "cannot specify two kinds of `message-format` arguments".into(),
                ));
            }
            kind = Some(new);
        }
    }
    match kind {
        Some(Some(_)) if json => Err(CliError::Invalid(
            "cannot specify two kinds of `message-format` arguments".into(),
        )),
        Some(Some(format)) => Ok(format),
        Some(None) => Ok(MessageFormat::Json {
            render_diagnostics,
            short,
            ansi,
        }),
        None if json => Ok(MessageFormat::Json {
            render_diagnostics,
            short,
            ansi,
        }),
        None => Ok(MessageFormat::Human),
    }
}

// ---------------------------------------------------------------------------
// The help texts.

/// The width cargo's help is wrapped at.
const HELP_WIDTH: usize = 100;

/// The help text of `ship` or of one of its commands, in cargo's layout
/// and from the tables the parser reads. For [`HelpTopic::Gc`], which
/// writes its own, a pointer to it.
pub fn help(topic: HelpTopic) -> String {
    match topic {
        HelpTopic::Ship => ship_help(),
        HelpTopic::Command(sub) => command_help(sub),
        HelpTopic::Gc => {
            "Remove old build artifacts\n\nRun `ship gc --help` for its options.\n".to_string()
        }
        HelpTopic::Tool(tool) => tools::help(tool),
    }
}

/// What `ship --list` prints: every command, with what it does.
pub fn list() -> String {
    let mut lines: Vec<(&str, String)> = Vec::new();
    for info in COMMANDS {
        let about = if info.kind == CommandKind::NotYet {
            format!("{}{NOT_YET}", info.about)
        } else {
            info.about.to_string()
        };
        lines.push((info.name, about));
        if let Some(alias) = info.alias {
            lines.push((alias, format!("alias: {}", info.name)));
        }
    }
    lines.sort();
    let mut text = String::from("Commands:\n");
    for (name, about) in lines {
        text.push_str(&format!("    {name:<20} {about}\n"));
    }
    text
}

fn ship_help() -> String {
    let mut text =
        format!("A replacement for cargo, with improvements\n\nUsage: {SHIP_USAGE}\n\nOptions:\n");
    option_rows(&mut text, &global_options(), Heading::Options);
    text.push_str("\nCommands:\n");
    let mut not_yet = Vec::new();
    let mut rows = Vec::new();
    for info in COMMANDS {
        match info.kind {
            CommandKind::NotYet => not_yet.push(info.name),
            CommandKind::Help | CommandKind::Version | CommandKind::NotProvided(_) => {}
            CommandKind::Build(_) | CommandKind::Gc | CommandKind::Tool(_) => {
                let names = match info.alias {
                    Some(alias) => format!("{}, {alias}", info.name),
                    None => info.name.to_string(),
                };
                rows.push((names, info.about));
            }
        }
    }
    let width = rows.iter().map(|(names, _)| names.len()).max().unwrap_or(0);
    for (names, about) in rows {
        text.push_str(&format!("    {names:<width$}  {about}\n"));
    }
    text.push_str("\nNot supported yet:\n");
    wrap(&mut text, &not_yet.join(", "), 4, 4);
    text.push_str("\nSee 'ship help <command>' for more information on a specific command.\n");
    text
}

fn command_help(sub: Subcommand) -> String {
    let info = COMMANDS
        .iter()
        .find(|c| c.kind == CommandKind::Build(sub))
        .expect("every build command is in the table");
    let mut text = format!("{}\n\nUsage: {}\n", info.about, sub.usage());
    match sub {
        Subcommand::Build
        | Subcommand::Check
        | Subcommand::Clean
        | Subcommand::Doc
        | Subcommand::Fix => {}
        Subcommand::Rustc => text.push_str("\nArguments:\n  [ARGS]...  Extra rustc flags\n"),
        Subcommand::Rustdoc => text.push_str("\nArguments:\n  [ARGS]...  Extra rustdoc flags\n"),
        Subcommand::Run => {
            text.push_str("\nArguments:\n  [ARGS]...  Arguments for the binary or example to run\n")
        }
        Subcommand::Test => text.push_str(
            "\nArguments:\n  [TESTNAME]  If specified, only run tests containing this string in \
             their names\n  [ARGS]...   Arguments for the test binary\n",
        ),
        Subcommand::Bench => text.push_str(
            "\nArguments:\n  [BENCHNAME]  If specified, only run benches containing this string \
             in their names\n  [ARGS]...    Arguments for the bench binary\n",
        ),
        Subcommand::Clippy => text.push_str(
            "\nArguments:\n  [ARGS]...  Lint arguments for clippy (`-W clippy::pedantic`, `-D \
             warnings`)\n",
        ),
        Subcommand::Fmt => {
            text.push_str("\nArguments:\n  [rustfmt_options]...  Options passed to rustfmt\n")
        }
        Subcommand::Update => text.push_str("\nArguments:\n  [SPEC]...  Package to update\n"),
        Subcommand::Deps(kind) => text.push_str(kind.arguments()),
        Subcommand::Publishing(kind) => text.push_str(kind.arguments()),
        Subcommand::Add => text.push_str(
            "\nArguments:\n  [DEP_ID]...  Reference to a package to add as a dependency\n",
        ),
        Subcommand::Remove => {
            text.push_str("\nArguments:\n  <DEP_ID>...  Dependencies to be removed\n")
        }
    }
    let opts = options(sub);
    for heading in Heading::ALL {
        if opts.iter().any(|o| o.heading == heading && !o.hidden) {
            text.push_str(&format!("\n{}:\n", heading.title()));
            option_rows(&mut text, &opts, heading);
        }
    }
    match sub {
        Subcommand::Run => {
            text.push_str("\nTo pass `--help` to the specified binary, use `-- --help`.\n");
        }
        Subcommand::Test => {
            text.push_str("\nRun `ship test -- --help` for test binary options.\n");
        }
        Subcommand::Bench => {
            text.push_str("\nRun `ship bench -- --help` for bench binary options.\n");
        }
        _ => {}
    }
    text
}

/// The rows of the options under `heading`: two spaces, `-x, --long
/// <VALUE>` padded to the longest of the group, two spaces, the help.
fn option_rows(text: &mut String, opts: &[Opt], heading: Heading) {
    let rows: Vec<(String, &str)> = opts
        .iter()
        .filter(|o| o.heading == heading && !o.hidden)
        .map(|o| {
            let mut left = match (o.short, o.long) {
                (Some(short), Some(long)) => format!("-{short}, --{long}"),
                (Some(short), None) => format!("-{short}"),
                (None, Some(long)) => format!("    --{long}"),
                (None, None) => String::new(),
            };
            match o.arity {
                Arity::Flag => {}
                Arity::Count => left.push_str("..."),
                Arity::Value => left.push_str(&format!(" <{}>", o.value)),
                Arity::Optional => left.push_str(&format!(" [<{}>]", o.value)),
            }
            (left, o.help.as_str())
        })
        .collect();
    let width = rows.iter().map(|(left, _)| left.len()).max().unwrap_or(0);
    for (left, help) in rows {
        text.push_str(&format!("  {left:<width$}  "));
        wrap(text, help, width + 4, 0);
    }
}

/// Appends `words` wrapped at [`HELP_WIDTH`], each line after the first
/// indented by `indent`, the first by `first`; ends with a newline.
fn wrap(text: &mut String, words: &str, indent: usize, first: usize) {
    text.push_str(&" ".repeat(first));
    let mut column = indent;
    for (i, word) in words.split(' ').enumerate() {
        if i > 0 {
            if column + 1 + word.len() > HELP_WIDTH {
                text.push('\n');
                text.push_str(&" ".repeat(indent));
                column = indent;
            } else {
                text.push(' ');
                column += 1;
            }
        }
        text.push_str(word);
        column += word.len();
    }
    text.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn cli(args: &[&str]) -> Cli {
        parse(&os(args)).unwrap_or_else(|e| panic!("{args:?}: {e}"))
    }

    fn err(args: &[&str]) -> CliError {
        match parse(&os(args)) {
            Ok(cli) => panic!("{args:?} was accepted: {cli:?}"),
            Err(e) => e,
        }
    }

    fn build(args: &[&str]) -> BuildArgs {
        match cli(args).command {
            Command::Build(b) | Command::Check(b) => b,
            Command::Run(r) => r.build,
            Command::Test(t) => t.build,
            other => panic!("{args:?}: {other:?}"),
        }
    }

    /// An argument that is not UTF-8, where the platform has such things.
    #[cfg(unix)]
    fn not_utf8(prefix: &str) -> OsString {
        use std::os::unix::ffi::OsStringExt;
        let mut bytes = prefix.as_bytes().to_vec();
        bytes.extend([0xff, b'x']);
        OsString::from_vec(bytes)
    }

    #[cfg(windows)]
    fn not_utf8(prefix: &str) -> OsString {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = prefix.encode_utf16().collect();
        wide.extend([0xd800, u16::from(b'x')]);
        OsString::from_wide(&wide)
    }

    #[test]
    fn no_arguments_is_help() {
        assert_eq!(cli(&[]).command, Command::Help(HelpTopic::Ship));
        assert_eq!(cli(&["-h"]).command, Command::Help(HelpTopic::Ship));
        assert_eq!(
            cli(&["--frozen", "--help"]).command,
            Command::Help(HelpTopic::Ship)
        );
        assert_eq!(cli(&["help"]).command, Command::Help(HelpTopic::Ship));
        assert_eq!(
            cli(&["help", "build"]).command,
            Command::Help(HelpTopic::Command(Subcommand::Build))
        );
        assert_eq!(
            cli(&["help", "t"]).command,
            Command::Help(HelpTopic::Command(Subcommand::Test))
        );
        assert_eq!(cli(&["help", "gc"]).command, Command::Help(HelpTopic::Gc));
        assert_eq!(
            cli(&["help", "d"]).command,
            Command::Help(HelpTopic::Command(Subcommand::Doc))
        );
        assert_eq!(
            cli(&["help", "report"]).command,
            Command::Unsupported("report".into())
        );
        assert!(matches!(
            err(&["help", "zzz"]),
            CliError::NoSuchCommand { .. }
        ));
    }

    #[test]
    fn help_stops_the_parse_where_it_stands() {
        let help = Command::Help(HelpTopic::Command(Subcommand::Build));
        assert_eq!(cli(&["build", "--help", "--foo"]).command, help);
        assert_eq!(cli(&["build", "-p", "x", "-hv"]).command, help);
        assert_eq!(cli(&["build", "-vh"]).command, help);
        assert_eq!(cli(&["b", "-h", "-Z", "x"]).command, help);
        // What is wrong before it is still wrong.
        assert!(matches!(
            err(&["build", "--foo", "--help"]),
            CliError::UnexpectedArgument { .. }
        ));
    }

    #[test]
    fn version_and_list_and_explain() {
        assert_eq!(cli(&["-V"]).command, Command::Version { verbose: false });
        assert_eq!(
            cli(&["--version"]).command,
            Command::Version { verbose: false }
        );
        assert_eq!(
            cli(&["version"]).command,
            Command::Version { verbose: false }
        );
        assert_eq!(cli(&["-vV"]).command, Command::Version { verbose: true });
        assert_eq!(
            cli(&["-V", "build"]).command,
            Command::Version { verbose: false }
        );
        assert_eq!(cli(&["--list"]).command, Command::List);
        assert_eq!(
            cli(&["--explain", "E0001"]).command,
            Command::Explain("E0001".into())
        );
        assert_eq!(
            cli(&["--explain=E0001"]).command,
            Command::Explain("E0001".into())
        );
        let e = err(&["--explain"]);
        assert_eq!(
            e.to_string(),
            "a value is required for '--explain <CODE>' but none was supplied\n\n\
             For more information, try '--help'."
        );
        assert_eq!(e.exit_code(), 1);
        // Not options of a command.
        assert_eq!(
            err(&["build", "-V"]).to_string(),
            "unexpected argument '-V' found\n\nUsage: ship build [OPTIONS]\n\n\
             For more information, try '--help'."
        );
        assert!(matches!(
            err(&["build", "--list"]),
            CliError::UnexpectedArgument { .. }
        ));
    }

    #[test]
    fn toolchain_is_the_first_argument_only() {
        let c = cli(&["+nightly", "build"]);
        assert_eq!(c.toolchain.as_deref(), Some("nightly"));
        assert!(matches!(c.command, Command::Build(_)));
        assert_eq!(cli(&["build"]).toolchain, None);
        assert_eq!(
            err(&["build", "+stable"]).to_string(),
            "unexpected argument '+stable' found\n\nUsage: ship build [OPTIONS]\n\n\
             For more information, try '--help'."
        );
        assert!(matches!(
            err(&["-v", "+stable", "build"]),
            CliError::NoSuchCommand { .. }
        ));
    }

    #[test]
    fn aliases() {
        assert!(matches!(cli(&["b"]).command, Command::Build(_)));
        assert!(matches!(cli(&["c"]).command, Command::Check(_)));
        assert!(matches!(cli(&["r"]).command, Command::Run(_)));
        assert!(matches!(cli(&["t"]).command, Command::Test(_)));
        assert_eq!(
            cli(&["build"]).command,
            Command::Build(BuildArgs::default())
        );
    }

    #[test]
    fn globals_before_and_after_the_command_merge() {
        let c = cli(&[
            "-v",
            "--config",
            "a=1",
            "--locked",
            "--color",
            "never",
            "build",
            "-v",
            "--config",
            "b=2",
            "--offline",
            "--color=always",
        ]);
        assert_eq!(
            c.global,
            Global {
                verbose: 2,
                quiet: false,
                color: Some(ColorChoice::Always),
                locked: true,
                offline: true,
                frozen: false,
                config: vec!["a=1".into(), "b=2".into()],
                directory: None,
            }
        );
        // The same option once before and once after is not "multiple times".
        let c = cli(&["--locked", "-q", "build", "--locked", "-q"]);
        assert!(c.global.quiet && c.global.is_locked() && !c.global.is_offline());
        let c = cli(&["build", "--frozen"]);
        assert!(c.global.is_locked() && c.global.is_offline());
        assert_eq!(cli(&["build", "-vvv"]).global.verbose, 3);
        assert_eq!(cli(&["build", "-v", "--verbose"]).global.verbose, 2);
    }

    #[test]
    fn verbose_and_quiet_exclude_each_other() {
        for args in [&["build", "-vq"][..], &["-q", "build", "-v"]] {
            let e = err(args);
            assert_eq!(e.to_string(), "cannot set both --verbose and --quiet");
            assert_eq!(e.exit_code(), 101);
        }
    }

    #[test]
    fn directory_needs_no_unstable_flag() {
        let c = cli(&["-C", "/somewhere", "build"]);
        assert_eq!(c.global.directory, Some(PathBuf::from("/somewhere")));
        assert_eq!(
            cli(&["-C/x", "check"]).global.directory,
            Some(PathBuf::from("/x"))
        );
        assert_eq!(
            err(&["-C"]).to_string(),
            "a value is required for '-C <DIRECTORY>' but none was supplied\n\n\
             For more information, try '--help'."
        );
        // As in cargo, only before the command.
        assert!(matches!(
            err(&["build", "-C", "/"]),
            CliError::UnexpectedArgument { .. }
        ));
    }

    #[test]
    fn unstable_flags_are_refused() {
        for args in [
            &["-Z", "unstable-options", "build"][..],
            &["build", "-Zfoo", "-Z", "bar"],
        ] {
            let e = err(args);
            assert_eq!(e, CliError::Unsupported("-Z".into()));
            assert_eq!(e.to_string(), "`-Z` is not supported yet");
            assert_eq!(e.exit_code(), 101);
        }
    }

    #[test]
    fn unknown_option_messages() {
        let e = err(&["build", "--foo"]);
        assert_eq!(
            e.to_string(),
            "unexpected argument '--foo' found\n\nUsage: ship build [OPTIONS]\n\n\
             For more information, try '--help'."
        );
        assert_eq!(e.exit_code(), 1);
        assert_eq!(
            err(&["build", "--relase"]).to_string(),
            "unexpected argument '--relase' found\n\n  \
             tip: a similar argument exists: '--release'\n\n\
             Usage: ship build [OPTIONS]\n\nFor more information, try '--help'."
        );
        // No prefix matching.
        assert!(err(&["build", "--rel"]).to_string().contains("'--release'"));
        assert_eq!(
            err(&["--foo", "build"]).to_string(),
            "unexpected argument '--foo' found\n\n\
             Usage: ship [+toolchain] [OPTIONS] [COMMAND]\n\n\
             For more information, try '--help'."
        );
        assert!(
            err(&["-x"])
                .to_string()
                .starts_with("unexpected argument '-x' found")
        );
        // Options cargo has on other commands only.
        assert_eq!(
            err(&["run", "--lib"]).to_string(),
            "unexpected argument '--lib' found\n\n  \
             tip: to pass '--lib' as a value, use '-- --lib'\n\n\
             Usage: ship run [OPTIONS] [ARGS]...\n\nFor more information, try '--help'."
        );
        assert!(matches!(
            err(&["run", "--workspace"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert!(matches!(
            err(&["check", "--artifact-dir", "x"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert!(matches!(
            err(&["build", "--no-run"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert_eq!(
            err(&["test", "--keep-going"]).to_string(),
            "unexpected argument '--keep-going' found\n\n  \
             tip: use `--no-fail-fast` to run as many tests as possible regardless of failure\n\n\
             Usage: ship test [OPTIONS] [TESTNAME] [-- [ARGS]...]\n\n\
             For more information, try '--help'."
        );
    }

    #[test]
    fn positionals_of_build_are_errors() {
        for args in [&["build", "extra"][..], &["build", "--", "extra"]] {
            assert_eq!(
                err(args).to_string(),
                "unexpected argument 'extra' found\n\nUsage: ship build [OPTIONS]\n\n\
                 For more information, try '--help'."
            );
        }
        assert!(matches!(cli(&["build", "--"]).command, Command::Build(_)));
        assert!(matches!(
            err(&["build", "-p", "a", "b"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert!(matches!(
            err(&["build", "--bin", "a", "b"]),
            CliError::UnexpectedArgument { .. }
        ));
    }

    #[test]
    fn value_spellings() {
        for args in [
            &["build", "--jobs", "4"][..],
            &["build", "--jobs=4"],
            &["build", "-j", "4"],
            &["build", "-j4"],
            &["build", "-j=4"],
            &["build", "-rj4"],
            &["build", "-rj", "4"],
        ] {
            assert_eq!(build(args).jobs, Some(Jobs::Count(4)), "{args:?}");
        }
        assert_eq!(build(&["build", "-rpfoo"]).packages, ["foo"]);
        assert!(build(&["build", "-rpfoo"]).release);
        assert_eq!(
            build(&["build", "-pa", "-p=b", "-p", "c", "--package=d"]).packages,
            ["a", "b", "c", "d"]
        );
        let b = build(&["build", "-qr"]);
        assert!(b.release);
        assert!(cli(&["build", "-qr"]).global.quiet);
        // A flag takes no value.
        assert_eq!(
            err(&["build", "--release=true"]).to_string(),
            "unexpected value 'true' for '--release' found; no more were expected\n\n\
             Usage: ship build [OPTIONS]\n\nFor more information, try '--help'."
        );
        assert!(
            err(&["build", "--verbose=1"])
                .to_string()
                .starts_with("unexpected value '1' for '--verbose...' found")
        );
        assert!(
            err(&["build", "-r=x"])
                .to_string()
                .starts_with("unexpected argument '-=' found")
        );
        assert!(
            err(&["build", "-rx"])
                .to_string()
                .starts_with("unexpected argument '-x' found")
        );
    }

    #[test]
    fn jobs() {
        assert_eq!(build(&["build", "-j", "default"]).jobs, Some(Jobs::Default));
        assert_eq!(
            build(&["build", "-j", "-2"]).jobs,
            Some(Jobs::FewerThanCpus(2))
        );
        assert_eq!(build(&["build", "-j-2"]).jobs, Some(Jobs::FewerThanCpus(2)));
        assert_eq!(
            build(&["build", "--jobs=-1"]).jobs,
            Some(Jobs::FewerThanCpus(1))
        );
        assert_eq!(build(&["build"]).jobs, None);
        let e = err(&["build", "-j", "0"]);
        assert_eq!(e.to_string(), "jobs may not be 0");
        assert_eq!(e.exit_code(), 101);
        assert_eq!(
            err(&["build", "-j", "x"]).to_string(),
            "could not parse `x`. Number of parallel jobs should be `default` or a number."
        );
        assert!(matches!(
            err(&["build", "--jobs", "99999999999999999999"]),
            CliError::Invalid(_)
        ));
        // The next argument is the value, whatever it looks like.
        assert_eq!(
            err(&["build", "-j", "--offline"]).to_string(),
            "could not parse `--offline`. Number of parallel jobs should be `default` or a number."
        );
        assert_eq!(
            err(&["build", "--jobs", "-p", "zz"]).to_string(),
            "unexpected argument 'zz' found\n\nUsage: ship build [OPTIONS]\n\n\
             For more information, try '--help'."
        );
        assert_eq!(
            err(&["build", "-j"]).to_string(),
            "a value is required for '--jobs <N>' but none was supplied\n\n\
             For more information, try '--help'."
        );

        assert_eq!(Jobs::Default.resolve(8), 8);
        assert_eq!(Jobs::Count(3).resolve(8), 3);
        assert_eq!(Jobs::FewerThanCpus(2).resolve(8), 6);
        assert_eq!(Jobs::FewerThanCpus(20).resolve(8), 1);
    }

    #[test]
    fn options_given_twice() {
        for (args, option) in [
            (&["build", "--release", "--release"][..], "--release"),
            (&["build", "-rr"], "--release"),
            (&["build", "-q", "-q"], "--quiet"),
            (
                &["build", "--color", "always", "--color", "never"],
                "--color <WHEN>",
            ),
            (
                &["build", "--profile", "a", "--profile", "b"],
                "--profile <PROFILE-NAME>",
            ),
            (
                &["build", "--target-dir", "a", "--target-dir", "b"],
                "--target-dir <DIRECTORY>",
            ),
            (&["build", "-j", "1", "-j", "2"], "--jobs <N>"),
            (&["build", "--lib", "--lib"], "--lib"),
            (&["build", "--workspace", "--workspace"], "--workspace"),
            (&["build", "--offline", "--offline"], "--offline"),
            (
                &["build", "--manifest-path", "a", "--manifest-path", "b"],
                "--manifest-path <PATH>",
            ),
            (&["test", "--no-run", "--no-run"], "--no-run"),
        ] {
            let e = err(args);
            assert_eq!(
                e,
                CliError::Repeated {
                    option: option.into(),
                    usage: if args[0] == "test" {
                        Subcommand::Test.usage()
                    } else {
                        Subcommand::Build.usage()
                    },
                },
                "{args:?}"
            );
            assert_eq!(e.exit_code(), 1);
        }
        assert_eq!(
            err(&["-q", "-q"]).to_string(),
            "the argument '--quiet' cannot be used multiple times\n\n\
             Usage: ship [+toolchain] [OPTIONS] [COMMAND]\n\n\
             For more information, try '--help'."
        );
        // `--all` and `--workspace` are two options.
        assert!(build(&["build", "--all", "--workspace"]).workspace);
    }

    #[test]
    fn color() {
        assert_eq!(cli(&["build"]).global.color, None);
        assert_eq!(
            cli(&["--color", "never", "build"]).global.color,
            Some(ColorChoice::Never)
        );
        let e = err(&["build", "--color=sometimes"]);
        assert_eq!(
            e.to_string(),
            "invalid value 'sometimes' for '--color <WHEN>'\n  \
             [possible values: auto, always, never]\n\nFor more information, try '--help'."
        );
        assert_eq!(e.exit_code(), 1);
        assert_eq!(
            err(&["--color"]).to_string(),
            "a value is required for '--color <WHEN>' but none was supplied\n  \
             [possible values: auto, always, never]\n\nFor more information, try '--help'."
        );
    }

    #[test]
    fn package_selection() {
        let b = build(&[
            "build",
            "-p",
            "a",
            "-p",
            "z*",
            "--workspace",
            "--exclude",
            "x",
            "--exclude=y",
        ]);
        assert_eq!(b.packages, ["a", "z*"]);
        assert!(b.workspace);
        assert_eq!(b.exclude, ["x", "y"]);
        assert!(build(&["test", "--all"]).workspace);
        assert_eq!(
            err(&["build", "--exclude", "foo"]).to_string(),
            "--exclude can only be used together with --workspace"
        );
        // A bare `-p`, at the end or before an option.
        for args in [&["build", "-p"][..], &["build", "-p", "--release"]] {
            let e = err(args);
            assert!(
                e.to_string()
                    .starts_with("\"--package <SPEC>\" requires a SPEC"),
                "{e}"
            );
            assert_eq!(e.exit_code(), 101);
        }
        assert!(matches!(
            err(&["build", "-p", "-x"]),
            CliError::UnexpectedArgument { .. }
        ));
    }

    #[test]
    fn target_selection() {
        assert!(build(&["build"]).targets.is_default());
        let b = build(&[
            "build",
            "--lib",
            "--bin",
            "a",
            "--bin=b",
            "--bins",
            "--example",
            "e",
            "--examples",
            "--test",
            "t",
            "--tests",
            "--bench",
            "n",
            "--benches",
            "--all-targets",
        ]);
        assert_eq!(
            b.targets,
            Targets {
                lib: true,
                bin: vec!["a".into(), "b".into()],
                bins: true,
                example: vec!["e".into()],
                examples: true,
                test: vec!["t".into()],
                tests: true,
                bench: vec!["n".into()],
                benches: true,
                all_targets: true,
            }
        );
        assert_eq!(
            err(&["build", "--bin"]).to_string(),
            "\"--bin\" takes one argument."
        );
        assert_eq!(
            err(&["run", "--example", "--release"]).to_string(),
            "\"--example\" takes one argument."
        );
        let r = build(&["run", "--bin", "a", "--example", "b"]);
        assert_eq!(
            (r.targets.bin, r.targets.example),
            (vec!["a".to_string()], vec!["b".to_string()])
        );
    }

    #[test]
    fn features() {
        let b = build(&[
            "build",
            "--features",
            "a b",
            "-F",
            "c,d",
            "--features=e",
            "-Ff",
            "-F=g,,h ",
            "--features",
            "",
            "--all-features",
            "--no-default-features",
        ]);
        assert_eq!(b.features, ["a", "b", "c", "d", "e", "f", "g", "h"]);
        assert!(b.all_features && b.no_default_features);
    }

    #[test]
    fn profiles() {
        assert_eq!(build(&["build"]).profile_name(), None);
        assert_eq!(build(&["build", "-r"]).profile_name(), Some("release"));
        assert_eq!(
            build(&["build", "--profile", "ci"]).profile_name(),
            Some("ci")
        );
        assert_eq!(build(&["build", "--profile="]).profile.as_deref(), Some(""));
        let e = err(&["build", "--release", "--profile", "dev"]);
        assert_eq!(
            e.to_string(),
            "the argument '--release' cannot be used with '--profile <PROFILE-NAME>'\n\n\
             Usage: ship build [OPTIONS]\n\nFor more information, try '--help'."
        );
        assert_eq!(e.exit_code(), 1);
    }

    #[test]
    fn targets_triples() {
        assert_eq!(
            build(&["build", "--target", "x86_64-pc-windows-msvc"])
                .target
                .as_deref(),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(
            build(&["build", "--target", "a", "--target=a"])
                .target
                .as_deref(),
            Some("a")
        );
        assert_eq!(
            err(&["build", "--target", "a", "--target", "b"]),
            CliError::Unsupported("--target (more than one)".into())
        );
        assert_eq!(
            err(&["build", "--target", "-p", "zz"]).to_string(),
            "\"--target\" takes a target architecture as an argument."
        );
        assert_eq!(err(&["build", "--target="]).to_string(), "target was empty");
    }

    #[test]
    fn other_build_options() {
        let b = build(&[
            "build",
            "--keep-going",
            "--target-dir",
            "t",
            "--artifact-dir=out",
            "-m",
            "x/Cargo.toml",
            "--ignore-rust-version",
            "--future-incompat-report",
        ]);
        assert!(b.keep_going && b.ignore_rust_version && b.future_incompat_report);
        assert_eq!(b.target_dir, Some(PathBuf::from("t")));
        assert_eq!(b.artifact_dir, Some(PathBuf::from("out")));
        assert_eq!(b.manifest_path, Some(PathBuf::from("x/Cargo.toml")));
        assert_eq!(
            build(&["check", "--manifest-path=a/Cargo.toml"]).manifest_path,
            Some(PathBuf::from("a/Cargo.toml"))
        );
        assert_eq!(
            err(&["build", "--manifest-path"]).to_string(),
            "a value is required for '--manifest-path <PATH>' but none was supplied\n\n\
             For more information, try '--help'."
        );
    }

    #[test]
    fn what_is_not_there_yet_is_refused() {
        for (args, what) in [
            (&["check", "--unit-graph"][..], "--unit-graph"),
            (&["build", "--build-plan"], "--build-plan"),
            (&["build", "--lockfile-path", "x"], "--lockfile-path"),
        ] {
            let e = err(args);
            assert_eq!(e, CliError::Unsupported(what.into()), "{args:?}");
            assert_eq!(e.exit_code(), 101);
        }
        assert_eq!(
            err(&["build", "--unit-graph"]).to_string(),
            "`--unit-graph` is not supported yet"
        );
        assert!(matches!(
            err(&["build", "--timings=html"]),
            CliError::UnexpectedValue { .. }
        ));
        // Hidden options are not suggested.
        assert!(
            !err(&["build", "--build-pla"])
                .to_string()
                .contains("build-plan")
        );
    }

    #[test]
    fn message_formats() {
        assert_eq!(build(&["build"]).message_format, MessageFormat::Human);
        assert_eq!(
            build(&["build", "--message-format", "short"]).message_format,
            MessageFormat::Short
        );
        assert_eq!(
            build(&["build", "--message-format=Human"]).message_format,
            MessageFormat::Human
        );
        // JSON, and what adds to it.
        assert_eq!(
            build(&["check", "--message-format", "json"]).message_format,
            MessageFormat::Json {
                render_diagnostics: false,
                short: false,
                ansi: false
            }
        );
        assert_eq!(
            build(&[
                "check",
                "--message-format=json-render-diagnostics,json-diagnostic-short",
                "--message-format",
                "JSON-diagnostic-rendered-ansi",
            ])
            .message_format,
            MessageFormat::Json {
                render_diagnostics: true,
                short: true,
                ansi: true
            }
        );
        // `ship doc` and `ship test --doc`.
        match cli(&[
            "d",
            "--no-deps",
            "--document-private-items",
            "--open",
            "-p",
            "a",
        ])
        .command
        {
            Command::Doc(args) => {
                assert!(args.no_deps && args.private_items && args.open);
                assert_eq!(args.build.packages, ["a"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            cli(&["test", "--doc"]).command,
            Command::Test(TestArgs { doc: true, .. })
        ));
        assert!(matches!(
            err(&["bench", "--doc"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert!(matches!(
            err(&["doc", "--tests"]),
            CliError::UnexpectedArgument { .. }
        ));
        let e = err(&["build", "--message-format", "foo"]);
        assert_eq!(
            e.to_string(),
            "invalid value 'foo' for '--message-format <FMT>'\n  [possible values: human, short, \
             json, json-diagnostic-short, json-diagnostic-rendered-ansi, \
             json-render-diagnostics]\n\nFor more information, try '--help'."
        );
        assert_eq!(e.exit_code(), 1);
        assert!(matches!(
            err(&["build", "--message-format="]),
            CliError::MissingValue { .. }
        ));
        for args in [
            &["build", "--message-format", "json,short"][..],
            &[
                "build",
                "--message-format",
                "short",
                "--message-format",
                "human",
            ],
            &["build", "--message-format", "short,short"],
            &["build", "--message-format=human,json-render-diagnostics"],
        ] {
            let e = err(args);
            assert_eq!(
                e.to_string(),
                "cannot specify two kinds of `message-format` arguments",
                "{args:?}"
            );
            assert_eq!(e.exit_code(), 101);
        }
    }

    #[test]
    fn run_arguments() {
        let run = |args: &[&str]| match cli(args).command {
            Command::Run(r) => r,
            other => panic!("{other:?}"),
        };
        let r = run(&["run", "--release", "a", "-p", "zz", "--release"]);
        assert!(r.build.release);
        assert!(r.build.packages.is_empty());
        assert_eq!(r.args, os(&["a", "-p", "zz", "--release"]));
        let r = run(&["run", "-p", "zz", "--", "a", "-p", "--"]);
        assert_eq!(r.build.packages, ["zz"]);
        assert_eq!(r.args, os(&["a", "-p", "--"]));
        let r = run(&["run", "--", "--help"]);
        assert_eq!(r.args, os(&["--help"]));
        assert_eq!(run(&["r"]).args, os(&[]));
        assert_eq!(run(&["run", "--"]).args, os(&[]));
        // `-p` takes the first word after it.
        let r = run(&["run", "-p", "a", "b"]);
        assert_eq!(
            (r.build.packages, r.args),
            (vec!["a".to_string()], os(&["b"]))
        );
        assert_eq!(
            cli(&["run", "-h"]).command,
            Command::Help(HelpTopic::Command(Subcommand::Run))
        );
        // After the first argument of the program, `-h` is the program's.
        assert_eq!(run(&["run", "x", "-h"]).args, os(&["x", "-h"]));
    }

    #[test]
    fn test_arguments() {
        let test = |args: &[&str]| match cli(args).command {
            Command::Test(t) => t,
            other => panic!("{other:?}"),
        };
        let t = test(&[
            "test",
            "-p",
            "zz",
            "name",
            "--release",
            "--no-run",
            "--no-fail-fast",
        ]);
        assert_eq!(t.name.as_deref(), Some("name"));
        assert!(t.build.release && t.no_run && t.no_fail_fast);
        assert!(t.args.is_empty());
        let t = test(&["test", "a", "--", "b", "--nocapture"]);
        assert_eq!(t.name.as_deref(), Some("a"));
        assert_eq!(t.args, os(&["b", "--nocapture"]));
        let t = test(&["t", "--", "a", "b"]);
        assert_eq!(t.name, None);
        assert_eq!(t.args, os(&["a", "b"]));
        assert_eq!(
            err(&["test", "a", "b"]).to_string(),
            "unexpected argument 'b' found\n\n\
             Usage: ship test [OPTIONS] [TESTNAME] [-- [ARGS]...]\n\n\
             For more information, try '--help'."
        );
        assert_eq!(
            err(&["test", "a", "--nocapture"]).to_string(),
            "unexpected argument '--nocapture' found\n\n  \
             tip: a similar argument exists: '--features'\n  \
             tip: to pass '--nocapture' as a value, use '-- --nocapture'\n\n\
             Usage: ship test [OPTIONS] [TESTNAME] [-- [ARGS]...]\n\n\
             For more information, try '--help'."
        );
        assert!(cli(&["test", "-q"]).global.quiet);
    }

    #[test]
    fn gc_keeps_its_arguments() {
        let c = cli(&["-q", "gc", "--max-age", "7d", "--nonsense", "-h"]);
        assert!(c.global.quiet);
        assert_eq!(
            c.command,
            Command::Gc(os(&["--max-age", "7d", "--nonsense", "-h"]))
        );
    }

    #[test]
    fn cargo_commands_not_written_yet() {
        assert_eq!(
            cli(&["report", "--whatever", "x"]).command,
            Command::Unsupported("report".into())
        );
        // And those there will not be, each with why.
        for name in ["miri", "read-manifest", "verify-project"] {
            for args in [&[name, "--whatever"][..], &["help", name][..]] {
                let Command::NotProvided(why) = cli(args).command else {
                    panic!("{args:?}");
                };
                assert!(why.contains(name), "{why}");
            }
        }
    }

    #[test]
    fn unknown_commands() {
        let e = err(&["biuld"]);
        assert_eq!(
            e.to_string(),
            "no such command: `biuld`\n\n\
             help: a command with a similar name exists: `build`\n\n\
             help: view all commands with `ship --list`"
        );
        assert_eq!(e.exit_code(), 101);
        let suggestion = |name: &str| match err(&[name, "--offline"]) {
            CliError::NoSuchCommand { suggestion, .. } => suggestion,
            other => panic!("{other:?}"),
        };
        assert_eq!(suggestion("tset"), Some("test"));
        assert_eq!(suggestion("chekc"), Some("check"));
        assert_eq!(suggestion("foo"), Some("doc"));
        assert_eq!(suggestion("something-else-entirely"), None);
        assert_eq!(
            err(&["something-else-entirely"]).to_string(),
            "no such command: `something-else-entirely`\n\n\
             help: view all commands with `ship --list`"
        );
        assert!(matches!(
            err(&["--", "build"]),
            CliError::UnexpectedArgument { .. }
        ));
    }

    #[test]
    fn distances() {
        assert_eq!(edit_distance("build", "build", 3), Some(0));
        assert_eq!(edit_distance("biuld", "build", 3), Some(1));
        assert_eq!(edit_distance("zzz", "fuzz", 3), Some(2));
        assert_eq!(edit_distance("foo", "doc", 3), Some(2));
        assert_eq!(edit_distance("", "abc", 3), Some(3));
        assert_eq!(edit_distance("", "abcd", 3), None);
        assert_eq!(edit_distance("abcdef", "uvwxyz", 3), None);
        assert!((jaro("relase", "release") - 0.869).abs() < 0.001);
        assert_eq!(jaro("abc", "abc"), 1.0);
        assert_eq!(jaro("abc", "xyz"), 0.0);
        assert!((jaro("martha", "marhta") - 0.944).abs() < 0.001);
        assert!(jaro("x", "exclude") > 0.7);
    }

    #[test]
    fn arguments_that_are_not_utf8() {
        let bad = not_utf8("p");
        // Paths may be anything, in every spelling.
        let mut args = os(&["build", "--manifest-path"]);
        args.push(bad.clone());
        args.push(not_utf8("--target-dir=p"));
        let Command::Build(b) = parse(&args).unwrap().command else {
            panic!()
        };
        assert_eq!(b.manifest_path, Some(PathBuf::from(&bad)));
        assert_eq!(b.target_dir, Some(PathBuf::from(&bad)));
        let args = [OsString::from("build"), not_utf8("-mp")];
        let Command::Build(b) = parse(&args).unwrap().command else {
            panic!()
        };
        assert_eq!(b.manifest_path, Some(PathBuf::from(&bad)));
        let args = [OsString::from("-C"), bad.clone(), OsString::from("check")];
        assert_eq!(
            parse(&args).unwrap().global.directory,
            Some(PathBuf::from(&bad))
        );

        // So may what is handed on.
        let args = [OsString::from("run"), bad.clone(), bad.clone()];
        let Command::Run(r) = parse(&args).unwrap().command else {
            panic!()
        };
        assert_eq!(r.args, [bad.clone(), bad.clone()]);
        let args = [OsString::from("test"), OsString::from("--"), bad.clone()];
        let Command::Test(t) = parse(&args).unwrap().command else {
            panic!()
        };
        assert_eq!(t.args, std::slice::from_ref(&bad));

        // Names may not.
        for args in [
            vec![OsString::from("build"), OsString::from("-p"), bad.clone()],
            vec![OsString::from("build"), not_utf8("--features=p")],
            vec![OsString::from("build"), not_utf8("-jp")],
            vec![
                OsString::from("build"),
                OsString::from("--profile"),
                bad.clone(),
            ],
            vec![OsString::from("build"), not_utf8("--config=p")],
        ] {
            let e = parse(&args).unwrap_err();
            assert_eq!(
                e.to_string(),
                "invalid UTF-8 was detected in one or more arguments\n\n\
                 Usage: ship build [OPTIONS]\n\nFor more information, try '--help'.",
                "{args:?}"
            );
            assert_eq!(e.exit_code(), 1);
        }
        let args = [OsString::from("test"), bad.clone()];
        assert!(matches!(parse(&args), Err(CliError::InvalidUtf8 { .. })));
        let args = [OsString::from("--color"), bad.clone()];
        assert!(matches!(parse(&args), Err(CliError::InvalidUtf8 { .. })));

        // And an option or a command that is not UTF-8 does not exist.
        let args = [OsString::from("build"), not_utf8("--p")];
        assert!(matches!(
            parse(&args),
            Err(CliError::UnexpectedArgument { .. })
        ));
        let args = [OsString::from("build"), not_utf8("-r")];
        assert!(matches!(
            parse(&args),
            Err(CliError::UnexpectedArgument { .. })
        ));
        assert!(matches!(parse(&[bad]), Err(CliError::NoSuchCommand { .. })));
    }

    #[test]
    fn inline_config() {
        let table = config_inline("build.jobs=2").unwrap();
        assert_eq!(table["build"]["jobs"].as_integer(), Some(2));
        let table = config_inline("net.git-fetch-with-cli = true").unwrap();
        assert_eq!(table["net"]["git-fetch-with-cli"].as_bool(), Some(true));
        let table = config_inline("term.color='never'").unwrap();
        assert_eq!(table["term"]["color"].as_str(), Some("never"));
        let e = config_inline("a").unwrap_err();
        assert!(
            e.starts_with(
                "failed to parse value from --config argument `a` as a dotted key expression"
            ),
            "{e}"
        );
        assert!(config_inline("a=1\nb=2").is_err());
        assert!(config_inline("").is_err());
    }

    #[test]
    fn every_option_can_be_told_from_the_others() {
        let mut tables = vec![global_options()];
        tables.extend(
            [
                Subcommand::Build,
                Subcommand::Check,
                Subcommand::Run,
                Subcommand::Test,
            ]
            .map(options),
        );
        for table in tables {
            for (i, a) in table.iter().enumerate() {
                assert!(a.short.is_some() || a.long.is_some());
                assert!(a.hidden || !a.help.is_empty(), "{a:?}");
                for b in &table[i + 1..] {
                    assert_ne!(a.id, b.id);
                    assert!(a.short.is_none() || a.short != b.short, "{a:?} {b:?}");
                    assert!(a.long.is_none() || a.long != b.long, "{a:?} {b:?}");
                }
            }
        }
        let mut names: Vec<&str> = COMMANDS
            .iter()
            .flat_map(|c| [Some(c.name), c.alias])
            .flatten()
            .collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
    }

    /// cargo 1.101's `cargo check --help`, with `ship` for `cargo` and the
    /// differences this module documents.
    #[test]
    fn check_help_is_cargos() {
        let expected = "\
Check a local package and all of its dependencies for errors

Usage: ship check [OPTIONS]

Options:
      --future-incompat-report   Outputs a future incompatibility report at the end of the build
      --message-format <FMT>     Error format [possible values: human, short, json,
                                 json-diagnostic-short, json-diagnostic-rendered-ansi,
                                 json-render-diagnostics]
  -v, --verbose...               Use verbose output (-vv very verbose/build.rs output)
  -q, --quiet                    Do not print ship log messages
      --color <WHEN>             Coloring [possible values: auto, always, never]
      --config <KEY=VALUE|PATH>  Override a configuration value
  -Z <FLAG>                      Unstable flags of cargo: ship has none and refuses them
  -h, --help                     Print help

Package Selection:
  -p, --package [<SPEC>]  Package(s) to check (a package spec or a glob pattern)
      --workspace         Check all packages in the workspace
      --exclude <SPEC>    Exclude packages from the check
      --all               Alias for --workspace (deprecated)

Target Selection:
      --lib               Check only this package's library
      --bins              Check all binaries
      --bin [<NAME>]      Check only the specified binary
      --examples          Check all examples
      --example [<NAME>]  Check only the specified example
      --tests             Check all targets that have `test = true` set
      --test [<NAME>]     Check only the specified test target
      --benches           Check all targets that have `bench = true` set
      --bench [<NAME>]    Check only the specified bench target
      --all-targets       Check all targets

Feature Selection:
  -F, --features <FEATURES>  Space or comma separated list of features to activate
      --all-features         Activate all available features
      --no-default-features  Do not activate the `default` feature

Compilation Options:
  -j, --jobs <N>                Number of parallel jobs, defaults to # of CPUs.
      --keep-going              Do not abort the build as soon as there is an error
  -r, --release                 Check artifacts in release mode, with optimizations
      --profile <PROFILE-NAME>  Check artifacts with the specified profile
      --target [<TUPLE>]        Check for the target tuple
      --target-dir <DIRECTORY>  Directory for all generated artifacts
      --unit-graph              Output build graph in JSON (not supported yet)
      --timings                 Output a build timing report at the end of the build

Manifest Options:
  -m, --manifest-path <PATH>  Path to Cargo.toml
      --ignore-rust-version   Ignore `rust-version` specification in packages
      --locked                Assert that `Cargo.lock` will remain unchanged
      --offline               Run without accessing the network
      --frozen                Equivalent to specifying both --locked and --offline
";
        assert_eq!(help(HelpTopic::Command(Subcommand::Check)), expected);
    }

    #[test]
    fn help_of_the_other_commands() {
        let build = help(HelpTopic::Command(Subcommand::Build));
        assert!(build.starts_with(
            "Compile a local package and all of its dependencies\n\nUsage: ship build [OPTIONS]\n\nOptions:\n"
        ));
        // `build` lists `--release` before `--jobs` and has `--artifact-dir`.
        assert!(build.contains(
            "Compilation Options:\n  -r, --release                 Build artifacts in release mode, with optimizations\n      --profile <PROFILE-NAME>  Build artifacts with the specified profile\n  -j, --jobs <N>   "
        ));
        assert!(
            build.contains(
                "      --artifact-dir <PATH>     Copy final artifacts to this directory\n"
            )
        );
        assert!(!build.contains("build-plan") && !build.contains("lockfile-path"));

        let run = help(HelpTopic::Command(Subcommand::Run));
        assert!(run.starts_with(
            "Run a binary or example of the local package\n\nUsage: ship run [OPTIONS] [ARGS]...\n\nArguments:\n  [ARGS]...  Arguments for the binary or example to run\n\nOptions:\n      --message-format <FMT> "
        ));
        assert!(run.contains(
            "\nPackage Selection:\n  -p, --package [<SPEC>]  Package with the target to run (a package spec or a glob pattern)\n\nTarget Selection:\n      --bin [<NAME>]      Name of the bin target to run\n      --example [<NAME>]  Name of the example target to run\n\nFeature Selection:\n"
        ));
        assert!(run.ends_with("\nTo pass `--help` to the specified binary, use `-- --help`.\n"));
        assert!(!run.contains("--workspace") && !run.contains("future-incompat"));

        let test = help(HelpTopic::Command(Subcommand::Test));
        assert!(test.contains(
            "\nArguments:\n  [TESTNAME]  If specified, only run tests containing this string in their names\n  [ARGS]...   Arguments for the test binary\n\nOptions:\n      --no-run                   Compile, but don't run tests\n      --no-fail-fast             Run all tests regardless of failure\n"
        ));
        assert!(test.contains(
            "  -q, --quiet                    Display one character per test instead of one line\n  -v, --verbose...  "
        ));
        assert!(test.contains("      --all-targets       Test all targets (does not include doctests)\n      --doc               Test only this library's documentation\n"));
        assert!(!test.contains("--keep-going"));
        assert!(test.ends_with("\nRun `ship test -- --help` for test binary options.\n"));

        for text in [&build, &run, &test] {
            assert!(text.lines().all(|line| line.len() <= HELP_WIDTH), "{text}");
            assert!(!text.contains("cargo") || text.contains("flags of cargo"));
        }
    }

    #[test]
    fn help_of_ship() {
        let text = help(HelpTopic::Ship);
        assert!(text.starts_with(
            "A replacement for cargo, with improvements\n\nUsage: ship [+toolchain] [OPTIONS] [COMMAND]\n\nOptions:\n  -V, --version                  Print version info and exit\n      --list                     List commands\n      --explain <CODE>           Provide a detailed explanation of a rustc error message\n  -v, --verbose...               Use verbose output (-vv very verbose/build.rs output)\n  -q, --quiet                    Do not print ship log messages\n      --color <WHEN>             Coloring [possible values: auto, always, never]\n  -C <DIRECTORY>                 Change to DIRECTORY before doing anything\n      --locked                   Assert that `Cargo.lock` will remain unchanged\n      --offline                  Run without accessing the network\n      --frozen                   Equivalent to specifying both --locked and --offline\n      --config <KEY=VALUE|PATH>  Override a configuration value\n  -Z <FLAG>                      Unstable flags of cargo: ship has none and refuses them\n  -h, --help                     Print help\n\nCommands:\n    build, b "
        ), "{text}");
        for line in [
            "    update             Update dependencies as recorded in the local lock file\n",
            "    generate-lockfile  Generate the lockfile for a package\n",
            "    gc                 Remove old build artifacts\n",
        ] {
            assert!(text.contains(line), "{text}");
        }
        assert!(text.ends_with(
            "\nSee 'ship help <command>' for more information on a specific command.\n"
        ));
        assert!(text.lines().all(|line| line.len() <= HELP_WIDTH));
        assert!(help(HelpTopic::Gc).contains("ship gc --help"));
    }

    #[test]
    fn list_names_every_command() {
        let text = list();
        assert!(text.starts_with("Commands:\n    add                  Add dependencies to a Cargo.toml manifest file\n    b                    alias: build\n    bench                Execute all benchmarks of a local package\n"));
        assert!(text.contains(
            "\n    build                Compile a local package and all of its dependencies\n"
        ));
        assert!(text.contains("\n    gc                   Remove old build artifacts\n"));
        assert!(text.contains("\n    t                    alias: test\n"));
        for info in COMMANDS {
            assert!(text.contains(&format!("\n    {:<20} ", info.name)));
        }
    }

    #[test]
    fn add_and_remove_arguments() {
        let Command::Add(args) = cli(&[
            "add",
            "serde@1",
            "-F",
            "derive rc,std",
            "--no-default-features",
            "--optional",
            "--rename",
            "ser",
            "--target",
            "cfg(unix)",
            "-p",
            "member",
            "-n",
            "itoa",
        ])
        .command
        else {
            panic!("not an add");
        };
        assert_eq!(args.crates, ["serde@1", "itoa"]);
        assert_eq!(args.features, ["derive", "rc", "std"]);
        assert_eq!(args.default_features, Some(false));
        assert_eq!(args.optional, Some(true));
        assert_eq!(args.rename.as_deref(), Some("ser"));
        assert_eq!(args.target.as_deref(), Some("cfg(unix)"));
        assert_eq!(args.package.as_deref(), Some("member"));
        assert!(args.dry_run && !args.dev && !args.build);
        let Command::Add(args) =
            cli(&["add", "--git", "https://h/r", "--tag", "v1", "--dev"]).command
        else {
            panic!("not an add");
        };
        assert!(args.crates.is_empty() && args.dev);
        assert_eq!(args.tag.as_deref(), Some("v1"));
        assert!(err(&["add", "x", "--dev", "--optional"]).to_string().starts_with(
            "the argument '--dev' cannot be used with '--optional'\n\nUsage: ship add [OPTIONS] \
             <DEP>[@<VERSION>] ...\n"
        ));
        assert!(
            err(&["add", "x", "--path", "p", "--git", "u"])
                .to_string()
                .contains("cannot be used with")
        );
        assert!(
            err(&["add", "x", "--branch", "b"])
                .to_string()
                .contains("--git <URI>")
        );
        assert!(err(&["add"]).to_string().contains("<DEP_ID>..."));
        assert_eq!(
            err(&["add", "x", "--registry", "r"]).to_string(),
            "`add --registry` is not supported yet"
        );
        assert_eq!(
            cli(&["rm", "a", "b", "--build", "--target", "t", "-n"]).command,
            Command::Remove(RemoveArgs {
                dependencies: vec!["a".into(), "b".into()],
                build: true,
                target: Some("t".into()),
                dry_run: true,
                ..RemoveArgs::default()
            })
        );
        assert!(err(&["remove"]).to_string().contains("<DEP_ID>..."));
        assert!(
            err(&["remove", "a", "--dev", "--build"])
                .to_string()
                .contains("cannot be used with")
        );
        let text = help(HelpTopic::Command(Subcommand::Add));
        assert!(text.contains("\nSource:\n      --path <PATH>"));
        assert!(text.contains("\nSection:\n      --dev "));
    }

    #[test]
    fn clean_arguments() {
        let Command::Clean(args) = cli(&[
            "clean",
            "-p",
            "a",
            "-p",
            "b@1",
            "-r",
            "--target",
            "t",
            "-n",
            "--target-dir",
            "d",
        ])
        .command
        else {
            panic!("not clean");
        };
        assert_eq!(args.packages, ["a", "b@1"]);
        assert!(args.release && args.dry_run && !args.doc && !args.workspace);
        assert_eq!(args.profile_name(), Some("release"));
        assert_eq!(args.targets, ["t"]);
        assert_eq!(args.target_dir.as_deref(), Some(std::path::Path::new("d")));
        assert!(matches!(
            cli(&["clean", "--doc"]).command,
            Command::Clean(CleanArgs { doc: true, .. })
        ));
        assert!(matches!(
            err(&["clean", "extra"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert!(matches!(
            err(&["clean", "-r", "--profile", "x"]),
            CliError::Conflict { .. }
        ));
        assert!(matches!(
            cli(&["clean", "--help"]).command,
            Command::Help(HelpTopic::Command(Subcommand::Clean))
        ));
        let text = help(HelpTopic::Command(Subcommand::Clean));
        assert!(text.contains("  -n, --dry-run "), "{text}");
        assert!(text.contains("  -p, --package [<SPEC>]  Package to clean artifacts for\n"));
    }

    #[test]
    fn update_arguments() {
        let Command::Update(args) =
            cli(&["update", "a", "-p", "b", "--precise", "1.2.3", "-n", "c@2"]).command
        else {
            panic!("not update");
        };
        assert_eq!(args.specs, ["b", "a", "c@2"]);
        assert_eq!(args.precise.as_deref(), Some("1.2.3"));
        assert!(args.dry_run && !args.recursive && !args.workspace);
        assert!(matches!(
            cli(&["update", "-w", "--recursive"]).command,
            Command::Update(UpdateArgs {
                workspace: true,
                recursive: true,
                ..
            })
        ));
        assert!(matches!(
            err(&["update", "--recursive", "--precise", "1"]),
            CliError::Conflict { .. }
        ));
        assert_eq!(
            err(&["update", "--breaking"]),
            CliError::Unsupported("update --breaking".into())
        );
        let text = help(HelpTopic::Command(Subcommand::Update));
        assert!(
            text.contains("Usage: ship update [OPTIONS] [SPEC]...\n"),
            "{text}"
        );
        assert!(!text.contains("--breaking") && !text.contains("--package"));
    }

    #[test]
    fn bench_clippy_and_fmt_arguments() {
        let Command::Bench(args) =
            cli(&["bench", "--no-run", "--bench", "b", "name", "--", "--exact"]).command
        else {
            panic!("not bench");
        };
        assert!(args.no_run && !args.no_fail_fast);
        assert_eq!(args.name.as_deref(), Some("name"));
        assert_eq!(args.build.targets.bench, ["b"]);
        assert_eq!(args.args, os(&["--exact"]));
        let text = help(HelpTopic::Command(Subcommand::Bench));
        assert!(text.contains("      --no-run "), "{text}");
        assert!(text.contains("Package to run benchmarks for"), "{text}");
        assert!(!text.contains("--doc"), "{text}");

        let Command::Clippy(args) = cli(&[
            "clippy",
            "--all-targets",
            "--no-deps",
            "-p",
            "a",
            "--",
            "-D",
            "warnings",
        ])
        .command
        else {
            panic!("not clippy");
        };
        assert!(args.no_deps && args.build.targets.all_targets);
        assert_eq!(args.build.packages, ["a"]);
        assert_eq!(args.args, os(&["-D", "warnings"]));
        assert_eq!(args.fix, None);
        let Command::Clippy(args) = cli(&["clippy", "--fix", "--allow-dirty"]).command else {
            panic!("not clippy");
        };
        assert_eq!(
            args.fix,
            Some(FixOptions {
                allow_dirty: true,
                ..FixOptions::default()
            })
        );
        let Command::Fix(args) = cli(&[
            "fix",
            "--allow-no-vcs",
            "--allow-staged",
            "--broken-code",
            "--edition",
            "--edition-idioms",
            "--lib",
        ])
        .command
        else {
            panic!("not fix");
        };
        assert!(args.build.targets.lib);
        assert_eq!(
            args.fix,
            FixOptions {
                allow_dirty: false,
                allow_staged: true,
                allow_no_vcs: true,
                broken_code: true,
                edition: true,
                edition_idioms: true,
            }
        );
        let Command::Rustc(args) = cli(&[
            "rustc",
            "--lib",
            "--crate-type",
            "cdylib,rlib",
            "--timings",
            "--",
            "-C",
            "debuginfo=1",
        ])
        .command
        else {
            panic!("not rustc");
        };
        assert!(args.build.targets.lib && args.build.timings);
        assert_eq!(args.crate_types, ["cdylib", "rlib"]);
        assert_eq!(args.args, os(&["-C", "debuginfo=1"]));
        assert_eq!(
            err(&["rustc", "--print", "cfg"]),
            CliError::Unsupported("rustc --print".into())
        );
        let Command::Rustdoc(args) = cli(&["rustdoc", "--open", "--", "--cfg", "x"]).command else {
            panic!("not rustdoc");
        };
        assert!(args.open);
        assert_eq!(args.args, os(&["--cfg", "x"]));
        assert!(matches!(
            err(&["clippy", "extra"]),
            CliError::UnexpectedArgument { .. }
        ));

        let Command::Fmt(args) = cli(&[
            "fmt",
            "--check",
            "-p",
            "a",
            "-p",
            "b",
            "--",
            "--edition",
            "2018",
        ])
        .command
        else {
            panic!("not fmt");
        };
        assert!(args.check && !args.all && !args.version);
        assert_eq!(args.packages, ["a", "b"]);
        assert_eq!(args.args, os(&["--edition", "2018"]));
        assert!(matches!(
            cli(&["fmt", "--all"]).command,
            Command::Fmt(FmtArgs { all: true, .. })
        ));
        // cargo-fmt's `-p a b`.
        for line in [
            &["fmt", "-p", "a", "b", "--check", "--", "c"][..],
            &["fmt", "--package=a", "b", "--check", "--", "c"][..],
            &["fmt", "--check", "-pa", "b", "--", "c"][..],
        ] {
            let Command::Fmt(args) = cli(line).command else {
                panic!("not fmt");
            };
            assert_eq!(args.packages, ["a", "b"], "{line:?}");
            assert!(args.check && args.args == os(&["c"]), "{line:?}");
        }
        assert!(matches!(
            err(&["fmt", "b", "-p", "a"]),
            CliError::UnexpectedArgument { .. }
        ));
        assert_eq!(
            err(&["fmt", "--message-format", "short"]),
            CliError::Unsupported("fmt --message-format".into())
        );
        let text = help(HelpTopic::Command(Subcommand::Fmt));
        assert!(text.contains("      --check "), "{text}");
    }
}
