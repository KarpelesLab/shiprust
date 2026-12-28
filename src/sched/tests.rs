//! Tests of the scheduler. Nothing here uses real memory pressure or real
//! load: the available memory and the clock are injected, and the jobs are
//! closures that wait to be told to finish.

use super::*;
use std::collections::HashSet;
use std::sync::Condvar;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::thread::JoinHandle;

/// How long a test waits for something that must happen before it gives
/// up, so that a bug fails the test instead of hanging it.
const PATIENCE: Duration = Duration::from_secs(60);

/// Long enough for the scheduler to do what it is not supposed to do: with
/// a poll of a millisecond, some thirty looks at the gate.
fn settle() {
    std::thread::sleep(Duration::from_millis(30));
}

#[derive(Default)]
struct LabState {
    running: usize,
    max: usize,
    /// `start NAME` and `end NAME`, as they happen.
    trace: Vec<String>,
    /// The jobs told to finish.
    released: HashSet<String>,
    /// Every job is told to finish.
    open: bool,
}

/// Where the fake jobs of a test report to, and wait.
#[derive(Default)]
struct Lab {
    state: Mutex<LabState>,
    changed: Condvar,
}

impl Lab {
    fn new() -> Arc<Lab> {
        Arc::default()
    }

    fn state(&self) -> MutexGuard<'_, LabState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wait(&self, what: &str, done: impl Fn(&LabState) -> bool) {
        let state = self.state();
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, PATIENCE, |state| !done(state))
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            !timeout.timed_out(),
            "waited in vain for {what}; trace: {:?}",
            state.trace
        );
    }

    fn enter(&self, name: &str) {
        let mut state = self.state();
        state.running += 1;
        state.max = state.max.max(state.running);
        state.trace.push(format!("start {name}"));
        self.changed.notify_all();
    }

    fn leave(&self, name: &str) {
        let mut state = self.state();
        state.running -= 1;
        state.trace.push(format!("end {name}"));
        self.changed.notify_all();
    }

    /// A job that returns `result` as soon as it runs.
    fn quick(
        self: &Arc<Lab>,
        name: &str,
        result: JobResult,
    ) -> impl FnOnce(&JobCtx<'_>) -> JobResult + Send + 'static {
        let (lab, name) = (Arc::clone(self), name.to_string());
        move |_| {
            lab.enter(&name);
            lab.leave(&name);
            result
        }
    }

    /// A job that returns `result` once it is released.
    fn blocking(
        self: &Arc<Lab>,
        name: &str,
        result: JobResult,
    ) -> impl FnOnce(&JobCtx<'_>) -> JobResult + Send + 'static {
        let (lab, name) = (Arc::clone(self), name.to_string());
        move |_| {
            lab.enter(&name);
            lab.wait(&format!("the release of {name}"), |state| {
                state.open || state.released.contains(&name)
            });
            lab.leave(&name);
            result
        }
    }

    /// A job that reaches [`META`] once `NAME@meta` is released, and
    /// returns `result` once `NAME` is.
    fn staged(
        self: &Arc<Lab>,
        name: &str,
        result: JobResult,
    ) -> impl FnOnce(&JobCtx<'_>) -> JobResult + Send + 'static {
        let (lab, name) = (Arc::clone(self), name.to_string());
        move |ctx| {
            lab.enter(&name);
            let stage = format!("{name}@meta");
            lab.wait(&format!("the release of {stage}"), |state| {
                state.open || state.released.contains(&stage)
            });
            ctx.reached(META);
            lab.wait(&format!("the release of {name}"), |state| {
                state.open || state.released.contains(&name)
            });
            lab.leave(&name);
            result
        }
    }

    fn wait_started(&self, name: &str) {
        let line = format!("start {name}");
        self.wait(&line, |state| state.trace.contains(&line));
    }

    fn release(&self, name: &str) {
        self.state().released.insert(name.to_string());
        self.changed.notify_all();
    }

    fn open(&self) {
        self.state().open = true;
        self.changed.notify_all();
    }

    fn wait_running(&self, count: usize) {
        self.wait(&format!("{count} running jobs"), |state| {
            state.running == count
        });
    }

    fn wait_ended(&self, name: &str) {
        let line = format!("end {name}");
        self.wait(&line, |state| state.trace.contains(&line));
    }

    fn running(&self) -> usize {
        self.state().running
    }

    fn max(&self) -> usize {
        self.state().max
    }

    fn trace(&self) -> Vec<String> {
        self.state().trace.clone()
    }

    /// The names of the jobs in the order they were started.
    fn started(&self) -> Vec<String> {
        self.trace()
            .iter()
            .filter_map(|line| line.strip_prefix("start ").map(str::to_string))
            .collect()
    }
}

/// The milestone of the tests.
const META: Milestone = Milestone("meta");

/// Options for tests: no signals, a poll of a millisecond, 100 bytes per
/// job.
fn options(jobs: usize) -> Options {
    Options {
        jobs,
        keep_going: false,
        mem_per_job: Some(100),
        signals: false,
        ramp: gate::RAMP,
        poll: Duration::from_millis(1),
        kill_after: Duration::from_secs(600),
        pipelining: true,
    }
}

/// A memory source to set from the test, which counts how often it is
/// read.
#[derive(Clone, Default)]
struct FakeMemory {
    available: Arc<AtomicU64>,
    reads: Arc<AtomicUsize>,
}

impl FakeMemory {
    fn new(available: u64) -> FakeMemory {
        let memory = FakeMemory::default();
        memory.set(available);
        memory
    }

    fn set(&self, available: u64) {
        self.available.store(available, Ordering::SeqCst);
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn source(&self) -> Memory {
        let this = self.clone();
        Memory::from_fn(move || {
            this.reads.fetch_add(1, Ordering::SeqCst);
            Some(this.available.load(Ordering::SeqCst))
        })
    }
}

/// A scheduler for tests: memory aplenty unless said otherwise, and a
/// clock that stands still.
fn scheduler(options: Options) -> Scheduler {
    Scheduler::new(options)
        .memory(FakeMemory::new(u64::MAX).source())
        .clock(|| Duration::ZERO)
}

fn describe(event: &Event<'_>) -> String {
    match event {
        Event::Started { name, .. } => format!("started {name}"),
        Event::Message { name, text, .. } => format!("message {name}: {text}"),
        Event::Reached {
            name, milestone, ..
        } => format!("reached {name} {milestone}"),
        Event::Finished {
            name, error: None, ..
        } => format!("finished {name}"),
        Event::Finished {
            name,
            error: Some(error),
            ..
        } => format!("failed {name}: {error}"),
        Event::Waiting {
            held,
            hold: Hold::Memory { .. },
        } => format!("waiting {held} memory"),
        Event::Waiting {
            held,
            hold: Hold::Jobserver,
        } => format!("waiting {held} jobserver"),
        Event::Resumed => "resumed".to_string(),
        Event::Interrupted(cause) => format!("interrupted {cause:?}"),
    }
}

/// What a run gave: the report, the events and the progress after the
/// last one.
struct Ran {
    report: Report,
    log: Vec<String>,
    /// The progress after each event of `log`.
    steps: Vec<Progress>,
    progress: Progress,
}

fn run(scheduler: Scheduler, graph: Graph<'_>) -> Ran {
    let mut log = Vec::new();
    let mut steps = Vec::new();
    let mut progress = Progress::default();
    let report = scheduler
        .run(graph, &mut |event, now| {
            log.push(describe(&event));
            steps.push(*now);
            progress = *now;
        })
        .unwrap();
    Ran {
        report,
        log,
        steps,
        progress,
    }
}

/// Runs in a thread of its own, for the tests that steer the jobs while
/// they run.
fn spawn(scheduler: Scheduler, graph: Graph<'static>) -> JoinHandle<Ran> {
    std::thread::spawn(move || run(scheduler, graph))
}

fn join(handle: JoinHandle<Ran>) -> Ran {
    let start = Instant::now();
    while !handle.is_finished() {
        assert!(start.elapsed() < PATIENCE, "the build does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
    handle.join().unwrap()
}

fn names(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|i| format!("{prefix}{i}")).collect()
}

#[test]
fn width_is_jobs_when_memory_is_plentiful() {
    let lab = Lab::new();
    let memory = FakeMemory::new(1_000_000);
    let mut graph = Graph::new();
    for name in names("job", 10) {
        graph.add(&name, Weight::Heavy, &[], lab.blocking(&name, Ok(())));
    }
    let handle = spawn(scheduler(options(4)).memory(memory.source()), graph);
    lab.wait_running(4);
    settle();
    assert_eq!(lab.running(), 4);
    // Nothing is polled: the memory was read for the three jobs after the
    // first, and not since.
    assert_eq!(memory.reads(), 3);
    lab.open();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(lab.max(), 4);
    // At most one read per job started, and none for a job that starts
    // when nothing else runs: no polling.
    assert!(memory.reads() <= 9, "{}", memory.reads());
    assert!(!ran.log.iter().any(|line| line.starts_with("waiting")));
    assert_eq!(ran.progress.ok, 10);
    assert_eq!(ran.progress.done(), 10);
    assert_eq!(ran.progress.running, 0);
}

#[test]
fn one_job_at_a_time_when_memory_is_short() {
    let lab = Lab::new();
    let memory = FakeMemory::new(0);
    let mut graph = Graph::new();
    let jobs = names("job", 5);
    for name in &jobs {
        graph.add(name, Weight::Heavy, &[], lab.blocking(name, Ok(())));
    }
    let handle = spawn(scheduler(options(4)).memory(memory.source()), graph);
    for (done, name) in jobs.iter().enumerate() {
        lab.wait_running(1);
        settle();
        assert_eq!(lab.running(), 1, "after {done} jobs");
        lab.release(name);
        lab.wait_ended(name);
    }
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(lab.max(), 1);
    assert_eq!(ran.log[0], "started job0");
    assert_eq!(ran.log[1], "waiting 3 memory");
    // Held while there was something to hold, and said to be over.
    assert!(ran.log.contains(&"waiting 1 memory".to_string()));
    assert_eq!(ran.log.iter().filter(|l| *l == "resumed").count(), 1);
    // It did look again while it waited.
    assert!(memory.reads() > 10);
}

#[test]
fn width_recovers_when_memory_does() {
    let lab = Lab::new();
    let memory = FakeMemory::new(99);
    let mut graph = Graph::new();
    for name in names("job", 8) {
        graph.add(&name, Weight::Heavy, &[], lab.blocking(&name, Ok(())));
    }
    let handle = spawn(scheduler(options(4)).memory(memory.source()), graph);
    lab.wait_running(1);
    settle();
    assert_eq!(lab.running(), 1);
    // Room for one more: its own share and the reserve of the first.
    memory.set(200);
    lab.wait_running(2);
    settle();
    assert_eq!(lab.running(), 2);
    memory.set(1_000_000);
    lab.wait_running(4);
    // And back down: what runs keeps running, nothing new starts.
    memory.set(0);
    lab.release("job0");
    lab.release("job1");
    lab.wait_running(2);
    settle();
    assert_eq!(lab.running(), 2);
    memory.set(1_000_000);
    lab.wait_running(4);
    lab.open();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(lab.max(), 4);
    assert!(ran.log.contains(&"resumed".to_string()));
}

#[test]
fn jobs_started_lately_have_memory_reserved() {
    let lab = Lab::new();
    // Enough for two and a half jobs, and it stays: the jobs take nothing.
    let memory = FakeMemory::new(250);
    let clock = Arc::new(AtomicU64::new(0));
    let now = Arc::clone(&clock);
    let mut graph = Graph::new();
    for name in names("job", 4) {
        graph.add(&name, Weight::Heavy, &[], lab.blocking(&name, Ok(())));
    }
    let scheduler = Scheduler::new(options(4))
        .memory(memory.source())
        .clock(move || Duration::from_secs(now.load(Ordering::SeqCst)));
    let handle = spawn(scheduler, graph);
    // The first is free, the second needs 100 and 100 reserved; the third
    // would need 300.
    lab.wait_running(2);
    settle();
    assert_eq!(lab.running(), 2);
    // Half the ramp later, half of each reserve is left: 100, and 100 for
    // the third. The fourth has the whole reserve of the third against it.
    clock.store(5, Ordering::SeqCst);
    lab.wait_running(3);
    settle();
    assert_eq!(lab.running(), 3);
    clock.store(6, Ordering::SeqCst);
    settle();
    assert_eq!(lab.running(), 3);
    // Past every ramp.
    clock.store(15, Ordering::SeqCst);
    lab.wait_running(4);
    lab.open();
    assert_eq!(join(handle).report.outcome, Outcome::Success);
}

#[test]
fn the_gate_can_be_turned_off() {
    let lab = Lab::new();
    let memory = FakeMemory::new(0);
    let mut graph = Graph::new();
    for name in names("job", 6) {
        graph.add(&name, Weight::Heavy, &[], lab.blocking(&name, Ok(())));
    }
    let options = Options {
        mem_per_job: None,
        ..options(3)
    };
    let handle = spawn(scheduler(options).memory(memory.source()), graph);
    lab.wait_running(3);
    lab.open();
    assert_eq!(join(handle).report.outcome, Outcome::Success);
    assert_eq!(lab.max(), 3);
    assert_eq!(memory.reads(), 0);
    // A system that cannot tell its memory has no gate either.
    let lab = Lab::new();
    let mut graph = Graph::new();
    for name in names("job", 6) {
        graph.add(&name, Weight::Heavy, &[], lab.blocking(&name, Ok(())));
    }
    let unknown = Memory::from_fn(|| None);
    let handle = spawn(scheduler(self::options(3)).memory(unknown), graph);
    lab.wait_running(3);
    lab.open();
    assert_eq!(join(handle).report.outcome, Outcome::Success);
}

#[test]
fn light_jobs_bypass_the_limits() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    graph.add("heavy0", Weight::Heavy, &[], lab.blocking("heavy0", Ok(())));
    graph.add("heavy1", Weight::Heavy, &[], lab.blocking("heavy1", Ok(())));
    for name in names("light", 5) {
        graph.add(&name, Weight::Light, &[], lab.blocking(&name, Ok(())));
    }
    // One job, and no memory for a second.
    let memory = FakeMemory::new(0);
    let handle = spawn(scheduler(options(1)).memory(memory.source()), graph);
    lab.wait_running(6);
    settle();
    assert_eq!(lab.running(), 6);
    assert_eq!(memory.reads(), 0);
    lab.open();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(lab.max(), 6);
}

#[test]
fn light_jobs_are_not_without_number() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    for name in names("light", 40) {
        graph.add(&name, Weight::Light, &[], lab.blocking(&name, Ok(())));
    }
    let handle = spawn(scheduler(options(2)), graph);
    lab.wait_running(LIGHT_JOBS);
    settle();
    assert_eq!(lab.running(), LIGHT_JOBS);
    lab.open();
    assert_eq!(join(handle).report.outcome, Outcome::Success);
    assert_eq!(lab.max(), LIGHT_JOBS);
}

#[test]
fn dependencies_come_first() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    // A diamond with a tail, added upside down where it can be.
    let top = graph.add("top", Weight::Heavy, &[], lab.quick("top", Ok(())));
    let left = graph.add("left", Weight::Light, &[top], lab.quick("left", Ok(())));
    let right = graph.add("right", Weight::Heavy, &[top], lab.quick("right", Ok(())));
    let bottom = graph.add(
        "bottom",
        Weight::Heavy,
        &[left, right, left],
        lab.quick("bottom", Ok(())),
    );
    let tail = graph.add("tail", Weight::Light, &[], lab.quick("tail", Ok(())));
    graph.depend(tail, bottom);
    assert_eq!(graph.len(), 5);
    assert_eq!(tail.index(), 4);
    let ran = run(scheduler(options(4)), graph);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(ran.report.status, vec![Status::Ok; 5]);
    let trace = lab.trace();
    let at = |line: &str| trace.iter().position(|l| l == line).unwrap();
    assert!(at("end top") < at("start left"));
    assert!(at("end top") < at("start right"));
    assert!(at("end left") < at("start bottom"));
    assert!(at("end right") < at("start bottom"));
    assert!(at("end bottom") < at("start tail"));
}

#[test]
fn ready_jobs_start_in_priority_order() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let mut add =
        |name: &str, deps: &[JobId]| graph.add(name, Weight::Heavy, deps, lab.quick(name, Ok(())));
    // Nothing depends on `a`; `b` heads a chain of three; `e` has two
    // dependents and `h` one.
    add("a", &[]);
    let b = add("b", &[]);
    let c = add("c", &[b]);
    add("d", &[c]);
    let e = add("e", &[]);
    add("f", &[e]);
    add("g", &[e]);
    let h = add("h", &[]);
    add("i", &[h]);
    let ran = run(scheduler(options(1)), graph);
    assert_eq!(ran.report.outcome, Outcome::Success);
    // The longest chain first; then the most dependents; then the order
    // of insertion (`c` before `h`, and the leaves as they were added).
    assert_eq!(lab.started(), ["b", "e", "c", "h", "a", "d", "f", "g", "i"]);
}

#[test]
fn only_heavy_jobs_make_a_chain_long() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let x = graph.add("x", Weight::Heavy, &[], lab.quick("x", Ok(())));
    let copy = graph.add("copy", Weight::Light, &[x], lab.quick("copy", Ok(())));
    graph.add("link", Weight::Light, &[copy], lab.quick("link", Ok(())));
    let y = graph.add("y", Weight::Heavy, &[], lab.quick("y", Ok(())));
    graph.add("z", Weight::Heavy, &[y], lab.quick("z", Ok(())));
    run(scheduler(options(1)), graph);
    let started = lab.started();
    let at = |name: &str| started.iter().position(|n| n == name).unwrap();
    assert!(at("y") < at("x"), "{started:?}");
}

#[test]
fn the_first_failure_stops_the_build() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.blocking("a", Ok(())));
    let b = graph.add(
        "b",
        Weight::Heavy,
        &[],
        lab.blocking("b", Err("boom".into())),
    );
    let c = graph.add("c", Weight::Heavy, &[], lab.quick("c", Ok(())));
    let d = graph.add("d", Weight::Heavy, &[a], lab.quick("d", Ok(())));
    let handle = spawn(scheduler(options(2)), graph);
    lab.wait_running(2);
    lab.release("b");
    lab.wait_ended("b");
    // `a` is left to finish; nothing takes the place of `b`.
    settle();
    assert_eq!(lab.running(), 1);
    lab.release("a");
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Failed);
    assert_eq!(ran.report.exit_code(), 101);
    assert_eq!(
        ran.report.status,
        [Status::Ok, Status::Failed, Status::Skipped, Status::Skipped]
    );
    assert_eq!(
        ran.report.failures,
        [Failure {
            job: b,
            name: "b".into(),
            error: "boom".into()
        }]
    );
    assert_eq!(lab.started().len(), 2);
    assert_eq!(ran.report.jobs(Status::Skipped).collect::<Vec<_>>(), [c, d]);
    assert_eq!(
        ran.log,
        ["started a", "started b", "failed b: boom", "finished a"]
    );
}

#[test]
fn keep_going_runs_what_does_not_depend_on_a_failure() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let bad = graph.add(
        "bad",
        Weight::Heavy,
        &[],
        lab.quick("bad", Err("no".into())),
    );
    let child = graph.add("child", Weight::Heavy, &[bad], lab.quick("child", Ok(())));
    let other = graph.add("other", Weight::Heavy, &[], lab.quick("other", Ok(())));
    // Depends on a job that fails and on one that does not.
    graph.add(
        "grandchild",
        Weight::Light,
        &[child, other],
        lab.quick("grandchild", Ok(())),
    );
    graph.add("after", Weight::Heavy, &[other], lab.quick("after", Ok(())));
    graph.add(
        "worse",
        Weight::Light,
        &[],
        lab.quick("worse", Err("x".into())),
    );
    let options = Options {
        keep_going: true,
        ..options(1)
    };
    let ran = run(scheduler(options), graph);
    assert_eq!(ran.report.outcome, Outcome::Failed);
    assert_eq!(
        ran.report.status,
        [
            Status::Failed,
            Status::Skipped,
            Status::Ok,
            Status::Skipped,
            Status::Ok,
            Status::Failed
        ]
    );
    assert_eq!(ran.report.failures.len(), 2);
    assert_eq!(
        ran.progress,
        Progress {
            total: 6,
            ok: 2,
            failed: 2,
            skipped: 2,
            running: 0
        }
    );
    let started: HashSet<String> = lab.started().into_iter().collect();
    assert!(!started.contains("child") && !started.contains("grandchild"));
}

#[test]
fn a_panic_is_a_failure() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let bad = graph.add("bad", Weight::Heavy, &[], |_| panic!("boom {}", 42));
    graph.add("child", Weight::Heavy, &[bad], lab.quick("child", Ok(())));
    graph.add("other", Weight::Heavy, &[], lab.quick("other", Ok(())));
    graph.add("light", Weight::Light, &[], |_| std::panic::panic_any(7u8));
    let options = Options {
        keep_going: true,
        ..options(2)
    };
    let ran = run(scheduler(options), graph);
    assert_eq!(ran.report.outcome, Outcome::Failed);
    assert_eq!(
        ran.report.status,
        [Status::Failed, Status::Skipped, Status::Ok, Status::Failed]
    );
    let error = |name: &str| {
        let failure = ran.report.failures.iter().find(|f| f.name == name);
        failure.unwrap().error.clone()
    };
    assert_eq!(error("bad"), "the job panicked: boom 42");
    assert_eq!(error("light"), "the job panicked: (no message)");
}

#[test]
fn events_and_progress() {
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], |ctx| {
        assert_eq!(ctx.id().index(), 0);
        assert!(!ctx.is_cancelled());
        assert!(ctx.jobserver().is_none());
        ctx.message("one");
        ctx.message(String::from("two"));
        Ok(())
    });
    graph.add("b", Weight::Light, &[a], |_| Err("bad".into()));
    let mut seen = Vec::new();
    let report = scheduler(options(2))
        .run(graph, &mut |event, progress| {
            seen.push((describe(&event), *progress));
        })
        .unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    let progress = |ok, failed, running| Progress {
        total: 2,
        ok,
        failed,
        skipped: 0,
        running,
    };
    assert_eq!(
        seen,
        [
            ("started a".to_string(), progress(0, 0, 1)),
            ("message a: one".to_string(), progress(0, 0, 1)),
            ("message a: two".to_string(), progress(0, 0, 1)),
            ("finished a".to_string(), progress(1, 0, 0)),
            ("started b".to_string(), progress(1, 0, 1)),
            ("failed b: bad".to_string(), progress(1, 1, 0)),
        ]
    );
}

#[test]
fn an_empty_graph_is_a_success() {
    let graph = Graph::new();
    assert!(graph.is_empty());
    let ran = run(scheduler(options(4)), graph);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(ran.report.exit_code(), 0);
    assert!(ran.log.is_empty());
}

#[test]
fn graphs_that_cannot_run() {
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], |_| Ok(()));
    let b = graph.add("b", Weight::Heavy, &[a], |_| Ok(()));
    let c = graph.add("c", Weight::Heavy, &[b], |_| Ok(()));
    graph.add("d", Weight::Heavy, &[c], |_| Ok(()));
    graph.add("free", Weight::Heavy, &[a], |_| Ok(()));
    graph.depend(b, c);
    let error = scheduler(options(1))
        .run(graph, &mut |_, _| panic!("nothing is to run"))
        .unwrap_err();
    assert_eq!(
        error,
        GraphError::Cycle(vec!["b".into(), "c".into(), "d".into()])
    );
    assert_eq!(error.to_string(), "jobs depend on one another: b, c, d");

    let mut other = Graph::new();
    for name in names("job", 3) {
        other.add(name, Weight::Heavy, &[], |_| Ok(()));
    }
    let stranger = other.add("stranger", Weight::Heavy, &[], |_| Ok(()));
    let mut graph = Graph::new();
    graph.add("a", Weight::Heavy, &[stranger], |_| Ok(()));
    let error = scheduler(options(1))
        .run(graph, &mut |_, _| panic!("nothing is to run"))
        .unwrap_err();
    assert_eq!(error, GraphError::UnknownDependency { job: "a".into() });
}

#[test]
fn jobs_may_borrow_from_the_caller() {
    let count = AtomicUsize::new(0);
    let mut graph = Graph::new();
    for name in names("job", 20) {
        graph.add(name, Weight::Heavy, &[], |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    }
    let ran = run(scheduler(options(3)), graph);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(count.load(Ordering::SeqCst), 20);
}

/// A job that runs until the build is cancelled.
fn until_cancelled(
    lab: &Arc<Lab>,
    name: &str,
) -> impl FnOnce(&JobCtx<'_>) -> JobResult + Send + 'static {
    let (lab, name) = (Arc::clone(lab), name.to_string());
    move |ctx| {
        lab.enter(&name);
        let start = Instant::now();
        while !ctx.is_cancelled() {
            assert!(start.elapsed() < PATIENCE, "never cancelled");
            std::thread::sleep(Duration::from_millis(1));
        }
        lab.leave(&name);
        Err("interrupted".into())
    }
}

#[test]
fn cancelling_stops_the_build() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], until_cancelled(&lab, "a"));
    graph.add("b", Weight::Heavy, &[], until_cancelled(&lab, "b"));
    graph.add("c", Weight::Heavy, &[], lab.quick("c", Ok(())));
    graph.add("d", Weight::Light, &[a], lab.quick("d", Ok(())));
    let scheduler = scheduler(options(2));
    let canceller = scheduler.canceller();
    let handle = spawn(scheduler, graph);
    lab.wait_running(2);
    canceller.cancel();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Interrupted(Cause::Cancelled));
    assert_eq!(ran.report.exit_code(), 130);
    assert_eq!(
        ran.report.status,
        [
            Status::Failed,
            Status::Failed,
            Status::Skipped,
            Status::Skipped
        ]
    );
    assert_eq!(ran.log[2], "interrupted Cancelled");
    assert_eq!(ran.log[..2], ["started a", "started b"]);
    assert_eq!(lab.started().len(), 2);
    // Too late to matter.
    canceller.cancel();
}

#[test]
fn cancelled_before_it_runs() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    graph.add("a", Weight::Heavy, &[], lab.quick("a", Ok(())));
    graph.add("b", Weight::Light, &[], lab.quick("b", Ok(())));
    let scheduler = scheduler(options(2));
    scheduler.canceller().cancel();
    let ran = run(scheduler, graph);
    assert_eq!(ran.report.outcome, Outcome::Interrupted(Cause::Cancelled));
    assert_eq!(ran.report.status, [Status::Skipped; 2]);
    assert_eq!(ran.log, ["interrupted Cancelled"]);
    assert!(lab.started().is_empty());
}

#[test]
fn exit_codes() {
    let report = |outcome| Report {
        outcome,
        status: Vec::new(),
        failures: Vec::new(),
    };
    assert_eq!(report(Outcome::Success).exit_code(), 0);
    assert_eq!(report(Outcome::Failed).exit_code(), 101);
    let interrupted = |cause| report(Outcome::Interrupted(cause)).exit_code();
    assert_eq!(interrupted(Cause::Interrupt), 130);
    assert_eq!(interrupted(Cause::Terminate), 143);
    assert_eq!(interrupted(Cause::Hangup), 129);
}

/// A few thousand jobs, most of them trivial, each depending on a few of
/// those before it.
#[test]
fn stress() {
    const JOBS: usize = 4000;
    let done: Vec<AtomicBool> = (0..JOBS).map(|_| AtomicBool::new(false)).collect();
    let running = AtomicUsize::new(0);
    let most = AtomicUsize::new(0);
    let mut graph = Graph::new();
    let mut ids: Vec<JobId> = Vec::new();
    // A fixed sequence: the same graph every time.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut random = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below.max(1) as u64) as usize
    };
    for job in 0..JOBS {
        let deps: Vec<usize> = (0..random(4)).map(|_| random(job)).collect();
        let deps = if job == 0 { Vec::new() } else { deps };
        let heavy = random(10) == 0;
        let (done, running, most) = (&done, &running, &most);
        let work = {
            let deps = deps.clone();
            move |_: &JobCtx<'_>| {
                if heavy {
                    most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                }
                let ready = deps.iter().all(|&dep| done[dep].load(Ordering::SeqCst));
                if heavy {
                    std::thread::yield_now();
                    running.fetch_sub(1, Ordering::SeqCst);
                }
                done[job].store(true, Ordering::SeqCst);
                if ready {
                    Ok(())
                } else {
                    Err("started before its dependencies".into())
                }
            }
        };
        let weight = if heavy { Weight::Heavy } else { Weight::Light };
        let deps: Vec<JobId> = deps.iter().map(|&dep| ids[dep]).collect();
        ids.push(graph.add(format!("job{job}"), weight, &deps, work));
    }
    let ran = run(scheduler(options(4)), graph);
    assert_eq!(ran.report.failures, []);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(ran.report.status, vec![Status::Ok; JOBS]);
    assert_eq!(ran.progress.ok, JOBS);
    assert!(done.iter().all(|done| done.load(Ordering::SeqCst)));
    assert!(most.load(Ordering::SeqCst) <= 4);
    assert_eq!(ran.log.len(), 2 * JOBS);
}

/// The same graph is started in the same order every time.
#[test]
fn order_is_reproducible() {
    let order = || {
        let lab = Lab::new();
        let mut graph = Graph::new();
        let mut ids: Vec<JobId> = Vec::new();
        for job in 0..200usize {
            let name = format!("job{job}");
            let deps: Vec<JobId> = [job / 3, job / 7]
                .iter()
                .filter(|&&dep| dep < job)
                .map(|&dep| ids[dep])
                .collect();
            ids.push(graph.add(&name, Weight::Heavy, &deps, lab.quick(&name, Ok(()))));
        }
        run(scheduler(options(1)), graph);
        lab.started()
    };
    let first = order();
    assert_eq!(first.len(), 200);
    assert_eq!(order(), first);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    /// A job that starts a shell which waits for input that never comes,
    /// and reports the signal it died of. The shell ends by itself when
    /// this process does: its input is a pipe from here.
    fn shell(
        lab: &Arc<Lab>,
        name: &str,
        script: &'static str,
        after_start: impl FnOnce() + Send + 'static,
    ) -> impl FnOnce(&JobCtx<'_>) -> JobResult + Send + 'static {
        let (lab, name) = (Arc::clone(lab), name.to_string());
        move |ctx| {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            let watch = ctx.watch(&child);
            // The shell says when it is set up: a signal that comes before
            // its `trap` would not find it deaf.
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut ready = String::new();
            stdout.read_line(&mut ready).map_err(|e| e.to_string())?;
            // `wait` would close it, and the shell would see the end of
            // its input.
            let stdin = child.stdin.take();
            lab.enter(&name);
            after_start();
            let status = child.wait().map_err(|e| e.to_string())?;
            drop(watch);
            drop(stdin);
            lab.leave(&name);
            Err(format!("signal {:?}", status.signal()))
        }
    }

    const WAITS: &str = "echo ready; read line";
    const DEAF: &str = "trap '' TERM; echo ready; read line";

    fn interrupted(options: Options, script: &'static str, cancels: usize) -> Ran {
        let lab = Lab::new();
        let mut graph = Graph::new();
        graph.add("a", Weight::Heavy, &[], shell(&lab, "a", script, || ()));
        graph.add("b", Weight::Heavy, &[], shell(&lab, "b", script, || ()));
        graph.add("c", Weight::Heavy, &[], lab.quick("c", Ok(())));
        let scheduler = scheduler(options);
        let canceller = scheduler.canceller();
        let handle = spawn(scheduler, graph);
        lab.wait_running(2);
        for _ in 0..cancels {
            canceller.cancel();
        }
        let ran = join(handle);
        assert_eq!(ran.report.outcome, Outcome::Interrupted(Cause::Cancelled));
        assert_eq!(ran.report.status[2], Status::Skipped);
        assert_eq!(ran.report.failures.len(), 2);
        ran
    }

    #[test]
    fn interruption_terminates_the_children() {
        let ran = interrupted(options(2), WAITS, 1);
        for failure in &ran.report.failures {
            assert_eq!(failure.error, "signal Some(15)");
        }
    }

    #[test]
    fn children_that_do_not_listen_are_killed() {
        let options = Options {
            kill_after: Duration::from_millis(50),
            ..options(2)
        };
        let start = Instant::now();
        let ran = interrupted(options, DEAF, 1);
        assert!(start.elapsed() >= Duration::from_millis(50));
        for failure in &ran.report.failures {
            assert_eq!(failure.error, "signal Some(9)");
        }
    }

    #[test]
    fn asked_twice_kills_at_once() {
        // `kill_after` is ten minutes here.
        let ran = interrupted(options(2), DEAF, 2);
        for failure in &ran.report.failures {
            assert_eq!(failure.error, "signal Some(9)");
        }
    }

    #[test]
    fn a_child_started_after_the_interruption_is_ended_too() {
        let lab = Lab::new();
        let mut graph = Graph::new();
        let waits = Arc::clone(&lab);
        graph.add("a", Weight::Heavy, &[], move |ctx| {
            waits.enter("a");
            // Started when the build is already being stopped.
            waits.wait("the release of a", |state| state.open);
            assert!(ctx.is_cancelled());
            shell(&waits, "child", WAITS, || ())(ctx)
        });
        let scheduler = scheduler(options(2));
        let canceller = scheduler.canceller();
        let handle = spawn(scheduler, graph);
        lab.wait_running(1);
        canceller.cancel();
        // Let the scheduler take it in before the job goes on.
        settle();
        lab.open();
        let ran = join(handle);
        assert_eq!(ran.report.outcome, Outcome::Interrupted(Cause::Cancelled));
        assert_eq!(ran.report.failures[0].error, "signal Some(15)");
    }

    /// The real thing: `SIGTERM` sent to this process, which no child
    /// gets by itself.
    #[test]
    fn sigterm_interrupts_the_build() {
        let lab = Lab::new();
        let mut graph = Graph::new();
        let signal = || {
            use oscall::process::unix::{SIGTERM, send_signal};
            send_signal(std::process::id(), SIGTERM).unwrap();
        };
        graph.add("a", Weight::Heavy, &[], shell(&lab, "a", WAITS, signal));
        graph.add("b", Weight::Heavy, &[], lab.quick("b", Ok(())));
        let options = Options {
            signals: true,
            ..options(1)
        };
        let ran = run(scheduler(options), graph);
        assert_eq!(ran.report.outcome, Outcome::Interrupted(Cause::Terminate));
        assert_eq!(ran.report.exit_code(), 143);
        assert_eq!(ran.report.failures[0].error, "signal Some(15)");
        assert_eq!(ran.report.status, [Status::Failed, Status::Skipped]);
        assert_eq!(
            ran.log,
            [
                "started a",
                "interrupted Terminate",
                "failed a: signal Some(15)"
            ]
        );
    }

    #[test]
    fn heavy_jobs_hold_jobserver_tokens() {
        let pool = Jobserver::new(3).unwrap();
        let drain =
            || -> Vec<jobserver::Token> { std::iter::from_fn(|| pool.try_acquire()).collect() };
        // Both tokens are out, as if a compiler's threads had them.
        let mut taken = drain();
        assert_eq!(taken.len(), 2);
        let lab = Lab::new();
        let mut graph = Graph::new();
        for name in names("job", 5) {
            let lab = Arc::clone(&lab);
            graph.add(name.clone(), Weight::Heavy, &[], move |ctx| {
                assert!(ctx.jobserver().is_some());
                lab.blocking(&name, Ok(()))(ctx)
            });
        }
        graph.add("light", Weight::Light, &[], lab.quick("light", Ok(())));
        let scheduler = scheduler(options(3)).jobserver(Some(pool.clone()));
        let handle = spawn(scheduler, graph);
        // One job runs on the token of the process itself.
        lab.wait_ended("light");
        lab.wait_running(1);
        settle();
        assert_eq!(lab.running(), 1);
        taken.pop();
        lab.wait_running(2);
        settle();
        assert_eq!(lab.running(), 2);
        taken.pop();
        lab.wait_running(3);
        // The jobs hold what there is.
        assert!(pool.try_acquire().is_none());
        lab.open();
        let ran = join(handle);
        assert_eq!(ran.report.outcome, Outcome::Success);
        assert_eq!(lab.max(), 3);
        assert!(ran.log.contains(&"waiting 2 jobserver".to_string()));
        assert!(ran.log.contains(&"waiting 1 jobserver".to_string()));
        assert!(ran.log.contains(&"resumed".to_string()));
        // And every token is back.
        assert_eq!(drain().len(), 2);
    }

    /// By hand (`cargo test --bin ship rustc_accepts -- --ignored`): a real
    /// rustc, compiling a crate of several codegen units as a job of the
    /// scheduler, takes the jobserver it is given without complaint, and
    /// leaves every token where it found it.
    #[test]
    #[ignore = "runs rustc"]
    fn rustc_accepts_the_jobserver() {
        let dir = std::env::temp_dir().join(format!("ship-test-rustc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut source = String::new();
        for module in 0..16 {
            source.push_str(&format!(
                "pub mod m{module} {{ pub fn f(x: u64) -> u64 {{ x.wrapping_mul({module} + 3) }} }}\n"
            ));
        }
        std::fs::write(dir.join("lib.rs"), source).unwrap();
        let rustc = |configure: &dyn Fn(&mut Command)| {
            let mut cmd = Command::new("rustc");
            cmd.args([
                "--crate-type=lib",
                "--crate-name=units",
                "-Ccodegen-units=16",
            ])
            .arg("--out-dir")
            .arg(&dir)
            .arg(dir.join("lib.rs"))
            .env_remove("MAKEFLAGS")
            .env_remove("MFLAGS")
            .env_remove("CARGO_MAKEFLAGS");
            configure(&mut cmd);
            cmd
        };
        let pool = Jobserver::new(4).unwrap();
        let stderr = Mutex::new(String::new());
        let mut graph = Graph::new();
        graph.add("units", Weight::Heavy, &[], |ctx| {
            let jobserver = ctx.jobserver().unwrap();
            let mut cmd = rustc(&|cmd| jobserver.configure(cmd));
            let child = cmd
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            let _watch = ctx.watch(&child);
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            *stderr.lock().unwrap() = String::from_utf8_lossy(&out.stderr).into_owned();
            if out.status.success() {
                Ok(())
            } else {
                Err(out.status.to_string())
            }
        });
        let ran = run(scheduler(options(4)).jobserver(Some(pool.clone())), graph);
        let stderr = stderr.into_inner().unwrap();
        assert_eq!(ran.report.outcome, Outcome::Success, "{stderr}");
        assert_eq!(stderr, "");
        let tokens: Vec<_> = std::iter::from_fn(|| pool.try_acquire()).collect();
        assert_eq!(tokens.len(), 3);
        // The check does see a jobserver that is not there: the same
        // flags, without the descriptors.
        let out = rustc(&|cmd| {
            cmd.env("CARGO_MAKEFLAGS", "-j --jobserver-auth=998,999");
        })
        .output()
        .unwrap();
        let complaint = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(complaint.contains("jobserver"), "{complaint}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Milestones
// ---------------------------------------------------------------------------

fn position(log: &[String], line: &str) -> usize {
    log.iter()
        .position(|l| l == line)
        .unwrap_or_else(|| panic!("no `{line}` in {log:?}"))
}

#[test]
fn dependents_start_at_the_milestone() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Ok(())));
    let b = graph.add("b", Weight::Heavy, &[], lab.blocking("b", Ok(())));
    graph.depend_at(b, a, META);
    // Needs `a` whole.
    graph.add("c", Weight::Heavy, &[a], lab.quick("c", Ok(())));
    // Light jobs wait for milestones as well.
    let d = graph.add("d", Weight::Light, &[], lab.quick("d", Ok(())));
    graph.depend_at(d, a, META);
    let handle = spawn(scheduler(options(4)), graph);
    lab.wait_running(1);
    settle();
    assert_eq!(lab.started(), ["a"]);
    lab.release("a@meta");
    lab.wait_started("b");
    lab.wait_ended("d");
    settle();
    // `a` is still running, and `c` still waits for it.
    assert_eq!(lab.running(), 2);
    assert!(!lab.started().contains(&"c".to_string()));
    lab.release("b");
    lab.wait_ended("b");
    settle();
    assert!(!lab.started().contains(&"c".to_string()));
    lab.release("a");
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(ran.report.status, [Status::Ok; 4]);
    let at = |line: &str| position(&ran.log, line);
    assert_eq!(ran.log[..2], ["started a", "reached a meta"]);
    assert!(at("started b") < at("finished b"));
    assert!(at("finished b") < at("finished a"));
    assert!(at("finished d") < at("finished a"));
    assert!(at("finished a") < at("started c"));
    // The job that reached its milestone is still counted as running.
    let reached = ran.steps[at("reached a meta")];
    assert_eq!((reached.running, reached.ok, reached.done()), (1, 0, 0));
    let finished_b = ran.steps[at("finished b")];
    assert_eq!(
        finished_b.running,
        1 + usize::from(at("finished d") > at("finished b"))
    );
    assert_eq!(ran.progress.ok, 4);
    assert_eq!(ran.progress.done(), 4);
    assert_eq!(ran.progress.running, 0);
}

#[test]
fn a_job_past_its_milestone_keeps_its_slot() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Ok(())));
    for name in ["b", "c", "d"] {
        let job = graph.add(name, Weight::Heavy, &[], lab.blocking(name, Ok(())));
        graph.depend_at(job, a, META);
    }
    let handle = spawn(scheduler(options(2)), graph);
    lab.wait_running(1);
    lab.release("a@meta");
    lab.wait_running(2);
    settle();
    // Two slots: `a` has one, the three that wait for it share the other.
    assert_eq!(lab.running(), 2);
    assert_eq!(lab.started(), ["a", "b"]);
    lab.release("b");
    lab.wait_started("c");
    settle();
    assert_eq!(lab.running(), 2);
    // Once `a` is over its slot is free.
    lab.release("a");
    lab.wait_started("d");
    lab.open();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(lab.max(), 2);
    assert_eq!(ran.progress.ok, 4);
}

#[cfg(unix)]
#[test]
fn a_job_past_its_milestone_holds_its_token() {
    let jobserver = Jobserver::new(3).unwrap();
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Ok(())));
    let b = graph.add("b", Weight::Heavy, &[], lab.blocking("b", Ok(())));
    graph.depend_at(b, a, META);
    let c = graph.add("c", Weight::Heavy, &[], lab.blocking("c", Ok(())));
    graph.depend_at(c, a, META);
    // Slots aplenty: the tokens are what is short.
    let handle = spawn(
        scheduler(options(8)).jobserver(Some(jobserver.clone())),
        graph,
    );
    lab.wait_running(1);
    lab.release("a@meta");
    lab.wait_running(3);
    // `a` runs on the token of the process, `b` and `c` hold the two of
    // the jobserver: none is left while all three run.
    assert!(jobserver.try_acquire().is_none());
    lab.release("b");
    lab.wait_ended("b");
    let start = Instant::now();
    let token = loop {
        if let Some(token) = jobserver.try_acquire() {
            break token;
        }
        assert!(start.elapsed() < PATIENCE, "the token never came back");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert!(jobserver.try_acquire().is_none());
    drop(token);
    lab.open();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
}

#[test]
fn a_job_past_its_milestone_counts_for_the_memory_gate() {
    let lab = Lab::new();
    let memory = FakeMemory::new(0);
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Ok(())));
    let b = graph.add("b", Weight::Heavy, &[], lab.blocking("b", Ok(())));
    graph.depend_at(b, a, META);
    let handle = spawn(scheduler(options(4)).memory(memory.source()), graph);
    lab.wait_running(1);
    lab.release("a@meta");
    // `b` is ready, but it is not the first job: `a` is running, and
    // there is no memory for a second one.
    let reads = memory.reads();
    let start = Instant::now();
    while memory.reads() < reads + 10 {
        assert!(start.elapsed() < PATIENCE, "the gate is not looked at");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(lab.started(), ["a"]);
    memory.set(1_000_000);
    lab.wait_started("b");
    lab.open();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    let at = |line: &str| position(&ran.log, line);
    assert!(at("reached a meta") < at("waiting 1 memory"));
    assert!(at("waiting 1 memory") < at("resumed"));
    assert!(at("started b") < at("finished a"));
}

#[test]
fn a_failure_after_the_milestone() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Err("late".into())));
    let b = graph.add("b", Weight::Heavy, &[], lab.blocking("b", Ok(())));
    graph.depend_at(b, a, META);
    // Waits for the end of `a`.
    let c = graph.add("c", Weight::Heavy, &[a], lab.quick("c", Ok(())));
    // Waits for the milestone, and for a slot.
    let d = graph.add("d", Weight::Heavy, &[], lab.quick("d", Ok(())));
    graph.depend_at(d, a, META);
    let e = graph.add("e", Weight::Heavy, &[b], lab.quick("e", Ok(())));
    let handle = spawn(scheduler(options(2)), graph);
    lab.wait_running(1);
    lab.release("a@meta");
    lab.wait_started("b");
    lab.release("a");
    lab.wait_ended("a");
    // `b` is left to finish; nothing else starts, not even `d`, which
    // waited for nothing but a slot.
    settle();
    assert_eq!(lab.running(), 1);
    assert_eq!(lab.started(), ["a", "b"]);
    lab.release("b");
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Failed);
    assert_eq!(
        ran.report.status,
        [
            Status::Failed,
            Status::Ok,
            Status::Skipped,
            Status::Skipped,
            Status::Skipped
        ]
    );
    assert_eq!(
        ran.report.jobs(Status::Skipped).collect::<Vec<_>>(),
        [c, d, e]
    );
    assert_eq!(ran.report.failures.len(), 1);
    assert_eq!(ran.report.failures[0].error, "late");
    assert_eq!(
        ran.log,
        [
            "started a",
            "reached a meta",
            "started b",
            "failed a: late",
            "finished b"
        ]
    );
    assert_eq!(
        ran.progress,
        Progress {
            total: 5,
            ok: 1,
            failed: 1,
            skipped: 0,
            running: 0
        }
    );
}

#[test]
fn keep_going_after_a_failure_past_the_milestone() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Err("late".into())));
    // Running when `a` fails.
    let b = graph.add("b", Weight::Heavy, &[], lab.blocking("b", Ok(())));
    graph.depend_at(b, a, META);
    // Needs `a` whole, and what needs that.
    let c = graph.add("c", Weight::Heavy, &[a], lab.quick("c", Ok(())));
    let e = graph.add("e", Weight::Heavy, &[c], lab.quick("e", Ok(())));
    // Ready when `a` fails, waiting for a slot.
    let d = graph.add("d", Weight::Heavy, &[], lab.quick("d", Ok(())));
    graph.depend_at(d, a, META);
    // Behind the jobs that only needed the milestone.
    let f = graph.add("f", Weight::Heavy, &[b], lab.quick("f", Ok(())));
    let g = graph.add("g", Weight::Heavy, &[], lab.quick("g", Ok(())));
    graph.depend_at(g, d, META);
    // Needs the milestone and the end: the end it is.
    let h = graph.add("h", Weight::Heavy, &[a], lab.quick("h", Ok(())));
    graph.depend_at(h, a, META);
    let mut options = options(2);
    options.keep_going = true;
    let handle = spawn(scheduler(options), graph);
    lab.wait_running(1);
    lab.release("a@meta");
    lab.wait_started("b");
    settle();
    assert_eq!(lab.started(), ["a", "b"]);
    lab.release("a");
    // The milestone was reached: what waited for it alone still runs.
    lab.wait_ended("d");
    lab.wait_ended("g");
    lab.release("b");
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Failed);
    let status = |job: JobId| ran.report.status[job.index()];
    assert_eq!(status(a), Status::Failed);
    for job in [b, d, f, g] {
        assert_eq!(status(job), Status::Ok, "{job:?}");
    }
    for job in [c, e, h] {
        assert_eq!(status(job), Status::Skipped, "{job:?}");
    }
    assert!(
        !lab.started()
            .iter()
            .any(|name| ["c", "e", "h"].contains(&name.as_str()))
    );
    assert_eq!(
        ran.progress,
        Progress {
            total: 8,
            ok: 4,
            failed: 1,
            skipped: 3,
            running: 0
        }
    );
    // The counts add up after every event.
    for (line, step) in ran.log.iter().zip(&ran.steps) {
        assert!(step.done() + step.running <= step.total, "{line}: {step:?}");
    }
    let failed = ran.steps[position(&ran.log, "failed a: late")];
    assert_eq!((failed.failed, failed.skipped), (1, 3));
}

#[test]
fn a_milestone_never_signalled() {
    // The end of a job is as good as its milestones.
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.quick("a", Ok(())));
    let b = graph.add("b", Weight::Heavy, &[], lab.quick("b", Ok(())));
    graph.depend_at(b, a, META);
    let ran = run(scheduler(options(2)), graph);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(
        ran.log,
        ["started a", "finished a", "started b", "finished b"]
    );

    // A failure without the milestone leaves its dependents out.
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.quick("a", Err("no".into())));
    let b = graph.add("b", Weight::Heavy, &[], lab.quick("b", Ok(())));
    graph.depend_at(b, a, META);
    let c = graph.add("c", Weight::Heavy, &[], lab.quick("c", Ok(())));
    graph.depend_at(c, b, META);
    let mut keep_going = options(2);
    keep_going.keep_going = true;
    let ran = run(scheduler(keep_going), graph);
    assert_eq!(
        ran.report.status,
        [Status::Failed, Status::Skipped, Status::Skipped]
    );
    assert_eq!(ran.progress.skipped, 2);
    assert_eq!(lab.started(), ["a"]);
}

#[test]
fn milestones_are_told_apart_and_told_once() {
    const OTHER: Milestone = Milestone("other");
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = {
        let lab = Arc::clone(&lab);
        graph.add("a", Weight::Heavy, &[], move |ctx| {
            lab.enter("a");
            ctx.reached(META);
            ctx.reached(META);
            lab.wait("the release of a@other", |state| {
                state.released.contains("a@other")
            });
            ctx.reached(OTHER);
            lab.wait("the release of a", |state| state.released.contains("a"));
            ctx.reached(META);
            lab.leave("a");
            Ok(())
        })
    };
    let meta = graph.add("meta", Weight::Heavy, &[], lab.quick("meta", Ok(())));
    graph.depend_at(meta, a, META);
    graph.depend_at(meta, a, META);
    let other = graph.add("other", Weight::Heavy, &[], lab.quick("other", Ok(())));
    graph.depend_at(other, a, OTHER);
    let both = graph.add("both", Weight::Heavy, &[], lab.quick("both", Ok(())));
    graph.depend_at(both, a, META);
    graph.depend_at(both, a, OTHER);
    // The plain dependency wins over the milestone, in either order.
    let whole = graph.add("whole", Weight::Heavy, &[], lab.quick("whole", Ok(())));
    graph.depend_at(whole, a, META);
    graph.depend(whole, a);
    let handle = spawn(scheduler(options(4)), graph);
    lab.wait_ended("meta");
    settle();
    assert_eq!(lab.started(), ["a", "meta"]);
    lab.release("a@other");
    lab.wait_ended("other");
    lab.wait_ended("both");
    settle();
    assert!(!lab.started().contains(&"whole".to_string()));
    lab.release("a");
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(ran.report.status, [Status::Ok; 5]);
    let count = |line: &str| ran.log.iter().filter(|l| *l == line).count();
    assert_eq!(count("reached a meta"), 1);
    assert_eq!(count("reached a other"), 1);
    assert!(position(&ran.log, "finished a") < position(&ran.log, "started whole"));
    assert_eq!(META.to_string(), "meta");
}

#[test]
fn without_pipelining_a_milestone_is_the_end() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], lab.staged("a", Ok(())));
    let b = graph.add("b", Weight::Heavy, &[], lab.quick("b", Ok(())));
    graph.depend_at(b, a, META);
    let mut options = options(4);
    options.pipelining = false;
    let handle = spawn(scheduler(options), graph);
    lab.wait_running(1);
    lab.release("a@meta");
    settle();
    assert_eq!(lab.started(), ["a"]);
    lab.release("a");
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(
        ran.log,
        [
            "started a",
            "reached a meta",
            "finished a",
            "started b",
            "finished b"
        ]
    );
}

#[test]
fn cancelling_with_jobs_past_their_milestone() {
    let lab = Lab::new();
    let mut graph = Graph::new();
    let a = {
        let lab = Arc::clone(&lab);
        let wait = until_cancelled(&lab, "a");
        graph.add("a", Weight::Heavy, &[], move |ctx| {
            ctx.reached(META);
            wait(ctx)
        })
    };
    let b = graph.add("b", Weight::Heavy, &[], until_cancelled(&lab, "b"));
    graph.depend_at(b, a, META);
    let c = graph.add("c", Weight::Heavy, &[], lab.quick("c", Ok(())));
    graph.depend_at(c, a, META);
    graph.add("d", Weight::Heavy, &[a], lab.quick("d", Ok(())));
    let scheduler = scheduler(options(2));
    let canceller = scheduler.canceller();
    let handle = spawn(scheduler, graph);
    lab.wait_running(2);
    canceller.cancel();
    let ran = join(handle);
    assert_eq!(ran.report.outcome, Outcome::Interrupted(Cause::Cancelled));
    assert_eq!(
        ran.report.status,
        [
            Status::Failed,
            Status::Failed,
            Status::Skipped,
            Status::Skipped
        ]
    );
    assert_eq!(lab.started().len(), 2);
    assert_eq!(
        ran.log[..4],
        [
            "started a",
            "reached a meta",
            "started b",
            "interrupted Cancelled"
        ]
    );
    assert_eq!(ran.progress.failed, 2);
    assert_eq!(ran.progress.running, 0);
}

#[test]
fn milestones_make_cycles_too() {
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], |_| Ok(()));
    let b = graph.add("b", Weight::Heavy, &[a], |_| Ok(()));
    graph.depend_at(a, b, META);
    assert_eq!(
        scheduler(options(2))
            .run(graph, &mut |_, _| {})
            .unwrap_err(),
        GraphError::Cycle(vec!["a".into(), "b".into()])
    );
    let mut graph = Graph::new();
    let a = graph.add("a", Weight::Heavy, &[], |_| Ok(()));
    graph.depend_at(a, JobId(7), META);
    assert_eq!(
        scheduler(options(2))
            .run(graph, &mut |_, _| {})
            .unwrap_err(),
        GraphError::UnknownDependency { job: "a".into() }
    );
}

#[test]
fn stress_with_milestones() {
    // A chain of jobs each waiting for the milestone of the one before,
    // with a job behind each that waits for its end: everything runs, in
    // an order that respects both kinds of dependency.
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut graph = Graph::new();
    let mut before: Option<JobId> = None;
    for index in 0..200 {
        let log = Arc::clone(&order);
        let job = graph.add(format!("lib{index}"), Weight::Heavy, &[], move |ctx| {
            log.lock().unwrap().push(format!("meta {index}"));
            ctx.reached(META);
            std::thread::yield_now();
            log.lock().unwrap().push(format!("end {index}"));
            Ok(())
        });
        if let Some(before) = before {
            graph.depend_at(job, before, META);
        }
        let log = Arc::clone(&order);
        graph.add(format!("bin{index}"), Weight::Light, &[job], move |_| {
            log.lock().unwrap().push(format!("bin {index}"));
            Ok(())
        });
        before = Some(job);
    }
    let ran = run(scheduler(options(8)), graph);
    assert_eq!(ran.report.outcome, Outcome::Success);
    assert_eq!(ran.progress.ok, 400);
    let order = order.lock().unwrap();
    let at = |line: String| order.iter().position(|l| *l == line).unwrap();
    for index in 1..200 {
        assert!(at(format!("meta {}", index - 1)) < at(format!("meta {index}")));
        assert!(at(format!("end {index}")) < at(format!("bin {index}")));
    }
}

#[test]
fn pipelining_setting() {
    if std::env::var_os("SHIP_PIPELINING").is_some() {
        return;
    }
    let options = |text| Options::from_config(&Config::from_toml(text).unwrap());
    assert!(Options::default().pipelining);
    assert!(options("").pipelining);
    assert!(options("[ship]\npipelining = true\n").pipelining);
    assert!(!options("[ship]\npipelining = false\n").pipelining);
    assert!(!options("[ship]\npipelining = 'off'\n").pipelining);
}
