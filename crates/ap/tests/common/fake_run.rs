//! A fake run, for the tests of the commands that reach a run through its
//! socket. Nothing boots: a test makes a run active the way a run process
//! does, by holding the lock on its record, and plays the run's `ap run` on
//! its socket.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use ap::runs::{FromRun, send_to_exec};
use store::{Held, Runs};

/// A guard against a hang, far past how long a fake run waits for `ap`.
pub const HANG: Duration = Duration::from_secs(60);

/// A test's own home, and the store `ap` uses in it.
pub struct Scratch {
    pub home: PathBuf,
    store: PathBuf,
}

impl Scratch {
    /// A new home for the test `name` of this test binary.
    pub fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(env!("CARGO_CRATE_NAME"))
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let store = home.join(".local/share/ap");
        fs::create_dir_all(&store).unwrap();
        Scratch { home, store }
    }

    /// `ap` with these arguments, and only `HOME` in its environment.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command.args(args).env_clear().env("HOME", &self.home);
        command
    }

    /// Runs `ap` with only `HOME` in its environment, and `input` as its
    /// standard input, which it may exit without reading.
    pub fn ap(&self, args: &[&str], input: &[u8]) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        child.wait_with_output().unwrap()
    }

    /// Runs `ap` with these arguments, both of its outputs one pipe, and
    /// closes the pipe's read end once something came through it, as `head`
    /// does.
    pub fn ap_whose_reader_leaves(&self, args: &[&str]) -> ExitStatus {
        let (mut reader, writer) = io::pipe().unwrap();
        let mut command = self.command(args);
        command
            .stdin(Stdio::null())
            .stdout(writer.try_clone().unwrap())
            .stderr(writer);
        let mut child = command.spawn().unwrap();
        // Only `ap` holds the write end from here on.
        drop(command);
        reader.read_exact(&mut [0]).unwrap();
        drop(reader);
        child.wait().unwrap()
    }

    /// Records a run, and makes it active, with its socket, as an `ap run`
    /// without `XDG_RUNTIME_DIR` does. The run is active until the returned
    /// hold drops.
    pub fn run(&self) -> (String, Held, UnixListener) {
        self.run_with(None)
    }

    /// Like [`Scratch::run`], for an `ap run` with this `XDG_RUNTIME_DIR`.
    pub fn run_with(&self, xdg_runtime_dir: Option<&Path>) -> (String, Held, UnixListener) {
        let runs = Runs::new(&self.store);
        let run = runs.create("notes", 1_794_567_729_000_000_000).unwrap();
        let record = runs.hold(&run.name).unwrap();
        let dir = ap::runs::runtime_dir(xdg_runtime_dir.map(Path::as_os_str), &self.store);
        let socket = ap::runs::bind(&dir, &self.store, &run.name).unwrap();
        (run.name, record, socket)
    }
}

/// Sends `message` on `stream` until `ap` hangs up, and returns whether it
/// did within [`HANG`]. One that didn't is hung up on, so it ends too.
pub fn send_until_hung_up(mut stream: UnixStream, message: &FromRun) -> bool {
    stream.set_write_timeout(Some(HANG)).unwrap();
    let guard = Instant::now() + HANG;
    while Instant::now() < guard {
        if let Err(error) = send_to_exec(&mut stream, message) {
            return error.kind() != io::ErrorKind::WouldBlock;
        }
    }
    false
}
