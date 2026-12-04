//! A fake run, for the tests of the commands that reach a run through its
//! socket. Nothing boots: a test makes a run active the way a run process
//! does, by holding the lock on its record, and plays the run's `ap run` on
//! its socket.

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use store::{Held, Runs};

/// A test's own home, and the runtime directory `ap` uses without
/// `XDG_RUNTIME_DIR`.
pub struct Scratch {
    pub home: PathBuf,
    store: PathBuf,
    runtime: PathBuf,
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
        let runtime = store.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        Scratch {
            home,
            store,
            runtime,
        }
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

    /// Records a run, and makes it active, with its socket. The run is
    /// active until the returned hold drops.
    pub fn run(&self) -> (String, Held, UnixListener) {
        let runs = Runs::new(&self.store);
        let run = runs.create("notes", 1_794_567_729_000_000_000).unwrap();
        let record = runs.hold(&run.name).unwrap();
        let dir = File::open(&self.runtime).unwrap();
        let socket = ap::runs::short_path(&dir, &ap::runs::socket_name(&run.name));
        (run.name, record, UnixListener::bind(socket).unwrap())
    }
}
