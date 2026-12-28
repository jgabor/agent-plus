//! Job control, for the tests that suspend an `ap`, and a way to hold each
//! process that it starts just as it begins, so that a test can send it a
//! stop there.

use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::mpsc;
use std::thread;

use super::{Started, wait_until};

/// Sends `signal` to each process in the job of `ap`, as a terminal does.
pub fn signal_job(ap: &Started, signal: i32) {
    // SAFETY: this call takes plain integers, and `ap`, which the test
    // hasn't reaped, leads a process group of its own.
    assert_eq!(unsafe { libc::kill(-(ap.id() as i32), signal) }, 0);
}

/// Whether job control has stopped the process `pid`, as its shell sees it:
/// only once each of its threads has stopped.
pub fn stopped(pid: u32) -> bool {
    let states = states(pid);
    !states.is_empty() && states.iter().all(|state| *state == 'T')
}

/// Whether job control has stopped each process in the job of `ap` that
/// hasn't ended.
fn job_stopped(ap: &Started) -> bool {
    let processes = fs::read_dir("/proc").unwrap();
    processes
        .filter_map(|process| process.ok()?.file_name().to_str()?.parse().ok())
        .filter(|pid| in_job(*pid, ap))
        .all(|pid| states(pid).iter().all(|state| "TZX".contains(*state)))
}

/// The state of each thread of the process `pid`, as
/// `/proc/<pid>/task/<thread>/stat` says, or none once the process is gone.
fn states(pid: u32) -> Vec<char> {
    let threads = fs::read_dir(format!("/proc/{pid}/task"));
    let stats = (threads.into_iter().flatten())
        .filter_map(|thread| fs::read_to_string(thread.ok()?.path().join("stat")).ok());
    stats
        .filter_map(|stat| stat.rsplit_once(") ")?.1.chars().next())
        .collect()
}

/// Whether the process `pid` blocks `signal`, as `/proc/<pid>/status` says.
fn blocks(pid: u32, signal: i32) -> bool {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    (status.lines())
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .is_some_and(|mask| u64::from_str_radix(mask.trim(), 16).unwrap() & 1 << (signal - 1) != 0)
}

/// Whether the process `pid` is in the job of `ap`.
fn in_job(pid: u32, ap: &Started) -> bool {
    // SAFETY: this call takes and returns plain integers.
    unsafe { libc::getpgid(pid as i32) == ap.id() as i32 }
}

/// Holds each process that an `ap` starts at the calls that begin it:
/// `setpgid`, by which it leaves the job, and `execve`, by which it starts
/// its program. Dropped, it fails the calls that it holds.
pub struct Starts(File);

/// A process that [`Starts`] holds at `call`.
struct Start {
    id: u64,
    pid: u32,
    call: libc::c_long,
}

impl Starts {
    /// What `start` starts, and each later start by that.
    pub fn of(start: impl FnOnce() -> Started + Send) -> (Starts, Started) {
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            // The filter is for a thread and what it starts, so it is on a
            // thread that does nothing else.
            let started = scope.spawn(move || {
                sender.send(Starts::hold()).unwrap();
                start()
            });
            let starts = receiver.recv().unwrap();
            // The `ap` itself, in a job of its own.
            for call in [libc::SYS_setpgid, libc::SYS_execve] {
                wait_until("the start of `ap`", || {
                    let start = starts.next();
                    start.is_some_and(|start| {
                        assert_eq!(start.call, call);
                        starts.go_on(&start);
                        true
                    })
                });
            }
            (starts, started.join().unwrap())
        })
    }

    /// Holds the calls of what this thread starts from here on.
    fn hold() -> Starts {
        let step = |code: u32, if_true, if_false, value| libc::sock_filter {
            code: code as u16,
            jt: if_true,
            jf: if_false,
            k: value,
        };
        let is = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        // The number of the call is the first word of what the filter reads.
        let mut filter = [
            step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
            step(is, 1, 0, libc::SYS_setpgid as u32),
            step(is, 0, 1, libc::SYS_execve as u32),
            step(libc::BPF_RET, 0, 0, libc::SECCOMP_RET_USER_NOTIF),
            step(libc::BPF_RET, 0, 0, libc::SECCOMP_RET_ALLOW),
        ];
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: `program` and the filter it points at outlive the calls,
        // and the descriptor is new, so nothing else owns it.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            let listener = libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                &raw const program,
            );
            assert!(listener >= 0, "{}", io::Error::last_os_error());
            Starts(File::from_raw_fd(listener as i32))
        }
    }

    /// Sends the job that `ap` leads a `SIGTSTP`, as Ctrl-Z does, at each
    /// call that this holds, until `ap` exits or `ended` is true. Each time,
    /// the whole job must stop, and then this resumes it, as `fg` does. It
    /// returns the calls, in order.
    pub fn suspend_in_each(
        &self,
        ap: &mut Started,
        mut ended: impl FnMut() -> bool,
    ) -> Vec<libc::c_long> {
        let mut held = Vec::new();
        wait_until("`ap`", || {
            let Some(start) = self.next() else {
                return ap.exited() || ended();
            };
            // One that stopped with the job asks again once it resumes.
            if held.contains(&(start.pid, start.call)) {
                self.go_on(&start);
                return false;
            }
            held.push((start.pid, start.call));
            signal_job(ap, libc::SIGTSTP);
            wait_until("the signal to reach the process", || {
                stopped(start.pid) || blocks(start.pid, libc::SIGTSTP) || !in_job(start.pid, ap)
            });
            self.go_on(&start);
            wait_until("the job to stop", || {
                // The process may have more of these calls to make before its
                // program starts, and what waits for it can't stop until
                // then.
                if let Some(start) = self.next() {
                    self.go_on(&start);
                }
                ap.exited() || job_stopped(ap)
            });
            if ap.exited() {
                return true;
            }
            signal_job(ap, libc::SIGCONT);
            false
        });
        held.into_iter().map(|(_, call)| call).collect()
    }

    /// The next process that it holds, if one waits now.
    fn next(&self) -> Option<Start> {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` and `held` outlive the calls, and a zeroed
        // `seccomp_notif` is valid, and what the kernel asks for.
        unsafe {
            if libc::poll(&raw mut poll, 1, 0) != 1 || poll.revents & libc::POLLIN == 0 {
                return None;
            }
            let mut held: libc::seccomp_notif = std::mem::zeroed();
            let fd = self.0.as_raw_fd();
            // It fails for a process that ended meanwhile.
            (libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_RECV, &raw mut held) == 0).then(|| Start {
                id: held.id,
                pid: held.pid,
                call: libc::c_long::from(held.data.nr),
            })
        }
    }

    /// Lets a process that it holds make its call. A signal that the process
    /// took meanwhile ended the call, and then this does nothing.
    fn go_on(&self, start: &Start) {
        let mut answer = libc::seccomp_notif_resp {
            id: start.id,
            val: 0,
            error: 0,
            flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
        };
        // SAFETY: `answer` outlives the call.
        unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SEND,
                &raw mut answer,
            )
        };
    }
}
