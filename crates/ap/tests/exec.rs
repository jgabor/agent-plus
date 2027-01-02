//! `ap exec`, from SPEC.md's `ap exec` section, against a fake run. Nothing
//! here boots: a test makes a run active the way a run process does, by
//! holding the lock on its record, and plays the run's `ap run` on its
//! socket. What the guest does with the command is checked in `t1`.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::io::Read;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::thread::{self, JoinHandle};
#[cfg(target_os = "linux")]
use std::{io, net::Shutdown};

use ap::runs::{End, FromExec, FromRun, read_from_exec, send_to_exec};
use common::fake_run::Scratch;
#[cfg(target_os = "linux")]
use common::fake_run::send_until_hung_up;
use guest::linux::{open_terminal, take_terminal};
use guest::protocol::{Exec, Size};

mod common;

/// The status `ap exec` exits with when `ap` fails.
const FAILED: i32 = 125;

/// Plays `ap run` for one `ap exec`: takes its connection, and hands it to
/// `serve`, which returns what it saw.
fn fake_run<T: Send + 'static>(
    listener: UnixListener,
    serve: impl FnOnce(UnixStream) -> T + Send + 'static,
) -> JoinHandle<T> {
    thread::spawn(move || serve(listener.accept().unwrap().0))
}

/// Reads the command `ap exec` sends first.
fn command(stream: &mut UnixStream) -> Exec {
    match read_from_exec(stream).unwrap() {
        Some(FromExec::Exec(exec)) => exec,
        other => panic!("{other:?}"),
    }
}

// spec(ap exec): `ap exec <run> <command> [<arg>...]` runs a command inside an active run, and exits with the command's status.
// spec(ap exec): Its standard input, output, and error are those of `ap exec`.
#[cfg(target_os = "linux")]
#[test]
fn ap_exec_passes_its_input_and_output_through_and_exits_with_the_command_s_status() {
    let scratch = Scratch::new("status");
    let (name, _record, listener) = scratch.run();
    let run = fake_run(listener, |mut stream| {
        let exec = command(&mut stream);
        let mut input = Vec::new();
        loop {
            match read_from_exec(&mut stream).unwrap() {
                Some(FromExec::Input(bytes)) => input.extend(bytes),
                Some(FromExec::EndOfInput) => break,
                other => panic!("{other:?}"),
            }
        }
        for message in [
            FromRun::Stdout(input),
            FromRun::Stderr(b"to stderr".to_vec()),
            FromRun::End(End::Exited(7)),
        ] {
            send_to_exec(&mut stream, &message).unwrap();
        }
        exec
    });

    let output = scratch.ap(&["exec", &name, "cat", "-", "--", "-n"], b"typed");
    let exec = run.join().unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"typed", "{output:?}");
    assert_eq!(output.stderr, b"to stderr", "{output:?}");
    // Every argument after the run is the command's, even one that looks
    // like a flag, and without a terminal on both sides there is none.
    assert_eq!(
        exec,
        Exec {
            argv: ["cat", "-", "--", "-n"]
                .map(|arg| arg.as_bytes().to_vec())
                .to_vec(),
            terminal: None,
        }
    );
}

/// Runs `ap exec` with a terminal of this size as its standard input, its
/// standard output, or both, and nothing as the other. Returns the command
/// the fake run got.
fn exec_in_terminal(name: &str, size: Size, input: bool, output: bool) -> Exec {
    let scratch = Scratch::new(name);
    let (run_name, _record, listener) = scratch.run();
    let run = fake_run(listener, |mut stream| {
        let exec = command(&mut stream);
        send_to_exec(&mut stream, &FromRun::End(End::Exited(0))).unwrap();
        exec
    });
    let (controller, terminal) = open_terminal(size).unwrap();
    let mut ap = scratch.command(&["exec", &run_name, "sh"]);
    let end = |is_terminal| match is_terminal {
        true => Stdio::from(terminal.try_clone().unwrap()),
        false => Stdio::null(),
    };
    ap.stdin(end(input))
        .stdout(end(output))
        .stderr(Stdio::null());
    if input {
        // SAFETY: `take_terminal` only makes system calls.
        unsafe { ap.pre_exec(take_terminal) };
    }
    let mut child = ap.spawn().unwrap();
    drop((ap, terminal));
    // The terminal must be read, or a write to it could block.
    thread::spawn(move || {
        let mut controller = controller;
        let mut buffer = [0; 4096];
        while let Ok(1..) = controller.read(&mut buffer) {}
    });
    assert_eq!(child.wait().unwrap().code(), Some(0), "{name}");
    run.join().unwrap()
}

// spec(ap exec): When both standard input and standard output of `ap exec` are terminals, the command gets a terminal too.
#[cfg(target_os = "linux")]
#[test]
fn the_command_gets_a_terminal_of_your_terminal_s_size_only_when_both_ends_are_terminals() {
    let size = Size {
        rows: 33,
        columns: 101,
    };
    for (name, input, output, terminal) in [
        ("terminal", true, true, Some(size)),
        ("input-terminal", true, false, None),
        ("output-terminal", false, true, None),
    ] {
        let exec = exec_in_terminal(name, size, input, output);
        assert_eq!(exec.terminal, terminal, "{name}");
    }
}

// spec(ap ps): `ap ps`, `ap attach`, `ap exec`, and `ap stop` find an active run whatever `XDG_RUNTIME_DIR` it started with.
#[cfg(target_os = "linux")]
#[test]
fn a_run_started_with_another_xdg_runtime_dir_is_reached() {
    let scratch = Scratch::new("elsewhere");
    let [one, other] = ["one", "other"].map(|name| scratch.home.join(name));
    for (run_s, ap_s) in [
        (None, Some(&*other)),
        (Some(&*one), None),
        (Some(&*one), Some(&*other)),
    ] {
        for (args, status) in [(&["exec", "true"][..], 3), (&["attach"], 7), (&["stop"], 0)] {
            let (name, record, listener) = scratch.run_with(run_s);
            // It asks for its command, for the run's output, or for a stop.
            let asked = thread::spawn(move || {
                let mut stream = listener.accept().unwrap().0;
                let asked = read_from_exec(&mut stream).unwrap();
                match asked {
                    Some(FromExec::Exec(_)) => {
                        let end = FromRun::End(End::Exited(3));
                        send_to_exec(&mut stream, &end).unwrap();
                    }
                    Some(FromExec::Attach(_)) => {
                        send_to_exec(&mut stream, &FromRun::Attached(false)).unwrap();
                    }
                    _ => {}
                }
                // The run ends, and its `ap run` hangs up.
                store::record_exit(&record, 7).unwrap();
                drop(record);
                stream.shutdown(Shutdown::Write).unwrap();
                io::copy(&mut stream, &mut io::sink()).unwrap();
                asked
            });
            let mut command = scratch.command(&[args[0], &name]);
            let output = command
                .args(&args[1..])
                .envs(ap_s.map(|dir| ("XDG_RUNTIME_DIR", dir)))
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let context = format!("{args:?} with {ap_s:?}, run with {run_s:?}: {output:?}");
            // Checked before the fake run is joined, which waits for a
            // connection that one that failed at once never makes.
            assert_eq!(output.status.code(), Some(status), "{context}");
            assert!(asked.join().unwrap().is_some(), "{context}");
        }
    }
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(Commands): `ap attach`, `ap exec`, and `ap mcp` do the same for a run that has finished.
#[cfg(target_os = "linux")]
#[test]
fn a_run_that_has_finished_or_does_not_exist_fails_with_125() {
    let scratch = Scratch::new("gone");
    let (finished, record, listener) = scratch.run();
    drop(record);
    drop(listener);
    for (run, says) in [
        (finished.as_str(), format!("run {finished} has finished")),
        ("nosuchrun", "no run is named nosuchrun".to_owned()),
        ("not/a/run", "no run is named not/a/run".to_owned()),
    ] {
        let output = scratch.ap(&["exec", run, "true"], b"");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(stderr.contains(&says), "{stderr}");
    }
}

// spec(ap exec): If the run ends while the command runs, `ap exec` exits with status 125.
#[cfg(target_os = "linux")]
#[test]
fn a_run_that_ends_while_the_command_runs_fails_with_125() {
    let scratch = Scratch::new("ended");
    let (name, record, listener) = scratch.run();
    let run = fake_run(listener, move |mut stream| {
        command(&mut stream);
        send_to_exec(&mut stream, &FromRun::Stdout(b"partial".to_vec())).unwrap();
        // The run ends, and its `ap run` with it.
        drop(record);
    });
    let output = scratch.ap(&["exec", &name, "sleep", "100"], b"");
    run.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    assert_eq!(output.stdout, b"partial", "{output:?}");
    assert!(
        stderr.contains(&format!("run {name} ended before the command did")),
        "{stderr}"
    );
}

// spec(Commands): If what reads the standard output or standard error of `ap attach` or `ap exec` goes away, the command exits with status 141 when the run, or the command that `ap exec` runs, next writes there.
#[cfg(target_os = "linux")]
#[test]
fn ap_exec_hangs_up_and_exits_with_141_once_the_reader_of_its_output_goes_away() {
    let scratch = Scratch::new("reader");
    for output in [FromRun::Stdout, FromRun::Stderr] {
        let (name, _record, listener) = scratch.run();
        let run = fake_run(listener, move |mut stream| {
            command(&mut stream);
            send_until_hung_up(stream, &output(b"y\n".to_vec()))
        });
        let status = scratch.ap_whose_reader_leaves(&["exec", &name, "yes"]);
        assert!(run.join().unwrap(), "{status:?}");
        assert_eq!(status.code(), Some(141), "{status:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_the_guest_refused_fails_with_the_status_it_gave() {
    let scratch = Scratch::new("refused");
    let (name, _record, listener) = scratch.run();
    let run = fake_run(listener, |mut stream| {
        command(&mut stream);
        let refused = End::Failed(125, "the guest closed the command's connection".to_owned());
        send_to_exec(&mut stream, &FromRun::End(refused)).unwrap();
    });
    let output = scratch.ap(&["exec", &name, "true"], b"");
    run.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    assert!(
        stderr.contains("ap: the guest closed the command's connection"),
        "{stderr}"
    );
}

#[test]
fn ap_exec_without_a_command_prints_usage() {
    let scratch = Scratch::new("usage");
    for args in [&["exec"][..], &["exec", "k3x9q2mf"]] {
        let output = scratch.ap(args, b"");
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ap exec run command"),
            "{output:?}"
        );
    }
}
