//! Compatibility diagnostics across `ap` commands and session lockfile updates,
//! from SPEC.md's Compatibility section.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agentfile::Harness;
use ap::session::ModelRecorder;

struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("compatibility")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        for dir in ["home", "bin", "agent"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Scratch {
            root: root.canonicalize().unwrap(),
        }
    }

    fn agent(&self) -> PathBuf {
        self.root.join("agent")
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.agent().join(name), text).unwrap();
    }

    fn ap(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(self.agent())
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("PATH", self.root.join("bin"))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn ap_version(scratch: &Scratch) -> String {
    let output = scratch.ap(&["--version"]);
    assert_eq!(output.status.code(), Some(0));
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_versioned_hint(message: &str, version: &str, subject: &str, context: &str) {
    assert!(
        message.contains(version),
        "{context}: expected version `{version}` in `{message}`"
    );
    let expected_hint = format!("later `ap` may support {subject}");
    assert!(
        message.contains(&expected_hint),
        "{context}: expected `{expected_hint}` in `{message}`"
    );
}

// spec(`ap` implementation): **Compatibility diagnostics.** When `ap` refuses an unknown instruction, an unquoted `--` argument (including an `ENV` key), or an unknown lockfile format or record, the error names `ap`'s version as `ap --version` prints it and says that a later `ap` may support it.
// spec(`ap` implementation): This holds across `ap build`, `ap update`, `ap fmt`, `ap lint`, `ap check`, and running sessions that read `Agentfile.lock`; a running session still reports the error on standard error and continues without modifying the lockfile.
#[test]
fn agentfile_compatibility_errors_name_ap_version_consistently_across_commands() {
    let scratch = Scratch::new("agentfile");
    let version = ap_version(&scratch);

    let cases = [
        (
            "unknown-instruction",
            "AGENT claude\nFUTURE value\n",
            "FUTURE",
            "this instruction",
        ),
        (
            "future-edition",
            "SPEC 2\nAGENT claude\n",
            "SPEC",
            "this instruction",
        ),
        (
            "reserved-flag",
            "AGENT claude\nSHARE --force\n",
            "--force",
            "this flag",
        ),
        (
            "rejected-env-key",
            "AGENT claude\nENV --flag value\n",
            "--flag",
            "this flag",
        ),
    ];
    let commands: &[&[&str]] = &[
        &["build"],
        &["update"],
        &["fmt"],
        &["fmt", "--check"],
        &["lint"],
        &["check"],
    ];

    for (label, source, token, subject) in cases {
        scratch.write("Agentfile", source);
        let mut first_output: Option<String> = None;
        for &args in commands {
            let output = scratch.ap(args);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{label} {args:?}: {}",
                stderr(&output)
            );
            assert!(
                output.stdout.is_empty(),
                "{label} {args:?}: unexpected stdout {:?}",
                String::from_utf8_lossy(&output.stdout)
            );
            let message = stderr(&output);
            assert!(
                message.contains(token),
                "{label} {args:?}: expected `{token}` in `{message}`"
            );
            let matching_line = message
                .lines()
                .find(|line| line.contains(token))
                .expect("line mentioning the rejected token");
            assert_versioned_hint(
                matching_line,
                &version,
                subject,
                &format!("{label} {args:?}"),
            );

            // In the `SPEC 2` case, line 2 (`AGENT` must be first) is not a
            // compatibility error and should not carry the upgrade hint.
            if label == "future-edition" {
                let agent_line = message
                    .lines()
                    .find(|line| line.contains("Agentfile:2:"))
                    .expect("line 2 AGENT error");
                assert!(
                    !agent_line.contains("later `ap` may support"),
                    "{label} {args:?}: unexpected hint on non-compatibility error `{agent_line}`"
                );
            }

            if let Some(expected) = &first_output {
                assert_eq!(
                    &message, expected,
                    "{label} {args:?} disagreed with earlier command"
                );
            } else {
                first_output = Some(message);
            }
            // `ap fmt` and every other command leave the invalid file intact.
            assert_eq!(
                fs::read_to_string(scratch.agent().join("Agentfile")).unwrap(),
                source
            );
        }
    }
}

#[test]
fn non_compatibility_agentfile_errors_omit_upgrade_hint() {
    let scratch = Scratch::new("agentfile-other");
    let version = ap_version(&scratch);

    for (label, source) in [
        ("duplicate-model", "AGENT claude\nMODEL a\nMODEL b\n"),
        ("unclosed-quote", "AGENT claude\nSHARE \"./out\n"),
        ("env-equals", "AGENT claude\nENV KEY=VAL\n"),
    ] {
        scratch.write("Agentfile", source);
        for args in [&["build"][..], &["fmt"][..], &["lint"][..], &["check"][..]] {
            let output = scratch.ap(args);
            assert_eq!(output.status.code(), Some(1), "{label} {args:?}");
            let message = stderr(&output);
            assert!(
                !message.contains(&version) && !message.contains("later `ap` may support"),
                "{label} {args:?}: unexpected compatibility hint in `{message}`"
            );
        }
    }
}

// spec(`ap` implementation): **Compatibility diagnostics.** When `ap` refuses an unknown instruction, an unquoted `--` argument (including an `ENV` key), or an unknown lockfile format or record, the error names `ap`'s version as `ap --version` prints it and says that a later `ap` may support it.
// spec(`ap` implementation): This holds across `ap build`, `ap update`, `ap fmt`, `ap lint`, `ap check`, and running sessions that read `Agentfile.lock`; a running session still reports the error on standard error and continues without modifying the lockfile.
#[test]
fn lockfile_compatibility_errors_name_ap_version_across_commands_and_sessions() {
    let scratch = Scratch::new("lockfile");
    let version = ap_version(&scratch);
    scratch.write("Agentfile", "AGENT claude\n");

    let cases = [
        (
            "unknown-format",
            "LOCK 2\n",
            "LOCK 2",
            "this lockfile format",
        ),
        (
            "unknown-record",
            "FUTURE foo bar\n",
            "FUTURE",
            "this lockfile record",
        ),
    ];
    let commands: &[&[&str]] = &[&["build"], &["update"], &["lint"], &["check"]];

    for (label, lockfile, token, subject) in cases {
        scratch.write("Agentfile.lock", lockfile);
        let mut first_output: Option<String> = None;
        for &args in commands {
            let output = scratch.ap(args);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{label} {args:?}: {}",
                stderr(&output)
            );
            assert!(
                output.stdout.is_empty(),
                "{label} {args:?}: unexpected stdout {:?}",
                String::from_utf8_lossy(&output.stdout)
            );
            let message = stderr(&output);
            assert!(
                message.contains(token),
                "{label} {args:?}: expected `{token}` in `{message}`"
            );
            assert_versioned_hint(&message, &version, subject, &format!("{label} {args:?}"));
            if let Some(expected) = &first_output {
                assert_eq!(
                    &message, expected,
                    "{label} {args:?} disagreed with earlier command"
                );
            } else {
                first_output = Some(message);
            }
            assert_eq!(
                fs::read_to_string(scratch.agent().join("Agentfile.lock")).unwrap(),
                lockfile
            );
        }

        // Running session hits the unreadable lockfile: reports the versioned
        // error in one line on stderr, continues, and leaves the file untouched.
        let mut recorder = ModelRecorder::new(
            "run-compat".to_string(),
            &scratch.agent(),
            Harness::Claude,
            Some("opus".to_string()),
        );
        let line = recorder
            .report(b"claude-opus-5-5")
            .expect("session should report unreadable lockfile");
        assert!(!line.contains('\n'), "{label}: {line:?}");
        assert!(line.contains("run-compat"), "{label}: {line}");
        assert!(line.contains("Agentfile.lock"), "{label}: {line}");
        assert!(line.contains(token), "{label}: {line}");
        assert_versioned_hint(&line, &version, subject, &format!("{label} session"));
        assert_eq!(
            fs::read_to_string(scratch.agent().join("Agentfile.lock")).unwrap(),
            lockfile
        );
        // Subsequent reports in the continuing session are ignored cleanly.
        assert_eq!(recorder.report(b"claude-opus-5-6"), None);
        assert_eq!(
            fs::read_to_string(scratch.agent().join("Agentfile.lock")).unwrap(),
            lockfile
        );
    }
}

#[test]
fn malformed_lockfile_errors_omit_upgrade_hint() {
    let scratch = Scratch::new("lockfile-malformed");
    let version = ap_version(&scratch);
    scratch.write("Agentfile", "AGENT claude\n");
    scratch.write("Agentfile.lock", "MODEL opus\n");

    for args in [
        &["build"][..],
        &["update"][..],
        &["lint"][..],
        &["check"][..],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let message = stderr(&output);
        assert!(
            !message.contains(&version) && !message.contains("later `ap` may support"),
            "{args:?}: unexpected compatibility hint in `{message}`"
        );
    }

    let mut recorder = ModelRecorder::new(
        "run-malformed".to_string(),
        &scratch.agent(),
        Harness::Claude,
        Some("opus".to_string()),
    );
    let line = recorder.report(b"claude-opus-5-5").unwrap();
    assert!(
        !line.contains(&version) && !line.contains("later `ap` may support"),
        "session: unexpected compatibility hint in `{line}`"
    );
}
