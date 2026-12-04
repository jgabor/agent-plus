//! `ap attach`, from SPEC.md's `ap attach` section, against a fake run.
//! Nothing here boots: a test makes a run active the way a run process does,
//! by holding the lock on its record, and plays the run's `ap run` on its
//! socket. Two terminals on one run in a VM are checked in `t1`.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::fs::{self, File};
use std::io::Write;
#[cfg(target_os = "linux")]
use std::net::Shutdown;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(target_os = "linux")]
use std::thread;

#[cfg(target_os = "linux")]
use ap::runs::{FromExec, FromRun, read_from_exec, send_to_exec};
use store::{Held, Runs};

/// The status `ap attach` exits with when `ap` fails.
const FAILED: i32 = 125;

/// A test's own home, and the runtime directory `ap` uses without
/// `XDG_RUNTIME_DIR`.
struct Scratch {
    home: PathBuf,
    store: PathBuf,
    runtime: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("attach")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = home.join(".local/share/ap");
        let runtime = store.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        Scratch {
            home,
            store,
            runtime,
        }
    }

    /// Runs `ap` with only `HOME` in its environment, and `input` as its
    /// standard input.
    fn ap(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // `ap attach` may exit without reading it.
        let _ = child.stdin.take().unwrap().write_all(input);
        child.wait_with_output().unwrap()
    }

    /// Records a run, and makes it active, with its socket. The run is
    /// active until the returned hold drops.
    fn run(&self) -> (String, Held, UnixListener) {
        let runs = Runs::new(&self.store);
        let run = runs.create("notes", 1_794_567_729_000_000_000).unwrap();
        let record = runs.hold(&run.name).unwrap();
        let dir = File::open(&self.runtime).unwrap();
        let socket = ap::runs::short_path(&dir, &ap::runs::socket_name(&run.name));
        (run.name, record, UnixListener::bind(socket).unwrap())
    }
}

// spec(ap attach): For a headless run, it streams the output from then on, and sends no input.
// spec(ap attach): When the run ends, `ap attach` exits with the run's exit status.
#[cfg(target_os = "linux")]
#[test]
fn ap_attach_streams_a_headless_run_s_output_and_exits_with_its_status() {
    let scratch = Scratch::new("headless");
    let (name, record, listener) = scratch.run();
    let run = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        let asked = read_from_exec(&mut stream).unwrap();
        for message in [
            FromRun::Attached(false),
            FromRun::Stdout(b"to stdout".to_vec()),
            FromRun::Stderr(b"to stderr".to_vec()),
        ] {
            send_to_exec(&mut stream, &message).unwrap();
        }
        // The run ends: its run process records its status, and its `ap
        // run` hangs up as it exits.
        store::record_exit(&record, 7).unwrap();
        drop(record);
        stream.shutdown(Shutdown::Write).unwrap();
        // All `ap attach` sends after it asks is the end of its stream.
        (asked, read_from_exec(&mut stream).unwrap())
    });

    let output = scratch.ap(&["attach", &name], b"typed\n");
    // Checked before the fake run is joined, which waits for a connection
    // that an `ap attach` that failed at once never makes.
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"to stdout", "{output:?}");
    assert_eq!(output.stderr, b"to stderr", "{output:?}");
    let (asked, after) = run.join().unwrap();
    assert_eq!(asked, Some(FromExec::Attach), "{output:?}");
    assert_eq!(after, None, "{output:?}");
}

// spec(ap attach): If the run has finished or doesn't exist, `ap attach` says so on standard error and exits with status 125.
#[cfg(target_os = "linux")]
#[test]
fn attaching_to_a_run_that_has_finished_or_does_not_exist_fails_with_125() {
    let scratch = Scratch::new("gone");
    let (finished, record, listener) = scratch.run();
    drop(record);
    drop(listener);
    for (run, says) in [
        (finished.as_str(), format!("run {finished} has finished")),
        ("nosuchrun", "no run is named nosuchrun".to_owned()),
        ("not/a/run", "no run is named not/a/run".to_owned()),
    ] {
        let output = scratch.ap(&["attach", run], b"");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(stderr.contains(&says), "{stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn attaching_to_a_run_whose_ap_run_hangs_up_with_no_status_fails_with_125() {
    let scratch = Scratch::new("lost");
    let (name, record, listener) = scratch.run();
    let run = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        read_from_exec(&mut stream).unwrap();
        send_to_exec(&mut stream, &FromRun::Attached(false)).unwrap();
        // Killed, `ap run` records nothing.
        drop(record);
    });
    let output = scratch.ap(&["attach", &name], b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    assert!(stderr.contains(&format!("lost run {name}")), "{stderr}");
    run.join().unwrap();
}

#[test]
fn ap_attach_takes_one_run() {
    let scratch = Scratch::new("usage");
    for args in [&["attach"][..], &["attach", "a", "b"], &["attach", "-x"]] {
        let output = scratch.ap(args, b"");
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ap attach run"),
            "{output:?}"
        );
    }
}
