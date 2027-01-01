//! `ap run` and the commands that reach an active run, on a Mac, with a
//! closed network. The checks in `run.rs` cover the same on Linux, and much
//! more, but they read `/proc`. So these check what `ap` does in its own way
//! on a Mac: how the run's processes start, and end with `ap run`, how a
//! command finds the run's socket, and how `ap stop` resumes a suspended
//! run.

#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use t1::report::{shown, string};
use t1::scratch::{Run, Scratch};
use t1::started::{Started, started_as, stopped, wait_until};
use t1::{guest_binary, os, running};

/// How long each `ap` that [`Scratch::ap`] runs may take.
const TIMEOUT: Duration = Duration::from_secs(120);
/// The fake harness exits with this, so that a run's status is the harness's.
const STATUS: i32 = 3;
/// The status of a run whose harness ended by `SIGTERM`.
const TERMINATED: i32 = 128 + 15;

/// A scratch home for the test `test`, with an agent named `agent`, whose
/// harness is the fake one, with `more` lines.
fn scratch(test: &str, more: &str) -> Scratch {
    let scratch = Scratch::new(&format!("mac-{test}"), os::put, TIMEOUT);
    let agentfile = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n";
    let status = format!("ENV FAKE_HARNESS_STATUS {STATUS}\n");
    scratch.build("agent", &format!("{agentfile}{status}{more}"));
    scratch
}

/// `ap` with `args`, and no `timeout` around it, so that a signal and a
/// terminal reach it alone.
fn ap(scratch: &Scratch, args: &[&str]) -> Command {
    let mut command = Command::new(guest_binary::host_ap());
    command
        .args(args)
        .env_clear()
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .stdin(Stdio::null());
    command
}

/// Starts a headless run as a job of its own, as a shell starts it, and
/// returns it once its harness has reported.
fn start(scratch: &Scratch) -> Run {
    let mut command = ap(scratch, &["run", "agent", "-p", "hi"]);
    Run::start(scratch, command.process_group(0))
}

/// The run's other processes: the one that holds the VM, the network
/// process, and the cleanup process.
fn others(run: &Run) -> [u32; 3] {
    ["ap-run-process", "ap-network", "ap-run-cleanup"].map(|program| {
        let found = started_as(run.process.0.id(), format!("{program}\0").as_bytes());
        assert_eq!(found.len(), 1, "{program}: {found:?}");
        found[0]
    })
}

/// The rows that `ap ps` prints after its header, each split into columns.
fn ps(scratch: &Scratch, options: &[&str]) -> Vec<Vec<String>> {
    let output = scratch.ap(&[&["ps"], options].concat());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let rows = String::from_utf8(output.stdout).unwrap();
    let columns = |row: &str| row.split_whitespace().map(str::to_owned).collect();
    rows.lines().skip(1).map(columns).collect()
}

/// Fails unless a command succeeded, and printed `stdout` and no error.
#[track_caller]
fn printed(output: &Output, stdout: &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), stdout);
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// The exit status of `process`, once it has one.
#[track_caller]
fn status(process: &mut Started) -> Option<i32> {
    let process = RefCell::new(&mut process.0);
    wait_until(
        || process.borrow_mut().try_wait().unwrap().is_some(),
        "it didn't exit",
    );
    process.into_inner().wait().unwrap().code()
}

/// Waits until none of `processes` runs.
#[track_caller]
fn ended(processes: &[u32]) {
    let all = || !processes.iter().any(|pid| running(*pid));
    wait_until(all, "a process outlived its run");
}

/// Suspends the whole job of `run`, as Ctrl-Z does, and returns once `ap
/// run` and each of `others` has stopped.
fn suspend(run: &Run, others: &[u32]) {
    let job = run.process.0.id();
    // SAFETY: `kill` takes and returns plain integers.
    let sent = unsafe { libc::kill(-(job as libc::pid_t), libc::SIGTSTP) };
    assert_eq!(sent, 0, "{}", io::Error::last_os_error());
    let all = || stopped(job) && others.iter().all(|pid| stopped(*pid));
    wait_until(all, "the run didn't stop");
}

// spec(Run): `ap run <agent> [-p <prompt>]` starts an agent in a new Linux microVM.
// spec(ap ps): `ap ps` lists the active runs.
// spec(ap logs): It prints the run's output from its start, for an active run up to that moment, and exits 0.
// spec(ap exec): `ap exec <run> <command> [<arg>...]` runs a command inside an active run, and exits with the command's status.
// spec(ap stop): `ap stop` returns once the VM has stopped.
#[test]
fn a_headless_run_is_listed_logged_reached_and_stopped() {
    let scratch = scratch("headless", "ENV FAKE_HARNESS_SLEEP 300\n");
    let mut run = start(&scratch);
    assert_eq!(string(&run.report, &["user"]), "agent", "{}", run.report);
    let others = others(&run);
    let rows = ps(&scratch, &[]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][..2], [run.name.as_str(), "agent"], "{rows:?}");
    printed(&scratch.ap(&["logs", &run.name]), &run.report);

    // Input, output, error, and status pass through `ap exec`.
    let script = "cat; id -un; echo oops >&2; exit 4";
    let mut exec = ap(&scratch, &["exec", &run.name, "sh", "-c", script]);
    exec.stdin(Stdio::piped());
    let mut exec = exec
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    exec.stdin.take().unwrap().write_all(b"typed\n").unwrap();
    let output = exec.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(output.stdout, b"typed\nagent\n", "{output:?}");
    assert_eq!(output.stderr, b"oops\n", "{output:?}");

    printed(&scratch.ap(&["stop", &run.name]), "");
    // The VM lives in the run process, which has ended by now.
    assert!(!running(others[0]), "the VM outlived ap stop");
    assert_eq!(status(&mut run.process), Some(TERMINATED));
    ended(&others);
    assert!(ps(&scratch, &[]).is_empty());
    let rows = ps(&scratch, &["-a"]);
    assert_eq!(rows[0][3..], ["exited", "143"], "{rows:?}");
    printed(&scratch.ap(&["logs", &run.name]), &run.report);
}

// spec(ap stop): If the run's `ap run` is suspended, `ap stop` resumes it.
// spec(ap stop): It resumes nothing else in the job of that `ap run`.
#[test]
fn ap_stop_resumes_a_suspended_ap_run_and_nothing_else_in_its_job() {
    let scratch = scratch("suspended", "ENV FAKE_HARNESS_SLEEP 300\n");
    let mut run = start(&scratch);
    let others = others(&run);
    // Another part of the job, as `less` is in `ap run ... | less`.
    let mut other = Command::new("sleep");
    other.arg("300").process_group(run.process.0.id() as i32);
    let other = Started(other.spawn().unwrap());

    // The cleanup process is a job of its own, and no stop reaches it.
    suspend(&run, &[others[0], others[1], other.0.id()]);
    printed(&scratch.ap(&["stop", &run.name]), "");
    assert_eq!(status(&mut run.process), Some(TERMINATED));
    ended(&others);
    assert!(running(other.0.id()) && stopped(other.0.id()));
}

// spec(Run): **End.** A run that `ap run` started ends when that `ap run` exits, for any reason, including a closed terminal or a killed `ap run` process, and its VM stops with it.
#[test]
fn killing_ap_run_ends_its_run_suspended_or_not() {
    let scratch = scratch("killed", "ENV FAKE_HARNESS_SLEEP 300\n");
    for suspended in [false, true] {
        let mut run = start(&scratch);
        let others = others(&run);
        let socket = scratch.runtime.join(format!("ap/{}.sock", run.name));
        assert!(socket.exists(), "{socket:?}");
        if suspended {
            suspend(&run, &others[..2]);
        }
        run.process.0.kill().unwrap();
        assert_eq!(status(&mut run.process), None);
        ended(&others);
        assert!(!socket.exists(), "{socket:?} outlived the run");
        assert!(ps(&scratch, &[]).is_empty(), "suspended: {suspended}");
    }
}

/// The network process has no profile yet for a run that connects out. So a
/// run that opens only its harness's hosts says that it can't reach them, and
/// one that opens another host doesn't start, rather than run unconfined.
#[test]
fn a_run_that_would_connect_out_says_so_or_does_not_start() {
    let scratch = scratch("connects", "");
    let closed = scratch.ap(&["run", "agent", "-p", "hi"]);
    assert_eq!(closed.status.code(), Some(STATUS), "{closed:?}");
    let says = "ap: the harness can't reach its own hosts on macOS yet\n";
    assert_eq!(String::from_utf8_lossy(&closed.stderr), says);

    let open = scratch.ap(&["run", "--network=+example.com", "agent", "-p", "hi"]);
    assert_eq!(open.status.code(), Some(125), "{open:?}");
    assert_eq!(open.stdout, b"", "{open:?}");
}

/// `ap` in a terminal of its own, which this test uses as you would.
struct Terminal {
    ap: Started,
    controller: File,
    /// Everything that the terminal has shown.
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    fn start(scratch: &Scratch, args: &[&str]) -> Terminal {
        let (mut controller, mut terminal) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the call writes a descriptor to each of the first two, and
        // reads `size`.
        let opened = unsafe {
            libc::openpty(
                &mut controller,
                &mut terminal,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            )
        };
        assert_eq!(opened, 0, "{}", io::Error::last_os_error());
        // SAFETY: both descriptors are new, and nothing else owns them.
        let [controller, terminal] =
            [controller, terminal].map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
        for end in [&controller, &terminal] {
            // SAFETY: `fcntl` with `F_SETFD` takes no pointer.
            let set = unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            assert_eq!(set, 0, "{}", io::Error::last_os_error());
        }
        let mut command = ap(scratch, args);
        command
            .stdin(terminal.try_clone().unwrap())
            .stdout(terminal.try_clone().unwrap())
            .stderr(terminal.try_clone().unwrap());
        // SAFETY: the hook only makes system calls.
        unsafe {
            command.pre_exec(|| {
                match libc::setsid() != -1 && libc::ioctl(0, libc::TIOCSCTTY.into(), 0) == 0 {
                    true => Ok(()),
                    false => Err(io::Error::last_os_error()),
                }
            })
        };
        let ap = Started(command.spawn().unwrap());
        let controller = File::from(controller);
        let screen = Arc::new(Mutex::new(Vec::new()));
        let (mut reading, showing) = (controller.try_clone().unwrap(), Arc::clone(&screen));
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(count @ 1..) = reading.read(&mut buffer) {
                showing.lock().unwrap().extend(&buffer[..count]);
            }
        });
        Terminal {
            ap,
            controller,
            screen,
        }
    }

    fn screen(&self) -> String {
        String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
    }

    /// Waits until the terminal has shown `text`.
    #[track_caller]
    fn wait_for(&self, text: &str) {
        wait_until(|| self.screen().contains(text), &format!("no {text:?}"));
    }

    /// Whether the terminal is in raw mode, as `ap` puts it while every key
    /// goes to the run. Only the controller's side tells once `ap` exits.
    fn raw(&self) -> bool {
        // SAFETY: all zeroes is a valid `termios`.
        let mut modes: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: the call writes `modes`, which outlives it.
        let read = unsafe { libc::tcgetattr(self.controller.as_raw_fd(), &mut modes) };
        assert_eq!(read, 0, "{}", io::Error::last_os_error());
        modes.c_lflag & libc::ICANON == 0
    }

    fn type_line(&mut self, line: &str) {
        self.controller
            .write_all(format!("{line}\r").as_bytes())
            .unwrap();
    }
}

// spec(Run): A run without a prompt opens the harness's interactive interface in your terminal.
// spec(ap attach): For an interactive run, both terminals show the same screen, and keys from either reach the harness.
// spec(ap attach): When the run ends, `ap attach` exits with the run's exit status.
#[test]
fn an_interactive_run_shares_its_terminal_with_ap_attach() {
    let scratch = scratch("interactive", "");
    let mut run = Terminal::start(&scratch, &["run", "agent"]);
    wait_until(|| shown(&run.screen()), "the harness didn't report");
    assert_eq!(string(&run.screen(), &["terminal"]), "24x80");

    let name = ps(&scratch, &[])[0][0].clone();
    let mut attached = Terminal::start(&scratch, &["attach", &name]);
    wait_until(|| attached.raw(), "ap attach didn't attach");
    attached.type_line("from attach");
    run.wait_for("typed from attach");
    attached.wait_for("typed from attach");
    run.type_line("from run");
    attached.wait_for("typed from run");

    run.type_line("exit");
    assert_eq!(status(&mut run.ap), Some(STATUS), "{:?}", run.screen());
    assert_eq!(status(&mut attached.ap), Some(STATUS));
    assert!(!run.raw() && !attached.raw());
    let sockets = fs::read_dir(scratch.runtime.join("ap")).unwrap().count();
    assert_eq!(sockets, 0, "a socket outlived the run");
}
