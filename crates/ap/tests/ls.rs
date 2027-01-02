//! `ap ls`, from SPEC.md's `ap ls` section: one line for each built agent,
//! with its name and the directory it was built from.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A test's own directory, with a home directory in it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ls").join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
        }
    }

    /// Runs `ap` in the root, with only `HOME` in its environment.
    fn ap(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .output()
            .unwrap()
    }

    /// Makes the directory `path` under the root with an Agentfile, builds
    /// it, and returns its path.
    fn build(&self, path: &str) -> PathBuf {
        let dir = self.root.join(path);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), "AGENT claude\nOS minimal\n").unwrap();
        common::pin_harness(&self.home, &dir);
        // Approval has tests of its own, so the build approves what it asks
        // for.
        let grants = self.root.join("approved-grants");
        fs::write(&grants, "AGENT claude\nNETWORK -\nPOLICY -\n").unwrap();
        let approve = format!("--approve={}", grants.display());
        let output = self.ap(&["build", &approve, dir.to_str().unwrap()]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        dir
    }

    /// Runs `ap ls`, fails the test unless it exits 0 with nothing on
    /// standard error, and returns its standard output.
    fn ls(&self) -> String {
        let output = self.ap(&["ls"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        String::from_utf8(output.stdout).unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

// spec(ap ls): `ap ls` lists the built agents.
// spec(ap ls): It prints one line for each, in the order of their names, with the agent's name, a space, and the directory that it was built from.
#[test]
fn ls_lists_the_built_agents() {
    let scratch = Scratch::new("lists");
    let zeta = scratch.build("zeta");
    let alpha = scratch.build("alpha");
    assert_eq!(
        scratch.ls(),
        format!("alpha {}\nzeta {}\n", alpha.display(), zeta.display())
    );
}

#[test]
fn ls_prints_nothing_for_an_empty_store() {
    let scratch = Scratch::new("empty");
    assert_eq!(scratch.ls(), "");
}

// spec(ap ls): It writes a directory that holds a space or a double quote as a quoted [argument](#arguments), and escapes the characters in one that approval prompts escape in a path.
#[test]
fn ls_escapes_control_characters_in_a_directory() {
    let scratch = Scratch::new("escapes");
    scratch.build("a\nb\u{202e}c/notes");
    assert_eq!(
        scratch.ls(),
        format!(
            "notes {}/a\\u{{a}}b\\u{{202e}}c/notes\n",
            scratch.root.display()
        )
    );
}

// spec(ap ls): It writes a directory that holds a space or a double quote as a quoted [argument](#arguments), and escapes the characters in one that approval prompts escape in a path.
#[test]
fn ls_quotes_a_directory_with_a_space_or_a_quote() {
    let scratch = Scratch::new("quotes");
    scratch.build("my projects/notes");
    assert_eq!(
        scratch.ls(),
        format!("notes \"{}/my projects/notes\"\n", scratch.root.display())
    );
    scratch.build("say\"hi\"/quoted");
    let quoted = format!(
        "quoted \"{}/say\\\"hi\\\"/quoted\"\n",
        scratch.root.display()
    );
    assert!(scratch.ls().ends_with(&quoted), "{}", scratch.ls());
}

#[test]
fn ls_takes_no_arguments() {
    let scratch = Scratch::new("arguments");
    let output = scratch.ap(&["ls", "notes"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("ap ls\n"), "{}", stderr(&output));
}

#[test]
fn usage_lists_ls() {
    let scratch = Scratch::new("usage");
    let output = scratch.ap(&[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("ap ls\n"), "{}", stderr(&output));
}

// spec(ap ls): If a stored agent record is unreadable or uses an unsupported Agentfile edition, `ap ls` and `_ap/agents` (see [Messages](#messages)) skip it, warn on standard error, and still list the remaining readable agents.
#[test]
fn ls_isolates_unreadable_and_unsupported_records() {
    let scratch = Scratch::new("isolate");
    let alpha = scratch.build("alpha");
    let legacy = scratch.build("legacy");
    let zeta = scratch.build("zeta");

    let agents_dir = scratch.home.join(".local/share/ap/agents");
    // Simulate a legacy pre-v0.1.0 record without `EDITION`.
    let legacy_path = agents_dir.join("legacy");
    let legacy_text = fs::read_to_string(&legacy_path).unwrap();
    let stripped = legacy_text
        .strip_prefix("EDITION 1\n")
        .expect("built record starts with EDITION 1");
    fs::write(&legacy_path, stripped).unwrap();

    // Add a corrupt record, an invalid filename, and an unsupported edition.
    fs::write(agents_dir.join("broken"), "DIRECTORY /work/broken\nBOGUS\n").unwrap();
    fs::write(agents_dir.join("Bad_Name"), "DIRECTORY /work/bad\n").unwrap();
    fs::write(
        agents_dir.join("future"),
        "EDITION 2\nDIRECTORY /work/future\nAGENTFILE /work/future/Agentfile\nAGENT claude\nFUTURE_LINE x\n",
    )
    .unwrap();

    let output = scratch.ap(&["ls"]);
    let err = stderr(&output);
    let out = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(
        out,
        format!(
            "alpha {}\nlegacy {}\nzeta {}\n",
            alpha.display(),
            legacy.display(),
            zeta.display()
        )
    );
    let warnings: Vec<&str> = err.lines().collect();
    assert_eq!(warnings.len(), 3, "{err}");
    assert!(warnings[0].contains("Bad_Name"), "{err}");
    assert!(warnings[1].contains("broken"), "{err}");
    assert!(
        warnings[2].contains("future") && warnings[2].contains("Agentfile edition 2"),
        "{err}"
    );
}
