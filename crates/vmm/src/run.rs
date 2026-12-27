//! What ends a run of the vCPU from another thread, which is the same for
//! every hypervisor: the watchdog at the deadline, and a [`Waker`]. Each
//! hypervisor has its own [`Kick`].

use crate::deadline::Deadline;
use crate::hypervisor::Kick;
use crate::{Bus, Stop};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, Thread};

/// Wakes a vCPU that [`Vcpu::run_waking`](crate::Vcpu::run_waking) runs, from
/// any thread, so that [`Bus::woken`] runs on the vCPU's thread soon after.
/// Wakes coalesce, and one that comes before the run starts is handled when
/// it does.
#[derive(Default)]
pub struct Waker {
    /// Whether a wake is waiting to be handled.
    pending: AtomicBool,
    /// What kicks the running vCPU, for as long as it runs.
    running: Mutex<Option<Kick>>,
}

impl Waker {
    /// Asks the vCPU's thread to call [`Bus::woken`].
    pub fn wake(&self) {
        self.pending.store(true, Ordering::SeqCst);
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kick) = *running {
            // SAFETY: `Running` clears this under this lock before the run
            // ends.
            unsafe { kick.send() };
        }
    }
}

/// Lets a [`Waker`] reach the vCPU until it drops.
struct Running<'a>(&'a Waker);

impl<'a> Running<'a> {
    fn start(waker: &'a Waker, kick: Kick) -> Self {
        let mut running = waker.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running = Some(kick);
        Running(waker)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *self
            .0
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Calls `enter`, which runs the guest until its next exit and handles that,
/// until it says why the vCPU stops. `kick` makes the run in `enter` return,
/// or the next one if none is under way. It comes at `deadline`, once the
/// flag that `enter` gets is set, and whenever `waker` wakes the vCPU, which
/// calls [`Bus::woken`] before the guest goes on.
///
/// # Safety
///
/// `kick` must stay valid until this returns.
pub unsafe fn until_stop<B: Bus>(
    kick: Kick,
    deadline: &Deadline,
    waker: &Waker,
    bus: &mut B,
    mut enter: impl FnMut(&mut B, &AtomicBool) -> io::Result<Option<Stop>>,
) -> io::Result<Stop> {
    let done = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let _running = Running::start(waker, kick);
    thread::scope(|scope| {
        let watchdog = scope.spawn(|| watch(deadline, &done, &timed_out, kick));
        let _cancel = CancelWatchdog {
            done: &done,
            watchdog: watchdog.thread(),
        };
        loop {
            if waker.pending.swap(false, Ordering::SeqCst) {
                bus.woken();
            }
            if let Some(stop) = enter(bus, &timed_out)? {
                return Ok(stop);
            }
        }
    })
}

/// Ends the watchdog on drop, so that a panic in a device doesn't wait
/// out the timeout.
struct CancelWatchdog<'a> {
    done: &'a AtomicBool,
    watchdog: &'a Thread,
}

impl Drop for CancelWatchdog<'_> {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        self.watchdog.unpark();
    }
}

/// Waits for `deadline`, and then stops the vCPU unless it is `done`. The
/// mark comes before the kick, so whatever run the kick ends sees it.
fn watch(deadline: &Deadline, done: &AtomicBool, timed_out: &AtomicBool, kick: Kick) {
    loop {
        if done.load(Ordering::SeqCst) {
            return;
        }
        let wait = deadline.wait();
        if wait.is_zero() {
            break;
        }
        thread::park_timeout(wait);
    }
    timed_out.store(true, Ordering::SeqCst);
    // SAFETY: `until_stop` joins this thread before it returns.
    unsafe { kick.send() };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[cfg(target_os = "linux")]
    #[test]
    fn a_wake_before_the_run_waits_for_it_and_one_during_kicks_the_vcpu() {
        use std::sync::atomic::AtomicU8;

        let waker = Waker::default();
        waker.wake();
        assert!(waker.pending.load(Ordering::SeqCst));

        let exit = AtomicU8::new(0);
        let running = Running::start(&waker, Kick::this_thread(&exit).unwrap());
        waker.wake();
        assert_eq!(exit.load(Ordering::SeqCst), 1);
        drop(running);
        exit.store(0, Ordering::SeqCst);
        waker.wake();
        assert_eq!(
            exit.load(Ordering::SeqCst),
            0,
            "a run that ended was kicked"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_watchdog_kicks_a_vcpu_that_outlives_the_timeout() {
        use std::sync::atomic::AtomicU8;

        let done = AtomicBool::new(false);
        let timed_out = AtomicBool::new(false);
        let exit = AtomicU8::new(0);
        watch(
            &Deadline::after(Duration::from_millis(1)),
            &done,
            &timed_out,
            Kick::this_thread(&exit).unwrap(),
        );
        assert_eq!(exit.load(Ordering::SeqCst), 1);
        assert!(timed_out.load(Ordering::SeqCst));
    }

    #[test]
    fn cancelling_the_watchdog_wakes_it_at_once() {
        let done = AtomicBool::new(false);
        let start = Instant::now();
        thread::scope(|scope| {
            let watchdog = scope.spawn(|| {
                while !done.load(Ordering::SeqCst) && start.elapsed() < TIMEOUT {
                    thread::park_timeout(TIMEOUT);
                }
            });
            drop(CancelWatchdog {
                done: &done,
                watchdog: watchdog.thread(),
            });
        });
        assert!(start.elapsed() < TIMEOUT);
        assert!(done.load(Ordering::SeqCst));
    }
}
