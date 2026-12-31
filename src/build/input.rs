//! What a build is asked to do: the packages of an already resolved
//! dependency graph and the request made of them.
//!
//! These are plain data, filled by whoever resolved the dependencies and
//! read the command line. Nothing here is looked up by the build: it does
//! not read manifests, lock files, configuration files or the environment.

use crate::manifest::{Edition, Package, Profiles, TargetKind};
use crate::sched;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

/// Names one package of the graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackageId {
    /// `package.name`.
    pub name: String,
    /// The exact version.
    pub version: String,
    /// What tells apart two packages of the same name and version: where
    /// the package comes from, in any spelling that is the same from one
    /// build to the next (`registry+https://...`, `path+/abs/dir`). It is
    /// part of the hash that names the package's build directories.
    pub source: String,
}

impl PackageId {
    /// A package identifier.
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        source: impl Into<String>,
    ) -> PackageId {
        PackageId {
            name: name.into(),
            version: version.into(),
            source: source.into(),
        }
    }
}

impl fmt::Display for PackageId {
    /// `name v1.2.3`, as cargo's status lines have it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} v{}", self.name, self.version)
    }
}

/// Where a package's sources are, which decides how it is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageKind {
    /// A member of the workspace being built: warnings are shown, the
    /// manifest's lints apply, `package."*"` profile overrides do not.
    Member,
    /// A path dependency outside the workspace: local sources that can
    /// change, warnings shown, but not a member.
    Path,
    /// A package from a registry (or any other immutable source): lints are
    /// capped, its sources are taken not to change and are not watched.
    Registry,
}

impl PackageKind {
    /// Whether the sources are local files that can be edited: members and
    /// path dependencies.
    pub fn is_local(self) -> bool {
        self != PackageKind::Registry
    }
}

/// The kind of a dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepKind {
    /// `[dependencies]`.
    Normal,
    /// `[build-dependencies]`: for the build script, built for the host.
    Build,
    /// `[dev-dependencies]`: for tests, examples and benchmarks only.
    Dev,
}

/// One activated dependency of a package.
///
/// Whether the dependency is built for the host or for the target is not
/// given: it follows from the edge. A build dependency and a procedural
/// macro are built for the host, with the host activation of their package;
/// anything else is built for the same side as the package depending on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dep {
    /// The name the dependent's code uses for the crate (`--extern`): the
    /// library's crate name, or the rename of the dependency, with `_` for
    /// `-`.
    pub extern_name: String,
    /// The package depended on. It must have a library target.
    pub package: PackageId,
    /// The table the dependency comes from.
    pub kind: DepKind,
}

/// A package as activated for one side of the build.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activation {
    /// The features that are on.
    pub features: Vec<String>,
    /// The dependencies that are on for this side's platform, optional ones
    /// only when their feature is on.
    pub deps: Vec<Dep>,
}

/// One package of the resolved graph.
#[derive(Debug, Clone)]
pub struct PackageInput {
    /// Its identifier, as [`Dep::package`] and [`Root::package`] name it.
    pub id: PackageId,
    /// Its manifest.
    pub manifest: Package,
    /// Where it comes from.
    pub kind: PackageKind,
    /// The registry it is from as status lines name it (``Compiling foo
    /// v1.0.0 (registry `name`)``), when that is not crates.io.
    pub registry: Option<String>,
    /// The package as built for the target platform (the one of `--target`,
    /// or the host without it). `None` when it is only ever needed on the
    /// host.
    pub target: Option<Activation>,
    /// The package as built for the host: as a build dependency, a
    /// procedural macro or a dependency of either. `None` means the same as
    /// [`PackageInput::target`], which is what feature resolver 1 does.
    pub host: Option<Activation>,
}

/// What to make of a selected target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Compile it: `ship build`.
    Build,
    /// Type-check it and write metadata only: `ship check`.
    Check,
    /// Compile it as a test executable (`--test`, or `--cfg test` for a
    /// target without the harness): `ship test`, `ship bench`.
    Test,
    /// Type-check it as a test: `ship check --tests`.
    CheckTest,
    /// Document it with `rustdoc`: `ship doc`.
    Doc,
    /// Prepare what the documentation tests of a library need: the
    /// library itself and its dependencies, the dev-dependencies included.
    /// Nothing is run by the build: [`crate::build::Artifact::doctest`] is
    /// the `rustdoc --test` to run afterwards.
    Doctest,
}

/// One target a package is asked to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selected {
    /// The kind of target. Not `CustomBuild`: build scripts are built when
    /// something needs them.
    pub kind: TargetKind,
    /// Its name, as in the manifest.
    pub name: String,
    /// What to make of it.
    pub mode: Mode,
    /// Whether the target was named on the command line (`--bin foo`). A
    /// target whose `required-features` are not all on is an error when it
    /// was named and is left out silently when it was not.
    pub explicit: bool,
}

impl Selected {
    /// A target selected by default (not named on the command line).
    pub fn new(kind: TargetKind, name: impl Into<String>, mode: Mode) -> Selected {
        Selected {
            kind,
            name: name.into(),
            mode,
            explicit: false,
        }
    }

    /// The targets of `package` a command builds when none is named, as
    /// cargo chooses them:
    ///
    /// - build and check: the library and the binaries;
    /// - test: every target with `test = true` as a test (by default the
    ///   library, the binaries and the integration tests), and the
    ///   examples that are not tested are built, to see that they still
    ///   compile. The binaries an integration test runs come with it;
    /// - bench: every target with `bench = true` as a test (by default the
    ///   library, the binaries and the benchmarks).
    ///
    /// `required-features` are not looked at here: the plan leaves out the
    /// targets selected by default whose features are off.
    pub fn defaults(package: &Package, intent: Intent) -> Vec<Selected> {
        let mut selected = Vec::new();
        for target in &package.targets {
            let lib_or_bin = matches!(target.kind, TargetKind::Lib | TargetKind::Bin);
            let mode = match (intent, target.kind) {
                (_, TargetKind::CustomBuild) => None,
                (Intent::Build, _) => lib_or_bin.then_some(Mode::Build),
                (Intent::Check, _) => lib_or_bin.then_some(Mode::Check),
                (Intent::Test, _) if target.test => Some(Mode::Test),
                (Intent::Test, TargetKind::Example) => Some(Mode::Build),
                (Intent::Test, _) => None,
                (Intent::Bench, _) => target.bench.then_some(Mode::Test),
            };
            if let Some(mode) = mode {
                selected.push(Selected::new(target.kind, target.name.clone(), mode));
            }
        }
        selected
    }
}

/// What a command is for, when it names no target: see
/// [`Selected::defaults`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// `ship build`.
    Build,
    /// `ship check`.
    Check,
    /// `ship test`.
    Test,
    /// `ship bench`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    Bench,
}

/// The targets of one package to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// The package.
    pub package: PackageId,
    /// Its targets to build.
    pub targets: Vec<Selected>,
}

/// How much the build says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verbosity {
    /// `-q`: errors and warnings only.
    Quiet,
    /// Status lines.
    Normal,
    /// `-v`: also the commands run, what is fresh and why what is not is
    /// built again.
    Verbose,
    /// `-vv`: also the output of build scripts as they run.
    VeryVerbose,
}

/// What `ship doc` asks of the documentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocOptions {
    /// `--no-deps`: only the requested targets are documented, not what
    /// they depend on.
    pub no_deps: bool,
    /// `--document-private-items`.
    pub private_items: bool,
}

/// What the `rustdoc --test` of a documentation test is given beyond what
/// the build decides, each where cargo puts it on the command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctestOptions {
    /// The value of `--color`: `auto`, `always` or `never`.
    pub color: String,
    /// The program that runs the tests, and its first arguments
    /// (`--test-runtool`, `--test-runtool-arg`): the target's `runner`.
    pub runner: Option<(PathBuf, Vec<String>)>,
    /// The arguments of the tests, each given as `--test-args`.
    pub test_args: Vec<std::ffi::OsString>,
}

/// `--message-format json`: the build writes cargo's JSON messages
/// ([`crate::build::message`]) as [`crate::build::Event::Json`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonOptions {
    /// `json-render-diagnostics`: the diagnostics are shown as for people
    /// and left out of the JSON.
    pub render_diagnostics: bool,
    /// `json-diagnostic-rendered-ansi`: the `rendered` text of a
    /// diagnostic keeps the compiler's colours.
    pub ansi: bool,
}

/// The programs a build runs.
#[derive(Debug, Clone)]
pub struct Toolchain {
    /// The compiler, a path or a name to find on `PATH`.
    pub rustc: PathBuf,
    /// The documentation tool: what documents and runs documentation
    /// tests, and what build scripts are given as `RUSTDOC`.
    pub rustdoc: PathBuf,
    /// `RUSTC_WRAPPER` / `build.rustc-wrapper`: a program run in place of
    /// the compiler, with the compiler as its first argument (sccache).
    pub wrapper: Option<PathBuf>,
    /// `RUSTC_WORKSPACE_WRAPPER`: the same for workspace members only,
    /// between the wrapper and the compiler.
    pub workspace_wrapper: Option<PathBuf>,
}

impl Toolchain {
    /// `rustc` and `rustdoc` from `PATH`, no wrapper.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn from_path() -> Toolchain {
        Toolchain {
            rustc: PathBuf::from("rustc"),
            rustdoc: PathBuf::from("rustdoc"),
            wrapper: None,
            workspace_wrapper: None,
        }
    }
}

/// A build to make.
#[derive(Debug, Clone)]
pub struct Request {
    /// Every package that may be needed. Packages nothing leads to are
    /// ignored.
    pub packages: Vec<PackageInput>,
    /// What to build. The packages named here are the "primary" ones
    /// (`CARGO_PRIMARY_PACKAGE`).
    pub roots: Vec<Root>,
    /// The profile: `dev`, `release`, `test`, `bench` or a custom one.
    pub profile: String,
    /// The profiles of the workspace.
    pub profiles: Profiles,
    /// `--target`: the triple (or target specification file) to build for.
    /// `None` builds for the host, and then a package needed both at build
    /// time and at run time is built once when its settings are the same.
    pub target: Option<String>,
    /// The target directory, absolute: where what was asked for ends up
    /// (the binaries and libraries, the documentation).
    pub target_dir: PathBuf,
    /// The build directory, absolute: where the units are built (their
    /// outputs, fingerprints, incremental state, build script output).
    /// The target directory unless `build.build-dir` names another.
    pub build_dir: PathBuf,
    /// The workspace root, absolute: the directory the compiler runs in for
    /// the local packages below it, which is what diagnostics' paths are
    /// relative to.
    pub workspace_root: PathBuf,
    /// Jobs, `--keep-going`, the memory gate: handed to the scheduler.
    pub sched: sched::Options,
    /// How much to say.
    pub verbosity: Verbosity,
    /// Whether diagnostics keep the compiler's colours
    /// ([`crate::rustc::color::use_color`]).
    pub color: bool,
    /// `--message-format short` (or `json-diagnostic-short`): one line
    /// per diagnostic.
    pub short_messages: bool,
    /// `--message-format json`, and how.
    pub json: Option<JsonOptions>,
    /// The extra compiler flags (`RUSTFLAGS`, or the configuration's). As
    /// cargo: for every crate without `--target`, for the target's crates
    /// only with it.
    pub rustflags: Vec<String>,
    /// The extra arguments of `rustdoc` (`RUSTDOCFLAGS`, or the
    /// configuration's), for documenting and for documentation tests.
    pub rustdocflags: Vec<String>,
    /// What [`Mode::Doc`] units are documented with.
    pub doc: DocOptions,
    /// What [`Mode::Doctest`] units are run with.
    pub doctest: DoctestOptions,
    /// The linker for the target's crates (`target.<triple>.linker`,
    /// `CARGO_TARGET_<TRIPLE>_LINKER`); without `--target`, for every crate.
    pub linker: Option<PathBuf>,
    /// With `--target`, the linker for the host's crates (build scripts,
    /// procedural macros): the host triple's `target.<triple>.linker`.
    pub host_linker: Option<PathBuf>,
    /// `CARGO_INCREMENTAL` / `build.incremental`: overrides the profiles'
    /// `incremental` when given. Never on for registry packages.
    pub incremental: Option<bool>,
    /// Arguments for the compiler, or `rustdoc`, of the requested units
    /// alone, after everything else (`ship rustc -- ARGS`, `ship rustdoc
    /// -- ARGS`). As in cargo they are part of what the unit is: what is
    /// built with them is kept apart from what is built without.
    pub extra_args: Vec<std::ffi::OsString>,
    /// Arguments for every compiler run of the packages the roots name
    /// (not their build scripts' runs), by the edition of the target: the
    /// lints of `ship fix --edition`. Part of what those units are, like
    /// [`Request::extra_args`].
    pub primary_args: BTreeMap<Edition, Vec<String>>,
    /// Whether the command is about every library and program of the
    /// packages (it names no target, or `--lib` and `--bins`, or
    /// `--all-targets`): only then can a `[dependencies]` entry be said to
    /// be unused ([`super::unused`]).
    pub exhaustive: bool,
    /// The compiler and its companions.
    pub toolchain: Toolchain,
    /// The value of `CARGO` for the compiler and build scripts. `None` uses
    /// the running executable: `ship` stands in for cargo.
    pub cargo_exe: Option<PathBuf>,
    /// What compilers and build scripts are started with
    /// ([`crate::prio::Priority::build_child`]): the priority, where a
    /// process does not inherit it from `ship`, and on Linux the
    /// `oom_score_adj` they raise themselves to.
    pub priority: crate::prio::Priority,
}
