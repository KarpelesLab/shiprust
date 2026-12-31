//! Running a plan: which units are up to date, building the others
//! through the scheduler, and putting the results where they are expected.

use super::fingerprint::{self, Dirty, Record, SystemProbe};
use super::input::{PackageId, Request, Verbosity};
use super::invoke::{Invocation, Invoker};
use super::message::{self, ArtifactInfo};
use super::report::{Event, Reporter};
use super::script::BuildOutput;
use super::unit::{Compiler, DepRole, Plan, UnitMode, package_label};
use super::{Error, Result, unused};
use crate::manifest::{DebugInfo, ProfileQuery, TargetKind};
use crate::rustc::cache::Cache;
use crate::rustc::depinfo::DepInfo;
use crate::rustc::diag::{self, Dedupe, LineSplitter, UnitOutput, unit_name};
use crate::rustc::target::{FileKind, TargetInfo};
use crate::rustc::version::Version;
use crate::sched::{
    self, Graph, JobCtx, JobId, JobResult, Jobserver, Milestone, Scheduler, Weight,
};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// The name of the file in the target directory that one build at a time
/// holds: whatever removes or rewrites what a build made takes it first.
pub const LOCK_FILE: &str = ".ship-build-lock";
/// Where the compiler's answers about itself are kept between builds.
const RUSTC_INFO_FILE: &str = ".ship-rustc-info.json";
/// What marks a directory as a cache for backup tools, as cargo writes it.
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by ship.\n\
# For information about cache directory tags see https://bford.info/cachedir/\n";

/// What the job of a library reaches when the compiler has written its
/// metadata: all that the libraries depending on it wait for
/// ([`Invoker::only_needs_metadata`]).
const METADATA: Milestone = Milestone("metadata");

/// How a build ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Everything asked for is built.
    Success,
    /// At least one unit failed.
    Failed,
    /// The build was interrupted.
    Interrupted,
}

/// What a requested target came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The package.
    pub package: PackageId,
    /// The target's name.
    pub target: String,
    /// The target's kind.
    pub kind: TargetKind,
    /// Whether it was built as a test: [`Artifact::executable`] is then
    /// the test executable to run, in the package's directory.
    pub test: bool,
    /// Its files: the libraries or the executable, where a user finds them
    /// (the profile directory for what is copied there, the unit's own
    /// directory for tests); the metadata file for a check.
    pub files: Vec<PathBuf>,
    /// The executable, for a binary, an example or a test.
    pub executable: Option<PathBuf>,
    /// The package's directory, which is where its tests are run from.
    pub package_dir: PathBuf,
    /// The path of the target's root source file, as the manifest has it.
    pub src_path: PathBuf,
    /// The variables cargo sets for a program it runs (`run`, `test`):
    /// `CARGO`, `CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, `OUT_DIR` when the
    /// package has a build script, and the dynamic library search path.
    pub env: Vec<(String, std::ffi::OsString)>,
    /// Whether the unit was up to date.
    pub fresh: bool,
    /// For the documentation tests of a library ([`super::Mode::Doctest`]):
    /// the `rustdoc --test` that runs them, the build being done.
    pub doctest: Option<Invocation>,
    /// Whether the files are documentation ([`super::Mode::Doc`]): the
    /// `index.html` of the crate.
    pub doc: bool,
}

/// When a unit of a build ran, in seconds since the build started: what
/// `--timings` draws.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitTiming {
    /// The package, as the status lines name it: `foo v1.0.0`.
    pub package: String,
    /// The unit: `lib`, `bin "foo"`, `build script`, `build script run`.
    pub unit: String,
    /// When its process was started.
    pub start: f64,
    /// When the compiler had written its metadata and the libraries
    /// depending on it could start; `None` for what does not pipeline.
    pub metadata: Option<f64>,
    /// When it ended.
    pub end: f64,
    /// Whether it succeeded.
    pub ok: bool,
}

/// A stretch of a build during which jobs were held back, in seconds
/// since the build started.
#[derive(Debug, Clone, PartialEq)]
pub struct Hold {
    /// When the hold began.
    pub start: f64,
    /// When it ended.
    pub end: f64,
    /// Whether the memory gate held the jobs (otherwise the jobserver had
    /// no token to give).
    pub memory: bool,
    /// The most jobs it held back at once.
    pub held: usize,
}

/// The result of a build.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// How it ended.
    pub status: Status,
    /// The status for the process to exit with: 0, 101 for a failure as
    /// cargo has it, 128 plus the signal's number when interrupted.
    pub exit_code: i32,
    /// One entry per requested target that was not skipped, in the order
    /// of the plan. Only meaningful after a success.
    pub artifacts: Vec<Artifact>,
    /// The units that were built, as `<package> <unit>`: `app lib`,
    /// `app bin "app"`, `app build script`, `app build script run`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub rebuilt: Vec<String>,
    /// The number of units of the build.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub units: usize,
    /// How many of them were up to date.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fresh: usize,
    /// The warnings of the compiler, shown or replayed.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub warnings: usize,
    /// When each unit that was built ran, in the order they started.
    pub timings: Vec<UnitTiming>,
    /// When jobs were held back, by the memory gate or for a job token.
    pub holds: Vec<Hold>,
    /// How long the build took, in seconds.
    pub elapsed: f64,
}

/// Asks the compiler who it is and what the platforms of `req` look like,
/// through the cache kept in the build directory.
pub fn query_compiler(req: &Request) -> Result<Compiler> {
    query_compiler_in(
        &req.build_dir,
        &req.toolchain.rustc,
        req.target.as_deref(),
        &req.rustflags,
    )
}

/// [`query_compiler`] before there is a request: for the compiler `rustc`,
/// a build into `target_dir` for `target` (`--target`) with the extra
/// flags `rustflags`.
pub fn query_compiler_in(
    target_dir: &Path,
    rustc: &Path,
    target: Option<&str>,
    rustflags: &[String],
) -> Result<Compiler> {
    fs::create_dir_all(target_dir).map_err(|e| {
        Error::new(format!(
            "cannot create the target directory `{}`: {e}",
            target_dir.display()
        ))
    })?;
    let mut cache = Cache::load(&target_dir.join(RUSTC_INFO_FILE), rustc, &[]);
    let version = Version::query(rustc, &mut cache).map_err(Error::new)?;
    let host_flags: &[String] = if target.is_some() { &[] } else { rustflags };
    let host = TargetInfo::query(rustc, &version.host, None, host_flags, &mut cache)
        .map_err(Error::new)?;
    let target = match target {
        Some(triple) => {
            TargetInfo::query(rustc, &version.host, Some(triple), rustflags, &mut cache)
                .map_err(Error::new)?
        }
        None => host.clone(),
    };
    let _ = cache.save();
    Ok(Compiler {
        version,
        host,
        target,
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the jobs of a build share.
struct State<'a> {
    req: &'a Request,
    plan: &'a Plan,
    compiler: &'a Compiler,
    invoker: Invoker<'a>,
    /// What each build script run said, once it is known.
    outputs: Mutex<Vec<Option<Arc<BuildOutput>>>>,
    /// The stamp of each unit, once it is fresh or built, or being built
    /// with its metadata written.
    stamps: Mutex<Vec<Option<String>>>,
    dedupe: Mutex<Dedupe>,
    /// What each unit said of the crates it was given and did not use, now
    /// or when it was built: `None` when it did not say.
    unused_externs: Mutex<Vec<Option<Vec<String>>>>,
    warnings: AtomicUsize,
    events: Sender<Event>,
}

impl State<'_> {
    fn script_output(&self, unit: usize) -> Option<Arc<BuildOutput>> {
        lock(&self.outputs)[unit].clone()
    }

    fn invocation(&self, unit: usize) -> Result<Invocation> {
        let outputs = |run: usize| self.script_output(run);
        match self.plan.units[unit].mode {
            UnitMode::RunBuildScript => self.invoker.run_script(unit, &outputs),
            UnitMode::Doc => self.invoker.doc(unit, &outputs),
            UnitMode::Doctest => self.invoker.doctest(unit, &outputs),
            _ => self.invoker.compile(unit, &outputs),
        }
    }

    /// Hands out a line of `--message-format json`, when that is asked.
    fn json(&self, ctx: Option<&JobCtx<'_>>, line: impl FnOnce() -> String) {
        if self.req.json.is_some() {
            self.send(ctx, Event::Json { line: line() });
        }
    }

    /// Whether diagnostics go out as JSON and are not shown.
    fn json_diagnostics(&self) -> bool {
        self.req.json.is_some_and(|json| !json.render_diagnostics)
    }

    /// The `compiler-message` of a line the compiler wrote, if it is a
    /// diagnostic.
    fn json_message(&self, unit: usize, line: &str, ctx: Option<&JobCtx<'_>>) {
        let Some(json) = self.req.json.filter(|json| !json.render_diagnostics) else {
            return;
        };
        let of = &self.plan.units[unit];
        let package = &self.req.packages[of.pkg];
        let target = &package.manifest.targets[of.target];
        if let Some(line) = message::compiler_message(package, target, line, json.ansi) {
            self.send(ctx, Event::Json { line });
        }
    }

    /// The `compiler-artifact` or `build-script-executed` line of a unit
    /// that is built or was up to date.
    fn json_artifact(&self, unit: usize, fresh: bool, ctx: Option<&JobCtx<'_>>) {
        let of = &self.plan.units[unit];
        let package = &self.req.packages[of.pkg];
        let target = &package.manifest.targets[of.target];
        match of.mode {
            UnitMode::Doctest => {}
            UnitMode::RunBuildScript => {
                if let Some(output) = self.script_output(unit) {
                    let out_dir = self.invoker.out_dir(unit);
                    self.json(ctx, || {
                        message::build_script_executed(package, &output, &out_dir)
                    });
                }
            }
            _ => self.json(ctx, || {
                let dir = self.invoker.uplift_dir(unit);
                let place = |file: &super::invoke::Output| match &file.uplift {
                    Some(name) if of.uplift => dir.join(name),
                    _ => file.path.clone(),
                };
                let outputs = self.invoker.outputs(unit).unwrap_or_default();
                let executable = match target.kind {
                    TargetKind::CustomBuild => None,
                    _ => self.invoker.executable(unit).ok().flatten(),
                }
                .and_then(|exe| outputs.iter().find(|f| f.path == exe).map(place));
                let filenames = outputs
                    .iter()
                    .filter(|file| file.required || file.path.exists())
                    .map(place)
                    .collect();
                let info = ArtifactInfo {
                    profile: &of.profile,
                    test: of.mode.is_test(),
                    features: &of.features,
                    filenames,
                    executable,
                    fresh,
                };
                message::compiler_artifact(package, target, &info)
            }),
        }
    }

    /// `<package> <unit>`, as [`Outcome::rebuilt`] has it.
    fn label(&self, unit: usize) -> String {
        let of = &self.plan.units[unit];
        let run = if of.mode == UnitMode::RunBuildScript {
            " run"
        } else {
            ""
        };
        format!(
            "{} {}{run}",
            self.req.packages[of.pkg].id.name,
            self.plan.describe(self.req, unit)
        )
    }

    /// The unit as the compiler's summaries name it: `` `foo` (lib) ``.
    fn summary_name(&self, unit: usize) -> String {
        let of = &self.plan.units[unit];
        unit_name(
            &self.req.packages[of.pkg].id.name,
            &self.plan.describe(self.req, unit),
        )
    }

    fn fingerprint_dir(&self, unit: usize) -> PathBuf {
        self.plan.units[unit].dir.join("fingerprint")
    }

    fn record_file(&self, unit: usize) -> PathBuf {
        self.fingerprint_dir(unit).join("record.json")
    }

    fn run_dir(&self, unit: usize) -> PathBuf {
        self.plan.units[unit].dir.join("run")
    }

    /// The stamps of the units `unit` depends on, with a name for each.
    fn dep_stamps(&self, unit: usize) -> Vec<(String, String)> {
        let of = &self.plan.units[unit];
        let stamps = lock(&self.stamps);
        of.deps
            .iter()
            .map(|dep| {
                let dep_unit = &self.plan.units[dep.unit];
                let name = if dep_unit.pkg == of.pkg {
                    self.plan.describe(self.req, dep.unit)
                } else {
                    self.req.packages[dep_unit.pkg].id.name.clone()
                };
                (name, stamps[dep.unit].clone().unwrap_or_default())
            })
            .collect()
    }

    fn is_local(&self, unit: usize) -> bool {
        self.req.packages[self.plan.units[unit].pkg].kind.is_local()
    }

    fn send(&self, ctx: Option<&JobCtx<'_>>, event: Event) {
        let _ = self.events.send(event);
        // Wakes the thread that reports.
        if let Some(ctx) = ctx {
            ctx.message(String::new());
        }
    }

    /// Whether a unit is up to date, all of its dependencies being so;
    /// when it is, takes note of its stamp and of what its build script
    /// said.
    fn check_fresh(&self, unit: usize) -> std::result::Result<(), Dirty> {
        let of = &self.plan.units[unit];
        let record = Record::load(&self.record_file(unit))?;
        let invocation = self.invocation(unit).map_err(|_| Dirty::Invocation)?;
        let hash = fingerprint::invocation_hash(&invocation, &self.compiler.version.verbose);
        let package = &self.req.packages[of.pkg];
        let probe = SystemProbe {
            package_dir: &package.manifest.dir,
        };
        let deps = self.dep_stamps(unit);
        if let Some(dirty) = record.check(&hash, &deps, package.kind.is_local(), &probe) {
            return Err(dirty);
        }
        if of.mode == UnitMode::RunBuildScript {
            let out_dir = self.invoker.out_dir(unit);
            if fingerprint::listing_hash(&out_dir) != record.out_dir {
                return Err(Dirty::MissingOutput(out_dir));
            }
            let stdout = self.run_dir(unit).join("stdout");
            let text =
                fs::read_to_string(&stdout).map_err(|_| Dirty::MissingOutput(stdout.clone()))?;
            let output =
                BuildOutput::parse(&text, &package.id.to_string()).map_err(Dirty::BadOutput)?;
            lock(&self.outputs)[unit] = Some(Arc::new(output));
        } else {
            let outputs = self.invoker.outputs(unit).map_err(|_| Dirty::Invocation)?;
            let mut files: Vec<PathBuf> = outputs
                .into_iter()
                .filter(|f| f.required)
                .map(|f| f.path)
                .collect();
            // `rustdoc` writes no dep-info: the package's files are what
            // its record watches.
            if of.mode != UnitMode::Doc {
                files.push(self.invoker.dep_info(unit));
            }
            if let Some(missing) = files.into_iter().find(|file| !file.exists()) {
                return Err(Dirty::MissingOutput(missing));
            }
        }
        lock(&self.stamps)[unit] = Some(record.stamp);
        Ok(())
    }

    /// Shows again what a fresh unit said when it was built.
    fn replay(&self, unit: usize) {
        if !self.is_local(unit) {
            return;
        }
        let of = &self.plan.units[unit];
        if of.mode == UnitMode::RunBuildScript {
            if let Some(output) = self.script_output(unit) {
                self.script_warnings(unit, &output, None);
            }
            return;
        }
        let Ok(recorded) = fs::read_to_string(self.fingerprint_dir(unit).join("output")) else {
            return;
        };
        if self.json_diagnostics() {
            let output = UnitOutput::replay(&recorded, &mut Dedupe::new(), false, |_| {});
            lock(&self.unused_externs)[unit] = output.unused_externs;
            for line in recorded.lines() {
                self.json_message(unit, line, None);
            }
            return;
        }
        let output = UnitOutput::replay(
            &recorded,
            &mut lock(&self.dedupe),
            self.req.color,
            |event| {
                if let diag::Event::Print(text) = event {
                    self.send(None, Event::Diagnostic { text });
                }
            },
        );
        self.unit_warnings(unit, &output, None);
        lock(&self.unused_externs)[unit] = output.unused_externs;
    }

    fn unit_warnings(&self, unit: usize, output: &UnitOutput, ctx: Option<&JobCtx<'_>>) {
        self.warnings.fetch_add(output.warnings, Ordering::Relaxed);
        // As cargo: no count where the warnings themselves are not shown.
        if self.json_diagnostics() {
            return;
        }
        if let Some(text) = output.warning_summary(&self.summary_name(unit)) {
            self.send(ctx, Event::Warning { text });
        }
    }

    fn script_warnings(&self, unit: usize, output: &BuildOutput, ctx: Option<&JobCtx<'_>>) {
        let id = &self.req.packages[self.plan.units[unit].pkg].id;
        for warning in &output.warnings {
            let text = format!("{}@{}: {warning}", id.name, id.version);
            self.send(ctx, Event::Warning { text });
        }
    }

    /// Makes the unit's directories, forgets its last build and writes the
    /// stamp file that dates this one. Returns the stamp's time.
    fn prepare(&self, unit: usize) -> std::result::Result<u128, String> {
        let fingerprint = self.fingerprint_dir(unit);
        let _ = fs::remove_file(self.record_file(unit));
        let make = |dir: &Path| {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))
        };
        make(&self.invoker.out_dir(unit))?;
        make(&fingerprint)?;
        let stamp = fingerprint.join("invoked.timestamp");
        fs::write(&stamp, "This file has an mtime of when this was started.")
            .map_err(|e| format!("cannot write `{}`: {e}", stamp.display()))?;
        Ok(fingerprint::mtime_of(&stamp))
    }

    fn announce(&self, ctx: &JobCtx<'_>, invocation: &Invocation) {
        if self.req.verbosity >= Verbosity::Verbose {
            let command = invocation.display(self.req.verbosity >= Verbosity::VeryVerbose);
            self.send(Some(ctx), Event::Running { command });
        }
    }

    /// Writes the record of a unit that is built, which makes it so:
    /// `stamp` is the one drawn for this build of it.
    fn finish(&self, unit: usize, mut record: Record, stamp: String) -> JobResult {
        record.stamp = stamp;
        record.deps = self.dep_stamps(unit);
        let file = self.record_file(unit);
        record
            .store(&file)
            .map_err(|e| format!("cannot write `{}`: {e}", file.display()))?;
        lock(&self.stamps)[unit] = Some(record.stamp);
        Ok(())
    }

    fn compile(&self, unit: usize, ctx: &JobCtx<'_>) -> JobResult {
        let invocation = self.invocation(unit).map_err(|e| e.to_string())?;
        let built_at = self.prepare(unit)?;
        self.announce(ctx, &invocation);
        // Drawn before the compiler runs: the dependents that start on the
        // metadata record it while the unit is still being built.
        let stamp = fingerprint::new_stamp(&self.plan.units[unit].hash);
        let pipelines = self.invoker.pipelines(unit);
        let doc = self.plan.units[unit].mode == UnitMode::Doc;
        if doc {
            // What an earlier run wrote for the crate goes first, so that
            // the pages of items that are gone do not stay.
            for file in self.invoker.outputs(unit).map_err(|e| e.to_string())? {
                if let Some(dir) = file.path.parent()
                    && dir.is_dir()
                {
                    fs::remove_dir_all(dir)
                        .map_err(|e| format!("cannot remove `{}`: {e}", dir.display()))?;
                }
            }
        }
        let json_diagnostics = self.json_diagnostics();

        let mut cmd = invocation.command();
        cmd.stdin(Stdio::null()).stderr(Stdio::piped());
        self.req.priority.build_child(&mut cmd);
        if let Some(jobserver) = ctx.jobserver() {
            jobserver.configure(&mut cmd);
        }
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "could not execute process `{}` (never executed)\n\nCaused by:\n  {e}",
                invocation.display(false)
            )
        })?;
        let watch = ctx.watch(&child);
        let mut output = UnitOutput::new();
        let mut lines = LineSplitter::new();
        let mut on_line = |line: &str| {
            // As JSON every diagnostic goes out, the repeated ones too.
            let event = if json_diagnostics {
                output.line(line, &mut Dedupe::new(), self.req.color)
            } else {
                output.line(line, &mut lock(&self.dedupe), self.req.color)
            };
            match event {
                diag::Event::Print(_) if json_diagnostics && line.starts_with('{') => {
                    self.json_message(unit, line, Some(ctx));
                }
                diag::Event::Print(text) => self.send(Some(ctx), Event::Diagnostic { text }),
                // The metadata of a library is written: the libraries that
                // depend on it may be compiled from here on, against this
                // build of it. The stamp is there before they are.
                diag::Event::Artifact(artifact) if pipelines && artifact.emit == "metadata" => {
                    lock(&self.stamps)[unit] = Some(stamp.clone());
                    ctx.reached(METADATA);
                }
                _ => {}
            }
        };
        if let Some(mut stderr) = child.stderr.take() {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => lines.push(&buf[..n], &mut on_line),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            lines.finish(&mut on_line);
        }
        let status = child.wait();
        drop(watch);
        let status = status.map_err(|e| format!("cannot wait for the compiler: {e}"))?;
        let _ = fs::write(self.fingerprint_dir(unit).join("output"), output.recorded());
        if self.is_local(unit) || !status.success() {
            self.unit_warnings(unit, &output, Some(ctx));
        }
        lock(&self.unused_externs)[unit] = output.unused_externs.take();
        if !status.success() {
            if ctx.is_cancelled() {
                return Err(String::new());
            }
            let mut message = output.error_summary(&self.summary_name(unit));
            if doc {
                message = message.replacen("could not compile", "could not document", 1);
            }
            if output.errors == 0 {
                // Not a compile error: say how the compiler ended.
                message.push_str(&format!(
                    "\n\nCaused by:\n  process didn't exit successfully: `{}` ({status})",
                    invocation.display(false)
                ));
            }
            return Err(message);
        }

        for file in self.invoker.outputs(unit).map_err(|e| e.to_string())? {
            if file.required && !file.path.exists() {
                return Err(format!(
                    "the compiler did not write `{}` for {}",
                    file.path.display(),
                    self.summary_name(unit)
                ));
            }
        }
        let mut record = Record {
            invocation: fingerprint::invocation_hash(&invocation, &self.compiler.version.verbose),
            ..Record::default()
        };
        if doc {
            // `rustdoc` does not say what it read: every file of a local
            // package counts, as for cargo.
            if self.is_local(unit) {
                let dir = &self.req.packages[self.plan.units[unit].pkg].manifest.dir;
                record.package = Some(fingerprint::package_state(dir, Some(built_at)));
            }
            self.finish(unit, record, stamp)?;
            if !self.plan.units[unit].uplift {
                self.json_artifact(unit, false, Some(ctx));
            }
            return Ok(());
        }
        let dep_info = self.invoker.dep_info(unit);
        let info = DepInfo::read(&dep_info)
            .map_err(|e| format!("cannot read `{}`: {e}", dep_info.display()))?;
        for (name, value) in info.env {
            // What the build sets is part of the invocation already.
            if invocation.env_value(&name).is_none() {
                record.env.push((name, value));
            }
        }
        if self.is_local(unit) {
            for file in info.files {
                let path = invocation.cwd.join(file);
                let state = fingerprint::path_state(&path, Some(built_at));
                record.files.push((path, state));
            }
        }
        self.finish(unit, record, stamp)?;
        // A unit that is copied into place is announced once it is there.
        if !self.plan.units[unit].uplift {
            self.json_artifact(unit, false, Some(ctx));
        }
        Ok(())
    }

    fn run_script(&self, unit: usize, ctx: &JobCtx<'_>) -> JobResult {
        let of = &self.plan.units[unit];
        let package = &self.req.packages[of.pkg];
        let invocation = self.invocation(unit).map_err(|e| e.to_string())?;
        let built_at = self.prepare(unit)?;
        let run_dir = self.run_dir(unit);
        fs::create_dir_all(&run_dir)
            .map_err(|e| format!("cannot create `{}`: {e}", run_dir.display()))?;
        self.announce(ctx, &invocation);

        let mut cmd = invocation.command();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        self.req.priority.build_child(&mut cmd);
        if let Some(jobserver) = ctx.jobserver() {
            jobserver.configure(&mut cmd);
        }
        let label = package_label(package);
        let failed = |why: String| {
            format!("failed to run custom build command for `{label}`\n\nCaused by:\n  {why}")
        };
        let mut child = cmd.spawn().map_err(|e| {
            failed(format!(
                "could not execute process `{}` (never executed)\n  {e}",
                invocation.program.display()
            ))
        })?;
        let watch = ctx.watch(&child);
        let forward = self.req.verbosity >= Verbosity::VeryVerbose;
        let tag = format!("{} {}", package.id.name, package.id.version);
        // Both pipes are read at once: a script that fills one while the
        // other is waited on would never end.
        let collect = |mut pipe: Box<dyn Read + Send>| -> String {
            let mut text = String::new();
            let mut lines = LineSplitter::new();
            let mut on_line = |line: &str| {
                text.push_str(line);
                text.push('\n');
                if forward {
                    self.send(
                        Some(ctx),
                        Event::ScriptOutput {
                            package: tag.clone(),
                            line: line.to_string(),
                        },
                    );
                }
            };
            let mut buf = [0u8; 16 * 1024];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => lines.push(&buf[..n], &mut on_line),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            lines.finish(&mut on_line);
            text
        };
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let (stdout, stderr) = std::thread::scope(|scope| {
            let errors = scope.spawn(|| match stderr_pipe {
                Some(pipe) => collect(Box::new(pipe)),
                None => String::new(),
            });
            let out = match stdout_pipe {
                Some(pipe) => collect(Box::new(pipe)),
                None => String::new(),
            };
            (out, errors.join().unwrap_or_default())
        });
        let status = child.wait();
        drop(watch);
        let status = status.map_err(|e| failed(format!("cannot wait for the script: {e}")))?;
        let _ = fs::write(run_dir.join("stdout"), &stdout);
        let _ = fs::write(run_dir.join("stderr"), &stderr);
        let indent =
            |text: &str| -> String { text.lines().map(|line| format!("  {line}\n")).collect() };
        let streams = format!(
            "  --- stdout\n{}\n  --- stderr\n{}",
            indent(&stdout),
            indent(&stderr)
        );
        if !status.success() {
            if ctx.is_cancelled() {
                return Err(String::new());
            }
            return Err(failed(format!(
                "process didn't exit successfully: `{}` ({status})\n{}",
                invocation.program.display(),
                streams.trim_end()
            )));
        }
        let output = BuildOutput::parse(&stdout, &package.id.to_string())?;
        if package.kind.is_local() {
            self.script_warnings(unit, &output, Some(ctx));
        }
        if !output.errors.is_empty() {
            let errors: Vec<String> = output
                .errors
                .iter()
                .map(|e| format!("{}@{}: {e}", package.id.name, package.id.version))
                .collect();
            return Err(failed(format!(
                "the build script reported errors:\n  {}\n{}",
                errors.join("\n  "),
                streams.trim_end()
            )));
        }

        let mut record = Record {
            invocation: fingerprint::invocation_hash(&invocation, &self.compiler.version.verbose),
            out_dir: fingerprint::listing_hash(&self.invoker.out_dir(unit)),
            ..Record::default()
        };
        for path in &output.rerun_if_changed {
            let path = package.manifest.dir.join(path);
            let state = fingerprint::path_state(&path, Some(built_at));
            record.files.push((path, state));
        }
        for name in &output.rerun_if_env_changed {
            let value = std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
            record.env.push((name.clone(), value));
        }
        if !output.declares_rerun() && package.kind.is_local() {
            record.package = Some(fingerprint::package_state(
                &package.manifest.dir,
                Some(built_at),
            ));
        }
        lock(&self.outputs)[unit] = Some(Arc::new(output));
        let stamp = fingerprint::new_stamp(&of.hash);
        self.finish(unit, record, stamp)?;
        self.json_artifact(unit, false, Some(ctx));
        Ok(())
    }

    /// Puts the files of a unit in the profile directory under their plain
    /// names; `fresh` says whether the unit was up to date, for the JSON
    /// line that follows.
    fn uplift(&self, unit: usize, fresh: bool, ctx: &JobCtx<'_>) -> JobResult {
        let dir = self.invoker.uplift_dir(unit);
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))?;
        for file in self.invoker.outputs(unit).map_err(|e| e.to_string())? {
            let Some(name) = &file.uplift else {
                continue;
            };
            match fs::metadata(&file.path) {
                // Debug information on Apple platforms is a directory: it
                // stays with the unit.
                Ok(meta) if meta.is_dir() => continue,
                Ok(_) => {}
                Err(_) if !file.required => continue,
                Err(e) => return Err(format!("cannot find `{}`: {e}", file.path.display())),
            }
            link_or_copy(&file.path, &dir.join(name))?;
        }
        self.json_artifact(unit, fresh, Some(ctx));
        Ok(())
    }

    /// The files of a requested unit, where a user finds them.
    fn artifact(&self, unit: usize, fresh: bool) -> Result<Artifact> {
        let of = &self.plan.units[unit];
        let package = &self.req.packages[of.pkg];
        let target = &package.manifest.targets[of.target];
        let dir = self.invoker.uplift_dir(unit);
        let place = |path: PathBuf, uplift: Option<String>| match uplift {
            Some(name) if of.uplift => dir.join(name),
            _ => path,
        };
        let doctest = match of.mode {
            UnitMode::Doctest => Some(self.invocation(unit)?),
            _ => None,
        };
        let outputs = self.invoker.outputs(unit)?;
        let executable = self.invoker.executable(unit)?.and_then(|exe| {
            let file = outputs.iter().find(|f| f.path == exe)?;
            Some(place(file.path.clone(), file.uplift.clone()))
        });
        let files = outputs
            .into_iter()
            .filter(|f| f.kind == FileKind::Primary || of.mode.is_check())
            .map(|f| place(f.path, f.uplift))
            .collect();
        Ok(Artifact {
            package: package.id.clone(),
            target: target.name.clone(),
            kind: target.kind,
            test: of.mode.is_test(),
            files,
            executable,
            package_dir: package.manifest.dir.clone(),
            src_path: target.path.clone(),
            env: self.invoker.run_env(unit),
            fresh,
            doctest,
            doc: of.mode == UnitMode::Doc,
        })
    }
}

/// Makes `to` the same file as `from`: a hard link where the file system
/// allows, a copy otherwise. Nothing is done when `to` already is.
fn link_or_copy(from: &Path, to: &Path) -> JobResult {
    let describe = |what: &str, e: std::io::Error| {
        format!(
            "cannot {what} `{}` to `{}`: {e}",
            from.display(),
            to.display()
        )
    };
    let source = fs::metadata(from).map_err(|e| describe("read", e))?;
    if let Ok(existing) = fs::symlink_metadata(to) {
        let same = existing.is_file()
            && existing.len() == source.len()
            && existing.modified().ok() == source.modified().ok();
        if same {
            return Ok(());
        }
        if existing.is_dir() {
            fs::remove_dir_all(to).map_err(|e| describe("replace", e))?;
        } else {
            fs::remove_file(to).map_err(|e| describe("replace", e))?;
        }
    }
    if fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).map_err(|e| describe("copy", e))?;
    // The same time as the source says "already copied" next time.
    if let Ok(modified) = source.modified()
        && let Ok(file) = fs::File::options().write(true).open(to)
    {
        let _ = file.set_modified(modified);
    }
    Ok(())
}

/// Takes the lock of the target directory, telling `reporter` when it has
/// to wait for another build.
fn lock_target_dir(dir: &Path, reporter: &mut dyn Reporter) -> Result<fs::File> {
    let path = dir.join(LOCK_FILE);
    let file = fs::File::create(&path)
        .map_err(|e| Error::new(format!("cannot create `{}`: {e}", path.display())))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            reporter.report(Event::Blocking);
            file.lock()
                .map_err(|e| Error::new(format!("cannot lock `{}`: {e}", path.display())))?;
        }
        // A file system without locks: build unlocked, as cargo does.
        Err(fs::TryLockError::Error(_)) => {}
    }
    Ok(file)
}

fn drain(events: &Receiver<Event>, reporter: &mut dyn Reporter) {
    while let Ok(event) = events.try_recv() {
        reporter.report(event);
    }
}

enum Job {
    Unit(usize),
    Uplift,
}

/// Builds what `req` asks for and reports to `reporter`.
///
/// `Err` is for what keeps the build from starting or from being
/// understood: a request that does not hold together, a compiler that
/// cannot be run, a target directory that cannot be written. A unit that
/// fails to compile is not an `Err`: it is reported, and
/// [`Outcome::status`] says so.
pub fn build(req: &Request, reporter: &mut dyn Reporter) -> Result<Outcome> {
    let start = Instant::now();
    let compiler = query_compiler(req)?;
    let plan = Plan::new(req, &compiler)?;
    // The target directory, then the build directory when it is another:
    // always in this order, so that two builds cannot hold one each.
    let mut dirs = vec![&req.target_dir];
    if req.build_dir != req.target_dir {
        dirs.push(&req.build_dir);
    }
    let mut locks = Vec::new();
    for dir in dirs {
        fs::create_dir_all(dir)
            .map_err(|e| Error::new(format!("cannot create `{}`: {e}", dir.display())))?;
        let tag = dir.join("CACHEDIR.TAG");
        if !tag.exists() {
            let _ = fs::write(&tag, CACHEDIR_TAG);
        }
        locks.push(lock_target_dir(dir, reporter)?);
    }
    run(req, &plan, &compiler, reporter, start)
}

/// Runs a plan made for `req` and `compiler`. The target directory must be
/// held by the caller.
pub fn run(
    req: &Request,
    plan: &Plan,
    compiler: &Compiler,
    reporter: &mut dyn Reporter,
    start: Instant,
) -> Result<Outcome> {
    let (events, received) = mpsc::channel();
    let count = plan.units.len();
    let state = State {
        req,
        plan,
        compiler,
        invoker: Invoker::new(req, plan, compiler),
        outputs: Mutex::new(vec![None; count]),
        stamps: Mutex::new(vec![None; count]),
        dedupe: Mutex::new(Dedupe::new()),
        unused_externs: Mutex::new(vec![None; count]),
        warnings: AtomicUsize::new(0),
        events,
    };
    let verbose = req.verbosity >= Verbosity::Verbose;

    // What is up to date. A unit is only looked at when everything it
    // depends on is fresh: its command line may depend on what a build
    // script says, and it is built again anyway otherwise.
    let mut dirty: Vec<Option<Dirty>> = Vec::with_capacity(count);
    for unit in 0..count {
        let of = &plan.units[unit];
        let stale_dep = of.deps.iter().find(|dep| dirty[dep.unit].is_some());
        let verdict = match stale_dep {
            Some(dep) => {
                let dep_unit = &plan.units[dep.unit];
                let name = if dep_unit.pkg == of.pkg {
                    plan.describe(req, dep.unit)
                } else {
                    req.packages[dep_unit.pkg].id.name.clone()
                };
                Some(Dirty::Dependency(name))
            }
            // Nothing is made for documentation tests during the build.
            None if !of.mode.runs() => None,
            None => state.check_fresh(unit).err(),
        };
        if verdict.is_none() && of.mode.runs() {
            state.replay(unit);
            if !of.uplift {
                state.json_artifact(unit, true, None);
            }
        }
        dirty.push(verdict);
    }
    if verbose {
        let mut seen = HashSet::new();
        for unit in 0..count {
            let pkg = plan.units[unit].pkg;
            let package = plan.package_label(req, unit);
            let all_fresh = (0..count)
                .filter(|&other| plan.units[other].pkg == pkg)
                .all(|other| dirty[other].is_none());
            if all_fresh {
                if seen.insert(pkg) {
                    reporter.report(Event::Fresh { package });
                }
            } else if let Some(why) = &dirty[unit]
                && plan.units[unit].mode.runs()
            {
                reporter.report(Event::Dirty {
                    package,
                    unit: plan.describe(req, unit),
                    reason: why.to_string(),
                });
            }
        }
    }
    drain(&received, reporter);

    // The jobs: one per unit to build, one per unit to copy into place.
    let mut graph = Graph::new();
    let mut jobs: Vec<Job> = Vec::new();
    let mut unit_job: Vec<Option<JobId>> = vec![None; count];
    let mut uplift_job: Vec<Option<JobId>> = vec![None; count];
    for unit in 0..count {
        let of = &plan.units[unit];
        if dirty[unit].is_some() && of.mode.runs() {
            let mut deps = Vec::new();
            // The jobs whose metadata is all this one waits for.
            let mut metadata = Vec::new();
            for dep in &of.deps {
                let pipelined = matches!(dep.role, DepRole::Extern(_))
                    && state.invoker.only_needs_metadata(unit, dep.unit);
                if pipelined {
                    metadata.extend(unit_job[dep.unit]);
                } else {
                    deps.extend(unit_job[dep.unit]);
                }
                if dep.role == DepRole::Bin {
                    deps.extend(uplift_job[dep.unit]);
                }
            }
            if state.invoker.links(unit) {
                // What links needs the code of every library below it, and
                // a library it names may be done before one further down
                // is, having only waited for its metadata.
                let mut seen = HashSet::new();
                let mut stack: Vec<usize> = vec![unit];
                while let Some(at) = stack.pop() {
                    for dep in &plan.units[at].deps {
                        if matches!(dep.role, DepRole::Extern(_)) && seen.insert(dep.unit) {
                            deps.extend(unit_job[dep.unit]);
                            stack.push(dep.unit);
                        }
                    }
                }
            }
            let state = &state;
            let job = graph.add(state.label(unit), Weight::Heavy, &deps, move |ctx| {
                if state.plan.units[unit].mode == UnitMode::RunBuildScript {
                    state.run_script(unit, ctx)
                } else {
                    state.compile(unit, ctx)
                }
            });
            for on in metadata {
                graph.depend_at(job, on, METADATA);
            }
            unit_job[unit] = Some(job);
            jobs.push(Job::Unit(unit));
        }
        if of.uplift {
            let deps: Vec<JobId> = unit_job[unit].into_iter().collect();
            let state = &state;
            let name = format!("{} (copy)", state.label(unit));
            let fresh = dirty[unit].is_none();
            let job = graph.add(name, Weight::Light, &deps, move |ctx| {
                state.uplift(unit, fresh, ctx)
            });
            uplift_job[unit] = Some(job);
            jobs.push(Job::Uplift);
        }
    }

    // The packages said to be compiled, checked or documented: each once
    // for each of the three.
    let mut announced: HashSet<(usize, u8)> = HashSet::new();
    // The units running, as the progress bar names them.
    let mut active: Vec<(JobId, String)> = Vec::new();
    // When things happened, for `--timings`.
    let mut timings: Vec<(JobId, UnitTiming)> = Vec::new();
    let mut holds: Vec<Hold> = Vec::new();
    let mut holding = false;
    let mut on_event = |event: sched::Event<'_>, progress: &sched::Progress| {
        drain(&received, reporter);
        let now = start.elapsed().as_secs_f64();
        match event {
            sched::Event::Started { job, .. } => {
                if let Job::Unit(unit) = jobs[job.index()] {
                    let run = match plan.units[unit].mode {
                        UnitMode::RunBuildScript => " run",
                        _ => "",
                    };
                    timings.push((
                        job,
                        UnitTiming {
                            package: {
                                let id = &req.packages[plan.units[unit].pkg].id;
                                format!("{} v{}", id.name, id.version)
                            },
                            unit: format!("{}{run}", plan.describe(req, unit)),
                            start: now,
                            metadata: None,
                            end: now,
                            ok: false,
                        },
                    ));
                    let of = &plan.units[unit];
                    let package = plan.package_label(req, unit);
                    if of.mode == UnitMode::Doc {
                        if announced.insert((of.pkg, 1)) {
                            reporter.report(Event::Documenting { package });
                        }
                    } else if announced.insert((of.pkg, 0)) {
                        reporter.report(Event::Compiling {
                            package,
                            check: of.mode.is_check(),
                        });
                    }
                    active.push((job, plan.short_name(req, unit)));
                    reporter.report(Event::Progress {
                        done: progress.done(),
                        total: progress.total,
                        active: active.iter().map(|(_, name)| name.clone()).collect(),
                    });
                }
            }
            // What a job said, or that the dependents of a library may
            // start: nothing to show beyond what was drained above.
            sched::Event::Message { .. } => {}
            sched::Event::Reached { job, .. } => {
                if let Some((_, timing)) = timings.iter_mut().find(|(of, _)| *of == job) {
                    timing.metadata = Some(now);
                }
            }
            sched::Event::Finished { job, error, .. } => {
                if let Some((_, timing)) = timings.iter_mut().find(|(of, _)| *of == job) {
                    timing.end = now;
                    timing.ok = error.is_none();
                }
                if let Some(text) = error.filter(|text| !text.is_empty()) {
                    reporter.report(Event::Error {
                        text: text.to_string(),
                    });
                }
                active.retain(|(running, _)| *running != job);
                reporter.report(Event::Progress {
                    done: progress.done(),
                    total: progress.total,
                    active: active.iter().map(|(_, name)| name.clone()).collect(),
                });
            }
            sched::Event::Waiting { held, hold } => {
                let (why, available) = match hold {
                    sched::Hold::Memory { available, .. } => ("not enough memory", Some(available)),
                    sched::Hold::Jobserver => ("no job token", None),
                };
                let memory = available.is_some();
                match holds.last_mut() {
                    Some(last) if holding && last.memory == memory => {
                        last.end = now;
                        last.held = last.held.max(held);
                    }
                    _ => {
                        if let Some(last) = holds.last_mut().filter(|_| holding) {
                            last.end = now;
                        }
                        holds.push(Hold {
                            start: now,
                            end: now,
                            memory,
                            held,
                        });
                    }
                }
                holding = true;
                reporter.report(Event::Waiting {
                    held,
                    why: why.to_string(),
                    available,
                });
            }
            sched::Event::Resumed => {
                if let Some(last) = holds.last_mut().filter(|_| holding) {
                    last.end = now;
                }
                holding = false;
                reporter.report(Event::Resumed)
            }
            sched::Event::Interrupted(_) => reporter.report(Event::Interrupted),
        }
    };
    let jobserver = Jobserver::for_build(req.sched.jobs.max(1));
    let report = Scheduler::new(req.sched.clone())
        .jobserver(jobserver)
        .run(graph, &mut on_event)
        .map_err(|e| Error::new(e.to_string()))?;
    drain(&received, reporter);

    let elapsed = start.elapsed().as_secs_f64();
    if let Some(last) = holds.last_mut().filter(|_| holding) {
        last.end = elapsed;
    }
    let mut status = match report.outcome {
        sched::Outcome::Success => Status::Success,
        sched::Outcome::Failed => Status::Failed,
        sched::Outcome::Interrupted(_) => Status::Interrupted,
    };
    let mut exit_code = report.exit_code();
    if status != Status::Interrupted {
        let said = lock(&state.unused_externs);
        let width = crate::ui::terminal_width();
        for found in unused::find(req, plan, compiler, &said) {
            let package = &req.packages[found.package].manifest;
            let Some(shown) = found.show(package, &req.workspace_root, req.color, width) else {
                continue;
            };
            if shown.error && status == Status::Success {
                status = Status::Failed;
                exit_code = 101;
            }
            reporter.report(Event::Unused {
                text: shown.text,
                summary: shown.summary,
                error: shown.error,
            });
        }
    }
    let mut rebuilt = Vec::new();
    for (unit, job) in unit_job.iter().enumerate() {
        if let Some(job) = job
            && report.status[job.index()] == sched::Status::Ok
        {
            rebuilt.push(state.label(unit));
        }
    }
    if req.json.is_some() {
        reporter.report(Event::Json {
            line: message::build_finished(status == Status::Success),
        });
    }
    let mut artifacts = Vec::new();
    if status == Status::Success {
        for &root in &plan.roots {
            artifacts.push(state.artifact(root, dirty[root].is_none())?);
        }
        let query = ProfileQuery {
            package_name: "",
            package_version: "0.0.0",
            is_member: true,
            for_host: false,
            is_local: true,
        };
        let profile = req
            .profiles
            .resolve(&req.profile, &query)
            .map_err(Error::new)?;
        reporter.report(Event::Finished {
            profile: req.profile.clone(),
            optimized: profile.opt_level != "0",
            debuginfo: profile.debug != DebugInfo::None,
            elapsed: start.elapsed(),
        });
    }
    Ok(Outcome {
        status,
        exit_code,
        artifacts,
        rebuilt,
        units: count,
        fresh: dirty.iter().filter(|verdict| verdict.is_none()).count(),
        warnings: state.warnings.load(Ordering::Relaxed),
        timings: timings.into_iter().map(|(_, timing)| timing).collect(),
        holds,
        elapsed,
    })
}
