//! The unit graph: what is compiled or run, with which settings, and what
//! each of those needs first.
//!
//! See the [module documentation](super) for the model. [`Plan::new`] is
//! pure: it reads nothing but its arguments.

use super::hash::StableHasher;
use super::input::{Activation, DepKind, Mode, PackageInput, PackageKind, Request, Selected};
use super::{Error, Result};
use crate::manifest::{
    DebugInfo, Lto, Panic, ProfileQuery, ProfileSettings, Strip, Target, TargetKind,
};
use crate::rustc::target::{CrateType, TargetInfo, target_name};
use crate::rustc::version::Version;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

/// What is known about the compiler: who it is and what the two platforms
/// of the build look like.
#[derive(Debug, Clone)]
pub struct Compiler {
    /// `rustc -vV`.
    pub version: Version,
    /// The host platform, as seen with the flags host crates get.
    pub host: TargetInfo,
    /// The target platform, as seen with the flags target crates get. The
    /// same as `host` without `--target`.
    pub target: TargetInfo,
}

/// Which platform a unit is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Side {
    /// The machine the build runs on: build scripts, procedural macros and
    /// what they depend on.
    Host,
    /// The platform the build is for.
    Target,
}

/// What a unit does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum UnitMode {
    /// A compiler run producing the target's crate types.
    Build,
    /// A compiler run producing metadata only; `test` adds `--test`.
    Check {
        /// Whether the target is checked as a test.
        test: bool,
    },
    /// A compiler run producing a test executable.
    Test,
    /// Running the package's build script.
    RunBuildScript,
    /// A `rustdoc` run writing the target's documentation.
    Doc,
    /// The documentation tests of a library: not run by the build, which
    /// only builds what they need and says how to run them.
    Doctest,
}

impl UnitMode {
    /// Whether the unit is a compiler run with `--test` or `--cfg test`.
    pub fn is_test(self) -> bool {
        matches!(self, UnitMode::Test | UnitMode::Check { test: true })
    }

    /// Whether the unit only type-checks.
    pub fn is_check(self) -> bool {
        matches!(self, UnitMode::Check { .. })
    }

    /// Whether the build starts a process for the unit: all but the
    /// documentation tests, which are run after it.
    pub fn runs(self) -> bool {
        self != UnitMode::Doctest
    }
}

/// How a unit takes part in link-time optimization, which decides what its
/// object files hold. Cargo's rules: see `lto_pass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LtoMode {
    /// The unit links with LTO: `-C lto=thin` or `-C lto=fat`.
    Run(&'static str),
    /// `-C lto=off -C embed-bitcode=no`.
    Off,
    /// Only bitcode is needed, by a dependent that runs LTO:
    /// `-C linker-plugin-lto`.
    OnlyBitcode,
    /// Both object code and bitcode: the compiler's default, no flag.
    ObjectAndBitcode,
    /// Only object code: `-C embed-bitcode=no`.
    OnlyObject,
}

/// Why a unit depends on another.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DepRole {
    /// A library the unit links to, by the name of its `--extern`.
    Extern(String),
    /// The run of the unit's own package's build script: its `OUT_DIR`,
    /// `--cfg`s and link flags.
    OwnScript,
    /// For the run of a build script: the compiled script.
    ScriptExe,
    /// For the run of a build script: the run of the build script of a
    /// dependency with `links`, whose metadata becomes `DEP_*` variables.
    LinkedScript,
    /// For an integration test or benchmark: a binary of the package,
    /// given as `CARGO_BIN_EXE_<name>`.
    Bin,
    /// For a documentation run: the documentation of a library it depends
    /// on, written first so that links to it can be made.
    Doc,
}

/// An edge of the unit graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnitDep {
    /// The unit depended on: an index into [`Plan::units`], always smaller
    /// than the index of the unit that has the edge.
    pub unit: usize,
    /// What it is needed for.
    pub role: DepRole,
}

/// One compiler run, or one run of a build script.
#[derive(Debug, Clone)]
pub struct Unit {
    /// The package: an index into [`Request::packages`].
    pub pkg: usize,
    /// The target: an index into the package's `manifest.targets`. For
    /// [`UnitMode::RunBuildScript`], the build script.
    pub target: usize,
    /// What the unit does.
    pub mode: UnitMode,
    /// The platform it is for. Without `--target` both sides are the host
    /// and a unit needed on both exists once, as [`Side::Target`] if any
    /// target-side unit needs it.
    pub side: Side,
    /// The settings it is compiled with. For a build script's run, only
    /// `name`, `opt_level` and `debug` mean something (`PROFILE`,
    /// `OPT_LEVEL`, `DEBUG`).
    pub profile: ProfileSettings,
    /// The features of the package that are on, sorted.
    pub features: Vec<String>,
    /// What must be built first, in the order `--extern` flags are given.
    pub deps: Vec<UnitDep>,
    /// Whether the request asked for this unit (rather than something that
    /// depends on it).
    pub requested: bool,
    /// Whether its files are also put in the profile directory under their
    /// plain names: requested libraries, binaries and examples, and the
    /// binaries an integration test runs.
    pub uplift: bool,
    /// How it takes part in LTO.
    pub lto: LtoMode,
    /// The hash naming the unit's directory, and its files where they carry
    /// one: 16 hexadecimal digits. See [`Plan`] for what is in it.
    pub hash: String,
    /// The hash given as `-C metadata`: as [`Unit::hash`] but for the extra
    /// compiler flags and the linker, so that symbol names stay the same
    /// when only those change.
    pub metadata: String,
    /// The unit's directory: everything the unit writes is below it.
    pub dir: PathBuf,
    /// The build script runs whose link flags (`-L`, and for the package's
    /// own script `-l`, link arguments, `--cfg`, environment) apply to this
    /// unit: its own package's first, then those of the libraries it links
    /// to, directly or not.
    pub to_link: Vec<usize>,
    /// The library units to give as `-L dependency=`: what the unit's
    /// dependencies depend on, directly or not.
    pub dep_dirs: Vec<usize>,
}

/// The directories of a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The target directory.
    pub root: PathBuf,
    /// `<target-dir>/<profile-dir>`: where host units and, without
    /// `--target`, all units go.
    pub host: PathBuf,
    /// `<target-dir>/<triple>/<profile-dir>` with `--target`; the same as
    /// `host` without.
    pub target: PathBuf,
    /// The build directory (`build.build-dir`): the target directory
    /// unless the configuration names another.
    pub build_root: PathBuf,
    /// `<build-dir>/<profile-dir>`: where the units of the host side are
    /// built.
    pub build_host: PathBuf,
    /// `<build-dir>/<triple>/<profile-dir>` with `--target`; the same as
    /// `build_host` without.
    pub build_target: PathBuf,
}

impl Layout {
    /// The profile directory of a side.
    pub fn base(&self, side: Side) -> &PathBuf {
        match side {
            Side::Host => &self.host,
            Side::Target => &self.target,
        }
    }

    /// Where the documentation of a side's crates is written: `doc` beside
    /// the side's profile directory (`<target-dir>/doc`, or
    /// `<target-dir>/<triple>/doc` for the target's crates of a build with
    /// `--target`).
    pub fn doc(&self, side: Side) -> PathBuf {
        match self.base(side).parent() {
            Some(parent) => parent.join("doc"),
            None => self.root.join("doc"),
        }
    }

    /// The profile directory of a side in the build directory: its unit
    /// directories are in `build` there.
    pub fn build_base(&self, side: Side) -> &PathBuf {
        match side {
            Side::Host => &self.build_host,
            Side::Target => &self.build_target,
        }
    }

    /// `CARGO_TARGET_TMPDIR`: a directory integration tests may write to,
    /// in the build directory as cargo has it.
    pub fn tmp(&self) -> PathBuf {
        self.build_root.join("tmp")
    }
}

/// The units of a build, dependencies first.
///
/// # The unit hash
///
/// [`Unit::hash`] names the unit's directory. It is made of what decides
/// what the compiler produces, short of the sources themselves:
///
/// - the compiler's `-vV` output;
/// - the package's name, version and source; the target's kind, name and
///   crate types; the mode;
/// - the platform: the `--target` triple for a target unit of a build that
///   has one;
/// - every profile setting, the LTO role, the features;
/// - the hashes of the units it depends on, with their roles;
/// - for a workspace member, the workspace wrapper (`ship clippy`'s
///   driver, `RUSTC_WORKSPACE_WRAPPER`): what a wrapper made of a member
///   is kept apart from what the compiler made of it, while the
///   dependencies, which the wrapper does not touch, are shared;
/// - the arguments a command adds for the requested units
///   ([`Request::extra_args`]) or for the packages it names
///   ([`Request::primary_args`]);
/// - the extra compiler flags and the linker that apply to it (these two
///   are left out of [`Unit::metadata`]).
///
/// So the hash changes with the compiler, the profile, the features, the
/// flags and the dependency versions, and two builds that differ in those
/// keep their artifacts side by side. It does not change with the sources,
/// the environment, the location of the target directory or the verbosity:
/// those are the business of the fingerprint ([`super::fingerprint`]),
/// which rebuilds a unit in place.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The units. A unit only depends on units before it.
    pub units: Vec<Unit>,
    /// The units the request asked for.
    pub roots: Vec<usize>,
    /// The packages named by the request's roots.
    pub primary: HashSet<usize>,
    /// The directories.
    pub layout: Layout,
    /// The selected targets left out because their `required-features` are
    /// off: package index and target name.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub skipped: Vec<(usize, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RawKey {
    pkg: usize,
    target: usize,
    mode: UnitMode,
    /// Where the unit is built for.
    side: Side,
    /// Which activation of the package gives its features and
    /// dependencies. Differs from `side` for a build script, compiled for
    /// the host with the features of the package it belongs to.
    act: Side,
    /// Whether the host profile rules apply.
    host_profile: bool,
    /// Whether `panic` is forced to `unwind`, for tests.
    unwind: bool,
}

struct Raw {
    key: RawKey,
    profile: ProfileSettings,
    features: Vec<String>,
    deps: Vec<(usize, DepRole)>,
    requested: bool,
    uplift: bool,
    done: bool,
}

struct Builder<'a> {
    req: &'a Request,
    compiler: &'a Compiler,
    by_id: HashMap<&'a super::PackageId, usize>,
    raw: Vec<Raw>,
    index: HashMap<RawKey, usize>,
}

/// The crate types of a target, as the compiler names them.
pub(super) fn crate_types(target: &Target) -> Vec<CrateType> {
    target
        .crate_types
        .iter()
        .filter_map(|name| CrateType::from_name(name))
        .collect()
}

/// Whether dependents need the unit's object code and not just its
/// metadata: any crate type but `lib` and `rlib`, and tests.
pub(super) fn requires_upstream_objects(target: &Target, mode: UnitMode) -> bool {
    mode == UnitMode::Test
        || crate_types(target)
            .iter()
            .any(|ty| !matches!(ty, CrateType::Lib | CrateType::Rlib))
}

/// Whether the target itself runs on the host: a procedural macro or a
/// build script.
fn target_for_host(target: &Target) -> bool {
    target.proc_macro || target.kind == TargetKind::CustomBuild
}

fn profile_key(profile: &ProfileSettings) -> String {
    // Not the name: `test` is `dev` by another name unless the manifest
    // says otherwise, and what `ship build` compiled, `ship test` uses.
    // Profiles that share a directory (`dev` and `test`, `release` and
    // `bench`) agree on what the name alone decides, a build script's
    // `PROFILE`.
    let mut settings = profile.clone();
    settings.name = String::new();
    format!("{settings:?}")
}

impl<'a> Builder<'a> {
    fn pkg(&self, index: usize) -> &'a PackageInput {
        &self.req.packages[index]
    }

    fn activation(&self, pkg: usize, side: Side) -> Result<&'a Activation> {
        let package = self.pkg(pkg);
        let found = match side {
            Side::Host => package.host.as_ref().or(package.target.as_ref()),
            Side::Target => package.target.as_ref().or(package.host.as_ref()),
        };
        found.ok_or_else(|| {
            Error::new(format!(
                "package `{}` is needed but has no activated features and dependencies",
                package.id
            ))
        })
    }

    /// The profile of a package's crates, before what a single unit
    /// changes in it.
    fn base_profile(&self, pkg: usize, host_profile: bool) -> Result<ProfileSettings> {
        let package = self.pkg(pkg);
        let query = ProfileQuery {
            package_name: &package.id.name,
            package_version: &package.id.version,
            is_member: package.kind == PackageKind::Member,
            for_host: host_profile,
            is_local: package.kind.is_local(),
        };
        let mut profile = self
            .req
            .profiles
            .resolve(&self.req.profile, &query)
            .map_err(Error::new)?;
        if let Some(incremental) = self.req.incremental {
            profile.incremental = incremental && package.kind.is_local();
        }
        // Without debug information there is nothing to keep: cargo strips
        // what the standard library brings.
        if profile.strip_deferred && profile.debug == DebugInfo::None {
            profile.strip = Strip::Debuginfo;
        }
        profile.strip_deferred = false;
        Ok(profile)
    }

    fn profile(&self, key: &RawKey) -> Result<ProfileSettings> {
        let mut profile = self.base_profile(key.pkg, key.host_profile)?;
        if key.unwind {
            profile.panic = Panic::Unwind;
        }
        // Apple platforms keep debug information out of the binary by
        // default, which spares running `dsymutil` on every build.
        let triple = match key.side {
            Side::Host => &self.compiler.host.triple,
            Side::Target => &self.compiler.target.triple,
        };
        if profile.debug != DebugInfo::None
            && profile.split_debuginfo.is_none()
            && triple.contains("-apple-")
        {
            profile.split_debuginfo = Some("unpacked".to_string());
        }
        if key.mode == UnitMode::RunBuildScript {
            // Only what the script is told about the profile.
            let base = self.base_profile(key.pkg, key.host_profile)?;
            profile = ProfileSettings {
                name: base.name,
                release: base.release,
                opt_level: base.opt_level,
                debug: base.debug,
                debug_deferred: base.debug_deferred,
                split_debuginfo: None,
                strip: Strip::None,
                strip_deferred: false,
                debug_assertions: base.debug_assertions,
                overflow_checks: false,
                lto: Lto::ThinLocal,
                panic: Panic::Unwind,
                incremental: false,
                codegen_units: None,
                rpath: false,
            };
        }
        Ok(profile)
    }

    /// The unit for `key`, created with everything it depends on.
    fn unit(&mut self, mut key: RawKey) -> Result<usize> {
        // Forcing `unwind` on what unwinds anyway would make two units of
        // one.
        if key.unwind
            && (key.host_profile
                || key.mode == UnitMode::RunBuildScript
                || self.base_profile(key.pkg, false)?.panic == Panic::Unwind)
        {
            key.unwind = false;
        }
        if let Some(&index) = self.index.get(&key) {
            if !self.raw[index].done {
                let package = self.pkg(key.pkg);
                return Err(Error::new(format!(
                    "cyclic dependency involving package `{}`",
                    package.id
                )));
            }
            return Ok(index);
        }
        let mut features = self.activation(key.pkg, key.act)?.features.clone();
        features.sort();
        features.dedup();
        let index = self.raw.len();
        self.raw.push(Raw {
            key,
            profile: self.profile(&key)?,
            features,
            deps: Vec::new(),
            requested: false,
            uplift: false,
            done: false,
        });
        self.index.insert(key, index);
        let deps = self.deps(&key)?;
        self.raw[index].deps = deps;
        self.raw[index].done = true;
        Ok(index)
    }

    fn lookup(&self, id: &super::PackageId, from: usize) -> Result<usize> {
        self.by_id.get(id).copied().ok_or_else(|| {
            Error::new(format!(
                "package `{}` depends on `{id}`, which is not among the packages of the build",
                self.pkg(from).id
            ))
        })
    }

    fn deps(&mut self, key: &RawKey) -> Result<Vec<(usize, DepRole)>> {
        let package = self.pkg(key.pkg);
        let target = &package.manifest.targets[key.target];
        let activation = self.activation(key.pkg, key.act)?;
        let script = package
            .manifest
            .targets
            .iter()
            .position(|t| t.kind == TargetKind::CustomBuild);
        let mut deps = Vec::new();

        if key.mode == UnitMode::RunBuildScript {
            let exe = self.unit(RawKey {
                mode: UnitMode::Build,
                side: Side::Host,
                host_profile: true,
                unwind: false,
                ..*key
            })?;
            deps.push((exe, DepRole::ScriptExe));
            // The runs of the build scripts of the dependencies that link
            // a native library: their metadata is this script's `DEP_*`.
            for dep in activation.deps.iter().filter(|d| d.kind == DepKind::Normal) {
                let dep_pkg = self.lookup(&dep.package, key.pkg)?;
                let manifest = &self.pkg(dep_pkg).manifest;
                let Some(dep_script) = manifest
                    .targets
                    .iter()
                    .position(|t| t.kind == TargetKind::CustomBuild)
                else {
                    continue;
                };
                if manifest.links.is_none() {
                    continue;
                }
                let proc_macro = manifest.is_proc_macro();
                let side = if proc_macro { Side::Host } else { key.side };
                let run = self.unit(RawKey {
                    pkg: dep_pkg,
                    target: dep_script,
                    mode: UnitMode::RunBuildScript,
                    side,
                    act: side,
                    host_profile: key.host_profile || proc_macro,
                    unwind: false,
                })?;
                deps.push((run, DepRole::LinkedScript));
            }
            return Ok(deps);
        }

        let is_script = target.kind == TargetKind::CustomBuild;
        let doc = key.mode == UnitMode::Doc;
        let with_dev = !is_script
            && (key.mode.is_test()
                || key.mode == UnitMode::Doctest
                || matches!(
                    target.kind,
                    TargetKind::Test | TargetKind::Bench | TargetKind::Example
                ));
        for dep in &activation.deps {
            let wanted = match dep.kind {
                DepKind::Normal => !is_script,
                DepKind::Build => is_script,
                DepKind::Dev => with_dev,
            };
            if !wanted {
                continue;
            }
            let dep_pkg = self.lookup(&dep.package, key.pkg)?;
            let manifest = &self.pkg(dep_pkg).manifest;
            let Some(lib) = manifest.targets.iter().position(Target::is_linkable) else {
                // Cargo ignores a dependency without a library too (and
                // warns when resolving).
                continue;
            };
            let proc_macro = manifest.targets[lib].proc_macro;
            let side = if proc_macro || is_script {
                Side::Host
            } else {
                key.side
            };
            // What a procedural macro links runs in the compiler, like the
            // macro: built for the host with the host's settings, also
            // when the macro itself was asked for and has the profile's.
            let host_profile = key.host_profile || proc_macro || is_script || target.proc_macro;
            // Documenting, like checking, reads metadata only.
            let mode = match key.mode {
                UnitMode::Check { .. } | UnitMode::Doc if !proc_macro => {
                    UnitMode::Check { test: false }
                }
                _ => UnitMode::Build,
            };
            let dep_key = RawKey {
                pkg: dep_pkg,
                target: lib,
                mode,
                side,
                act: side,
                host_profile,
                unwind: key.unwind && !host_profile,
            };
            let unit = self.unit(dep_key)?;
            let role = DepRole::Extern(dep.extern_name.clone());
            if !deps.contains(&(unit, role.clone())) {
                deps.push((unit, role));
            }
            // The documentation of what is depended on, unless `--no-deps`.
            if doc && !self.req.doc.no_deps && manifest.targets[lib].doc {
                let unit = self.unit(RawKey {
                    mode: UnitMode::Doc,
                    ..dep_key
                })?;
                if !deps.contains(&(unit, DepRole::Doc)) {
                    deps.push((unit, DepRole::Doc));
                }
            }
        }
        if is_script {
            return Ok(deps);
        }

        // The package's own library, for everything else in it, and for
        // the documentation tests of the library itself.
        if (target.kind != TargetKind::Lib || key.mode == UnitMode::Doctest)
            && let Some(lib) = package
                .manifest
                .targets
                .iter()
                .position(Target::is_linkable)
        {
            let mode = if key.mode.is_check() || doc {
                UnitMode::Check { test: false }
            } else {
                UnitMode::Build
            };
            let unit = self.unit(RawKey {
                target: lib,
                mode,
                ..*key
            })?;
            let name = package.manifest.targets[lib].crate_name();
            deps.push((unit, DepRole::Extern(name)));
            // Its documentation too, for the links to it.
            if doc && package.manifest.targets[lib].doc {
                let unit = self.unit(RawKey {
                    target: lib,
                    ..*key
                })?;
                deps.push((unit, DepRole::Doc));
            }
        }

        // The binaries an integration test or benchmark may run.
        if key.mode == UnitMode::Test && matches!(target.kind, TargetKind::Test | TargetKind::Bench)
        {
            let features = &activation.features;
            for (index, bin) in package.manifest.targets.iter().enumerate() {
                if bin.kind != TargetKind::Bin
                    || !bin.required_features.iter().all(|f| features.contains(f))
                {
                    continue;
                }
                let unit = self.unit(RawKey {
                    target: index,
                    mode: UnitMode::Build,
                    unwind: false,
                    ..*key
                })?;
                self.raw[unit].uplift = true;
                deps.push((unit, DepRole::Bin));
            }
        }

        if let Some(script) = script {
            let run = self.unit(RawKey {
                target: script,
                mode: UnitMode::RunBuildScript,
                unwind: false,
                ..*key
            })?;
            deps.push((run, DepRole::OwnScript));
        }
        Ok(deps)
    }

    fn root(&mut self, pkg: usize, selected: &Selected) -> Result<Option<usize>> {
        let package = self.pkg(pkg);
        if selected.kind == TargetKind::CustomBuild {
            return Err(Error::new(format!(
                "the build script of `{}` cannot be selected as a target",
                package.id
            )));
        }
        let Some(target) = package
            .manifest
            .targets
            .iter()
            .position(|t| t.kind == selected.kind && t.name == selected.name)
        else {
            return Err(Error::new(format!(
                "package `{}` has no {:?} target named `{}`",
                package.id, selected.kind, selected.name
            )));
        };
        let manifest_target = &package.manifest.targets[target];
        let side = if manifest_target.proc_macro {
            Side::Host
        } else {
            Side::Target
        };
        let features = &self.activation(pkg, side)?.features;
        let missing: Vec<&str> = manifest_target
            .required_features
            .iter()
            .filter(|f| !features.contains(f))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            if selected.explicit {
                return Err(Error::new(format!(
                    "target `{}` in package `{}` requires the features: `{}`\n\
                     Consider enabling them by passing, e.g., `--features=\"{}\"`",
                    selected.name,
                    package.id.name,
                    missing.join("`, `"),
                    missing.join(" ")
                )));
            }
            return Ok(None);
        }
        let mode = match selected.mode {
            Mode::Build => UnitMode::Build,
            Mode::Check => UnitMode::Check { test: false },
            Mode::Test => UnitMode::Test,
            Mode::CheckTest => UnitMode::Check { test: true },
            Mode::Doc => UnitMode::Doc,
            Mode::Doctest => UnitMode::Doctest,
        };
        let index = self.unit(RawKey {
            pkg,
            target,
            mode,
            side,
            act: side,
            host_profile: false,
            unwind: mode.is_test() || mode == UnitMode::Doctest,
        })?;
        let raw = &mut self.raw[index];
        raw.requested = true;
        if mode == UnitMode::Build
            && matches!(
                selected.kind,
                TargetKind::Lib | TargetKind::Bin | TargetKind::Example
            )
        {
            raw.uplift = true;
        }
        Ok(Some(index))
    }
}

impl Plan {
    /// Plans the build `req` asks for, for the compiler `compiler`.
    pub fn new(req: &Request, compiler: &Compiler) -> Result<Plan> {
        let mut by_id = HashMap::new();
        for (index, package) in req.packages.iter().enumerate() {
            if by_id.insert(&package.id, index).is_some() {
                return Err(Error::new(format!(
                    "package `{}` ({}) is given twice",
                    package.id, package.id.source
                )));
            }
        }
        let mut builder = Builder {
            req,
            compiler,
            by_id,
            raw: Vec::new(),
            index: HashMap::new(),
        };
        let mut raw_roots = Vec::new();
        let mut primary = HashSet::new();
        let mut skipped = Vec::new();
        for root in &req.roots {
            let Some(&pkg) = builder.by_id.get(&root.package) else {
                return Err(Error::new(format!(
                    "package `{}` is to be built but is not among the packages of the build",
                    root.package
                )));
            };
            primary.insert(pkg);
            for selected in &root.targets {
                match builder.root(pkg, selected)? {
                    Some(unit) => raw_roots.push(unit),
                    None => skipped.push((pkg, selected.name.clone())),
                }
            }
        }
        let mut raw = builder.raw;
        // What the manifest reader could not honour must not be built as
        // if it were not there.
        for unit in &raw {
            if let Some(unsupported) = req.packages[unit.key.pkg].manifest.unsupported.first() {
                return Err(Error::new(unsupported));
            }
        }

        // A host unit's debug information, when no profile said: cargo
        // keeps it if that makes the unit the same as one built for the
        // target, and drops it otherwise. With `--target` nothing can be
        // shared and cargo leaves the profile's value: so does this.
        if req.target.is_none() {
            let twin = |unit: &Raw| {
                let mut profile = unit.profile.clone();
                profile.debug_deferred = false;
                (
                    unit.key.pkg,
                    unit.key.target,
                    unit.key.mode,
                    unit.features.clone(),
                    profile_key(&profile),
                )
            };
            let explicit: HashSet<_> = raw
                .iter()
                .filter(|unit| !unit.profile.debug_deferred)
                .map(twin)
                .collect();
            for unit in &mut raw {
                if unit.profile.debug_deferred && !explicit.contains(&twin(unit)) {
                    unit.profile.debug = DebugInfo::None;
                }
            }
        }
        for unit in &mut raw {
            unit.profile.debug_deferred = false;
        }

        let profile_dir = req.profiles.dir_name(&req.profile);
        let host = req.target_dir.join(profile_dir);
        let build_host = req.build_dir.join(profile_dir);
        let layout = Layout {
            root: req.target_dir.clone(),
            target: match &req.target {
                Some(triple) => req.target_dir.join(target_name(triple)).join(profile_dir),
                None => host.clone(),
            },
            host,
            build_root: req.build_dir.clone(),
            build_target: match &req.target {
                Some(triple) => req.build_dir.join(target_name(triple)).join(profile_dir),
                None => build_host.clone(),
            },
            build_host,
        };

        // Units that came out the same are one unit. Dependencies first,
        // so that "the same" includes what they depend on.
        let mut order = Vec::new();
        let mut seen = vec![false; raw.len()];
        fn visit(at: usize, raw: &[Raw], seen: &mut [bool], order: &mut Vec<usize>) {
            if std::mem::replace(&mut seen[at], true) {
                return;
            }
            for (dep, _) in &raw[at].deps {
                visit(*dep, raw, seen, order);
            }
            order.push(at);
        }
        for &root in &raw_roots {
            visit(root, &raw, &mut seen, &mut order);
        }
        type FinalKey = (
            usize,
            usize,
            UnitMode,
            Option<Side>,
            String,
            Vec<String>,
            Vec<UnitDep>,
        );
        let mut merged: HashMap<FinalKey, usize> = HashMap::new();
        let mut final_of = vec![usize::MAX; raw.len()];
        let mut units: Vec<Unit> = Vec::new();
        for &at in &order {
            let unit = &raw[at];
            let mut deps: Vec<UnitDep> = unit
                .deps
                .iter()
                .map(|(dep, role)| UnitDep {
                    unit: final_of[*dep],
                    role: role.clone(),
                })
                .collect();
            // Cargo's order: by package, the library before the rest.
            deps.sort_by_key(|dep| {
                let of = &units[dep.unit];
                let package = &req.packages[of.pkg];
                (package.id.clone(), of.target, of.mode, dep.unit)
            });
            deps.dedup();
            let key: FinalKey = (
                unit.key.pkg,
                unit.key.target,
                unit.key.mode,
                req.target.as_ref().map(|_| unit.key.side),
                profile_key(&unit.profile),
                unit.features.clone(),
                deps.clone(),
            );
            let index = *merged.entry(key).or_insert_with(|| {
                units.push(Unit {
                    pkg: unit.key.pkg,
                    target: unit.key.target,
                    mode: unit.key.mode,
                    side: unit.key.side,
                    profile: unit.profile.clone(),
                    features: unit.features.clone(),
                    deps,
                    requested: false,
                    uplift: false,
                    lto: LtoMode::OnlyObject,
                    hash: String::new(),
                    metadata: String::new(),
                    dir: PathBuf::new(),
                    to_link: Vec::new(),
                    dep_dirs: Vec::new(),
                });
                units.len() - 1
            });
            final_of[at] = index;
            let merged_unit = &mut units[index];
            merged_unit.requested |= unit.requested;
            merged_unit.uplift |= unit.uplift;
            if unit.key.side == Side::Target {
                merged_unit.side = Side::Target;
            }
        }
        let mut roots: Vec<usize> = raw_roots.iter().map(|&root| final_of[root]).collect();
        roots.sort_unstable();
        roots.dedup();

        let mut plan = Plan {
            units,
            roots,
            primary,
            layout,
            skipped,
        };
        plan.lto_pass(req);
        plan.link_pass(req);
        plan.hash_pass(req, compiler);
        Ok(plan)
    }

    /// Cargo's LTO rules: what each unit's object files must hold for the
    /// units that link them.
    fn lto_pass(&mut self, req: &Request) {
        fn needs_object(types: &[CrateType]) -> bool {
            types
                .iter()
                .any(|ty| !matches!(ty, CrateType::Lib | CrateType::Rlib))
        }
        fn can_lto(ty: &CrateType) -> bool {
            matches!(
                ty,
                CrateType::Bin | CrateType::Staticlib | CrateType::Cdylib
            )
        }
        fn when_needs_object(types: &[CrateType]) -> LtoMode {
            if types.iter().any(can_lto) {
                LtoMode::ObjectAndBitcode
            } else {
                LtoMode::OnlyObject
            }
        }
        fn calculate(
            at: usize,
            parent: LtoMode,
            units: &[Unit],
            req: &Request,
            map: &mut [Option<LtoMode>],
        ) {
            let unit = &units[at];
            let target = &req.packages[unit.pkg].manifest.targets[unit.target];
            // Documentation tests are executables too.
            let types = if matches!(unit.mode, UnitMode::Test | UnitMode::Doctest) {
                vec![CrateType::Bin]
            } else {
                crate_types(target)
            };
            let lto = if target_for_host(target) {
                LtoMode::OnlyObject
            } else if types.iter().all(can_lto) {
                match unit.profile.lto {
                    Lto::Thin => LtoMode::Run("thin"),
                    Lto::Fat => LtoMode::Run("fat"),
                    Lto::Off => LtoMode::Off,
                    Lto::ThinLocal => LtoMode::OnlyObject,
                }
            } else {
                match (parent, needs_object(&types)) {
                    (LtoMode::Run(_), false) => LtoMode::OnlyBitcode,
                    (LtoMode::Run(_), true) | (LtoMode::OnlyBitcode, true) => {
                        when_needs_object(&types)
                    }
                    (LtoMode::Off, _) => LtoMode::OnlyObject,
                    (LtoMode::OnlyBitcode, false) => LtoMode::OnlyBitcode,
                    (LtoMode::ObjectAndBitcode, _) => LtoMode::ObjectAndBitcode,
                    (LtoMode::OnlyObject, _) => LtoMode::OnlyObject,
                }
            };
            let result = match (lto, map[at]) {
                (_, None) => lto,
                (LtoMode::OnlyBitcode, Some(LtoMode::OnlyBitcode)) => LtoMode::OnlyBitcode,
                (LtoMode::OnlyObject, Some(LtoMode::OnlyObject)) => LtoMode::OnlyObject,
                (run @ LtoMode::Run(_), _) | (_, Some(run @ LtoMode::Run(_))) => run,
                (LtoMode::Off, _) | (_, Some(LtoMode::Off)) => LtoMode::Off,
                _ => LtoMode::ObjectAndBitcode,
            };
            if map[at] == Some(result) {
                return;
            }
            map[at] = Some(result);
            for dep in &unit.deps {
                calculate(dep.unit, lto, units, req, map);
            }
        }
        let mut map = vec![None; self.units.len()];
        for &root in &self.roots {
            let unit = &self.units[root];
            let target = &req.packages[unit.pkg].manifest.targets[unit.target];
            let types = crate_types(target);
            let start = match unit.profile.lto {
                Lto::ThinLocal => LtoMode::OnlyObject,
                Lto::Off => LtoMode::Off,
                Lto::Thin | Lto::Fat => {
                    if target_for_host(target) {
                        LtoMode::OnlyObject
                    } else if needs_object(&types) {
                        when_needs_object(&types)
                    } else {
                        LtoMode::OnlyBitcode
                    }
                }
            };
            calculate(root, start, &self.units, req, &mut map);
        }
        for (unit, lto) in self.units.iter_mut().zip(map) {
            unit.lto = lto.unwrap_or(LtoMode::OnlyObject);
        }
    }

    /// What each unit is given of the others: build script outputs and
    /// `-L dependency=` directories.
    fn link_pass(&mut self, req: &Request) {
        for at in 0..self.units.len() {
            let unit = &self.units[at];
            if unit.mode == UnitMode::RunBuildScript {
                continue;
            }
            let mut to_link = Vec::new();
            let mut dirs = BTreeSet::new();
            let add = |run: usize, to_link: &mut Vec<usize>| {
                if !to_link.contains(&run) {
                    to_link.push(run);
                }
            };
            for dep in &unit.deps {
                if dep.role == DepRole::OwnScript {
                    add(dep.unit, &mut to_link);
                }
            }
            for dep in &unit.deps {
                let of = &self.units[dep.unit];
                let target = &req.packages[of.pkg].manifest.targets[of.target];
                match dep.role {
                    DepRole::Extern(_) => {
                        if !target.proc_macro {
                            for &run in &of.to_link {
                                add(run, &mut to_link);
                            }
                            // What a library was compiled against must be
                            // found again by whoever uses it. A procedural
                            // macro has its dependencies linked in.
                            for sub in &of.deps {
                                if matches!(sub.role, DepRole::Extern(_)) {
                                    dirs.insert(sub.unit);
                                }
                            }
                            dirs.extend(of.dep_dirs.iter().copied());
                        }
                    }
                    DepRole::Bin => {
                        for sub in &of.deps {
                            if matches!(sub.role, DepRole::Extern(_)) {
                                dirs.insert(sub.unit);
                            }
                        }
                        dirs.extend(of.dep_dirs.iter().copied());
                    }
                    _ => {}
                }
            }
            let unit = &mut self.units[at];
            unit.to_link = to_link;
            unit.dep_dirs = dirs.into_iter().collect();
        }
    }

    fn hash_pass(&mut self, req: &Request, compiler: &Compiler) {
        for at in 0..self.units.len() {
            let unit = &self.units[at];
            let package = &req.packages[unit.pkg];
            let target = &package.manifest.targets[unit.target];
            let mut h = StableHasher::new();
            h.str("ship-unit-1")
                .str(&compiler.version.verbose)
                .str(&package.id.name)
                .str(&package.id.version)
                .str(&package.id.source)
                .str(&format!("{:?}", target.kind))
                .str(&target.name)
                .strs(&target.crate_types)
                .bool(target.harness)
                .str(target.edition.as_str())
                .str(&format!("{:?}", unit.mode))
                .str(&format!("{:?}", unit.lto))
                .str(&profile_key(&unit.profile))
                .strs(&unit.features);
            match (&req.target, unit.side) {
                (Some(triple), Side::Target) => h.str("target").str(triple),
                _ => h.str("host"),
            };
            h.u64(unit.deps.len() as u64);
            for dep in &unit.deps {
                h.str(&format!("{:?}", dep.role));
            }
            if package.kind == PackageKind::Member
                && unit.mode != UnitMode::RunBuildScript
                && let Some(wrapper) = &req.toolchain.workspace_wrapper
            {
                h.str("workspace-wrapper").path(wrapper);
            }
            if unit.mode != UnitMode::RunBuildScript {
                if !req.extra_args.is_empty() && self.roots.contains(&at) {
                    h.str("extra-args");
                    for arg in &req.extra_args {
                        h.os(arg);
                    }
                }
                if let Some(args) = req.primary_args.get(&target.edition)
                    && self.primary.contains(&unit.pkg)
                {
                    h.str("primary-args").strs(args);
                }
            }
            let mut meta = h.clone();
            for dep in &unit.deps {
                h.str(&self.units[dep.unit].hash);
                meta.str(&self.units[dep.unit].metadata);
            }
            h.strs(self.rustflags(req, at));
            if let Some(linker) = self.linker(req, at) {
                h.path(linker);
            }
            let hash = h.finish();
            let metadata = meta.finish();
            let dir = self
                .layout
                .build_base(self.placement(req, at))
                .join("build")
                .join(&package.id.name)
                .join(&hash);
            let unit = &mut self.units[at];
            unit.hash = hash;
            unit.metadata = metadata;
            unit.dir = dir;
        }
    }

    /// The side whose directory a unit goes to: with `--target`, its own;
    /// without, there is only one.
    pub fn placement(&self, req: &Request, unit: usize) -> Side {
        match req.target {
            Some(_) => self.units[unit].side,
            None => Side::Host,
        }
    }

    /// The extra compiler flags that apply to a unit: all of them without
    /// `--target`, and with it only for the units built for the target.
    pub fn rustflags<'r>(&self, req: &'r Request, unit: usize) -> &'r [String] {
        match (&req.target, self.units[unit].side) {
            (Some(_), Side::Host) => &[],
            _ => &req.rustflags,
        }
    }

    /// The linker a unit is linked with, if one was given.
    pub fn linker<'r>(&self, req: &'r Request, unit: usize) -> Option<&'r PathBuf> {
        match (&req.target, self.units[unit].side) {
            (Some(_), Side::Host) => req.host_linker.as_ref(),
            _ => req.linker.as_ref(),
        }
    }

    /// How cargo names a unit in its messages: `lib`, `bin "foo"`,
    /// `lib test`, `test "it"`, `build script`.
    pub fn describe(&self, req: &Request, unit: usize) -> String {
        let of = &self.units[unit];
        let target = &req.packages[of.pkg].manifest.targets[of.target];
        let test = if of.mode.is_test() { " test" } else { "" };
        match of.mode {
            UnitMode::Doc => return format!("{} doc", self.describe_target(target)),
            UnitMode::Doctest => return "lib doctest".to_string(),
            _ => {}
        }
        match target.kind {
            TargetKind::Lib => format!("lib{test}"),
            TargetKind::Bin => format!("bin \"{}\"{test}", target.name),
            TargetKind::Example => format!("example \"{}\"{test}", target.name),
            TargetKind::Test => format!("test \"{}\"", target.name),
            TargetKind::Bench => format!("bench \"{}\"", target.name),
            TargetKind::CustomBuild => "build script".to_string(),
        }
    }

    /// A target as [`Plan::describe`] names it when nothing is said of the
    /// mode.
    fn describe_target(&self, target: &Target) -> String {
        match target.kind {
            TargetKind::Lib => "lib".to_string(),
            TargetKind::Bin => format!("bin \"{}\"", target.name),
            TargetKind::Example => format!("example \"{}\"", target.name),
            TargetKind::Test => format!("test \"{}\"", target.name),
            TargetKind::Bench => format!("bench \"{}\"", target.name),
            TargetKind::CustomBuild => "build script".to_string(),
        }
    }

    /// A unit as cargo's progress bar names it: the package, and what of it
    /// when that is not the library: `foo`, `foo(build.rs)`, `foo(build)`,
    /// `foo(bin)`, `foo(test)`.
    pub fn short_name(&self, req: &Request, unit: usize) -> String {
        let of = &self.units[unit];
        let package = &req.packages[of.pkg];
        let target = &package.manifest.targets[of.target];
        let what = match (target.kind, of.mode) {
            (TargetKind::CustomBuild, UnitMode::RunBuildScript) => "(build)",
            (TargetKind::CustomBuild, _) => "(build.rs)",
            (_, mode) if mode.is_test() => "(test)",
            (_, UnitMode::Doc) => "(doc)",
            (_, UnitMode::Doctest) => "(doctest)",
            (TargetKind::Lib, _) => "",
            (TargetKind::Bin, _) => "(bin)",
            (TargetKind::Example, _) => "(example)",
            (TargetKind::Test, _) => "(test)",
            (TargetKind::Bench, _) => "(bench)",
        };
        format!("{}{what}", package.id.name)
    }

    /// The package of a unit as status lines show it: `foo v1.0.0 (/dir)`
    /// for local packages, `foo v1.0.0` for the others.
    pub fn package_label(&self, req: &Request, unit: usize) -> String {
        package_label(&req.packages[self.units[unit].pkg])
    }
}

/// A package as status lines show it: with its directory when it is
/// local, and with its repository and the start of its commit
/// (`foo v1.0.0 (https://host/repo?tag=v1#01234567)`) when it comes from
/// git, with the name of its registry (``foo v1.0.0 (registry `alt`)``)
/// when that is not crates.io, as cargo has them.
pub(super) fn package_label(package: &PackageInput) -> String {
    if package.kind.is_local() {
        return format!("{} ({})", package.id, package.manifest.dir.display());
    }
    match package.id.source.strip_prefix("git+") {
        Some(git) => {
            let (place, commit) = git.split_once('#').unwrap_or((git, ""));
            let short: String = commit.chars().take(8).collect();
            format!("{} ({place}#{short})", package.id)
        }
        None => match &package.registry {
            Some(registry) => format!("{} (registry `{registry}`)", package.id),
            None => package.id.to_string(),
        },
    }
}
