//! `ap acp` with the static `ap` in a scratch home, and the fake client in
//! place of an editor, which starts `ap acp` as its agent. The client opens
//! two sessions, takes two turns in the first, and then ends its input, as
//! an editor that quits does. Then the check starts `ap acp` itself, and a
//! signal ends it twice: once as an editor sends it, and once as a Ctrl-C
//! at your terminal would. Another check ends `ap acp`'s input while it
//! holds a session's VM back from booting.
//!
//! Its tests build guest programs with cargo, which reads the workspace.
//! Reads the whole tree.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{self, PipeReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ap::fetch;
use ap::store::Store;
use extensions::json;
use t1::client::{Client, LINE_WAIT, at, editor, ended, ps};
use t1::scratch::Scratch;
use t1::started::{children, still_stopped, stopped};
use t1::{guest_binary, os};

/// How long each `ap` that runs under `timeout` may take: a guard against a
/// hang, far past the slowest run seen.
const TIMEOUT: Duration = Duration::from_secs(600);
/// A Claude Code agent that reaches nothing.
const AGENTFILE: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n";

// spec(ap acp): `ap acp <agent>` exposes an agent over the Agent Client Protocol.
// spec(ap acp): It is the server of [`ap api`](#ap-api), on its standard input and output, with `<agent>` fixed, so an editor that speaks ACP starts it as it starts any ACP agent.
// spec(ap acp): It reads and writes one JSON-RPC message per line, in UTF-8, as ACP's transport on standard input and output says, and writes nothing else to standard output.
// spec(ap acp): It writes its own messages, such as a warning, to standard error.
// spec(ap acp): Each session that the editor opens is a new run of `<agent>`.
// spec(ap acp): When its standard input closes, `ap acp` ends, and every run it started ends with it.
// spec(ap acp): A signal ends `ap acp` at once, as that signal would.
// spec(ap acp): Each run it started then ends as `ap stop` would end it, even if the signal reached each process of its job, as a Ctrl-C at your terminal does.
// spec(Sessions): A session that a connection started ends when that connection closes, when `ap api` ends, or when the standard input of `ap acp` closes, so a client that dies leaves no VM running.
#[test]
fn an_editor_takes_turns_in_sessions_of_ap_acp() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "acp-turns", os::put, TIMEOUT);
    scratch.build("sessions", AGENTFILE);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    // The client starts `ap acp`, under its timeout, as an editor starts its
    // agent, and `ap acp` writes to the client's standard error.
    let errors = scratch.root.join("acp-errors");
    let mut editor = editor(&scratch.command(&["acp", "sessions"]));
    editor.stderr(File::create(&errors).unwrap());
    // Each line the client got is one JSON-RPC message, or it fails.
    let mut client = Client::start(&mut editor);

    // An editor names no agent, and sends its own MCP servers, which `ap
    // acp` warns of.
    let params = format!(
        r#"{{"cwd":{},"mcpServers":[{{"name":"editor's","command":"/bin/true","args":[],"env":[]}}]}}"#,
        json::string(project.to_str().unwrap()),
    );
    let (_, answer) = client.request("session/new", &params);
    let first = at(&answer, &["result", "sessionId"]).unwrap_or_else(|| panic!("{answer:?}"));
    client.put_two_files();
    // A second session, which names the same agent, is a run of its own.
    let second = client.new_session("sessions", &project);
    assert_ne!(first, second);
    let rows = ps(&scratch, false);
    let mut listed: Vec<&[String]> = rows.iter().map(|row| &row[..2]).collect();
    listed.sort();
    let mut sessions = [first, second];
    sessions.sort();
    let expected = sessions
        .clone()
        .map(|session| [session, "sessions".to_owned()]);
    assert_eq!(
        listed,
        expected,
        "{rows:?}\nall: {:?}\nerrors: {}",
        scratch.ap(&["ps", "-a"]),
        fs::read_to_string(&errors).unwrap_or_default(),
    );

    // The client ends `ap acp`'s input, and exits with its status once it
    // has ended, after each of its runs.
    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
    // `ap acp` stopped each run, as `ap stop` would, and the session
    // recorded how it ended: the harness's status after `SIGTERM`.
    for session in &sessions {
        assert_eq!(ended(&scratch, session), ["exited", "143"]);
    }
    let errors = fs::read_to_string(&errors).unwrap();
    let warning = "ap: ap starts none of the 1 MCP servers that the client sent, because an agent's MCP servers come from its Agentfile\n";
    assert!(errors.contains(warning), "{errors}");

    // An editor that ends its agent sends it a signal, and `ap acp` ends at
    // once, even while its session's process is stopped, and so can't stop
    // the session's run.
    // `ap acp` stays in this test's process group, because `SIGTERM` goes
    // only to its PID. With `ap acp` and its session in the test's group,
    // neither `ap acp`'s exit nor the session's reparenting can mark the
    // group orphaned, so no subreaper is needed. If `ap acp` led a group of
    // its own, Linux could still send `SIGHUP` and `SIGCONT` to the stopped
    // session when the last thread of `ap acp` to drop the live count to
    // zero wasn't the thread that forked the session, and checked for an
    // orphaned group before the forking thread reparented it.
    let (mut client, pipe) = start_acp(&scratch, "sessions", |_| {});
    let held = client.new_session("sessions", &project);
    let session = only_child(client.id());
    let stop = Stop::new(session);
    send(pid(client.id()), libc::SIGTERM);
    // Let the signal end `ap acp` before `client.end()` closes its input.
    wait_stopped_or_ended(client.id());
    let status = client.end();
    let listed = ps(&scratch, false);
    let held_still = still_stopped(session);
    let session_status = (!held_still)
        .then_some(())
        .and_then(|()| fs::read_to_string(format!("/proc/{session}/status")).ok());
    drop(stop);
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    assert!(
        held_still,
        "the session's process went on before `ap ps`: {session_status:?}"
    );
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0][0], held);
    // Once the session's process goes on, it stops the run.
    let errors = all(pipe);
    assert_eq!(ended(&scratch, &held), ["exited", "143"], "{errors}");

    // A Ctrl-C at your terminal goes to each process of the job, so here
    // the signal goes to each process of `ap acp`'s, its session's too,
    // which blocks it as `ap acp` does.
    let (mut client, pipe) = start_acp(&scratch, "sessions", |command| {
        command.process_group(0);
    });
    let last = client.new_session("sessions", &project);
    send(-pid(client.id()), libc::SIGINT);
    // Let the signal end `ap acp` before `client.end()` closes its input.
    wait_stopped_or_ended(client.id());
    let status = client.end();
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    let errors = all(pipe);
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new(), "{errors}");
    // A session that the signal ended would leave no status, and `?` in its
    // place.
    assert_eq!(ended(&scratch, &last), ["exited", "143"], "{errors}");
}

// A stop that comes before the VM has booted counts none of the boot against
// the harness, which still ends on `SIGTERM`.
// spec(ap stop): If the VM hasn't booted yet, the harness gets `SIGTERM` once it has, and the 10 seconds count from then.
#[test]
fn a_session_that_ends_before_its_vm_boots_still_ends_on_sigterm() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "acp-boot", os::put, TIMEOUT);
    scratch.build("sessions", AGENTFILE);
    let held = Held::new(&scratch);
    let (mut client, pipe) = start_acp(&scratch, "sessions", |_| {});
    let session = client.new_session("sessions", &scratch.root);
    held.wait_for_a_reader();

    // The client ends `ap acp`'s input, which stops the run, and waits for
    // `ap acp` to end. The VM can't boot until long after the 10 seconds
    // that a harness has.
    let (tell, ends) = mpsc::channel();
    thread::spawn(move || tell.send(client.end()));
    let early = ends.recv_timeout(PAST_THE_GRACE);
    assert!(
        matches!(early, Err(RecvTimeoutError::Timeout)),
        "{early:?}: {}",
        all(pipe)
    );
    drop(held);
    let status = ends.recv_timeout(LINE_WAIT).expect("ap acp to end");
    let errors = all(pipe);
    assert_eq!(status.code(), Some(0), "{status:?}: {errors}");
    assert_eq!(ended(&scratch, &session), ["exited", "143"], "{errors}");
}

/// How long the check holds a VM back from booting once its run was
/// stopped: past the 10 seconds that a harness has to exit after `SIGTERM`,
/// and well within the 60 that the VM has to boot, and the 45 for which
/// Linux lets a lease hold a reader.
const PAST_THE_GRACE: Duration = Duration::from_secs(15);

/// A write lease on the kernel in a scratch's store, which holds each
/// process that opens that file until this drops, so that no VM boots.
struct Held(File);

impl Held {
    fn new(scratch: &Scratch) -> Held {
        /// Which signal says that a lease is wanted, from `fcntl.h`.
        const F_SETSIG: libc::c_int = 10;
        let store = Store::new(scratch.home.join(".local/share/ap"));
        let kernel = File::open(store.path(fetch::kernel().sha256).unwrap()).unwrap();
        // `SIGURG` does nothing, where the default, `SIGIO`, would end this
        // process.
        for (command, value) in [(F_SETSIG, libc::SIGURG), (libc::F_SETLEASE, libc::F_WRLCK)] {
            // SAFETY: `kernel` is open, and each command takes an integer.
            let set = unsafe { libc::fcntl(kernel.as_raw_fd(), command, value) };
            assert_eq!(set, 0, "{}", io::Error::last_os_error());
        }
        Held(kernel)
    }

    /// Waits until a process is held, which Linux shows as the read lease
    /// that this one should change to.
    fn wait_for_a_reader(&self) {
        // SAFETY: the file is open, and the command takes nothing more.
        let lease = || unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_GETLEASE) };
        wait_until(|| lease() == libc::F_RDLCK, "no run read the kernel");
    }
}

/// Starts `ap acp` for `agent` in `scratch`, with no `timeout` around it,
/// which would take a group's signal itself, once `with` has changed its
/// command (such as putting it in a process group of its own for Ctrl-C).
/// A job is out of reach of a kill of the test's process group, so `ap acp`
/// dies with the thread that starts it. Returns the client and the end of a
/// pipe that `ap acp` and each process it starts write their errors to.
fn start_acp(
    scratch: &Scratch,
    agent: &str,
    with: impl FnOnce(&mut Command),
) -> (Client, PipeReader) {
    let (pipe, written) = io::pipe().unwrap();
    let mut command = Command::new(guest_binary::ap());
    command
        .args(["acp", agent])
        .env_clear()
        .env("HOME", &scratch.home)
        .env("XDG_RUNTIME_DIR", &scratch.runtime)
        .stderr(written);
    with(&mut command);
    // SAFETY: `prctl` takes and returns plain integers.
    unsafe {
        command.pre_exec(|| {
            match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        })
    };
    (Client::start(&mut command), pipe)
}

/// What the processes that hold `pipe` wrote to it, once each one has
/// ended.
fn all(mut pipe: PipeReader) -> String {
    let (read, written) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = pipe.read_to_string(&mut text);
        let _ = read.send(text);
    });
    written
        .recv_timeout(LINE_WAIT)
        .expect("each process to end")
}

/// The one child process of `parent`.
fn only_child(parent: u32) -> u32 {
    match children(parent)[..] {
        [child] => child,
        ref others => panic!("{others:?}"),
    }
}

/// Process `id`'s ID, as `kill` takes it.
fn pid(id: u32) -> libc::pid_t {
    libc::pid_t::try_from(id).unwrap()
}

/// Sends `signal` to the process `to`, or with a negative `to`, to each
/// process of the group it names.
fn send(to: libc::pid_t, signal: libc::c_int) {
    // SAFETY: `kill` takes any ID and signal, and says if it failed.
    assert_eq!(unsafe { libc::kill(to, signal) }, 0);
}

/// Waits until every thread of process `id` has stopped or ended.
fn wait_stopped_or_ended(id: u32) {
    wait_until(|| stopped(id), &format!("process {id} didn't stop or end"));
}

/// Waits until `met` holds, or fails with `failure`.
fn wait_until(met: impl Fn() -> bool, failure: &str) {
    let deadline = Instant::now() + LINE_WAIT;
    while !met() {
        assert!(Instant::now() < deadline, "{failure}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(10));
    }
}

/// A process that the check stopped, as `SIGSTOP` stops it, until this
/// drops, so that a failed check leaves no run behind.
struct Stop(u32);

impl Stop {
    /// Stops process `id`, and returns once every thread of it is stopped.
    fn new(id: u32) -> Stop {
        send(pid(id), libc::SIGSTOP);
        let stop = Stop(id);
        wait_stopped_or_ended(id);
        stop
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        // SAFETY: as in `send`. It may fail once the process has ended.
        unsafe { libc::kill(pid(self.0), libc::SIGCONT) };
    }
}
