//! A share server ends when the `ap run` that started it is killed, even
//! one that a guest took over and that ignores the end of its socket.

#![cfg(target_os = "linux")]

mod guest;

use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use share::{Mode, Root};

/// Set for the process that stands in for `ap run`, which starts the
/// servers, and hidden from the servers it starts.
const PARENT: &str = "AP_SHARE_DEATH_PARENT";
/// Set for the servers, which stand in for ones a guest took over.
const SERVER: &str = "AP_SHARE_DEATH_SERVER";

/// The processes the test starts, when it starts this program again with
/// [`SERVER`] set, and [`PARENT`] too for the stand-in for `ap run`. They
/// run before the test harness, so each is its process's only thread, as
/// `ap run` is when it starts the servers.
#[used]
#[unsafe(link_section = ".init_array")]
static STAND_IN: extern "C" fn() = stand_in;

extern "C" fn stand_in() {
    // The stand-in for `ap run` has both set, and the servers it starts
    // have only the second.
    let parent = env::var_os(PARENT).is_some();
    guest::server_process(SERVER, |_| {
        if parent {
            start_servers();
        }
        // A server that ignores the end of its socket, or `ap run` waiting
        // on its run, until it is killed.
        loop {
            // SAFETY: `pause` takes nothing, and changes no memory.
            unsafe { libc::pause() };
        }
    });
}

/// Starts a server of `rw` shares, and one of the others, as `ap run`
/// does, and writes their process ids to standard output.
fn start_servers() {
    let directory = File::open(env::temp_dir()).unwrap();
    let roots = [
        Root::new(directory.as_fd(), Mode::ReadWrite),
        Root::new(directory.as_fd(), Mode::ReadOnly),
    ];
    let exe = env::current_exe().unwrap();
    let hidden = [PARENT.to_string()];
    let servers = share::start(&exe, &roots, &hidden, None, io::stderr().as_fd()).unwrap();
    let pids: Vec<_> = (servers.started.iter())
        .map(|server| server.process.id().to_string())
        .collect();
    let mut stdout = std::io::stdout();
    writeln!(stdout, "{}", pids.join(" ")).unwrap();
    stdout.flush().unwrap();
}

/// A pidfd for `pid`, which needn't be a child of this process.
fn pidfd_open(pid: libc::pid_t) -> OwnedFd {
    // SAFETY: this call takes plain integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    assert!(fd >= 0, "pidfd_open: {}", std::io::Error::last_os_error());
    // SAFETY: the descriptor is new, and nothing else owns it.
    unsafe { OwnedFd::from_raw_fd(fd as i32) }
}

/// Whether the process of `pidfd` ends within `millis`.
fn ends_within(pidfd: &OwnedFd, millis: i32) -> bool {
    let mut watched = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `watched` is one valid `pollfd`, which outlives the call.
        match unsafe { libc::poll(&mut watched, 1, millis) } {
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            ready => return ready == 1,
        }
    }
}

// spec(Run): **End.** A run that `ap run` started ends when that `ap run` exits, for any reason, including a closed terminal or a killed `ap run` process, and its VM stops with it.
#[test]
fn a_share_server_ends_when_the_ap_run_that_started_it_is_killed() {
    let mut parent = Command::new(env::current_exe().unwrap());
    parent
        .env(PARENT, "1")
        .env(SERVER, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // The stand-in for `ap run` ends with the test, however it ends.
    // SAFETY: the closure runs in the forked child, and makes only a system
    // call that takes and returns plain integers.
    unsafe {
        parent.pre_exec(|| {
            match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
    let mut parent = parent.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(parent.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let servers: Vec<OwnedFd> = (line.split_whitespace())
        .map(|pid| pidfd_open(pid.parse().unwrap()))
        .collect();
    assert_eq!(servers.len(), 2, "{line:?}");
    // Both are running before the stand-in for `ap run` is killed.
    let running: Vec<bool> = servers.iter().map(|pidfd| !ends_within(pidfd, 0)).collect();
    assert_eq!(running, [true, true], "the rw server, then the other");
    parent.kill().unwrap();
    parent.wait().unwrap();
    let ended: Vec<bool> = servers
        .iter()
        .map(|pidfd| ends_within(pidfd, 10_000))
        .collect();
    for pidfd in &servers {
        // SAFETY: this call takes plain integers and a null `siginfo_t`.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
    }
    assert_eq!(ended, [true, true], "the rw server, then the other");
}
