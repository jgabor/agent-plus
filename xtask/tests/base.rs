//! Runs `gate` in real git repositories, to compare a branch with its base.
//! A fake `gh` on `PATH` stands in for GitHub, so no test reaches it.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const SPEC: &str = "# A\n\nOne. Two.\n\n## B\n\nThree.\n";
const CHECK_ONE: &str = "// spec(A): One.\n#[test]\nfn one() {}\n";
const NO_CHECK: &str = "pub fn f() {}\n";

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs a program with no access to the machine's git configuration, which
/// could sign commits or pick another default branch.
fn isolated(program: impl AsRef<std::ffi::OsStr>, root: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("PATH", common::path(&[]))
        .env_remove("CARGO_TARGET_DIR");
    command
}

struct Repo {
    root: PathBuf,
    bin: PathBuf,
}

impl Repo {
    /// A workspace with `crates/demo`, not yet under git.
    fn files(name: &str, lib: &str, extra: &[(&str, &str)]) -> Repo {
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("base")
            .join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let repo = Repo {
            root: parent.join("repo"),
            bin: parent.join("bin"),
        };
        fs::create_dir_all(&repo.bin).unwrap();
        repo.set_gh("echo \"unexpected gh call: $*\" >&2\nexit 3\n");
        let manifest = common::manifest("demo");
        let base = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
            ),
            (".gitignore", "/target\n"),
            ("SPEC.md", SPEC),
            ("crates/demo/Cargo.toml", manifest.as_str()),
            ("crates/demo/src/lib.rs", lib),
        ];
        for (path, content) in base.iter().chain(extra) {
            repo.write(path, content);
        }
        common::lockfile(&repo.root);
        repo
    }

    /// The same workspace committed on `main`, with `origin/main` at that
    /// commit, and branch `work` checked out from it.
    fn new(name: &str, lib: &str, extra: &[(&str, &str)]) -> Repo {
        let repo = Repo::files(name, lib, extra);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.commit();
        repo.publish();
        repo.git(&["checkout", "-q", "-b", "work"]);
        repo
    }

    fn write(&self, path: &str, content: &str) {
        common::write(&self.root, path, content);
    }

    #[track_caller]
    fn git(&self, args: &[&str]) {
        let output = isolated("git", &self.root).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "change",
        ]);
    }

    fn publish(&self) {
        self.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    fn set_gh(&self, body: &str) {
        let path = self.bin.join("gh");
        common::write_tool(&path, &format!("#!/bin/sh\n{body}"));
    }

    fn gate_command(&self) -> Command {
        let mut command = isolated(env!("CARGO_BIN_EXE_xtask"), &self.root);
        command.arg("gate").env("PATH", common::path(&[&self.bin]));
        command
    }

    fn gate(&self) -> Output {
        self.gate_command().output().unwrap()
    }
}

#[track_caller]
fn assert_passes(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

#[track_caller]
fn assert_fails(output: &Output, step: &str, message: &str) {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    let out = stdout(output);
    assert!(out.contains(&format!("fail {step}\n")), "{out}");
    assert!(out.contains("gate: fail"), "{out}");
    assert!(stderr(output).contains(message), "{}", stderr(output));
}

#[test]
fn a_kept_check_passes() {
    let repo = Repo::new("kept", CHECK_ONE, &[]);
    let output = repo.gate();
    assert_passes(&output);
    assert!(stdout(&output).contains("pass checks-kept\n"));
}

#[test]
fn a_deleted_check_fails() {
    let repo = Repo::new("deleted", CHECK_ONE, &[]);
    repo.write("crates/demo/src/lib.rs", NO_CHECK);
    repo.commit();
    assert_fails(&repo.gate(), "checks-kept", "One.");
}

#[test]
fn a_deleted_check_that_only_a_mac_runs_fails() {
    let check = CHECK_ONE.replace("#[test]", "#[cfg(target_os = \"macos\")]\n#[test]");
    let repo = Repo::new("deleted-mac", &check, &[]);
    repo.write("crates/demo/src/lib.rs", NO_CHECK);
    repo.commit();
    assert_fails(&repo.gate(), "checks-kept", "One.");
}

#[test]
fn an_uncommitted_deletion_fails() {
    let repo = Repo::new("uncommitted", CHECK_ONE, &[]);
    repo.write("crates/demo/src/lib.rs", NO_CHECK);
    assert_fails(&repo.gate(), "checks-kept", "One.");
}

#[test]
fn deleting_one_of_two_checks_on_a_sentence_fails() {
    let two =
        "// spec(A): One.\n#[test]\nfn one() {}\n\n// spec(A): One.\n#[test]\nfn again() {}\n";
    let repo = Repo::new("one-of-two", two, &[]);
    repo.write("crates/demo/src/lib.rs", CHECK_ONE);
    repo.commit();
    assert_fails(&repo.gate(), "checks-kept", "One.");
}

#[test]
fn repeating_a_quote_does_not_stand_in_for_a_check() {
    let two =
        "// spec(A): One.\n#[test]\nfn one() {}\n\n// spec(A): One.\n#[test]\nfn again() {}\n";
    let repeated = "// spec(A): One.\n// spec(A): One.\n#[test]\nfn one() {}\n";
    let repo = Repo::new("repeated", two, &[]);
    repo.write("crates/demo/src/lib.rs", repeated);
    repo.commit();
    assert_fails(&repo.gate(), "checks-kept", "One.");
}

#[test]
fn deleting_a_crate_with_a_check_fails() {
    let manifest = common::manifest("other");
    let repo = Repo::new(
        "crate",
        CHECK_ONE,
        &[
            ("crates/other/Cargo.toml", manifest.as_str()),
            ("crates/other/src/lib.rs", NO_CHECK),
        ],
    );
    fs::remove_dir_all(repo.root.join("crates/demo")).unwrap();
    common::lockfile(&repo.root);
    repo.commit();
    assert_fails(&repo.gate(), "checks-kept", "One.");
}

#[test]
fn a_renamed_check_passes() {
    let repo = Repo::new("renamed", CHECK_ONE, &[]);
    repo.write(
        "crates/demo/src/lib.rs",
        "// spec(A): One.\n#[test]\nfn first() {}\n",
    );
    repo.commit();
    assert_passes(&repo.gate());
}

#[test]
fn a_check_moved_to_another_file_passes() {
    let repo = Repo::new("moved", CHECK_ONE, &[]);
    repo.write("crates/demo/src/lib.rs", NO_CHECK);
    repo.write("crates/demo/tests/one.rs", CHECK_ONE);
    repo.commit();
    assert_passes(&repo.gate());
}

#[test]
fn removing_the_sentence_too_passes() {
    let repo = Repo::new("sentence", CHECK_ONE, &[]);
    repo.write("crates/demo/src/lib.rs", NO_CHECK);
    repo.write("SPEC.md", "# A\n\nTwo.\n\n## B\n\nThree.\n");
    repo.commit();
    assert_passes(&repo.gate());
}

#[test]
fn a_check_main_gained_later_is_not_missing_from_the_branch() {
    let repo = Repo::new("later", NO_CHECK, &[]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("crates/demo/src/lib.rs", CHECK_ONE);
    repo.commit();
    repo.publish();
    repo.git(&["checkout", "-q", "work"]);
    assert_passes(&repo.gate());
}

#[test]
fn outside_a_repository_nothing_is_compared() {
    let repo = Repo::files("no-git", CHECK_ONE, &[]);
    let output = repo.gate();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("skip base\n"),
        "{}",
        stdout(&output)
    );
    assert!(stderr(&output).contains("origin/main"));
}

#[test]
fn without_origin_main_nothing_is_compared() {
    let repo = Repo::files("no-origin", CHECK_ONE, &[]);
    repo.git(&["init", "-q", "-b", "main"]);
    repo.commit();
    let output = repo.gate();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("skip base\n"),
        "{}",
        stdout(&output)
    );
}

/// Only the comparison's own call fails, because the gate runs git before it
/// too, and would stop there if every call failed.
#[test]
fn a_git_failure_in_the_comparison_is_a_problem() {
    let repo = Repo::new("broken-git", CHECK_ONE, &[]);
    repo.write("crates/demo/src/lib.rs", NO_CHECK);
    repo.commit();
    let call = "rev-parse --verify --quiet refs/remotes/origin/main^{commit}";
    // The wrapper's directory is the first on `PATH`, so the rest has the real
    // git.
    let wrapper = format!(
        r#"#!/bin/sh
case "$*" in
  *'{call}') echo "fatal: broken" >&2; exit 128 ;;
esac
PATH="${{PATH#*:}}"
exec git "$@"
"#
    );
    common::write_tool(&repo.bin.join("git"), &wrapper);
    let output = repo.gate();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains(&format!("`git {call}` failed: fatal: broken")),
        "{stderr}"
    );
}

#[test]
fn an_unrelated_history_is_a_problem() {
    let repo = Repo::new("unrelated", CHECK_ONE, &[]);
    repo.git(&["checkout", "-q", "--orphan", "fresh"]);
    repo.write("README.md", "So this root commit differs from the first.\n");
    repo.commit();
    let output = repo.gate();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
}

/// What waits for the owner is for `merge` to decide from the diff, so the
/// gate reads no label, and never asks GitHub.
#[test]
fn any_path_passes_without_asking_github() {
    let paths: Vec<(usize, &str)> = [
        "SPEC.md",
        "AGENTS.md",
        "HARNESS.md",
        "harness/journey.toml",
        "harness/budgets.toml",
        "harness/tasks/nightly.md",
        "xtask/src/gate.rs",
        ".github/workflows/x.yml",
    ]
    .into_iter()
    .enumerate()
    .collect();
    common::each(&paths, |&(index, path)| {
        let repo = Repo::new(&format!("any-path-{index}"), NO_CHECK, &[]);
        let content = if path == "SPEC.md" {
            format!("{SPEC}\nFour.\n")
        } else {
            "# comment\n".to_string()
        };
        repo.write(path, &content);
        repo.commit();
        let output = repo.gate();
        assert_passes(&output);
        assert!(!stdout(&output).contains("labels"), "{}", stdout(&output));
    });
}

fn record_with_proven(proven: u32) -> String {
    format!(
        "issue = 1\npr = 2\ncommit = \"c\"\ndate = \"2026-01-01\"\nhost = \"h\"\nspec = {{ proven = {proven}, promises = 3 }}\njourney = {{ passing = 0, steps = 1 }}\nreason = \"\"\n\n[budgets]\n"
    )
}

#[test]
fn a_count_below_the_base_record_fails() {
    let record = record_with_proven(2);
    let repo = Repo::new(
        "hills-lower",
        CHECK_ONE,
        &[("harness/ledger/1.toml", record.as_str())],
    );
    assert_fails(&repo.gate(), "hills", "2");
}

#[test]
fn a_count_level_with_the_base_record_passes() {
    let record = record_with_proven(1);
    let repo = Repo::new(
        "hills-level",
        CHECK_ONE,
        &[("harness/ledger/1.toml", record.as_str())],
    );
    let output = repo.gate();
    assert_passes(&output);
    assert!(stdout(&output).contains("pass hills\n"));
}

/// A level spec count is fine for the gate, and tells the worker what the
/// merge will need.
#[test]
fn a_level_spec_count_says_the_pr_needs_a_hill_line() {
    let line = "Hill: none, <reason>";
    for (proven, says) in [(1, true), (0, false)] {
        let record = record_with_proven(proven);
        let repo = Repo::new(
            &format!("hills-line-{proven}"),
            CHECK_ONE,
            &[("harness/ledger/1.toml", record.as_str())],
        );
        let output = repo.gate();
        assert_passes(&output);
        assert_eq!(stderr(&output).contains(line), says, "{}", stderr(&output));
        if says {
            assert!(
                stderr(&output).contains("unless the journey or a budget rises"),
                "{}",
                stderr(&output)
            );
        }
    }
}

/// The base makes three general promises. A target of 4 leaves room for none,
/// and the base is past a target of 2, which fails only a change that adds one.
#[test]
fn a_promise_that_spec_md_has_no_room_for_fails() {
    for target in [4, 2] {
        let budgets = format!(
            "[[budget]]\nkey = \"spec_general\"\nname = \"General\"\ntarget = {target}.0\n"
        );
        let repo = Repo::new(
            &format!("room-{target}"),
            NO_CHECK,
            &[("harness/budgets.toml", budgets.as_str())],
        );
        let output = repo.gate();
        assert_passes(&output);
        assert!(stdout(&output).contains("pass spec-room\n"));
        repo.write("SPEC.md", &format!("{SPEC}\nFour.\n"));
        let why = format!(
            "rise from 3 to 4, and `spec_general` has to stay under its target of {target}. Remove, merge, or move other promises first"
        );
        assert_fails(&repo.gate(), "spec-room", &why);
    }
}

#[test]
fn with_no_record_the_base_scores_zero() {
    let repo = Repo::new("hills-none", NO_CHECK, &[]);
    let output = repo.gate();
    assert_passes(&output);
    assert!(stdout(&output).contains("pass hills\n"));
}

#[test]
fn the_newest_record_in_the_base_history_counts() {
    let older = record_with_proven(5);
    let newer = record_with_proven(1);
    let repo = Repo::new(
        "hills-newest",
        CHECK_ONE,
        &[("harness/ledger/1.toml", older.as_str())],
    );
    repo.git(&["checkout", "-q", "main"]);
    repo.write("harness/ledger/2.toml", &newer);
    repo.commit();
    repo.publish();
    repo.git(&["checkout", "-q", "work"]);
    repo.git(&["reset", "-q", "--hard", "main"]);
    assert_passes(&repo.gate());
}

#[test]
fn a_record_main_gained_later_is_not_the_base() {
    let later = record_with_proven(5);
    let repo = Repo::new("hills-later", CHECK_ONE, &[]);
    repo.git(&["checkout", "-q", "main"]);
    repo.write("harness/ledger/2.toml", &later);
    repo.commit();
    repo.publish();
    repo.git(&["checkout", "-q", "work"]);
    assert_passes(&repo.gate());
}

#[test]
fn a_deleted_record_no_longer_counts() {
    let kept = record_with_proven(1);
    let deleted = record_with_proven(5);
    let repo = Repo::new(
        "hills-deleted",
        CHECK_ONE,
        &[("harness/ledger/1.toml", kept.as_str())],
    );
    repo.git(&["checkout", "-q", "main"]);
    repo.write("harness/ledger/2.toml", &deleted);
    repo.commit();
    repo.git(&["rm", "-q", "harness/ledger/2.toml"]);
    repo.commit();
    repo.publish();
    repo.git(&["checkout", "-q", "work"]);
    repo.git(&["reset", "-q", "--hard", "main"]);
    assert_passes(&repo.gate());
}

#[test]
fn an_unreadable_base_record_is_a_problem() {
    let repo = Repo::new(
        "hills-bad",
        CHECK_ONE,
        &[("harness/ledger/1.toml", "issue = \"nope\"\n")],
    );
    let output = repo.gate();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("harness/ledger/1.toml"),
        "{}",
        stderr(&output)
    );
}

const T2_FAILS: &str = "#[test]\nfn planted_in_t2() {\n    panic!(\"planted\");\n}\n";

/// A workspace whose `t2` package has a test that fails, so that a gate that
/// runs it fails `t2`.
fn with_failing_t2(name: &str) -> Repo {
    let t2 = common::manifest("t2");
    let ap = common::manifest("ap");
    let upstream = common::manifest("fake-upstream");
    Repo::new(
        name,
        CHECK_ONE,
        &[
            ("crates/t2/Cargo.toml", t2.as_str()),
            ("crates/t2/src/lib.rs", T2_FAILS),
            ("crates/ap/Cargo.toml", ap.as_str()),
            ("crates/ap/src/lib.rs", NO_CHECK),
            ("crates/fake-upstream/Cargo.toml", upstream.as_str()),
            ("crates/fake-upstream/src/lib.rs", NO_CHECK),
        ],
    )
}

#[test]
fn a_change_outside_the_adapter_paths_leaves_t2_out() {
    let repo = with_failing_t2("t2-left-out");
    repo.write("crates/demo/src/lib.rs", &format!("{CHECK_ONE}{NO_CHECK}"));
    repo.write("crates/ap/src/lib.rs", "pub fn g() {}\n");
    repo.commit();
    let output = repo.gate();
    assert_passes(&output);
    assert!(stdout(&output).contains("skip t2\n"), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("no change touches an adapter path"),
        "{}",
        stderr(&output)
    );
    assert!(
        !stderr(&output).contains("planted_in_t2"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_change_to_an_adapter_path_runs_t2() {
    let paths: Vec<(usize, &str)> = [
        "crates/ap/src/adapter/mod.rs",
        "crates/ap/src/lock.rs",
        "crates/t2/tests/probe.rs",
        "crates/fake-upstream/src/main.rs",
        "guest/os/pin.toml",
        "guest/kernel/config",
    ]
    .into_iter()
    .enumerate()
    .collect();
    common::each(&paths, |&(index, path)| {
        let repo = with_failing_t2(&format!("t2-runs-{index}"));
        repo.write(path, "// changed\n");
        repo.commit();
        assert_fails(&repo.gate(), "t2", "planted_in_t2");
    });
}

#[test]
fn an_untracked_file_on_an_adapter_path_runs_t2() {
    let repo = with_failing_t2("t2-untracked");
    repo.write("crates/t2/tests/new.rs", "#[test]\nfn new() {}\n");
    assert_fails(&repo.gate(), "t2", "planted_in_t2");
}

#[test]
fn an_uncommitted_edit_on_an_adapter_path_runs_t2() {
    let repo = with_failing_t2("t2-uncommitted");
    repo.write("crates/t2/src/lib.rs", &format!("{T2_FAILS}// edited\n"));
    assert_fails(&repo.gate(), "t2", "planted_in_t2");
}

/// A test program of `t2` that fails, for the harness it is named for.
fn failing_harness(harness: &str) -> String {
    format!("#[test]\nfn planted_in_{harness}() {{\n    panic!(\"planted\");\n}}\n")
}

/// A workspace whose `t2` package has a failing test program for each of two
/// harnesses that no list in `xtask` names, `alpha` and `beta`, beside the
/// packages that hold their adapters and their guest code.
fn with_two_harnesses(name: &str) -> Repo {
    let t2 = common::manifest("t2");
    let ap = common::manifest("ap");
    let guest = common::manifest("guest");
    let alpha = failing_harness("alpha");
    let beta = failing_harness("beta");
    Repo::new(
        name,
        CHECK_ONE,
        &[
            ("crates/t2/Cargo.toml", t2.as_str()),
            ("crates/t2/src/lib.rs", NO_CHECK),
            ("crates/t2/tests/alpha.rs", alpha.as_str()),
            ("crates/t2/tests/beta.rs", beta.as_str()),
            ("crates/ap/Cargo.toml", ap.as_str()),
            ("crates/ap/src/lib.rs", NO_CHECK),
            ("crates/guest/Cargo.toml", guest.as_str()),
            ("crates/guest/src/lib.rs", NO_CHECK),
        ],
    )
}

#[test]
fn a_change_to_one_harness_s_own_files_runs_only_its_t2_program() {
    let alpha = failing_harness("alpha");
    let paths: Vec<(usize, &str, &str)> = [
        ("crates/ap/src/adapter/alpha.rs", "// changed\n"),
        ("crates/guest/src/alpha.rs", "// changed\n"),
        ("crates/t2/tests/alpha.rs", alpha.as_str()),
        ("crates/t2/tests/alpha/probe.rs", "// changed\n"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (path, content))| (index, path, content))
    .collect();
    common::each(&paths, |&(index, path, content)| {
        let repo = with_two_harnesses(&format!("t2-one-harness-{index}"));
        repo.write(path, &format!("{content}// edited\n"));
        repo.commit();
        let output = repo.gate();
        assert_fails(&output, "t2", "planted_in_alpha");
        assert!(
            !stderr(&output).contains("planted_in_beta"),
            "{path}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains("t2: left out beta, because"),
            "{path}: {}",
            stderr(&output)
        );
    });
}

/// `--only-t2` narrows what an adapter change runs, and never widens it.
#[test]
fn only_t2_with_a_harness_the_change_can_t_affect_skips_t2() {
    let repo = with_two_harnesses("t2-only-other-harness");
    repo.write("crates/ap/src/adapter/alpha.rs", "// changed\n");
    repo.commit();
    let only = |args: &[&str]| {
        let mut command = repo.gate_command();
        command.arg("--only-t2").args(args).output().unwrap()
    };
    let output = only(&["beta"]);
    assert_passes(&output);
    assert_eq!(stdout(&output), "skip t2\ngate: pass\n");
    let error = stderr(&output);
    assert!(error.contains("t2: left out beta, because"), "{error}");

    let output = only(&["alpha"]);
    assert_fails(&output, "t2", "planted_in_alpha");
    assert!(!stderr(&output).contains("beta"), "{}", stderr(&output));
}

#[test]
fn a_change_to_a_file_the_harnesses_share_runs_every_t2_program() {
    let paths: Vec<(usize, &str)> = [
        "crates/ap/src/adapter/mod.rs",
        "crates/ap/src/adapter/plugin.rs",
        "crates/ap/src/lock.rs",
        "crates/t2/tests/common/mod.rs",
        "crates/t2/harnesses.lock",
        "guest/os/pin.toml",
    ]
    .into_iter()
    .enumerate()
    .collect();
    common::each(&paths, |&(index, path)| {
        let repo = with_two_harnesses(&format!("t2-shared-{index}"));
        repo.write(path, "// changed\n");
        repo.commit();
        let output = repo.gate();
        assert_fails(&output, "t2", "planted_in_alpha");
        assert!(
            stderr(&output).contains("planted_in_beta"),
            "{path}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains("left out"),
            "{path}: {}",
            stderr(&output)
        );
    });
}

#[test]
fn a_change_to_two_harnesses_runs_both_t2_programs() {
    let repo = with_two_harnesses("t2-two-harnesses");
    repo.write("crates/ap/src/adapter/alpha.rs", "// changed\n");
    repo.write("crates/guest/src/beta.rs", "// changed\n");
    repo.commit();
    let output = repo.gate();
    assert_fails(&output, "t2", "planted_in_alpha");
    assert!(
        stderr(&output).contains("planted_in_beta"),
        "{}",
        stderr(&output)
    );
}

/// T1 tests the guest's code for every harness with the fake harness, and
/// the guest's own tests are T0.
#[test]
fn a_change_to_the_guest_s_shared_code_or_tests_leaves_t2_out() {
    let paths: Vec<(usize, &str)> = ["crates/guest/src/agent.rs", "crates/guest/tests/alpha.rs"]
        .into_iter()
        .enumerate()
        .collect();
    common::each(&paths, |&(index, path)| {
        let repo = with_two_harnesses(&format!("t2-guest-shared-{index}"));
        repo.write(path, "// changed\n");
        repo.commit();
        let output = repo.gate();
        assert_passes(&output);
        assert!(
            stdout(&output).contains("skip t2\n"),
            "{path}: {}",
            stdout(&output)
        );
    });
}

/// A tree with no change from its base is `main` as it is, as the nightly job,
/// the runner gate, and the refresh's proof of `main` test it.
#[test]
fn a_tree_like_its_base_runs_t2() {
    let repo = with_failing_t2("t2-unchanged");
    assert_fails(&repo.gate(), "t2", "planted_in_t2");
}

/// An earlier attempt at a record may leave one in the ledger, as the nightly
/// job allows.
#[test]
fn a_tree_like_its_base_but_in_the_ledger_runs_t2() {
    let repo = with_failing_t2("t2-ledger");
    repo.write("harness/ledger/9.toml", &record_with_proven(0));
    assert_fails(&repo.gate(), "t2", "planted_in_t2");
}

#[test]
fn a_file_beside_an_adapter_file_leaves_t2_out() {
    let repo = with_failing_t2("t2-beside");
    repo.write("crates/ap/src/lock.rs.orig", "// beside\n");
    let output = repo.gate();
    assert_passes(&output);
    assert!(stdout(&output).contains("skip t2\n"), "{}", stdout(&output));
}

#[test]
fn without_origin_main_t2_runs() {
    let t2 = common::manifest("t2");
    let repo = Repo::files(
        "t2-no-origin",
        CHECK_ONE,
        &[
            ("crates/t2/Cargo.toml", t2.as_str()),
            ("crates/t2/src/lib.rs", T2_FAILS),
        ],
    );
    repo.git(&["init", "-q", "-b", "main"]);
    repo.commit();
    assert_fails(&repo.gate(), "t2", "planted_in_t2");
}

#[test]
fn without_a_base_t2_runs() {
    let t2 = common::manifest("t2");
    let repo = Repo::files(
        "t2-no-base",
        CHECK_ONE,
        &[
            ("crates/t2/Cargo.toml", t2.as_str()),
            ("crates/t2/src/lib.rs", T2_FAILS),
        ],
    );
    assert_fails(&repo.gate(), "t2", "planted_in_t2");
}

/// Sentence `Three.` has a passing check only in `t2`; `demo` quotes it in an
/// ignored test so the pre-test `spec` check lets the tests run.
const T2_CHECKS_THREE: &str = "// spec(B): Three.\n#[test]\nfn three() {}\n";
const IGNORED_THREE: &str = "// spec(B): Three.\n#[test]\n#[ignore]\nfn ignored_three() {}\n";

/// The count reaches the record's 2, so `hills` passes, and `spec` still
/// fails, because no passing check in another tier proves `Three.`.
#[test]
fn a_t2_check_counts_toward_the_spec_score_when_t2_runs() {
    let t2 = common::manifest("t2");
    let record = record_with_proven(2);
    let demo = format!("{CHECK_ONE}{IGNORED_THREE}");
    let repo = Repo::new(
        "t2-counts",
        &demo,
        &[
            ("crates/t2/Cargo.toml", t2.as_str()),
            ("crates/t2/src/lib.rs", T2_CHECKS_THREE),
            ("harness/ledger/1.toml", record.as_str()),
        ],
    );
    repo.write("crates/t2/tests/probe.rs", "// changed\n");
    repo.commit();
    let output = repo.gate();
    assert_fails(&output, "spec", "another tier");
    for line in ["pass t2\n", "pass hills\n"] {
        assert!(stdout(&output).contains(line), "{}", stdout(&output));
    }
}

#[test]
fn a_t2_check_left_out_does_not_count() {
    let t2 = common::manifest("t2");
    let record = record_with_proven(2);
    let demo = format!("{CHECK_ONE}{IGNORED_THREE}");
    let repo = Repo::new(
        "t2-left-out-count",
        &demo,
        &[
            ("crates/t2/Cargo.toml", t2.as_str()),
            ("crates/t2/src/lib.rs", T2_CHECKS_THREE),
            ("harness/ledger/1.toml", record.as_str()),
        ],
    );
    repo.write("crates/demo/src/lib.rs", &format!("{demo}{NO_CHECK}"));
    repo.commit();
    let output = repo.gate();
    assert!(stdout(&output).contains("skip t2\n"), "{}", stdout(&output));
    assert_fails(&output, "hills", "from 2 to 1");
    assert!(
        stderr(&output).contains("another tier"),
        "{}",
        stderr(&output)
    );
}
