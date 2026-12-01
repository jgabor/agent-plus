//! A time limit that counts no long stop of this process.
//!
//! Job control can stop the process that holds a VM, and every thread of it
//! stops, the vCPU's too. No clock leaves out the time a process spends
//! stopped, so a [`Deadline`] counts the time between one look at it and the
//! next. While the VM runs, its watchdog looks at least every [`STEP`], so a
//! gap longer than [`LONGEST`] is one in which the process was stopped, and
//! it counts nothing. Such a stop costs the limit nothing, and makes it run
//! at most a step longer. A shorter stop counts as running time. Whatever
//! waits on a deadline when nothing else looks must look every [`STEP`]
//! too.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// The longest that a wait on a deadline lasts before it looks again.
pub const STEP: Duration = Duration::from_secs(1);

/// The longest gap between two looks that counts. A thread that a busy
/// machine wakes later than this makes the limit run longer, never shorter.
pub const LONGEST: Duration = Duration::from_secs(2);

/// A time limit that its clones share, so that the threads of one machine
/// agree on it.
#[derive(Clone, Debug)]
pub struct Deadline(Arc<Mutex<Counted>>);

#[derive(Debug)]
struct Counted {
    left: Duration,
    seen: Instant,
}

impl Deadline {
    /// A deadline `limit` from now.
    pub fn after(limit: Duration) -> Self {
        Self::starting(limit, Instant::now())
    }

    /// A deadline `limit` from `start`.
    pub fn starting(limit: Duration, start: Instant) -> Self {
        Self(Arc::new(Mutex::new(Counted {
            left: limit,
            seen: start,
        })))
    }

    /// What is left at `now`. It counts the time since the last look,
    /// unless that is longer than [`LONGEST`].
    pub fn left_at(&self, now: Instant) -> Duration {
        let mut counted = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let gap = now.saturating_duration_since(counted.seen);
        if gap <= LONGEST {
            counted.left = counted.left.saturating_sub(gap);
        }
        counted.seen = counted.seen.max(now);
        counted.left
    }

    /// How long to wait before looking again: what is left, up to
    /// [`STEP`]. It is zero once the deadline has passed.
    pub fn wait(&self) -> Duration {
        self.left_at(Instant::now()).min(STEP)
    }

    /// Whether the deadline has passed.
    pub fn passed(&self) -> bool {
        self.wait().is_zero()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_passes_once_its_limit_has_run() {
        let start = Instant::now();
        let deadline = Deadline::starting(STEP * 3, start);
        assert_eq!(deadline.left_at(start + STEP), STEP * 2);
        assert_eq!(deadline.left_at(start + STEP * 2), STEP);
        assert_eq!(deadline.left_at(start + STEP * 3), Duration::ZERO);
        assert_eq!(deadline.left_at(start + STEP * 4), Duration::ZERO);
    }

    #[test]
    fn a_gap_longer_than_the_longest_counts_nothing() {
        let start = Instant::now();
        let limit = LONGEST * 2;
        let deadline = Deadline::starting(limit, start);
        assert_eq!(deadline.left_at(start + LONGEST), limit - LONGEST);
        let stopped = start + LONGEST + Duration::from_secs(3600);
        assert_eq!(deadline.left_at(stopped), limit - LONGEST);
        // The look after the gap counts from the gap's end.
        assert_eq!(deadline.left_at(stopped + STEP), limit - LONGEST - STEP);
    }

    #[test]
    fn a_look_from_before_the_last_one_counts_nothing() {
        let start = Instant::now();
        let deadline = Deadline::starting(Duration::from_secs(60), start);
        assert_eq!(deadline.left_at(start + STEP), Duration::from_secs(59));
        assert_eq!(deadline.left_at(start), Duration::from_secs(59));
        assert_eq!(deadline.left_at(start + STEP), Duration::from_secs(59));
    }

    #[test]
    fn clones_share_one_deadline() {
        let start = Instant::now();
        let deadline = Deadline::starting(Duration::from_secs(60), start);
        let clone = deadline.clone();
        assert_eq!(clone.left_at(start + STEP), Duration::from_secs(59));
        assert_eq!(deadline.left_at(start + STEP), Duration::from_secs(59));
    }

    #[test]
    fn a_wait_lasts_at_most_a_step_and_ends_at_the_deadline() {
        let long = Deadline::after(Duration::from_secs(60));
        assert_eq!(long.wait(), STEP);
        assert!(!long.passed());
        assert!(Deadline::after(STEP / 2).wait() <= STEP / 2);
        assert!(Deadline::after(Duration::ZERO).passed());
    }
}
