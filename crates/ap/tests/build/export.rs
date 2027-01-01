//! `ap build --exe`, where it refuses before it builds. A check in T1 runs what
//! it exports.

#![cfg(target_os = "linux")]

use super::*;

const CODEX: &str = "AGENT codex\nOS minimal\n";

/// Checks that `ap build` with `args` fails in `dir`, says `reason`, and
/// builds no agent.
fn refused(scratch: &Scratch, dir: &Path, args: &[&str], reason: &str) {
    let output = scratch.ap(dir, &[&["build"], args].concat());
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains(reason), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ap build): If anything else is there, including a directory or a symlink, the build fails and changes nothing.
#[test]
fn an_export_replaces_nothing_but_an_export() {
    let scratch = Scratch::new("export-taken");
    let dir = scratch.project("notes", CODEX);
    let taken = "didn't write";
    // Under the agent's name in the current directory, and where the path says.
    fs::write(dir.join("notes"), "mine").unwrap();
    refused(&scratch, &dir, &["--exe"], taken);
    refused(&scratch, &dir, &["--exe=notes"], taken);
    assert_eq!(fs::read_to_string(dir.join("notes")).unwrap(), "mine");

    fs::create_dir(dir.join("directory")).unwrap();
    refused(&scratch, &dir, &["--exe=directory"], taken);
    refused(&scratch, &dir, &["--exe=directory/"], taken);
    assert!(files(&dir.join("directory")).is_empty());

    for (link, to) in [("dangling", "nothing"), ("link", "notes")] {
        symlink(to, dir.join(link)).unwrap();
        refused(&scratch, &dir, &[&format!("--exe={link}")], taken);
        assert_eq!(fs::read_link(dir.join(link)).unwrap(), Path::new(to));
    }
    assert!(!dir.join("nothing").exists());

    // An `ap` has a mark, and only an export's says anything.
    let ap = dir.join("ap");
    fs::copy(env!("CARGO_BIN_EXE_ap"), &ap).unwrap();
    let before = fs::metadata(&ap).unwrap();
    refused(&scratch, &dir, &["--exe=ap"], taken);
    assert_eq!(fs::metadata(&ap).unwrap().ino(), before.ino());

    // Nothing is there, and nothing can be.
    refused(&scratch, &dir, &["--exe=missing/notes"], "No such file");
}

#[test]
fn an_agent_that_an_export_can_t_hold_yet_is_refused_by_name() {
    let scratch = Scratch::new("export-refused");
    for (name, lines, reason) in [
        ("claude", "AGENT claude\nOS minimal\n", "Claude Code"),
        (
            "antigravity",
            "AGENT antigravity\nOS minimal\n",
            "Antigravity",
        ),
        (
            "sealed",
            "AGENT codex\nOS minimal\nSEAL TOKEN @example.com\nNETWORK +\n",
            "`SEAL TOKEN @example.com`",
        ),
    ] {
        let dir = scratch.project(name, lines);
        refused(&scratch, &dir, &["--exe"], reason);
        refused(&scratch, &dir, &["--exe"], "is not built yet");
        assert!(!dir.join(name).exists());
    }
}

/// The names in `dir`.
fn files(dir: &Path) -> Vec<String> {
    (fs::read_dir(dir).unwrap())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}
