//! The memory gate: whether another heavy job may be started now.
//!
//! The rule is a pure function of what the scheduler knows: the memory
//! available, when each running heavy job was started, the time, and two
//! settings. See [`Gate::may_start`].

use std::time::Duration;

/// The time a job is given to claim its memory: see [`Gate`].
///
/// A compiler does not take its memory at once. rustc grows through parsing,
/// macro expansion and type checking, and usually peaks in code generation;
/// for most crates that is the matter of a few seconds, for the largest of
/// tens. Ten seconds covers the first and most of the second. Erring on the
/// long side is cheap: the reserve only matters when the available memory is
/// less than `mem-per-job` for each job the build may run, and what it costs
/// then is a slower ramp-up of a build that is short of memory anyway.
/// Erring on the short side is what the gate is there to prevent: jobs
/// admitted on the strength of memory that the jobs before them are about to
/// take.
pub const RAMP: Duration = Duration::from_secs(10);

/// How often the gate looks at the memory again while it holds jobs back.
///
/// Nothing is read while nothing is held. A quarter of a second is short
/// against the seconds a compiler runs for and the time memory takes to come
/// back, and four reads of a few small files per second cost nothing.
pub const POLL: Duration = Duration::from_millis(250);

/// The rule of the memory gate.
///
/// Each running heavy job is assumed to take `mem_per_job` bytes, linearly
/// over the `ramp` that follows its start. What it has taken already shows in
/// the available memory; what it has not taken yet is *reserved*: at its
/// start the whole of `mem_per_job`, half of it at half the ramp, nothing
/// from the end of the ramp on. Another job may start when the available
/// memory, less everything reserved, still holds one `mem_per_job`.
///
/// So when memory is plentiful nothing is held: `n` jobs started in the same
/// instant need `n * mem_per_job` available, as a job count computed up
/// front would. When it is not, jobs are admitted as fast as the ones before
/// them prove to need less than their share, or finish. And when memory
/// frees up all at once, the gate does not start one job per poll on the
/// strength of the same free memory: each start reserves its share at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gate {
    /// The memory to count for a job, in bytes.
    pub mem_per_job: u64,
    /// The time a job is given to claim it: [`RAMP`].
    pub ramp: Duration,
}

impl Gate {
    /// The memory, in bytes, set aside for what the running heavy jobs have
    /// yet to take. `started` holds the time each was started at, on the
    /// clock `now` is read from.
    pub fn reserved(&self, started: &[Duration], now: Duration) -> u64 {
        let ramp = self.ramp.as_nanos();
        let total: u128 = started
            .iter()
            .map(|&start| {
                let age = now.saturating_sub(start).as_nanos();
                match ramp.checked_sub(age) {
                    // Past the ramp, or no ramp at all.
                    None | Some(0) => 0,
                    Some(left) => u128::from(self.mem_per_job) * left / ramp,
                }
            })
            .sum();
        u64::try_from(total).unwrap_or(u64::MAX)
    }

    /// The available memory, in bytes, that starting another heavy job
    /// takes: one `mem_per_job` on top of what is [`reserved`](Gate::reserved).
    pub fn needed(&self, started: &[Duration], now: Duration) -> u64 {
        self.reserved(started, now).saturating_add(self.mem_per_job)
    }

    /// Whether another heavy job may be started now, with `available` bytes
    /// of memory and the running heavy jobs started at the times in
    /// `started`.
    ///
    /// The first job may always start: a build must make progress however
    /// little memory there is, and one compiler at a time is the least it
    /// can run.
    pub fn may_start(&self, available: u64, started: &[Duration], now: Duration) -> bool {
        started.is_empty() || available >= self.needed(started, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    const fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    const GATE: Gate = Gate {
        mem_per_job: 2 * G,
        ramp: secs(10),
    };

    #[test]
    fn one_job_always_runs() {
        assert!(GATE.may_start(0, &[], secs(0)));
        assert!(GATE.may_start(0, &[], secs(100)));
        // A second one never does without memory, however old the first.
        assert!(!GATE.may_start(0, &[secs(0)], secs(100)));
        assert!(!GATE.may_start(2 * G - 1, &[secs(0)], secs(100)));
        assert!(GATE.may_start(2 * G, &[secs(0)], secs(100)));
    }

    #[test]
    fn reserve_decays_over_the_ramp() {
        let started = [secs(100)];
        assert_eq!(GATE.reserved(&started, secs(100)), 2 * G);
        assert_eq!(GATE.reserved(&started, secs(105)), G);
        assert_eq!(GATE.reserved(&started, secs(109)), G / 5);
        assert_eq!(GATE.reserved(&started, secs(110)), 0);
        assert_eq!(GATE.reserved(&started, secs(1000)), 0);
        // A clock that went backwards reserves everything, no more.
        assert_eq!(GATE.reserved(&started, secs(50)), 2 * G);
        assert_eq!(GATE.reserved(&[], secs(100)), 0);
        // Each job has its own.
        let started = [secs(100), secs(105), secs(80)];
        assert_eq!(GATE.reserved(&started, secs(105)), G + 2 * G);
        assert_eq!(GATE.needed(&started, secs(105)), 5 * G);
    }

    #[test]
    fn a_burst_needs_a_share_for_each_job() {
        // Eight jobs in the same instant take what a job count would.
        let mut started = Vec::new();
        let available = 8 * 2 * G;
        for _ in 0..8 {
            assert!(GATE.may_start(available, &started, secs(0)));
            started.push(secs(0));
        }
        assert!(!GATE.may_start(available, &started, secs(0)));
        // 7 GiB let three start: the fourth would need 8.
        let mut started = Vec::new();
        while GATE.may_start(7 * G, &started, secs(0)) {
            started.push(secs(0));
        }
        assert_eq!(started.len(), 3);
    }

    #[test]
    fn admits_as_earlier_jobs_prove_small() {
        // 5 GiB that stay available: the jobs running take next to nothing.
        let mut started = vec![secs(0), secs(0)];
        assert!(!GATE.may_start(5 * G, &started, secs(0)));
        assert!(!GATE.may_start(5 * G, &started, secs(2)));
        // 2 * 2 GiB * 3/4 reserved, and 2 GiB for the new one.
        assert!(GATE.may_start(5 * G, &started, secs(3)));
        started.push(secs(3));
        // The new job brings its whole share back.
        assert!(!GATE.may_start(5 * G, &started, secs(3)));
        assert!(GATE.may_start(5 * G, &started, secs(8)));
    }

    #[test]
    fn memory_freed_at_once_is_not_spent_twice() {
        // Under pressure with one old job running; then 6 GiB come back.
        let mut started = vec![secs(0)];
        assert!(!GATE.may_start(G, &started, secs(60)));
        let mut admitted = 0;
        // Polled again and again within the same second, before the new
        // jobs have had the time to take anything.
        for _ in 0..10 {
            if GATE.may_start(6 * G, &started, secs(61)) {
                started.push(secs(61));
                admitted += 1;
            }
        }
        assert_eq!(admitted, 3);
    }

    #[test]
    fn degenerate_settings() {
        // No ramp: only what is available now counts.
        let gate = Gate {
            mem_per_job: G,
            ramp: Duration::ZERO,
        };
        assert_eq!(gate.reserved(&[secs(5)], secs(5)), 0);
        assert!(gate.may_start(G, &[secs(5)], secs(5)));
        // Nothing overflows.
        let gate = Gate {
            mem_per_job: u64::MAX,
            ramp: secs(10),
        };
        assert_eq!(gate.reserved(&[secs(0), secs(0)], secs(0)), u64::MAX);
        assert_eq!(gate.needed(&[secs(0)], secs(0)), u64::MAX);
        assert!(!gate.may_start(u64::MAX - 1, &[secs(0)], secs(5)));
    }
}
