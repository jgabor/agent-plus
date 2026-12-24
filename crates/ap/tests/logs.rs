//! `ap logs`, from SPEC.md's `ap logs` section. Nothing here boots: a test
//! writes a run's log the way `ap run` does, and reads it back with `ap
//! logs`.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use ap::runs;
use store::Runs;

/// A test's own directory, which holds a home with a store.
struct Scratch {
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("logs")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        Scratch {
            home: home.canonicalize().unwrap(),
        }
    }

    fn runs(&self) -> Runs {
        Runs::new(self.home.join(".local/share/ap"))
    }

    /// Runs `ap` with only `HOME` in its environment and no terminal.
    fn ap(&self, args: &[&str]) -> Output {
        self.ap_writing_to(args, Stdio::piped(), Stdio::piped())
    }

    /// Runs `ap` as [`Scratch::ap`] does, with its output going to `stdout`
    /// and `stderr`.
    fn ap_writing_to(&self, args: &[&str], stdout: Stdio, stderr: Stdio) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(&self.home)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .output()
            .unwrap()
    }

    /// Makes a run whose log holds output on both streams, and a decision.
    fn logged_run(&self) -> String {
        let runs = self.runs();
        let run = runs.create("notes", 1).unwrap();
        let mut log = runs.create_log(&run.name).unwrap();
        runs::write_log(&mut log, false, b"out\n").unwrap();
        runs::write_log(&mut log, true, b"err\n").unwrap();
        runs::write_decision(&mut log, 0, "deny   denied.example  the default").unwrap();
        run.name
    }
}

/// A file that every write to fails, as on a full disk.
#[cfg(target_os = "linux")]
fn full() -> Stdio {
    File::options()
        .write(true)
        .open("/dev/full")
        .unwrap()
        .into()
}

/// A pipe that nothing reads.
fn unread() -> Stdio {
    io::pipe().unwrap().1.into()
}

// spec(Run): A command that takes a run accepts a name of any length, so names can get longer later.
#[test]
fn logs_prints_a_run_under_a_name_shorter_or_longer_than_a_new_one() {
    let scratch = Scratch::new("any-length");
    let runs = scratch.runs();
    for name in ["k3x", "k3x9q2mfa1b2c3d4e5f6g7h8"] {
        let mut picks = vec![Ok(name.to_owned())];
        let run = runs.create_with("notes", 1, || picks.pop().unwrap());
        let mut log = runs.create_log(&run.unwrap().name).unwrap();
        runs::write_log(&mut log, false, format!("ran as {name}\n").as_bytes()).unwrap();

        let output = scratch.ap(&["logs", name]);

        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let said = String::from_utf8(output.stdout).unwrap();
        assert_eq!(said, format!("ran as {name}\n"));
    }
}

// spec(Grants): `ap diff`, `ap logs`, and `ap trace` do the same for names that an agent chose.
#[test]
fn a_name_the_agent_chose_prints_with_controls_and_overrides_escaped() {
    let scratch = Scratch::new("escaped");
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap();
    let mut log = runs.create_log(&run.name).unwrap();
    runs::write_log(&mut log, false, b"out\n").unwrap();
    // A name that clears your screen, one that a right-to-left override
    // shows as `example.com`, one that rings the bell, and one with a tab,
    // an isolate, and a newline. A backslash shows doubled, and a newline
    // as an escape, so neither forges an escape or a line.
    for line in [
        "deny   clear\x1b[2J.example  the default",
        "allow  \u{202e}moc.elpmaxe:443  NETWORK +example.com",
        "deny   bell\x07.example  the default",
        "deny   a\tb\u{2066}c\\u{7}\n.example  the default",
    ] {
        runs::write_decision(&mut log, 0, line).unwrap();
    }

    let output = scratch.ap(&["logs", &run.name]);

    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "out\n");
    let shown = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        shown,
        concat!(
            r"1970-01-01T00:00:00Z  deny   clear\u{1b}[2J.example  the default",
            "\n",
            r"1970-01-01T00:00:00Z  allow  \u{202e}moc.elpmaxe:443  NETWORK +example.com",
            "\n",
            r"1970-01-01T00:00:00Z  deny   bell\u{7}.example  the default",
            "\n",
            r"1970-01-01T00:00:00Z  deny   a\u{9}b\u{2066}c\\u{7}\u{a}.example  the default",
            "\n",
        )
    );
}

// spec(ap logs): On any other failed write, it says so on standard error and exits 1.
#[cfg(target_os = "linux")]
#[test]
fn logs_fails_when_it_cannot_write() {
    let scratch = Scratch::new("full");
    let run = scratch.logged_run();

    let output = scratch.ap_writing_to(&["logs", &run], full(), Stdio::piped());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("ap: can't print the log of run {run}: No space left on device (os error 28)\n")
    );

    // A failed write to standard error leaves nowhere to say so.
    let output = scratch.ap_writing_to(&["logs", &run], Stdio::piped(), full());
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    // So does one of the decisions alone.
    let runs = scratch.runs();
    let run = runs.create("notes", 1).unwrap();
    let mut log = runs.create_log(&run.name).unwrap();
    runs::write_decision(&mut log, 0, "deny   denied.example  the default").unwrap();
    let output = scratch.ap_writing_to(&["logs", &run.name], Stdio::piped(), full());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

// spec(ap logs): If what reads `ap logs`'s standard output or standard error goes away, as `head` does once it has its lines, `ap logs` exits 0.
#[test]
fn logs_is_done_when_its_reader_goes_away() {
    let scratch = Scratch::new("unread");
    let run = scratch.logged_run();

    let output = scratch.ap_writing_to(&["logs", &run], unread(), Stdio::piped());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");

    let output = scratch.ap_writing_to(&["logs", &run], Stdio::piped(), unread());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "out\n");
}
