//! `ap logs`, from SPEC.md's `ap logs` section. Nothing here boots: a test
//! writes a run's log the way `ap run` does, and reads it back with `ap
//! logs`.

use std::fs::{self, File};
#[cfg(target_os = "linux")]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use ap::runs;
#[cfg(target_os = "linux")]
use guest::linux::open_terminal;
#[cfg(target_os = "linux")]
use guest::protocol::Size;
use store::Runs;

#[cfg(target_os = "linux")]
#[path = "common/drawn.rs"]
mod drawn;
#[path = "common/outputs.rs"]
mod outputs;

#[cfg(target_os = "linux")]
use outputs::full;
use outputs::unread;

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

    /// Makes a run whose log holds what `write` puts there.
    fn logged_run(&self, write: impl FnOnce(&mut File)) -> String {
        let runs = self.runs();
        let run = runs.create("notes", 1).unwrap();
        write(&mut runs.create_log(&run.name).unwrap());
        run.name
    }

    /// What `ap logs` writes to a terminal for `run`.
    #[cfg(target_os = "linux")]
    fn logs_on_a_terminal(&self, run: &str) -> String {
        let (mut controller, terminal) = open_terminal(SIZE).unwrap();
        let stdout = terminal.try_clone().unwrap();
        let status = self.ap_writing_to(&["logs", run], stdout.into(), terminal.into());
        assert_eq!(status.status.code(), Some(0), "{status:?}");
        // With nothing left that holds the terminal, a read fails once it has
        // returned all that was written.
        let mut shown = Vec::new();
        let _ = controller.read_to_end(&mut shown);
        String::from_utf8(shown).unwrap()
    }
}

/// The size of the terminal of [`Scratch::logs_on_a_terminal`].
#[cfg(target_os = "linux")]
const SIZE: Size = Size {
    rows: 24,
    columns: 80,
};

/// Writes output on both streams to `log`, and a decision.
fn both_streams(log: &mut File) {
    runs::write_log(log, false, b"out\n").unwrap();
    runs::write_log(log, true, b"err\n").unwrap();
    decision(log);
}

/// Writes a decision to `log`.
fn decision(log: &mut File) {
    runs::write_decision(log, 0, "deny   denied.example  the default").unwrap();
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

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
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

// spec(Commands): If `ap ls`, `ap inspect`, `ap logs`, `ap ps`, `ap secret`, or `ap --version` can't write its standard output, or `ap logs` its standard error, it says so on standard error and exits with status 1, or 125 for `ap inspect --network`.
#[cfg(target_os = "linux")]
#[test]
fn logs_fails_when_it_cannot_write() {
    let scratch = Scratch::new("full");
    let run = scratch.logged_run(both_streams);
    // Output with no newline at its end is written last, by a flush.
    let unended = scratch.logged_run(|log| runs::write_log(log, false, b"out").unwrap());
    for run in [&run, &unended] {
        let output = scratch.ap_writing_to(&["logs", run], full(), Stdio::piped());
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!(
                "ap: can't print the log of run {run}: No space left on device (os error 28)\n"
            )
        );
    }

    // A failed write to standard error, even of the decisions alone, leaves
    // nowhere to say so.
    let decided = scratch.logged_run(decision);
    for run in [&run, &decided] {
        let output = scratch.ap_writing_to(&["logs", run], Stdio::piped(), full());
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }
}

// spec(Commands): If what reads that output goes away, as `head` does once it has its lines, the command says nothing about it and exits as if it had written it all.
// spec(ap logs): If what reads its standard output or standard error goes away, `ap logs` stops writing to both.
#[test]
fn logs_is_done_when_its_reader_goes_away() {
    let scratch = Scratch::new("unread");
    // Each stream has output after the other's.
    let run = scratch.logged_run(|log| {
        both_streams(log);
        runs::write_log(log, false, b"more\n").unwrap();
    });

    let output = scratch.ap_writing_to(&["logs", &run], unread(), Stdio::piped());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");

    let output = scratch.ap_writing_to(&["logs", &run], Stdio::piped(), unread());
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "out\n");
}

// spec(ap logs): On a terminal, it first ends and resets what the output left, as `ap run` does before it lists the hosts it blocked (see [Run](#run)).
#[cfg(target_os = "linux")]
#[test]
fn what_the_output_left_open_hides_no_decision_on_a_terminal() {
    let scratch = Scratch::new("left-open");
    let decided = "1970-01-01T00:00:00Z  deny   denied.example  the default";
    // Strings that nothing ended, and a style that conceals text.
    for output in ["out\x1b_", "out\x1b]0;half a title", "out\x1b[8m"] {
        let run = scratch.logged_run(|log| {
            runs::write_log(log, false, output.as_bytes()).unwrap();
            decision(log);
        });
        let shown = scratch.logs_on_a_terminal(&run);
        let line = drawn::in_exact_colors(decided);
        assert_eq!(shown, format!("{output}{}\r\n{line}", drawn::RESET));

        // A pipe gets nothing more than the output and the decision.
        let piped = scratch.ap(&["logs", &run]);
        assert_eq!(String::from_utf8(piped.stdout).unwrap(), output);
        let stderr = String::from_utf8(piped.stderr).unwrap();
        assert_eq!(stderr, format!("\n{decided}\n"));
    }
}

// spec(ap logs): There, the decisions are in the colors of that list.
#[cfg(target_os = "linux")]
#[test]
fn the_output_s_colors_hide_no_decision_on_a_terminal() {
    hides_no_decision("colors", drawn::ONE_COLOR);
}

// spec(ap logs): On a terminal, it first ends and resets what the output left, as `ap run` does before it lists the hosts it blocked (see [Run](#run)).
#[cfg(target_os = "linux")]
#[test]
fn the_output_s_scroll_region_hides_no_decision_on_a_terminal() {
    hides_no_decision("region", drawn::TWO_ROWS);
}

// spec(ap logs): On a terminal, it first ends and resets what the output left, as `ap run` does before it lists the hosts it blocked (see [Run](#run)).
#[cfg(target_os = "linux")]
#[test]
fn the_output_s_autowrap_mode_hides_no_decision_on_a_terminal() {
    hides_no_decision("autowrap", drawn::NO_WRAP);
}

// spec(ap logs): On a terminal, it first ends and resets what the output left, as `ap run` does before it lists the hosts it blocked (see [Run](#run)).
#[cfg(target_os = "linux")]
#[test]
fn the_output_s_left_and_right_margins_hide_no_decision_on_a_terminal() {
    hides_no_decision("margins", drawn::TWO_COLUMNS);
}

// spec(ap logs): On a terminal, it first ends and resets what the output left, as `ap run` does before it lists the hosts it blocked (see [Run](#run)).
#[cfg(target_os = "linux")]
#[test]
fn text_that_the_output_drew_doesn_t_follow_a_decision_on_its_row() {
    let full = "x".repeat(usize::from(SIZE.rows) * usize::from(SIZE.columns));
    hides_no_decision("text", &format!("{full}\x1b[H"));
}

/// Fails if output that holds `set` hides any of the decisions after it on a
/// terminal, or changes them in a pipe.
#[cfg(target_os = "linux")]
#[track_caller]
fn hides_no_decision(name: &str, set: &str) {
    let scratch = Scratch::new(name);
    // Each is wider than the terminal, and there are more than the scroll
    // region has rows.
    let decided: Vec<String> = (0..5)
        .map(|host| {
            let long = "x".repeat(60);
            format!("deny   denied{host}.{long}.example  the default")
        })
        .collect();
    let output = format!("out{set}\n");
    let run = scratch.logged_run(|log| {
        runs::write_log(log, false, output.as_bytes()).unwrap();
        for line in &decided {
            runs::write_decision(log, 0, line).unwrap();
        }
    });
    let lines: Vec<String> = (decided.iter())
        .map(|line| format!("1970-01-01T00:00:00Z  {line}"))
        .collect();
    drawn::shows_in_exact_colors(&scratch.logs_on_a_terminal(&run), SIZE, &lines);

    let piped = scratch.ap(&["logs", &run]);
    assert_eq!(String::from_utf8(piped.stdout).unwrap(), output);
    let stderr = String::from_utf8(piped.stderr).unwrap();
    assert_eq!(stderr, lines.join("\n") + "\n");
}
