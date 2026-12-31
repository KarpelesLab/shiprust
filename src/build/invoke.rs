//! The processes of a build: the compiler's command line and environment
//! for a unit, and the environment a build script runs in.
//!
//! The command lines are cargo's, argument for argument and in its order,
//! as `cargo build -v` of cargo 1.101 shows them; the
//! [module documentation](super) lists where they differ on purpose.

use super::input::{PackageInput, PackageKind, Request};
use super::script::{BuildOutput, envify};
use super::unit::{
    Compiler, DepRole, LtoMode, Plan, Side, Unit, UnitMode, crate_types, requires_upstream_objects,
};
use super::{Error, Result, unused};
use crate::manifest::{Panic, Strip, Target, TargetKind};
use crate::rustc::color::compiler_args;
use crate::rustc::flags::encode_flags;
use crate::rustc::target::{CrateType, FileKind, TargetInfo, dep_info_name, rmeta_name};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// A process to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// The program.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// The variables set for it, on top of the environment of `ship`.
    pub env: Vec<(String, OsString)>,
    /// The variables of `ship`'s environment it must not see.
    pub env_remove: Vec<&'static str>,
    /// The directory it runs in.
    pub cwd: PathBuf,
}

impl Invocation {
    /// The command, ready to be given its pipes and started.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args).current_dir(&self.cwd);
        for name in &self.env_remove {
            cmd.env_remove(name);
        }
        for (name, value) in &self.env {
            cmd.env(name, value);
        }
        cmd
    }

    /// The arguments as text, for tests and messages.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn args_lossy(&self) -> Vec<String> {
        self.args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// The value the invocation sets `name` to.
    pub fn env_value(&self, name: &str) -> Option<&OsStr> {
        self.env
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_os_str())
    }

    /// The command as a shell would take it, for `-v`; `with_env` puts the
    /// variables in front, for `-vv`.
    pub fn display(&self, with_env: bool) -> String {
        let mut out = String::new();
        if with_env {
            for (name, value) in &self.env {
                out.push_str(name);
                out.push('=');
                out.push_str(&shell_quote(&value.to_string_lossy()));
                out.push(' ');
            }
        }
        out.push_str(&shell_quote(&self.program.to_string_lossy()));
        for arg in &self.args {
            out.push(' ');
            out.push_str(&shell_quote(&arg.to_string_lossy()));
        }
        out
    }
}

/// `text` as one word of a shell command line.
fn shell_quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || "_-./=:,+@%^".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// A file a compiler run leaves in the unit's `out` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Where it is.
    pub path: PathBuf,
    /// What it is for.
    pub kind: FileKind,
    /// Whether the unit is not built without it. Debug information and
    /// what a linker writes beside its output may or may not be there.
    pub required: bool,
    /// The name it has in the profile directory when the unit is uplifted;
    /// `None` for what is not copied there.
    pub uplift: Option<String>,
}

/// The name of the variable holding the dynamic library search path on the
/// host.
pub fn dylib_path_var(host: &str) -> &'static str {
    if host.contains("-windows") {
        "PATH"
    } else if host.contains("-apple-") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    }
}

/// Gives the script output of a build script run unit, once it has run.
pub type ScriptOutputs<'a> = &'a dyn Fn(usize) -> Option<Arc<BuildOutput>>;

/// Makes the [`Invocation`]s of a plan.
#[derive(Debug, Clone)]
pub struct Invoker<'a> {
    /// The request.
    pub req: &'a Request,
    /// Its plan.
    pub plan: &'a Plan,
    /// The compiler.
    pub compiler: &'a Compiler,
    /// The value of `CARGO`.
    pub cargo: PathBuf,
    /// The compiler's path, as build scripts are given it in `RUSTC`.
    pub rustc: PathBuf,
    /// The dynamic library search path `ship` was started with.
    pub inherited_dylib_path: Option<OsString>,
}

impl<'a> Invoker<'a> {
    /// An invoker that reads `CARGO`'s value and the library search path
    /// from this process.
    pub fn new(req: &'a Request, plan: &'a Plan, compiler: &'a Compiler) -> Invoker<'a> {
        let cargo = req
            .cargo_exe
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_else(|| PathBuf::from("ship"));
        let rustc = crate::rustc::resolve_program(&req.toolchain.rustc)
            .unwrap_or_else(|| req.toolchain.rustc.clone());
        Invoker {
            req,
            plan,
            compiler,
            cargo,
            rustc,
            inherited_dylib_path: std::env::var_os(dylib_path_var(&compiler.version.host)),
        }
    }

    fn package(&self, unit: &Unit) -> &'a PackageInput {
        &self.req.packages[unit.pkg]
    }

    fn target(&self, unit: &Unit) -> &'a Target {
        &self.package(unit).manifest.targets[unit.target]
    }

    fn info(&self, unit: usize) -> &'a TargetInfo {
        match self.plan.placement(self.req, unit) {
            Side::Host => &self.compiler.host,
            Side::Target => &self.compiler.target,
        }
    }

    /// The `out` directory of a unit: the compiler's `--out-dir`, or a
    /// build script's `OUT_DIR`.
    pub fn out_dir(&self, unit: usize) -> PathBuf {
        self.plan.units[unit].dir.join("out")
    }

    /// Whether the unit's files carry its hash in their names. Executables
    /// and the libraries other languages link to keep their plain name:
    /// the directory already tells the builds apart.
    fn extra_filename(&self, unit: &Unit) -> String {
        let plain = unit.mode == UnitMode::Build
            && crate_types(self.target(unit))
                .iter()
                .any(|ty| !matches!(ty, CrateType::Lib | CrateType::Rlib | CrateType::ProcMacro));
        if plain {
            String::new()
        } else {
            format!("-{}", unit.hash)
        }
    }

    /// The files the compiler writes for a unit, the dep-info file aside.
    pub fn outputs(&self, unit: usize) -> Result<Vec<Output>> {
        let of = &self.plan.units[unit];
        let target = self.target(of);
        let info = self.info(unit);
        let out_dir = self.out_dir(unit);
        let crate_name = target.crate_name();
        let extra = self.extra_filename(of);
        let mut files: Vec<Output> = Vec::new();
        let unsupported = |ty: CrateType| {
            Error::new(format!(
                "cannot produce {} for `{}` as the target `{}` does not support these crate types",
                ty.as_str(),
                self.package(of).id,
                info.triple
            ))
        };
        match of.mode {
            UnitMode::RunBuildScript | UnitMode::Doctest => {}
            UnitMode::Doc => files.push(Output {
                path: self.doc_dir(unit).join(&crate_name).join("index.html"),
                kind: FileKind::Primary,
                required: true,
                uplift: None,
            }),
            UnitMode::Check { .. } => files.push(Output {
                path: out_dir.join(rmeta_name(&crate_name, &extra)),
                kind: FileKind::Metadata,
                required: true,
                uplift: None,
            }),
            UnitMode::Test | UnitMode::Build => {
                let types = if of.mode == UnitMode::Test {
                    vec![CrateType::Bin]
                } else {
                    crate_types(target)
                };
                let with_rmeta = !requires_upstream_objects(target, of.mode);
                // Executables are known by the target's name, hyphens
                // included; libraries by the crate's.
                let plain_stem = if target.kind == TargetKind::Lib {
                    crate_name.clone()
                } else {
                    target.name.clone()
                };
                for ty in types {
                    let built = info
                        .outputs(ty, &crate_name, &extra)
                        .ok_or_else(|| unsupported(ty))?;
                    let plain = info
                        .outputs(ty, &plain_stem, "")
                        .ok_or_else(|| unsupported(ty))?;
                    let debug_plain = info.debug_file_name(ty, &crate_name, "");
                    for (file, plain) in built.into_iter().zip(plain) {
                        let path = out_dir.join(&file.name);
                        if files.iter().any(|f| f.path == path) {
                            continue;
                        }
                        let (required, uplift) = match file.kind {
                            FileKind::Primary => (true, Some(plain.name)),
                            FileKind::Metadata => (with_rmeta, None),
                            FileKind::DebugInfo => (false, debug_plain.clone()),
                            _ => (false, Some(plain.name)),
                        };
                        if file.kind == FileKind::Metadata && !with_rmeta {
                            continue;
                        }
                        files.push(Output {
                            path,
                            kind: file.kind,
                            required,
                            uplift,
                        });
                    }
                }
            }
        }
        Ok(files)
    }

    /// Where the documentation of a unit's crate goes: each crate has a
    /// directory of its name in it.
    pub fn doc_dir(&self, unit: usize) -> PathBuf {
        self.plan.layout.doc(self.plan.placement(self.req, unit))
    }

    /// The dep-info file the compiler writes for a unit.
    pub fn dep_info(&self, unit: usize) -> PathBuf {
        let of = &self.plan.units[unit];
        let name = dep_info_name(&self.target(of).crate_name(), &self.extra_filename(of));
        self.out_dir(unit).join(name)
    }

    /// The executable of a unit that makes one: a binary, an example, a
    /// test, a build script.
    pub fn executable(&self, unit: usize) -> Result<Option<PathBuf>> {
        let of = &self.plan.units[unit];
        let is_exe = match of.mode {
            UnitMode::Test => true,
            UnitMode::Build => crate_types(self.target(of)) == [CrateType::Bin],
            _ => false,
        };
        if !is_exe {
            return Ok(None);
        }
        Ok(self
            .outputs(unit)?
            .into_iter()
            .find(|f| f.kind == FileKind::Primary)
            .map(|f| f.path))
    }

    /// Where the files of an uplifted unit are copied to: the profile
    /// directory, or its `examples` directory.
    pub fn uplift_dir(&self, unit: usize) -> PathBuf {
        let of = &self.plan.units[unit];
        let base = self.plan.layout.base(self.plan.placement(self.req, unit));
        if self.target(of).kind == TargetKind::Example {
            base.join("examples")
        } else {
            base.clone()
        }
    }

    /// Whether the unit is a library whose metadata is written, and
    /// announced by the compiler, before its code is generated, and is all
    /// that some dependents need: an `rlib` built as such. Not a
    /// procedural macro or a dynamic library, which are loaded or linked
    /// whole, and not a check, which makes nothing else.
    pub fn pipelines(&self, unit: usize) -> bool {
        let of = &self.plan.units[unit];
        of.mode == UnitMode::Build && !requires_upstream_objects(self.target(of), of.mode)
    }

    /// Whether the unit `parent` needs nothing of the code of its
    /// dependency `dep`, only the metadata, and so may be compiled while
    /// `dep` is: both are libraries that [pipeline](Invoker::pipelines).
    /// This is cargo's `only_requires_rmeta`. Anything that links (a
    /// binary, a test, a procedural macro, a build script, a dynamic
    /// library) needs its dependencies whole.
    pub fn only_needs_metadata(&self, parent: usize, dep: usize) -> bool {
        self.pipelines(parent) && self.pipelines(dep)
    }

    /// Whether the unit links, and so needs the code of every library
    /// below it, not just of the ones it names.
    pub fn links(&self, unit: usize) -> bool {
        let of = &self.plan.units[unit];
        of.mode != UnitMode::RunBuildScript && requires_upstream_objects(self.target(of), of.mode)
    }

    /// The files given to a dependent as `--extern`: the metadata when that
    /// is all the dependent needs, the libraries otherwise.
    fn extern_files(&self, parent: usize, dep: usize) -> Result<Vec<PathBuf>> {
        let of = &self.plan.units[dep];
        let target = self.target(of);
        let outputs = self.outputs(dep)?;
        let rmeta_only = of.mode.is_check() || self.only_needs_metadata(parent, dep);
        if rmeta_only {
            return Ok(outputs
                .into_iter()
                .filter(|f| f.kind == FileKind::Metadata)
                .map(|f| f.path)
                .collect());
        }
        let info = self.info(dep);
        let crate_name = target.crate_name();
        let extra = self.extra_filename(of);
        let mut files = Vec::new();
        for ty in crate_types(target) {
            if !ty.is_rust_lib() {
                continue;
            }
            if let Some(name) = info.file_name(ty, &crate_name, &extra) {
                let path = self.out_dir(dep).join(name);
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }
        Ok(files)
    }

    /// The source file as given to the compiler and the directory the
    /// compiler runs in: relative to the workspace root for the local
    /// packages below it, so that diagnostics show short paths; the full
    /// path, from the package's directory, for the others.
    fn path_args(&self, package: &PackageInput, target: &Target) -> (PathBuf, PathBuf) {
        if package.kind.is_local()
            && let Ok(relative) = target.path.strip_prefix(&self.req.workspace_root)
        {
            return (relative.to_path_buf(), self.req.workspace_root.clone());
        }
        (target.path.clone(), package.manifest.dir.clone())
    }

    fn script_output(&self, run: usize, outputs: ScriptOutputs<'_>) -> Result<Arc<BuildOutput>> {
        outputs(run).ok_or_else(|| {
            Error::new(format!(
                "the output of the build script of `{}` is not known",
                self.package(&self.plan.units[run]).id
            ))
        })
    }

    /// The directories to put on the dynamic library search path, in front
    /// of what was inherited.
    fn dylib_path(&self, first: Vec<PathBuf>) -> OsString {
        let mut dirs = first;
        if let Some(inherited) = &self.inherited_dylib_path {
            dirs.extend(std::env::split_paths(inherited));
        } else if dylib_path_var(&self.compiler.version.host) == "DYLD_FALLBACK_LIBRARY_PATH" {
            // What the system uses when the variable is not set, which
            // setting it would otherwise take away.
            if let Some(home) = std::env::var_os("HOME") {
                dirs.push(PathBuf::from(home).join("lib"));
            }
            dirs.push(PathBuf::from("/usr/local/lib"));
            dirs.push(PathBuf::from("/usr/lib"));
        }
        let mut unique: Vec<PathBuf> = Vec::new();
        for dir in dirs {
            if !unique.contains(&dir) {
                unique.push(dir);
            }
        }
        std::env::join_paths(unique).unwrap_or_default()
    }

    /// The `CARGO_PKG_*` and manifest variables, the same for the compiler
    /// and the build script.
    fn package_env(&self, package: &PackageInput, env: &mut Vec<(String, OsString)>) {
        let manifest = &package.manifest;
        let version = &manifest.version;
        let (core, _build) = version.split_once('+').unwrap_or((version, ""));
        let (numbers, pre) = core.split_once('-').unwrap_or((core, ""));
        let mut parts = numbers.split('.');
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        env.push(("CARGO".to_string(), self.cargo.clone().into()));
        env.push((
            "CARGO_MANIFEST_DIR".to_string(),
            manifest.dir.clone().into(),
        ));
        env.push((
            "CARGO_MANIFEST_PATH".to_string(),
            manifest.manifest_path.clone().into(),
        ));
        let mut set = |name: &str, value: &str| env.push((name.to_string(), value.into()));
        set("CARGO_PKG_AUTHORS", &manifest.authors.join(":"));
        set("CARGO_PKG_DESCRIPTION", &text(&manifest.description));
        set("CARGO_PKG_HOMEPAGE", &text(&manifest.homepage));
        set("CARGO_PKG_LICENSE", &text(&manifest.license));
        set("CARGO_PKG_LICENSE_FILE", &text(&manifest.license_file));
        set("CARGO_PKG_NAME", &manifest.name);
        set("CARGO_PKG_README", &text(&manifest.readme));
        set("CARGO_PKG_REPOSITORY", &text(&manifest.repository));
        set("CARGO_PKG_RUST_VERSION", &text(&manifest.rust_version));
        set("CARGO_PKG_VERSION", version);
        set("CARGO_PKG_VERSION_MAJOR", parts.next().unwrap_or(""));
        set("CARGO_PKG_VERSION_MINOR", parts.next().unwrap_or(""));
        set("CARGO_PKG_VERSION_PATCH", parts.next().unwrap_or(""));
        set("CARGO_PKG_VERSION_PRE", pre);
    }

    /// The variables a program built by `unit` is run with, by `ship run`
    /// and `ship test`, as cargo sets them: those of the package, `OUT_DIR`
    /// when the package has a build script, and the dynamic library
    /// search path with the directories of the build first (the profile
    /// directory, the `out` directories of the unit's dependencies, where
    /// a `dylib` dependency is) and the libraries of the toolchain.
    pub fn run_env(&self, unit: usize) -> Vec<(String, OsString)> {
        let of = &self.plan.units[unit];
        let mut env: Vec<(String, OsString)> = Vec::new();
        self.package_env(self.package(of), &mut env);
        let side = self.plan.placement(self.req, unit);
        let mut dirs = vec![self.plan.layout.base(side).clone()];
        for dep in &of.deps {
            match dep.role {
                DepRole::OwnScript => {
                    env.push(("OUT_DIR".to_string(), self.out_dir(dep.unit).into()));
                }
                DepRole::Extern(_) => dirs.push(self.out_dir(dep.unit)),
                _ => {}
            }
        }
        let host = &self.compiler.version.host;
        dirs.push(self.info(unit).target_libdir());
        dirs.push(self.compiler.host.sysroot_dylib_dir(host));
        env.push((dylib_path_var(host).to_string(), self.dylib_path(dirs)));
        env
    }

    /// The compiler run of a unit. `outputs` gives what the build scripts
    /// the unit depends on have said; they have all run.
    pub fn compile(&self, unit: usize, outputs: ScriptOutputs<'_>) -> Result<Invocation> {
        let of = &self.plan.units[unit];
        let package = self.package(of);
        let target = self.target(of);
        let profile = &of.profile;
        let test = of.mode.is_test();
        let (source, cwd) = self.path_args(package, target);
        let mut args: Vec<OsString> = Vec::new();
        let mut arg = |value: &str| args.push(value.into());

        arg("--crate-name");
        arg(&target.crate_name());
        arg(&format!("--edition={}", target.edition.as_str()));
        args.push(source.into());
        let tells_unused = unused::supported(&self.compiler.version);
        for mut value in compiler_args(self.req.short_messages).args {
            if tells_unused && value.starts_with("--json=") {
                value.push_str(",unused-externs-silent");
            }
            args.push(value.into());
        }
        let mut arg = |value: &str| args.push(value.into());
        let types = crate_types(target);
        if !test {
            for ty in &types {
                arg("--crate-type");
                arg(ty.as_str());
            }
        }
        arg(match of.mode {
            UnitMode::Check { .. } => "--emit=dep-info,metadata",
            _ if requires_upstream_objects(target, of.mode) => "--emit=dep-info,link",
            _ => "--emit=dep-info,metadata,link",
        });
        let primary = self.plan.primary.contains(&of.pkg);
        if target.proc_macro || (types.contains(&CrateType::Dylib) && !primary) {
            arg("-C");
            arg("prefer-dynamic");
        }
        if profile.opt_level != "0" {
            arg("-C");
            arg(&format!("opt-level={}", profile.opt_level));
        }
        if profile.panic == Panic::Abort {
            arg("-C");
            arg("panic=abort");
        }
        args.extend(lto_args(of.lto).into_iter().map(OsString::from));
        let mut arg = |value: &str| args.push(value.into());
        if let Some(units) = profile.codegen_units {
            arg("-C");
            arg(&format!("codegen-units={units}"));
        }
        if let Some(debug) = profile.debug.rustc_value() {
            arg("-C");
            arg(&format!("debuginfo={debug}"));
        }
        if let Some(split) = &profile.split_debuginfo {
            arg("-C");
            arg(&format!("split-debuginfo={split}"));
        }
        for flag in package.manifest.lints.rustflags() {
            arg(&flag);
        }
        // The compiler ties both to the optimization level: only say what
        // differs.
        if profile.opt_level != "0" {
            if profile.debug_assertions {
                arg("-C");
                arg("debug-assertions=on");
                if !profile.overflow_checks {
                    arg("-C");
                    arg("overflow-checks=off");
                }
            } else if profile.overflow_checks {
                arg("-C");
                arg("overflow-checks=on");
            }
        } else if !profile.debug_assertions {
            arg("-C");
            arg("debug-assertions=off");
            if profile.overflow_checks {
                arg("-C");
                arg("overflow-checks=on");
            }
        } else if !profile.overflow_checks {
            arg("-C");
            arg("overflow-checks=off");
        }
        if test && target.harness {
            arg("--test");
        } else if test {
            arg("--cfg");
            arg("test");
        }
        args.extend(cfg_args(of, package).into_iter().map(OsString::from));
        let mut arg = |value: &str| args.push(value.into());
        arg("-C");
        arg(&format!("metadata={}", of.metadata));
        let extra = self.extra_filename(of);
        if !extra.is_empty() {
            arg("-C");
            arg(&format!("extra-filename={extra}"));
        }
        if profile.rpath {
            arg("-C");
            arg("rpath");
        }
        arg("--out-dir");
        args.push(self.out_dir(unit).into());
        if let (Some(triple), Side::Target) = (&self.req.target, of.side) {
            args.push("--target".into());
            args.push(triple.into());
        }
        if let Some(linker) = self.plan.linker(self.req, unit) {
            args.push("-C".into());
            let mut value = OsString::from("linker=");
            value.push(linker);
            args.push(value);
        }
        if profile.incremental {
            args.push("-C".into());
            let mut value = OsString::from("incremental=");
            value.push(of.dir.join("incremental"));
            args.push(value);
        }
        match profile.strip {
            Strip::None => {}
            Strip::Debuginfo => args.extend(["-C".into(), "strip=debuginfo".into()]),
            Strip::Symbols => args.extend(["-C".into(), "strip=symbols".into()]),
        }
        args.extend(self.dep_dir_args(unit));
        let mut env: Vec<(String, OsString)> = Vec::new();
        let mut plugin_dirs: Vec<PathBuf> = Vec::new();
        for dep in &of.deps {
            match &dep.role {
                DepRole::Extern(name) => {
                    for file in self.extern_files(unit, dep.unit)? {
                        args.push("--extern".into());
                        let mut value = OsString::from(format!("{name}="));
                        value.push(file);
                        args.push(value);
                    }
                    // A procedural macro may load the native libraries the
                    // build scripts below it built.
                    let dep_unit = &self.plan.units[dep.unit];
                    if self.target(dep_unit).proc_macro {
                        for &run in &dep_unit.to_link {
                            let output = self.script_output(run, outputs)?;
                            plugin_dirs.extend(self.search_dirs_in_target(&output));
                        }
                    }
                }
                DepRole::Bin => {
                    let bin = &self.plan.units[dep.unit];
                    let name = &self.target(bin).name;
                    let file = self
                        .outputs(dep.unit)?
                        .into_iter()
                        .find(|f| f.kind == FileKind::Primary)
                        .and_then(|f| f.uplift)
                        .ok_or_else(|| Error::new(format!("binary `{name}` has no file")))?;
                    env.push((
                        format!("CARGO_BIN_EXE_{name}"),
                        self.uplift_dir(dep.unit).join(file).into(),
                    ));
                }
                DepRole::OwnScript => {
                    env.push(("OUT_DIR".to_string(), self.out_dir(dep.unit).into()));
                }
                DepRole::ScriptExe | DepRole::LinkedScript | DepRole::Doc => {}
            }
        }
        // A check of an integration test or benchmark builds no binary, but
        // `env!("CARGO_BIN_EXE_<name>")` must still compile: as in cargo,
        // it is told where each binary would be.
        if of.mode.is_check() && matches!(target.kind, TargetKind::Test | TargetKind::Bench) {
            let base = self.plan.layout.base(self.plan.placement(self.req, unit));
            for bin in &package.manifest.targets {
                if bin.kind != TargetKind::Bin {
                    continue;
                }
                let file = self
                    .info(unit)
                    .outputs(CrateType::Bin, &bin.name, "")
                    .and_then(|files| files.into_iter().find(|f| f.kind == FileKind::Primary));
                if let Some(file) = file {
                    env.push((
                        format!("CARGO_BIN_EXE_{}", bin.name),
                        base.join(file.name).into(),
                    ));
                }
            }
        }
        if target.proc_macro {
            args.extend(["--extern".into(), "proc_macro".into()]);
        }
        if test && target.kind == TargetKind::Lib && self.compiler.version.at_least(1, 101, 0) {
            // What a library exports is not dead code in its own tests.
            args.push("-Adead_code_pub_in_binary".into());
        }
        if !package.kind.is_local() {
            args.extend(["--cap-lints".into(), "allow".into()]);
        }
        args.extend(
            self.plan
                .rustflags(self.req, unit)
                .iter()
                .map(OsString::from),
        );
        if tells_unused {
            // For every unit and whatever the lint's level, so that no
            // command and no `[lints]` makes other command lines.
            args.push("--force-warn=unused_crate_dependencies".into());
        }
        if primary && let Some(own) = self.req.primary_args.get(&target.edition) {
            args.extend(own.iter().map(OsString::from));
        }
        if self.plan.roots.contains(&unit) {
            args.extend(self.req.extra_args.iter().cloned());
        }

        // What the build scripts said.
        let own_script = of
            .deps
            .iter()
            .find(|dep| dep.role == DepRole::OwnScript)
            .map(|dep| dep.unit);
        let mut scripts = Vec::new();
        for &run in &of.to_link {
            scripts.push((run, self.script_output(run, outputs)?));
        }
        let target_root = &self.plan.layout.build_root;
        let mut search: Vec<&String> = scripts
            .iter()
            .flat_map(|(_, output)| &output.library_paths)
            .collect();
        // Stable: the paths inside the target directory first, the order
        // otherwise kept.
        search.sort_by_key(|path| !search_dir(path).starts_with(target_root));
        for path in search {
            args.extend(["-L".into(), path.into()]);
        }
        let pass_l = target.kind == TargetKind::Lib || package.manifest.lib().is_none();
        for (run, output) in &scripts {
            let own = Some(*run) == own_script;
            if own && pass_l {
                for lib in &output.library_links {
                    args.extend(["-l".into(), lib.into()]);
                }
            }
            for (scope, link_arg) in &output.linker_args {
                let cdylib = *scope == super::script::LinkArgFor::Cdylib;
                if (own || cdylib) && scope.applies_to(target) {
                    args.extend(["-C".into(), format!("link-arg={link_arg}").into()]);
                }
            }
        }
        if let Some(run) = own_script {
            let output = self.script_output(run, outputs)?;
            for cfg in &output.cfgs {
                args.extend(["--cfg".into(), cfg.into()]);
            }
            for cfg in &output.check_cfgs {
                args.extend(["--check-cfg".into(), cfg.into()]);
            }
            for (name, value) in &output.env {
                env.push((name.clone(), value.into()));
            }
        }

        self.package_env(package, &mut env);
        env.push(("CARGO_CRATE_NAME".to_string(), target.crate_name().into()));
        let is_bin = matches!(target.kind, TargetKind::Bin)
            || (target.kind == TargetKind::Example && types == [CrateType::Bin]);
        if is_bin {
            env.push(("CARGO_BIN_NAME".to_string(), target.name.clone().into()));
        }
        if primary {
            env.push(("CARGO_PRIMARY_PACKAGE".to_string(), "1".into()));
        }
        if matches!(target.kind, TargetKind::Test | TargetKind::Bench) {
            env.push((
                "CARGO_TARGET_TMPDIR".to_string(),
                self.plan.layout.tmp().into(),
            ));
        }
        env.push(self.plugin_path(plugin_dirs));

        // The wrappers come first, each given the next program as its
        // first argument.
        let toolchain = &self.req.toolchain;
        let mut programs: Vec<&PathBuf> = Vec::new();
        programs.extend(&toolchain.wrapper);
        if package.kind == PackageKind::Member {
            programs.extend(&toolchain.workspace_wrapper);
        }
        programs.push(&toolchain.rustc);
        let program = programs[0].clone();
        let mut all: Vec<OsString> = programs[1..].iter().map(|p| p.into()).collect();
        all.extend(args);
        Ok(Invocation {
            program,
            args: all,
            env,
            env_remove: vec![
                "CARGO_PRIMARY_PACKAGE",
                "CARGO_BIN_NAME",
                "OUT_DIR",
                "CARGO_TARGET_TMPDIR",
            ],
            cwd,
        })
    }

    /// The `-L dependency=` arguments of a unit: the `out` directories of
    /// what its dependencies depend on, and, as cargo has it, the place
    /// the unit would have on the host side of a build with `--target`,
    /// which nothing fills.
    fn dep_dir_args(&self, unit: usize) -> Vec<OsString> {
        let of = &self.plan.units[unit];
        let mut dirs: Vec<PathBuf> = of.dep_dirs.iter().map(|&dep| self.out_dir(dep)).collect();
        dirs.sort();
        if self.req.target.is_some()
            && of.side == Side::Target
            && let Ok(inside) = of.dir.strip_prefix(&self.plan.layout.build_target)
        {
            dirs.push(self.plan.layout.build_host.join(inside).join("out"));
        }
        let mut args = Vec::new();
        for dir in dirs {
            args.push("-L".into());
            let mut value = OsString::from("dependency=");
            value.push(dir);
            args.push(value);
        }
        args
    }

    /// The dynamic library search path of a compiler or `rustdoc` run:
    /// `first` (where the native libraries of procedural macros are), then
    /// the toolchain's libraries, then what was inherited.
    fn plugin_path(&self, mut first: Vec<PathBuf>) -> (String, OsString) {
        let host = &self.compiler.version.host;
        first.push(self.compiler.host.sysroot_dylib_dir(host));
        (dylib_path_var(host).to_string(), self.dylib_path(first))
    }

    /// What `rustdoc` is given of a unit's dependencies and of its own
    /// build script: the `--extern` arguments, the variables to set
    /// (`OUT_DIR`, the script's `rustc-env`), the `--cfg` and
    /// `--check-cfg` arguments the script asked for, and the dynamic
    /// library directories of the procedural macros.
    fn rustdoc_deps(&self, unit: usize, outputs: ScriptOutputs<'_>) -> Result<RustdocDeps> {
        let of = &self.plan.units[unit];
        let mut deps = RustdocDeps::default();
        for dep in &of.deps {
            match &dep.role {
                DepRole::Extern(name) => {
                    for file in self.extern_files(unit, dep.unit)? {
                        deps.externs.push("--extern".into());
                        let mut value = OsString::from(format!("{name}="));
                        value.push(file);
                        deps.externs.push(value);
                    }
                    let dep_unit = &self.plan.units[dep.unit];
                    if self.target(dep_unit).proc_macro {
                        for &run in &dep_unit.to_link {
                            let output = self.script_output(run, outputs)?;
                            deps.plugin_dirs.extend(self.search_dirs_in_target(&output));
                        }
                    }
                }
                DepRole::OwnScript => {
                    deps.env
                        .push(("OUT_DIR".to_string(), self.out_dir(dep.unit).into()));
                    let output = self.script_output(dep.unit, outputs)?;
                    for cfg in &output.cfgs {
                        deps.cfgs.extend(["--cfg".into(), cfg.into()]);
                    }
                    for cfg in &output.check_cfgs {
                        deps.cfgs.extend(["--check-cfg".into(), cfg.into()]);
                    }
                    for (name, value) in &output.env {
                        deps.env.push((name.clone(), value.into()));
                    }
                }
                _ => {}
            }
        }
        if self.target(of).proc_macro {
            deps.externs
                .extend(["--extern".into(), "proc_macro".into()]);
        }
        Ok(deps)
    }

    /// The `rustdoc` run that documents a unit ([`UnitMode::Doc`]), with
    /// cargo's arguments in cargo's order. `outputs` gives what the
    /// package's build script said.
    pub fn doc(&self, unit: usize, outputs: ScriptOutputs<'_>) -> Result<Invocation> {
        let of = &self.plan.units[unit];
        let package = self.package(of);
        let target = self.target(of);
        let (source, cwd) = self.path_args(package, target);
        let deps = self.rustdoc_deps(unit, outputs)?;
        let mut args: Vec<OsString> = Vec::new();
        args.push(format!("--edition={}", target.edition.as_str()).into());
        for ty in crate_types(target) {
            args.extend(["--crate-type".into(), ty.as_str().into()]);
        }
        args.extend(["--crate-name".into(), target.crate_name().into()]);
        args.push(source.into());
        if !package.kind.is_local() {
            args.extend(["--cap-lints".into(), "allow".into()]);
        }
        if let (Some(triple), Side::Target) = (&self.req.target, of.side) {
            args.extend(["--target".into(), triple.into()]);
        }
        args.push("-o".into());
        args.push(self.doc_dir(unit).into());
        args.extend(cfg_args(of, package).into_iter().map(OsString::from));
        args.extend(
            compiler_args(self.req.short_messages)
                .args
                .into_iter()
                .map(OsString::from),
        );
        args.extend(
            package
                .manifest
                .lints
                .rustflags()
                .into_iter()
                .map(OsString::from),
        );
        args.extend(["-C".into(), format!("metadata={}", of.metadata).into()]);
        args.extend(self.dep_dir_args(unit));
        args.extend(deps.externs);
        // A program's items are all private: cargo always shows them.
        // `--document-private-items` is about the packages the command
        // names, as in cargo: the documentation of their dependencies
        // stays what a plain `ship doc` makes of it.
        let program = target.kind == TargetKind::Bin;
        let asked = self.req.doc.private_items && self.plan.primary.contains(&of.pkg);
        if asked || program {
            args.push("--document-private-items".into());
            if program {
                args.push("-Arustdoc::private-intra-doc-links".into());
            }
        }
        args.extend(self.req.rustdocflags.iter().map(OsString::from));
        if self.plan.roots.contains(&unit) {
            args.extend(self.req.extra_args.iter().cloned());
        }
        args.extend([
            "--crate-version".into(),
            package.manifest.version.clone().into(),
        ]);
        args.extend(deps.cfgs);

        let mut env = deps.env;
        self.package_env(package, &mut env);
        env.push(("CARGO_CRATE_NAME".to_string(), target.crate_name().into()));
        env.push(self.plugin_path(deps.plugin_dirs));
        Ok(Invocation {
            program: self.req.toolchain.rustdoc.clone(),
            args,
            env,
            env_remove: vec!["CARGO_PRIMARY_PACKAGE", "CARGO_BIN_NAME", "OUT_DIR"],
            cwd,
        })
    }

    /// The `rustdoc --test` run of a library's documentation tests
    /// ([`UnitMode::Doctest`]), with cargo's arguments in cargo's order.
    /// `outputs` gives what the build scripts said.
    pub fn doctest(&self, unit: usize, outputs: ScriptOutputs<'_>) -> Result<Invocation> {
        let of = &self.plan.units[unit];
        let package = self.package(of);
        let target = self.target(of);
        let options = &self.req.doctest;
        let (source, cwd) = self.path_args(package, target);
        let deps = self.rustdoc_deps(unit, outputs)?;
        let mut args: Vec<OsString> = Vec::new();
        args.push(format!("--edition={}", target.edition.as_str()).into());
        for ty in crate_types(target) {
            args.extend(["--crate-type".into(), ty.as_str().into()]);
        }
        args.extend(["--color".into(), options.color.clone().into()]);
        args.extend(["--crate-name".into(), target.crate_name().into()]);
        args.push("--test".into());
        args.push(source.into());
        args.push("--test-run-directory".into());
        args.push(package.manifest.dir.clone().into());
        if let (Some(triple), Side::Target) = (&self.req.target, of.side) {
            args.extend(["--target".into(), triple.into()]);
        }
        if let Some((program, first)) = &options.runner {
            args.extend(["--test-runtool".into(), program.into()]);
            for arg in first {
                args.extend(["--test-runtool-arg".into(), arg.into()]);
            }
        }
        if let Some(linker) = self.plan.linker(self.req, unit) {
            args.push("-C".into());
            let mut value = OsString::from("linker=");
            value.push(linker);
            args.push(value);
        }
        if of.profile.panic == Panic::Abort {
            args.extend(["-C".into(), "panic=abort".into()]);
        }
        // Where the build scripts put native libraries.
        let own_script = of
            .deps
            .iter()
            .find(|dep| dep.role == DepRole::OwnScript)
            .map(|dep| dep.unit);
        let mut link_args: Vec<OsString> = Vec::new();
        for &run in &of.to_link {
            let output = self.script_output(run, outputs)?;
            for path in &output.library_paths {
                args.extend(["-L".into(), path.into()]);
            }
            if Some(run) == own_script {
                for (scope, link_arg) in &output.linker_args {
                    if scope.applies_to(target) {
                        link_args.extend(["-C".into(), format!("link-arg={link_arg}").into()]);
                    }
                }
            }
        }
        for test_arg in &options.test_args {
            args.push("--test-args".into());
            args.push(test_arg.clone());
        }
        args.extend(
            package
                .manifest
                .lints
                .rustflags()
                .into_iter()
                .map(OsString::from),
        );
        args.extend(deps.externs);
        args.extend(self.dep_dir_args(unit));
        args.extend(lto_args(of.lto).into_iter().map(OsString::from));
        args.extend(cfg_args(of, package).into_iter().map(OsString::from));
        args.extend(deps.cfgs);
        args.extend(link_args);
        args.extend(self.req.rustdocflags.iter().map(OsString::from));
        args.push("--error-format".into());
        args.push(
            match (self.req.json.is_some(), self.req.short_messages) {
                (true, _) => "json",
                (false, true) => "short",
                (false, false) => "human",
            }
            .into(),
        );

        let mut env = deps.env;
        self.package_env(package, &mut env);
        env.push(("CARGO_CRATE_NAME".to_string(), target.crate_name().into()));
        env.push(self.plugin_path(deps.plugin_dirs));
        Ok(Invocation {
            program: self.req.toolchain.rustdoc.clone(),
            args,
            env,
            env_remove: vec!["CARGO_PRIMARY_PACKAGE", "CARGO_BIN_NAME", "OUT_DIR"],
            cwd,
        })
    }

    /// The `-L` directories of a build script that are inside the target
    /// directory: the libraries the build itself made.
    fn search_dirs_in_target(&self, output: &BuildOutput) -> Vec<PathBuf> {
        output
            .library_paths
            .iter()
            .map(|path| search_dir(path).to_path_buf())
            .filter(|dir| dir.starts_with(&self.plan.layout.build_root))
            .collect()
    }

    /// The run of a build script. `outputs` gives what the scripts of the
    /// dependencies with `links` have said.
    pub fn run_script(&self, unit: usize, outputs: ScriptOutputs<'_>) -> Result<Invocation> {
        let of = &self.plan.units[unit];
        let package = self.package(of);
        let manifest = &package.manifest;
        let exe_unit = of
            .deps
            .iter()
            .find(|dep| dep.role == DepRole::ScriptExe)
            .map(|dep| dep.unit)
            .ok_or_else(|| Error::new("a build script run without its executable"))?;
        let program = self
            .executable(exe_unit)?
            .ok_or_else(|| Error::new("a build script without an executable"))?;
        let host = &self.compiler.version.host;
        let info = match of.side {
            Side::Host => &self.compiler.host,
            Side::Target => &self.compiler.target,
        };
        let mut env: Vec<(String, OsString)> = Vec::new();
        self.package_env(package, &mut env);
        let mut set = |name: &str, value: OsString| env.push((name.to_string(), value));
        set("OUT_DIR", self.out_dir(unit).into());
        set("TARGET", info.triple.clone().into());
        set("HOST", host.into());
        set("NUM_JOBS", self.req.sched.jobs.max(1).to_string().into());
        set("OPT_LEVEL", of.profile.opt_level.clone().into());
        let debug = of.profile.debug != crate::manifest::DebugInfo::None;
        set("DEBUG", debug.to_string().into());
        // The root of the profile's `inherits` chain, as in cargo.
        let release = of.profile.release;
        set("PROFILE", if release { "release" } else { "debug" }.into());
        set("RUSTC", self.rustc.clone().into());
        set("RUSTDOC", self.req.toolchain.rustdoc.clone().into());
        if let Some(linker) = self.plan.linker(self.req, unit) {
            set("RUSTC_LINKER", linker.into());
        }
        if let Some(wrapper) = &self.req.toolchain.wrapper {
            set("RUSTC_WRAPPER", wrapper.into());
        }
        if let Some(wrapper) = &self.req.toolchain.workspace_wrapper {
            set("RUSTC_WORKSPACE_WRAPPER", wrapper.into());
        }
        set(
            "CARGO_ENCODED_RUSTFLAGS",
            encode_flags(self.plan.rustflags(self.req, unit)).into(),
        );
        if let Some(links) = &manifest.links {
            set("CARGO_MANIFEST_LINKS", links.into());
        }
        for feature in &of.features {
            set(&format!("CARGO_FEATURE_{}", envify(feature)), "1".into());
        }
        let mut cfgs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for cfg in &info.cfg {
            let values = cfgs.entry(&cfg.name).or_default();
            values.extend(cfg.value.as_deref());
        }
        // The compiler was asked without the profile: this one is the
        // profile's to say.
        cfgs.remove("debug_assertions");
        if of.profile.debug_assertions {
            cfgs.insert("debug_assertions", Vec::new());
        }
        cfgs.insert("feature", of.features.iter().map(String::as_str).collect());
        for (name, values) in cfgs {
            set(
                &format!("CARGO_CFG_{}", envify(name)),
                values.join(",").into(),
            );
        }
        for dep in &of.deps {
            if dep.role != DepRole::LinkedScript {
                continue;
            }
            let dep_unit = &self.plan.units[dep.unit];
            let Some(links) = &self.package(dep_unit).manifest.links else {
                continue;
            };
            let output = self.script_output(dep.unit, outputs)?;
            for (key, value) in &output.metadata {
                set(
                    &format!("DEP_{}_{}", envify(links), envify(key)),
                    value.into(),
                );
            }
        }
        let dirs = vec![
            self.plan.layout.host.clone(),
            self.compiler.host.host_libdir(host),
        ];
        set(dylib_path_var(host), self.dylib_path(dirs));
        Ok(Invocation {
            program,
            args: Vec::new(),
            env,
            env_remove: vec!["CARGO_PRIMARY_PACKAGE", "CARGO_BIN_NAME"],
            cwd: manifest.dir.clone(),
        })
    }
}

/// What [`Invoker::rustdoc_deps`] gathers.
#[derive(Debug, Default)]
struct RustdocDeps {
    externs: Vec<OsString>,
    cfgs: Vec<OsString>,
    env: Vec<(String, OsString)>,
    plugin_dirs: Vec<PathBuf>,
}

/// The arguments that tell the compiler a unit's part in link-time
/// optimization.
fn lto_args(lto: LtoMode) -> Vec<String> {
    let flags: &[&str] = match lto {
        LtoMode::Run("thin") => &["-C", "lto=thin"],
        LtoMode::Run(_) => &["-C", "lto=fat"],
        LtoMode::Off => &["-C", "lto=off", "-C", "embed-bitcode=no"],
        LtoMode::OnlyBitcode => &["-C", "linker-plugin-lto"],
        LtoMode::ObjectAndBitcode => &[],
        LtoMode::OnlyObject => &["-C", "embed-bitcode=no"],
    };
    flags.iter().map(|flag| flag.to_string()).collect()
}

/// The `--cfg feature=` of the features that are on, and the `--check-cfg`
/// of what the package declares.
fn cfg_args(unit: &Unit, package: &PackageInput) -> Vec<String> {
    let mut args = Vec::new();
    for feature in &unit.features {
        args.push("--cfg".to_string());
        args.push(format!("feature=\"{feature}\""));
    }
    args.push("--check-cfg".to_string());
    args.push("cfg(docsrs,test)".to_string());
    args.push("--check-cfg".to_string());
    let declared: Vec<String> = package
        .manifest
        .features
        .keys()
        .map(|name| format!("\"{name}\""))
        .collect();
    args.push(format!("cfg(feature, values({}))", declared.join(", ")));
    args
}

/// The directory of a `rustc-link-search` value: what follows the `KIND=`.
fn search_dir(value: &str) -> &Path {
    let known = ["dependency", "crate", "native", "framework", "all"];
    match value.split_once('=') {
        Some((kind, path)) if known.contains(&kind) => Path::new(path),
        _ => Path::new(value),
    }
}
