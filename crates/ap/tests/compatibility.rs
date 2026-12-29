//! Compatibility diagnostics across `ap` commands and session lockfile updates,
//! from SPEC.md's Compatibility section.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agentfile::Harness;
use ap::fetch::Arch;
use ap::lock::Lock;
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

    fn agent_id(&self) -> Option<String> {
        Some(ap::paths::directory_id(&fs::File::open(self.agent()).unwrap()).unwrap())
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
            scratch.agent_id(),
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
        scratch.agent_id(),
        Harness::Claude,
        Some("opus".to_string()),
    );
    let line = recorder.report(b"claude-opus-5-5").unwrap();
    assert!(
        !line.contains(&version) && !line.contains("later `ap` may support"),
        "session: unexpected compatibility hint in `{line}`"
    );
}

// spec(Build): A `LOCK` line is valid only as the first record and at most once, with a positive base-10 integer version without leading zeros.
// spec(`ap` implementation): **Lockfile writes.** `ap build`, `ap update`, and running sessions that record `MODEL` write `LOCK 1` as the first line of `Agentfile.lock`, convert headerless legacy lockfiles on a successful write without discarding valid pins, and refuse an unsupported `LOCK <n>`, unknown record, or malformed record before any resolution or replacement.
// spec(Agentfile specification): A `LOCK 1` lockfile has `LOCK 1` as its first record, and a reader refuses an unsupported `LOCK <n>`, an unknown record, or a malformed record before rewriting the file.
#[test]
fn session_lockfile_writes_emit_lock_1_and_refuse_invalid_or_unsupported_headers() {
    let scratch = Scratch::new("lock-1-session");
    let version = ap_version(&scratch);
    let sha = format!("x86_64 {} arm64 {}", "a".repeat(64), "c".repeat(64));
    let os_sha = format!("x86_64 {} arm64 {}", "b".repeat(64), "d".repeat(64));
    let commit = "1".repeat(40);
    let lock_path = scratch.agent().join("Agentfile.lock");

    // 1. A `LOCK 1` lockfile without `MODEL` gains `MODEL` while keeping `LOCK 1` first.
    let v1_body = format!(
        "HARNESS claude 2.1.3 {sha}\n\
         OS minimal 13-ap.2 {os_sha}\n\
         SOURCE https://github.com/torvalds/linux v6.12 refs/tags/v6.12 {commit}\n"
    );
    let v1_lock = format!("LOCK 1\n{v1_body}");
    fs::write(&lock_path, &v1_lock).unwrap();
    let mut recorder = ModelRecorder::new(
        "run-v1".to_string(),
        &scratch.agent(),
        scratch.agent_id(),
        Harness::Claude,
        Some("opus".to_string()),
    );
    let notice = recorder
        .report(b"claude-opus-5-5")
        .expect("session should record MODEL in LOCK 1 file");
    assert!(notice.contains("claude-opus-5-5"), "{notice}");
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap(),
        format!("{v1_lock}MODEL opus claude-opus-5-5\n")
    );

    // 2. A legacy headerless lockfile without `MODEL` converts to `LOCK 1` on write
    // without discarding valid pins.
    fs::write(&lock_path, &v1_body).unwrap();
    let mut legacy = ModelRecorder::new(
        "run-legacy".to_string(),
        &scratch.agent(),
        scratch.agent_id(),
        Harness::Claude,
        Some("opus".to_string()),
    );
    let notice = legacy
        .report(b"claude-opus-5-5")
        .expect("session should record MODEL in legacy file");
    assert!(notice.contains("claude-opus-5-5"), "{notice}");
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap(),
        format!("LOCK 1\n{v1_body}MODEL opus claude-opus-5-5\n")
    );

    // 3. Unsupported `LOCK <n>`, unknown records, and misplaced/duplicate/invalid
    // `LOCK` lines are refused before rewriting the file (same bytes and inode),
    // with versioned hints for unsupported formats and unknown records only.
    let cases = [
        (
            "lock-2",
            format!("LOCK 2\n{v1_body}"),
            Some(("LOCK 2", "this lockfile format")),
        ),
        (
            "lock-99",
            format!("# comment\n\nlock 99\n{v1_body}"),
            Some(("LOCK 99", "this lockfile format")),
        ),
        (
            "unknown-record",
            format!("LOCK 1\nFUTURE foo bar\n{v1_body}"),
            Some(("FUTURE", "this lockfile record")),
        ),
        ("lock-zero", format!("LOCK 0\n{v1_body}"), None),
        ("lock-leading-zero", format!("LOCK 01\n{v1_body}"), None),
        ("lock-duplicate", format!("LOCK 1\nLOCK 1\n{v1_body}"), None),
        (
            "lock-after-record",
            format!("HARNESS claude 2.1.3 {sha}\nLOCK 1\n"),
            None,
        ),
        (
            "lock-2-after-record",
            format!("HARNESS claude 2.1.3 {sha}\nLOCK 2\n"),
            None,
        ),
        ("malformed-model", "LOCK 1\nMODEL opus\n".to_string(), None),
    ];

    for (label, contents, hint) in cases {
        fs::write(&lock_path, &contents).unwrap();
        let inode = fs::symlink_metadata(&lock_path).unwrap().ino();
        let mut rec = ModelRecorder::new(
            format!("run-{label}"),
            &scratch.agent(),
            scratch.agent_id(),
            Harness::Claude,
            Some("opus".to_string()),
        );
        let line = rec
            .report(b"claude-opus-5-5")
            .unwrap_or_else(|| panic!("{label}: expected error notice"));
        assert!(!line.contains('\n'), "{label}: {line:?}");
        assert!(line.contains("Agentfile.lock"), "{label}: {line}");
        match hint {
            Some((token, subject)) => {
                assert!(line.contains(token), "{label}: {line}");
                assert_versioned_hint(&line, &version, subject, label);
            }
            None => {
                assert!(
                    !line.contains(&version) && !line.contains("later `ap` may support"),
                    "{label}: unexpected versioned hint in `{line}`"
                );
            }
        }
        // Session continues cleanly and never modifies the file.
        assert_eq!(rec.report(b"claude-opus-5-6"), None, "{label}");
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), contents, "{label}");
        assert_eq!(
            fs::symlink_metadata(&lock_path).unwrap().ino(),
            inode,
            "{label}: inode changed"
        );
    }
}

/// `cargo xtask bench` builds its agents from this lockfile, as a test of its own
/// checks. It has a digest for each architecture, so `ap` asks no publisher for
/// one while the bench times it.
#[test]
fn the_lockfile_of_the_bench_has_a_digest_for_each_architecture() {
    let lock = Lock::read(include_str!("golden/bench/Agentfile.lock")).unwrap();
    let files = lock.harness.expect("it locks a harness").files;
    for arch in Arch::ALL {
        let program = &files.get(arch).program;
        assert!(program.digest().is_some(), "{}: {program:?}", arch.name());
    }
}
