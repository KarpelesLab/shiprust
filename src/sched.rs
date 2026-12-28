//! Runs the jobs of a build in dependency order, as many at once as the machine can take.
//!
//! The planner of a build describes it as a [`Graph`] of jobs: each has a
//! name, the jobs it depends on, a [`Weight`] and the work itself, a closure
//! that typically starts a compiler or a build script and waits for it. A
//! [`Scheduler`] runs the graph and reports what happens through a callback,
//! from which the caller prints its `Compiling foo v1.0` lines and draws its
//! progress bar.
//!
//! ```ignore
//! let jobserver = Jobserver::for_build(options.jobs);
//! let mut graph = Graph::new();
//! let script = graph.add("build script of foo", Weight::Heavy, &[], |ctx| {
//!     let mut cmd = Command::new("rustc");
//!     // ...
//!     if let Some(jobserver) = ctx.jobserver() {
//!         jobserver.configure(&mut cmd);
//!     }
//!     let mut child = cmd.spawn().map_err(|e| e.to_string())?;
//!     let _watch = ctx.watch(&child);
//!     let status = child.wait().map_err(|e| e.to_string())?;
//!     if status.success() { Ok(()) } else { Err(format!("rustc: {status}")) }
//! });
//! graph.add("foo", Weight::Heavy, &[script], |ctx| /* ... */ Ok(()));
//! let report = Scheduler::new(options)
//!     .jobserver(jobserver)
//!     .run(graph, &mut |event, progress| { /* print */ })?;
//! std::process::exit(report.exit_code());
//! ```
//!
//! # How many jobs run
//!
//! A [`Weight::Heavy`] job is a process that takes a CPU and memory: a
//! compilation, a link, a build script. At most `jobs` of them run at once
//! (`-j`; by default the number of logical CPUs), each of them holds a token
//! of the [`Jobserver`] they share with their own threads and sub-makes, and
//! each one after the first has to pass the memory gate below. A
//! [`Weight::Light`] job is a step that takes neither, such as copying a
//! file into place: those start as soon as they are ready, whatever the
//! limits (only so many at once that the build does not turn into thousands
//! of threads).
//!
//! # The memory gate
//!
//! Before each heavy job after the first, the scheduler reads the available
//! memory ([`crate::mem`]). If it does not hold one `mem-per-job` on top of
//! what is reserved for the jobs started in the last seconds, the job is not
//! started: the scheduler waits for a running job to finish or for a
//! quarter of a second, and looks again. The rule and the reasons for its
//! constants are in [`gate`]. One job always runs, so a build makes progress
//! however short of memory the machine is. Memory is read once per job
//! started and nothing is polled while nothing is held back.
//!
//! What is held back, and why, is reported ([`Event::Waiting`]) for the
//! caller's status line.
//!
//! The settings, in the `[ship]` table of a cargo `config.toml` (or as the
//! environment variable in parentheses), which [`Options::from_config`]
//! reads:
//!
//! - `mem-per-job` (`SHIP_MEM_PER_JOB`), the one of [`crate::mem`]: the
//!   memory to count for a job. Default `"1.5G"`; `false` or `0` turns the
//!   gate off.
//! - `pipelining` (`SHIP_PIPELINING`): whether jobs that wait for a
//!   milestone of a job start when it is reached (see
//!   [Milestones](self#milestones)), which for a build is whether the
//!   dependents of a library start when its metadata is written. Default
//!   `true`; `false` makes them wait for the job to end.
//!
//! # Order
//!
//! Among the jobs that are ready, the one started first is the one with the
//! longest chain of heavy jobs depending on it, then the one with the most
//! direct dependents, then the one that was added to the graph first.
//!
//! The longest chain is what bounds the duration of a build with enough
//! processors, so the jobs on it must never wait behind jobs that are not
//! (this is the "highest level first" rule, which is optimal for jobs of
//! equal length on a tree and a good heuristic otherwise; cargo orders by
//! the number of jobs that transitively depend on a job, which is close in
//! effect, and costs a set per job to compute). The number of dependents
//! favours what makes the most jobs ready, keeping the queue wide. The
//! order of insertion makes the whole order a total one that depends on the
//! graph alone: two builds of the same graph start their jobs in the same
//! order, as far as the time each job takes allows.
//!
//! # Milestones
//!
//! A job usually has something to give before it is over: a compiler has
//! written the metadata of a library long before it has generated its
//! code, and that is all the compilers of most dependents read. A
//! [`Milestone`] is a name for such a point. A dependency can be declared
//! on a milestone of a job rather than on its end ([`Graph::depend_at`]),
//! and the work of the job says when it has reached it
//! ([`JobCtx::reached`]): the jobs that waited for nothing else become
//! ready at once, while the job goes on running. Nothing else changes for
//! the job: it keeps its slot and its jobserver token, it counts for the
//! memory gate and in [`Progress::running`] until it returns, and the jobs
//! that depend on it plainly ([`Graph::add`], [`Graph::depend`]) wait for
//! it to succeed. What the milestones mean is the caller's business: the
//! scheduler only compares them.
//!
//! - A job that succeeds has reached all of its milestones, signalled or
//!   not: a dependency on a milestone is never harder to satisfy than a
//!   plain one.
//! - A milestone reached stays reached, whatever becomes of the job: what
//!   it stood for was there when it was signalled. See below for a job
//!   that fails afterwards.
//! - With [`Options::pipelining`] off, a dependency on a milestone is a
//!   plain dependency: the same graph runs in the stricter order, which is
//!   the switch to tell whether an oddity comes from the overlap.
//!
//! [`Event::Reached`] tells the caller.
//!
//! # Failure
//!
//! When a job fails, no further job is started and the ones running are
//! left to finish, as cargo does; with [`Options::keep_going`], everything
//! that does not depend on a failed job still runs. A job that panics has
//! failed. The [`Report`] says what became of each job.
//!
//! A job that fails after it signalled a milestone is a failed job like
//! any other: the jobs that waited for its end are not run. The jobs that
//! only waited for the milestone are another matter, for what they needed
//! was there and is not taken back. Those already running are left to
//! finish, and may well succeed (cargo does the same with the dependents
//! of a library whose code generation fails after its metadata was
//! written: stopping them would save little and lose their diagnostics);
//! the build has failed all the same. Those not yet started are not
//! started, as nothing is after a failure; with
//! [`Options::keep_going`] they run, being jobs that do not depend on
//! anything that failed: every dependency they declared was satisfied. A
//! caller for whom the end of the job matters to some dependent must say
//! so with a plain dependency.
//!
//! # Interruption
//!
//! While it runs, the scheduler listens to Ctrl-C (`SIGINT`), `SIGTERM` and
//! `SIGHUP`; on Windows to Ctrl-C and to the console being closed. On the
//! first one it starts nothing more, sends `SIGTERM` to every process the
//! jobs have registered with [`JobCtx::watch`] (a Ctrl-C at the terminal has
//! reached them already, a `kill` of `ship` alone has not), waits for the
//! jobs to return and reports [`Outcome::Interrupted`], for the caller to
//! exit with the conventional status ([`Report::exit_code`]). Processes
//! that are still there after [`Options::kill_after`] (3 seconds), or when a
//! second signal comes, are killed. Since the jobs wait for their processes
//! before they return, none is left behind, running or as a zombie.
//!
//! What this cannot reach: the processes of a job that registered none, and
//! the grandchildren (a linker started by rustc, a compiler started by a
//! build script) of a process that was killed rather than interrupted from
//! the terminal. On Windows nothing is sent before the kill: a console
//! event reaches every process of the console by itself.

pub mod gate;
pub mod jobserver;
mod signals;

pub use gate::Gate;
pub use jobserver::Jobserver;
pub use signals::Cause;

use crate::config::Config;
use crate::mem::Memory;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often the scheduler looks for a jobserver token while it has a job
/// to start, a free slot and no token: that is, while the compilers running
/// hold every token for their threads. Tokens come back from other
/// processes, so there is nothing to wait on but the time; 20 ms is nothing
/// against the start of a compiler, and one read that does not wait is
/// nothing against a machine with every CPU busy.
const TOKEN_POLL: Duration = Duration::from_millis(20);

/// The most light jobs running at once, when that is more than `jobs`.
const LIGHT_JOBS: usize = 16;

/// Names a job of a [`Graph`]: what [`Graph::add`] returns. Jobs are
/// numbered from 0 in the order they were added; [`JobId::index`] is that
/// number, and the index of the job in [`Report::status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(usize);

impl JobId {
    /// The position of the job in the order of insertion.
    pub fn index(self) -> usize {
        self.0
    }
}

/// How much of the machine a job takes while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weight {
    /// A process that takes a CPU and memory: a compilation, a link, a
    /// build script. Counted against `jobs`, the jobserver and the memory
    /// gate.
    Heavy,
    /// A step that takes next to nothing, such as copying or linking a
    /// file. Not counted against anything.
    Light,
}

/// What a job returns: `Err` with the message to show when it failed.
pub type JobResult = Result<(), String>;

/// A point in the work of a job that other jobs may wait for instead of
/// its end, by the name the caller gives it (`Milestone("metadata")`): see
/// the [module documentation](self#milestones). Two milestones are the
/// same when their names are; the milestones of different jobs have
/// nothing to do with one another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Milestone(pub &'static str);

impl fmt::Display for Milestone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

type Work<'a> = Box<dyn FnOnce(&JobCtx<'_>) -> JobResult + Send + 'a>;

/// What a job waits for: a job, and the milestone of it that is enough;
/// `None` for its end.
type Edge = (usize, Option<Milestone>);

struct Node<'a> {
    name: String,
    weight: Weight,
    deps: Vec<Edge>,
    work: Work<'a>,
}

/// The jobs of a build and what each depends on.
///
/// The work of a job may borrow from the caller (`'a`): the scheduler runs
/// it on threads that end before [`Scheduler::run`] returns.
#[derive(Default)]
pub struct Graph<'a> {
    nodes: Vec<Node<'a>>,
}

impl<'a> Graph<'a> {
    /// An empty graph.
    pub fn new() -> Graph<'a> {
        Graph::default()
    }

    /// Adds a job: `name` is what events and the report call it, `deps` the
    /// jobs that must have succeeded before it starts, and `work` what it
    /// does, on a thread of its own. See [`JobCtx`] for what the work is
    /// given.
    ///
    /// The order jobs are added in is the last criterion of the order they
    /// are started in: see the [module documentation](self).
    pub fn add(
        &mut self,
        name: impl Into<String>,
        weight: Weight,
        deps: &[JobId],
        work: impl FnOnce(&JobCtx<'_>) -> JobResult + Send + 'a,
    ) -> JobId {
        self.nodes.push(Node {
            name: name.into(),
            weight,
            deps: deps.iter().map(|dep| (dep.0, None)).collect(),
            work: Box::new(work),
        });
        JobId(self.nodes.len() - 1)
    }

    /// Makes `job` depend on `on` as well, for the dependencies that are
    /// only known once both jobs exist. A cycle made this way is found by
    /// [`Scheduler::run`].
    ///
    /// # Panics
    ///
    /// If `job` is not a job of this graph.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn depend(&mut self, job: JobId, on: JobId) {
        self.nodes[job.0].deps.push((on.0, None));
    }

    /// Makes `job` depend on `on` having reached `milestone`: `job` may
    /// start as soon as the work of `on` has said so
    /// ([`JobCtx::reached`]), while `on` is still running, or when `on`
    /// has succeeded without saying so. See the
    /// [module documentation](self#milestones).
    ///
    /// A job that depends on another both plainly and on a milestone waits
    /// for its end; one that depends on several milestones of a job waits
    /// for all of them.
    ///
    /// # Panics
    ///
    /// If `job` is not a job of this graph.
    pub fn depend_at(&mut self, job: JobId, on: JobId, milestone: Milestone) {
        self.nodes[job.0].deps.push((on.0, Some(milestone)));
    }

    /// The number of jobs.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether there is no job at all.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

/// A graph that cannot be run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    /// A job depends on a [`JobId`] that is not of this graph.
    UnknownDependency {
        /// The name of the job.
        job: String,
    },
    /// Jobs depend on one another in a circle: the names of jobs that are
    /// on a cycle or depend on one.
    Cycle(Vec<String>),
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphError::UnknownDependency { job } => {
                write!(f, "job `{job}` depends on a job that does not exist")
            }
            GraphError::Cycle(names) => {
                write!(f, "jobs depend on one another: {}", names.join(", "))
            }
        }
    }
}

impl std::error::Error for GraphError {}

/// What the scheduler is told to do.
#[derive(Debug, Clone)]
pub struct Options {
    /// The most heavy jobs running at once: `-j`. At least 1 is used.
    pub jobs: usize,
    /// Whether to go on, after a job failed, with every job that does not
    /// depend on it: `--keep-going`.
    pub keep_going: bool,
    /// The memory to count for a heavy job, in bytes; `None` turns the
    /// memory gate off.
    pub mem_per_job: Option<u64>,
    /// Whether to listen to Ctrl-C, `SIGTERM` and `SIGHUP` while running.
    pub signals: bool,
    /// The time a job is given to claim its memory: [`gate::RAMP`].
    pub ramp: Duration,
    /// How often memory is read again while jobs are held: [`gate::POLL`].
    pub poll: Duration,
    /// How long after an interruption the processes still running are
    /// killed.
    pub kill_after: Duration,
    /// Whether a dependency on a [`Milestone`] is satisfied when the
    /// milestone is reached, which lets a job and the jobs that wait for
    /// its milestone run at once; `false` makes every such dependency a
    /// plain one, satisfied when the job has succeeded.
    pub pipelining: bool,
}

impl Default for Options {
    /// One job per logical CPU, the default `mem-per-job`.
    fn default() -> Options {
        Options {
            jobs: std::thread::available_parallelism().map_or(1, |n| n.get()),
            keep_going: false,
            mem_per_job: Some(crate::mem::DEFAULT_MEM_PER_JOB),
            signals: true,
            ramp: gate::RAMP,
            poll: gate::POLL,
            kill_after: Duration::from_secs(3),
            pipelining: true,
        }
    }
}

impl Options {
    /// The defaults, with `[ship] mem-per-job` and `[ship] pipelining`
    /// from the configuration.
    pub fn from_config(cfg: &Config) -> Options {
        Options {
            mem_per_job: crate::mem::mem_per_job(cfg),
            pipelining: pipelining(cfg),
            ..Options::default()
        }
    }
}

/// `[ship] pipelining` (`SHIP_PIPELINING`): `true` unless it is set to
/// `false`. A value that is neither is reported in a warning and taken for
/// `true`.
fn pipelining(cfg: &Config) -> bool {
    match cfg.ship("pipelining") {
        None => true,
        Some(value) => cfg.ship_bool("pipelining").unwrap_or_else(|| {
            let shown = match &value {
                toml::Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            eprintln!("ship: warning: ignoring invalid [ship] pipelining = {shown}");
            true
        }),
    }
}

/// Why jobs that are ready, with a slot free for them, are not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// The memory gate: `available` bytes are there and `needed` bytes are
    /// what starting another job takes.
    Memory {
        /// The memory available when last read, in bytes.
        available: u64,
        /// What the next job needs to be available, in bytes: one
        /// `mem-per-job` and the reserve for the jobs started lately.
        needed: u64,
    },
    /// The jobserver has no token: the processes of the build hold them
    /// all, for their threads.
    Jobserver,
}

/// Something that happened in a build, as given to the callback of
/// [`Scheduler::run`] together with the [`Progress`] after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event<'a> {
    /// A job was started.
    Started {
        /// The job.
        job: JobId,
        /// Its name.
        name: &'a str,
    },
    /// A job said something: [`JobCtx::message`]. Messages of one job come
    /// in the order it sent them, and before its `Finished`.
    Message {
        /// The job.
        job: JobId,
        /// Its name.
        name: &'a str,
        /// What it said.
        text: &'a str,
    },
    /// A job that is still running reached a milestone
    /// ([`JobCtx::reached`]): the jobs that waited for it may start. Sent
    /// once per milestone of a job, before its `Finished`, and not for the
    /// milestones a job never signalled.
    Reached {
        /// The job.
        job: JobId,
        /// Its name.
        name: &'a str,
        /// The milestone.
        milestone: Milestone,
    },
    /// A job returned.
    Finished {
        /// The job.
        job: JobId,
        /// Its name.
        name: &'a str,
        /// The message it failed with; `None` when it succeeded.
        error: Option<&'a str>,
    },
    /// Jobs are held back. Sent when that begins and again whenever what
    /// is said here changes, which for memory is about every
    /// [`Options::poll`].
    Waiting {
        /// How many jobs would be running were it not for the hold.
        held: usize,
        /// What holds them.
        hold: Hold,
    },
    /// Nothing is held back any more.
    Resumed,
    /// The build was asked to stop: nothing more is started, and the
    /// processes of the jobs running were told to end.
    Interrupted(Cause),
}

/// Where a build stands. `ok + failed + skipped + running` and the jobs not
/// yet started add up to `total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    /// The number of jobs in the graph.
    pub total: usize,
    /// Jobs that ran and succeeded.
    pub ok: usize,
    /// Jobs that ran and failed.
    pub failed: usize,
    /// Jobs that will not run, because a job they depend on failed.
    pub skipped: usize,
    /// Jobs running now, heavy and light: started and not returned, those
    /// that have reached a milestone included.
    pub running: usize,
}

impl Progress {
    /// Jobs that are over, one way or another.
    pub fn done(&self) -> usize {
        self.ok + self.failed + self.skipped
    }
}

/// What became of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// It ran and succeeded.
    Ok,
    /// It ran and failed.
    Failed,
    /// It was not run: a job it waited for failed, or the build stopped
    /// before its turn (after a failure, or interrupted).
    Skipped,
}

/// How a build ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Every job ran and succeeded.
    Success,
    /// At least one job failed.
    Failed,
    /// The build was asked to stop before it was over. Jobs may have
    /// failed too, of their own or for being interrupted.
    Interrupted(Cause),
}

/// A job that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The job.
    pub job: JobId,
    /// Its name.
    pub name: String,
    /// The message it returned, or the one of its panic.
    pub error: String,
}

/// What a build did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// How it ended.
    pub outcome: Outcome,
    /// What became of each job, by [`JobId::index`].
    pub status: Vec<Status>,
    /// The jobs that failed, in the order they did.
    pub failures: Vec<Failure>,
}

impl Report {
    /// The status for the process to exit with: 0 for a success, 101 for a
    /// failure as cargo has it, and for an interruption 128 plus the number
    /// of the signal, as a shell reports a program that died of it (130 for
    /// Ctrl-C, 143 for `SIGTERM`, 129 for `SIGHUP`).
    pub fn exit_code(&self) -> i32 {
        match self.outcome {
            Outcome::Success => 0,
            Outcome::Failed => 101,
            Outcome::Interrupted(Cause::Interrupt | Cause::Cancelled) => 130,
            Outcome::Interrupted(Cause::Terminate) => 143,
            Outcome::Interrupted(Cause::Hangup) => 129,
        }
    }

    /// The jobs with the given status.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn jobs(&self, status: Status) -> impl Iterator<Item = JobId> + '_ {
        self.status
            .iter()
            .enumerate()
            .filter(move |(_, s)| **s == status)
            .map(|(index, _)| JobId(index))
    }
}

enum Msg {
    Done(usize, JobResult),
    Reached(usize, Milestone),
    Message(usize, String),
    Cancel(Cause),
}

/// What the jobs and the scheduler share.
struct Shared {
    /// The build was asked to stop.
    cancelled: AtomicBool,
    /// The processes still running are to be killed, not asked.
    killing: AtomicBool,
    /// The processes the jobs are waiting for.
    children: Mutex<Vec<u32>>,
    jobserver: Option<Jobserver>,
}

impl Shared {
    fn children(&self) -> MutexGuard<'_, Vec<u32>> {
        self.children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Ends one process: asks, or kills when asking is over.
    fn end(&self, pid: u32) {
        if self.killing.load(Ordering::SeqCst) {
            let _ = oscall::process::kill(pid);
        } else {
            terminate(pid);
        }
    }

    /// Ends every process registered, in the way that is current.
    fn end_all(&self) {
        for &pid in self.children().iter() {
            self.end(pid);
        }
    }
}

/// Asks a process to end.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn terminate(pid: u32) {
    use oscall::process::unix::{SIGTERM, send_signal};
    let _ = send_signal(pid, SIGTERM);
}

/// Windows has nothing to ask one process with; the console event that
/// interrupted the build went to all of them.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn terminate(_pid: u32) {}

/// What the work of a job is given: the way to tell the scheduler things
/// and to learn from it.
pub struct JobCtx<'s> {
    job: usize,
    shared: &'s Shared,
    tx: Sender<Msg>,
}

impl JobCtx<'_> {
    /// The job this is.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn id(&self) -> JobId {
        JobId(self.job)
    }

    /// Whether the build was asked to stop. A job that waits for something
    /// other than a process registered with [`watch`](JobCtx::watch) should
    /// look at this now and then and return when it is set; what it returns
    /// then does not matter much, the build is reported as interrupted.
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancelled.load(Ordering::SeqCst)
    }

    /// Reports a line of output, a warning or a step of progress: it
    /// reaches the callback of [`Scheduler::run`] as an [`Event::Message`],
    /// on the thread that called `run`.
    pub fn message(&self, text: impl Into<String>) {
        let _ = self.tx.send(Msg::Message(self.job, text.into()));
    }

    /// Tells the scheduler that the job has reached `milestone`: the jobs
    /// that depend on it with [`Graph::depend_at`] and wait for nothing
    /// else may start now, while this one goes on. To be called when what
    /// the milestone stands for is there for good, since it is not taken
    /// back; calling it again, or for a milestone nothing waits for, does
    /// nothing. See the [module documentation](self#milestones).
    pub fn reached(&self, milestone: Milestone) {
        let _ = self.tx.send(Msg::Reached(self.job, milestone));
    }

    /// The jobserver of the build, to configure the commands of the job
    /// with ([`Jobserver::configure`]); `None` when there is none.
    pub fn jobserver(&self) -> Option<&Jobserver> {
        self.shared.jobserver.as_ref()
    }

    /// Registers a process the job has started and is going to wait for,
    /// so that the scheduler can end it when the build is interrupted. If
    /// the build was interrupted already, it is ended at once.
    ///
    /// Keep what is returned until the process has been waited for, and
    /// drop it right after: from then on its identifier may name another
    /// process.
    pub fn watch(&self, child: &std::process::Child) -> Watch<'_> {
        self.watch_pid(child.id())
    }

    /// As [`watch`](JobCtx::watch), for a process known by its identifier.
    pub fn watch_pid(&self, pid: u32) -> Watch<'_> {
        // Registered under the lock the scheduler ends processes under: a
        // process is either seen by that pass or ended here.
        let mut children = self.shared.children();
        children.push(pid);
        if self.is_cancelled() {
            self.shared.end(pid);
        }
        Watch {
            shared: self.shared,
            pid,
        }
    }
}

/// A process registered with [`JobCtx::watch`], until this is dropped.
pub struct Watch<'s> {
    shared: &'s Shared,
    pid: u32,
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        let mut children = self.shared.children();
        if let Some(at) = children.iter().position(|&pid| pid == self.pid) {
            children.swap_remove(at);
        }
    }
}

#[derive(Default)]
struct CancelSlot {
    /// Asked for before the build was running.
    pending: Option<Cause>,
    /// The build that is running.
    tx: Option<Sender<Msg>>,
}

/// Asks the build of a [`Scheduler`] to stop, from any thread: the effect
/// is that of a signal, with [`Cause::Cancelled`]. Asked before the build
/// runs, it stops it as it starts; asked twice, it kills the processes at
/// once, as a second signal does.
#[derive(Clone, Default)]
pub struct Canceller(Arc<Mutex<CancelSlot>>);

impl Canceller {
    fn slot(&self) -> MutexGuard<'_, CancelSlot> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Asks the build to stop.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn cancel(&self) {
        self.send(Cause::Cancelled);
    }

    fn send(&self, cause: Cause) {
        let mut slot = self.slot();
        match &slot.tx {
            Some(tx) => {
                let _ = tx.send(Msg::Cancel(cause));
            }
            None => slot.pending = Some(cause),
        }
    }
}

/// Runs a [`Graph`]: see the [module documentation](self).
pub struct Scheduler {
    options: Options,
    memory: Memory,
    clock: Box<dyn Fn() -> Duration + Send>,
    jobserver: Option<Jobserver>,
    canceller: Canceller,
}

impl Scheduler {
    /// A scheduler that reads the memory of this machine and the real
    /// time, and has no jobserver.
    pub fn new(options: Options) -> Scheduler {
        let start = Instant::now();
        Scheduler {
            options,
            memory: Memory::system(),
            clock: Box::new(move || start.elapsed()),
            jobserver: None,
            canceller: Canceller::default(),
        }
    }

    /// Reads the available memory from `memory` instead.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn memory(mut self, memory: Memory) -> Scheduler {
        self.memory = memory;
        self
    }

    /// Reads the time from `clock` instead: the time since a moment of its
    /// choosing, never decreasing. It dates the start of jobs for the
    /// memory gate and nothing else: how long the scheduler sleeps is not
    /// measured on it.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn clock(mut self, clock: impl Fn() -> Duration + Send + 'static) -> Scheduler {
        self.clock = Box::new(clock);
        self
    }

    /// The jobserver the heavy jobs take their tokens from, and that
    /// [`JobCtx::jobserver`] gives to the jobs: usually
    /// [`Jobserver::for_build`] with the same `jobs`.
    pub fn jobserver(mut self, jobserver: Option<Jobserver>) -> Scheduler {
        self.jobserver = jobserver;
        self
    }

    /// A handle to stop the build with.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    /// Runs the jobs of `graph` and returns when none is running any more:
    /// when all are done, or after a failure or an interruption, once the
    /// jobs that were running have returned.
    ///
    /// `on_event` is called on this thread for everything that happens,
    /// with the progress of the build after the event.
    pub fn run(
        self,
        graph: Graph<'_>,
        on_event: &mut dyn FnMut(Event<'_>, &Progress),
    ) -> Result<Report, GraphError> {
        let plan = Plan::new(&graph, self.options.pipelining)?;
        let (tx, rx) = mpsc::channel();
        let shared = Shared {
            cancelled: AtomicBool::new(false),
            killing: AtomicBool::new(false),
            children: Mutex::new(Vec::new()),
            jobserver: self.jobserver,
        };
        {
            let mut slot = self.canceller.slot();
            if let Some(cause) = slot.pending.take() {
                let _ = tx.send(Msg::Cancel(cause));
            }
            slot.tx = Some(tx.clone());
        }
        let _signals = self.options.signals.then(|| {
            let canceller = self.canceller.clone();
            signals::subscribe(Box::new(move |cause| canceller.send(cause)))
        });
        let total = graph.nodes.len();
        let mut names = Vec::with_capacity(total);
        let mut works = Vec::with_capacity(total);
        for node in graph.nodes {
            names.push(node.name);
            works.push(Some(node.work));
        }
        let jobs = self.options.jobs.max(1);
        let run = Run {
            gate: match self.options.mem_per_job {
                None | Some(0) => None,
                Some(mem_per_job) => Some(Gate {
                    mem_per_job,
                    ramp: self.options.ramp,
                }),
            },
            jobs,
            light_jobs: jobs.max(LIGHT_JOBS),
            options: self.options,
            memory: self.memory,
            clock: self.clock,
            shared: &shared,
            names: &names,
            plan,
            works,
            tx,
            rx,
            on_event,
            state: vec![State::Waiting; total],
            reached: vec![Vec::new(); total],
            ready_heavy: BinaryHeap::new(),
            ready_light: BinaryHeap::new(),
            running_heavy: Vec::new(),
            running_light: 0,
            tokens: Vec::new(),
            progress: Progress {
                total,
                ..Progress::default()
            },
            failures: Vec::new(),
            stopping: false,
            interrupted: None,
            kill_at: None,
            reported: None,
        };
        let report = std::thread::scope(|scope| run.run(scope));
        self.canceller.slot().tx = None;
        Ok(report)
    }
}

/// The order of a graph: who waits for whom, and who goes first.
struct Plan {
    /// For each job, the jobs that depend on it, each with the milestone
    /// that is enough for it (`None`: the end of the job).
    dependents: Vec<Vec<Edge>>,
    /// For each job, how many of its dependencies are not satisfied yet.
    waiting_for: Vec<usize>,
    weight: Vec<Weight>,
    /// For each job, what it is ordered by among the ready jobs: larger
    /// goes first.
    priority: Vec<Priority>,
}

/// The length of the longest chain of heavy jobs from this job on, itself
/// included; the number of jobs that depend on it directly; the order of
/// insertion, earlier first.
type Priority = (u32, u32, Reverse<usize>);

impl Plan {
    /// `pipelining` off makes every dependency a plain one.
    fn new(graph: &Graph<'_>, pipelining: bool) -> Result<Plan, GraphError> {
        let total = graph.nodes.len();
        let mut dependents = vec![Vec::new(); total];
        let mut waiting_for = vec![0; total];
        for (job, node) in graph.nodes.iter().enumerate() {
            let mut deps = node.deps.clone();
            if !pipelining {
                for dep in &mut deps {
                    dep.1 = None;
                }
            }
            // Said twice is said once. The plain dependency on a job comes
            // first of those on it, and says more than the others.
            deps.sort_unstable();
            deps.dedup();
            let mut plain = None;
            for (dep, milestone) in deps {
                if dep >= total {
                    return Err(GraphError::UnknownDependency {
                        job: node.name.clone(),
                    });
                }
                if milestone.is_none() {
                    plain = Some(dep);
                } else if plain == Some(dep) {
                    continue;
                }
                dependents[dep].push((job, milestone));
                waiting_for[job] += 1;
            }
        }
        // A topological order, dependencies first.
        let mut left = waiting_for.clone();
        let mut order: Vec<usize> = (0..total).filter(|&job| left[job] == 0).collect();
        let mut next = 0;
        while let Some(&job) = order.get(next) {
            next += 1;
            for &(dependent, _) in &dependents[job] {
                left[dependent] -= 1;
                if left[dependent] == 0 {
                    order.push(dependent);
                }
            }
        }
        if order.len() < total {
            let stuck = (0..total).filter(|&job| left[job] > 0);
            return Err(GraphError::Cycle(
                stuck.map(|job| graph.nodes[job].name.clone()).collect(),
            ));
        }
        let weight: Vec<Weight> = graph.nodes.iter().map(|node| node.weight).collect();
        let mut chain = vec![0u32; total];
        for &job in order.iter().rev() {
            let after = dependents[job]
                .iter()
                .map(|&(d, _)| chain[d])
                .max()
                .unwrap_or(0);
            chain[job] = after + u32::from(weight[job] == Weight::Heavy);
        }
        let priority = (0..total)
            .map(|job| {
                // A job that waits for two milestones of this one is one
                // dependent: close enough for an order.
                let fanout = u32::try_from(dependents[job].len()).unwrap_or(u32::MAX);
                (chain[job], fanout, Reverse(job))
            })
            .collect();
        Ok(Plan {
            dependents,
            waiting_for,
            weight,
            priority,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Not started: waiting for its dependencies, or for its turn.
    Waiting,
    Running,
    Ok,
    Failed,
    Skipped,
}

/// A build being run.
struct Run<'r, 'a> {
    options: Options,
    gate: Option<Gate>,
    jobs: usize,
    light_jobs: usize,
    memory: Memory,
    clock: Box<dyn Fn() -> Duration + Send>,
    shared: &'r Shared,
    names: &'r [String],
    plan: Plan,
    works: Vec<Option<Work<'a>>>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    on_event: &'r mut dyn FnMut(Event<'_>, &Progress),
    state: Vec<State>,
    /// For each job, the milestones it has signalled.
    reached: Vec<Vec<Milestone>>,
    ready_heavy: BinaryHeap<Priority>,
    ready_light: BinaryHeap<Priority>,
    /// The heavy jobs running, with the time each was started at.
    running_heavy: Vec<(usize, Duration)>,
    running_light: usize,
    /// The jobserver tokens held: one for each heavy job running but one.
    tokens: Vec<jobserver::Token>,
    progress: Progress,
    failures: Vec<Failure>,
    /// Nothing more is to be started.
    stopping: bool,
    interrupted: Option<Cause>,
    /// When the processes still running are to be killed.
    kill_at: Option<Instant>,
    /// The hold last reported, with the number of jobs held.
    reported: Option<(usize, Hold)>,
}

impl<'r, 'a> Run<'r, 'a> {
    fn run<'scope>(mut self, scope: &'scope std::thread::Scope<'scope, 'r>) -> Report
    where
        'a: 'scope,
    {
        for job in 0..self.state.len() {
            if self.plan.waiting_for[job] == 0 {
                self.ready(job);
            }
        }
        loop {
            // Whatever was sent is taken in before anything is started: a
            // failure or an interruption that is already there counts.
            while let Ok(msg) = self.rx.try_recv() {
                self.handle(msg);
            }
            let hold = self.start_jobs(scope);
            self.report_hold(hold);
            if self.progress.running == 0 {
                break;
            }
            let timeout = self.timeout(hold);
            let msg = match timeout {
                None => self.rx.recv().ok(),
                Some(timeout) => match self.rx.recv_timeout(timeout) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => None,
                },
            };
            if let Some(msg) = msg {
                self.handle(msg);
            }
            if self.kill_at.is_some_and(|at| Instant::now() >= at) {
                self.kill();
            }
        }
        let status = self
            .state
            .iter()
            .map(|state| match state {
                State::Ok => Status::Ok,
                State::Failed => Status::Failed,
                State::Waiting | State::Running | State::Skipped => Status::Skipped,
            })
            .collect();
        Report {
            outcome: match self.interrupted {
                Some(cause) => Outcome::Interrupted(cause),
                None if self.failures.is_empty() => Outcome::Success,
                None => Outcome::Failed,
            },
            status,
            failures: self.failures,
        }
    }

    fn emit(&mut self, event: Event<'_>) {
        (self.on_event)(event, &self.progress);
    }

    /// Takes note that a dependency of `dependent` is satisfied, and
    /// queues it when that was the last.
    fn satisfy(&mut self, dependent: usize) {
        self.plan.waiting_for[dependent] -= 1;
        if self.plan.waiting_for[dependent] == 0 && self.state[dependent] == State::Waiting {
            self.ready(dependent);
        }
    }

    /// Queues a job whose dependencies are all satisfied.
    fn ready(&mut self, job: usize) {
        let priority = self.plan.priority[job];
        match self.plan.weight[job] {
            Weight::Heavy => self.ready_heavy.push(priority),
            Weight::Light => self.ready_light.push(priority),
        }
    }

    /// Starts every job that may be started now. Returns what keeps the
    /// next heavy job from starting, if it is not the lack of a slot.
    fn start_jobs<'scope>(&mut self, scope: &'scope std::thread::Scope<'scope, 'r>) -> Option<Hold>
    where
        'a: 'scope,
    {
        if self.stopping {
            return None;
        }
        while self.running_light < self.light_jobs
            && let Some((.., Reverse(job))) = self.ready_light.pop()
        {
            self.running_light += 1;
            self.start(scope, job);
        }
        while self.running_heavy.len() < self.jobs && !self.ready_heavy.is_empty() {
            let now = (self.clock)();
            // The first job runs whatever the memory, on the token this
            // process owns.
            if !self.running_heavy.is_empty() {
                if let Some(gate) = self.gate
                    && let Some(available) = self.memory.available()
                {
                    let started: Vec<Duration> =
                        self.running_heavy.iter().map(|&(_, at)| at).collect();
                    if !gate.may_start(available, &started, now) {
                        return Some(Hold::Memory {
                            available,
                            needed: gate.needed(&started, now),
                        });
                    }
                }
                if let Some(jobserver) = &self.shared.jobserver {
                    match jobserver.try_acquire() {
                        Some(token) => self.tokens.push(token),
                        None => return Some(Hold::Jobserver),
                    }
                }
            }
            if let Some((.., Reverse(job))) = self.ready_heavy.pop() {
                self.running_heavy.push((job, now));
                self.start(scope, job);
            }
        }
        None
    }

    fn start<'scope>(&mut self, scope: &'scope std::thread::Scope<'scope, 'r>, job: usize)
    where
        'a: 'scope,
    {
        self.state[job] = State::Running;
        self.progress.running += 1;
        let names = self.names;
        self.emit(Event::Started {
            job: JobId(job),
            name: &names[job],
        });
        let Some(work) = self.works[job].take() else {
            return;
        };
        let ctx = JobCtx {
            job,
            shared: self.shared,
            tx: self.tx.clone(),
        };
        let spawned = std::thread::Builder::new()
            .name(names[job].clone())
            .spawn_scoped(scope, move || {
                let result = catch_unwind(AssertUnwindSafe(|| work(&ctx)))
                    .unwrap_or_else(|panic| Err(panic_message(panic.as_ref())));
                let _ = ctx.tx.send(Msg::Done(ctx.job, result));
            });
        if let Err(e) = spawned {
            let error = format!("cannot start a thread: {e}");
            let _ = self.tx.send(Msg::Done(job, Err(error)));
        }
    }

    fn handle(&mut self, msg: Msg) {
        let names = self.names;
        match msg {
            Msg::Message(job, text) => self.emit(Event::Message {
                job: JobId(job),
                name: &names[job],
                text: &text,
            }),
            Msg::Reached(job, milestone) => {
                // Only a job that is running reaches anything, and only
                // once.
                if self.state[job] != State::Running || self.reached[job].contains(&milestone) {
                    return;
                }
                self.reached[job].push(milestone);
                for at in 0..self.plan.dependents[job].len() {
                    let (dependent, needs) = self.plan.dependents[job][at];
                    if needs == Some(milestone) {
                        self.satisfy(dependent);
                    }
                }
                self.emit(Event::Reached {
                    job: JobId(job),
                    name: &names[job],
                    milestone,
                });
            }
            Msg::Done(job, result) => {
                if self.state[job] != State::Running {
                    return;
                }
                self.progress.running -= 1;
                match self.plan.weight[job] {
                    Weight::Light => self.running_light -= 1,
                    Weight::Heavy => {
                        self.running_heavy.retain(|&(running, _)| running != job);
                        self.tokens
                            .truncate(self.running_heavy.len().saturating_sub(1));
                    }
                }
                match &result {
                    Ok(()) => {
                        self.state[job] = State::Ok;
                        self.progress.ok += 1;
                        // Everything that was not satisfied by a milestone
                        // already.
                        for at in 0..self.plan.dependents[job].len() {
                            let (dependent, needs) = self.plan.dependents[job][at];
                            if needs.is_none_or(|m| !self.reached[job].contains(&m)) {
                                self.satisfy(dependent);
                            }
                        }
                    }
                    Err(error) => {
                        self.state[job] = State::Failed;
                        self.progress.failed += 1;
                        self.failures.push(Failure {
                            job: JobId(job),
                            name: names[job].clone(),
                            error: error.clone(),
                        });
                        if self.options.keep_going {
                            self.skip_dependents(job);
                        } else {
                            self.stopping = true;
                        }
                    }
                }
                self.emit(Event::Finished {
                    job: JobId(job),
                    name: &names[job],
                    error: result.as_ref().err().map(String::as_str),
                });
            }
            Msg::Cancel(cause) => {
                if self.interrupted.is_some() {
                    // Asked again: no more patience.
                    self.kill();
                    return;
                }
                self.interrupted = Some(cause);
                self.stopping = true;
                self.shared.cancelled.store(true, Ordering::SeqCst);
                self.shared.end_all();
                self.kill_at = Some(Instant::now() + self.options.kill_after);
                self.emit(Event::Interrupted(cause));
            }
        }
    }

    /// Marks everything that waits for `failed`, however far, as not to
    /// be run: the jobs with a dependency that will never be satisfied.
    /// Those that only waited for a milestone `failed` reached are not
    /// among them.
    fn skip_dependents(&mut self, failed: usize) {
        let mut stack = vec![failed];
        while let Some(job) = stack.pop() {
            for &(dependent, needs) in &self.plan.dependents[job] {
                // A job that never ran has reached nothing.
                if needs.is_some_and(|m| self.reached[job].contains(&m)) {
                    continue;
                }
                // A job that waits for a failed job never became ready.
                if self.state[dependent] == State::Waiting {
                    self.state[dependent] = State::Skipped;
                    self.progress.skipped += 1;
                    stack.push(dependent);
                }
            }
        }
    }

    /// Kills the processes that are still there, and from now on those
    /// that get registered.
    fn kill(&mut self) {
        self.kill_at = None;
        self.shared.killing.store(true, Ordering::SeqCst);
        self.shared.end_all();
    }

    fn report_hold(&mut self, hold: Option<Hold>) {
        let now = hold.map(|hold| {
            let free = self.jobs - self.running_heavy.len();
            (free.min(self.ready_heavy.len()), hold)
        });
        if now == self.reported {
            return;
        }
        self.reported = now;
        match now {
            Some((held, hold)) => self.emit(Event::Waiting { held, hold }),
            None => self.emit(Event::Resumed),
        }
    }

    /// How long to sleep at most before looking again.
    fn timeout(&self, hold: Option<Hold>) -> Option<Duration> {
        let poll = hold.map(|hold| match hold {
            Hold::Memory { .. } => self.options.poll,
            Hold::Jobserver => TOKEN_POLL,
        });
        let kill = self
            .kill_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        match (poll, kill) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    let text = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no message)");
    format!("the job panicked: {text}")
}

#[cfg(test)]
mod tests;
