//! Runs `cargo xtask gaps` against throwaway repositories.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const SPEC: &str = "# A\n\nZulu. Yankee.\n\n# B\n\nAlpha.\n";
const CHECK_YANKEE: &str = "// spec(A): Yankee.\n#[test]\nfn yankee() {}\n";
const JOURNEY: &str = "[[milestone]]\nname = \"Early\"\nsummary = \"s\"\ncommands = []\n\n[[milestone]]\nname = \"Later on\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"first\"\nmilestone = \"Early\"\nneeds = []\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 2\nname = \"second\"\nmilestone = \"Later on\"\nneeds = [1]\nscript = \"harness/journey/bad.sh\"\n\n[[step]]\nid = 3\nname = \"third\"\nmilestone = \"Early\"\nneeds = [2]\nscript = \"harness/journey/ok.sh\"\n";
const BUDGETS: &str = "[[budget]]\nkey = \"version_ms\"\nname = \"Version\"\ntarget = 5\n\n[[budget]]\nkey = \"run_ms\"\nname = \"Run\"\ntarget = 1000\n\n[[budget]]\nkey = \"boot_ms\"\nname = \"Boot\"\ntarget = 150\n\n[[budget]]\nkey = \"binary_bytes\"\nname = \"Size\"\n";
const RECORD: &str = "issue = 3\npr = 2\ncommit = \"c\"\ndate = \"2026-01-01\"\nhost = \"h\"\nspec = { proven = 0, promises = 3 }\njourney = { passing = 1, steps = 3 }\nreason = \"\"\n\n[budgets]\nrun_ms = 2000\nversion_ms = 1\n";

fn repository(name: &str, extra: &[(&str, &str)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("gaps")
        .join(name);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    let manifest = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n")
    };
    let (ap, demo) = (manifest("ap"), manifest("demo"));
    let files = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
        ),
        (".gitignore", "/target\n"),
        ("SPEC.md", SPEC),
        ("crates/ap/Cargo.toml", &ap),
        ("crates/ap/src/main.rs", "fn main() {}\n"),
        ("crates/demo/Cargo.toml", &demo),
        ("crates/demo/src/lib.rs", CHECK_YANKEE),
        ("harness/budgets.toml", BUDGETS),
        ("harness/journey.toml", JOURNEY),
        ("harness/journey/ok.sh", "exit 0\n"),
        ("harness/journey/bad.sh", "exit 1\n"),
    ];
    for (path, content) in files.iter().chain(extra) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
    };
    let lockfile = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&root)
        .env("CARGO_HOME", common::cargo_home())
        .output()
        .unwrap();
    assert!(lockfile.status.success());
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "start"]);
    root
}

fn gaps(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gaps")
        .args(args)
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("XTASK_ACTIVITY_HELD")
        .output()
        .unwrap()
}

/// A journey whose first milestone has a step that spends, and a step that
/// needs it, so `gaps` skips both.
const PAID: &str = "[[milestone]]\nname = \"Paid\"\nsummary = \"s\"\ncommands = []\n\n[[milestone]]\nname = \"Later on\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"first\"\nmilestone = \"Paid\"\nneeds = []\nscript = \"harness/journey/ok.sh\"\nspend = true\n\n[[step]]\nid = 2\nname = \"second\"\nmilestone = \"Paid\"\nneeds = [1]\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 3\nname = \"third\"\nmilestone = \"Later on\"\nneeds = []\nscript = \"harness/journey/bad.sh\"\n";

/// A fake `gh` that lists the open issues in `issues.json` beside it.
const GH: &str = r#"#!/bin/sh
d="$(dirname "$0")"
case "$*" in
  "issue list --state open "*) cat "$d/issues.json" ;;
  *) echo "unexpected gh call: $*" >&2; exit 3 ;;
esac
"#;

/// Runs `gaps` with these open issues on GitHub, each a number, a title, and
/// a body.
fn gaps_with_issues(root: &Path, issues: &[(u64, &str, &str)]) -> Output {
    let bin = root.with_extension("bin");
    if bin.exists() {
        fs::remove_dir_all(&bin).unwrap();
    }
    fs::create_dir_all(&bin).unwrap();
    common::write_tool(&bin.join("gh"), GH);
    let rows: Vec<String> = issues
        .iter()
        .map(|(number, title, body)| {
            let body = body.replace('\r', "\\r").replace('\n', "\\n");
            format!(
                "{{\"number\":{number},\"state\":\"OPEN\",\"title\":\"{title}\",\"body\":\"{body}\",\"labels\":[],\"url\":\"https://github.com/o/r/issues/{number}\",\"parent\":null,\"createdAt\":\"2026-01-01T00:00:00Z\"}}"
            )
        })
        .collect();
    fs::write(bin.join("issues.json"), format!("[{}]\n", rows.join(","))).unwrap();
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gaps")
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[&bin]))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("XTASK_ACTIVITY_HELD")
        .output()
        .unwrap()
}

fn gaps_with_details(root: &Path, body: &str) -> Output {
    gaps_with_issues(root, &[(7, "Roadmap details", body)])
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn lists_steps_then_budgets_then_promises_in_order() {
    let root = repository("order", &[("harness/ledger/3.toml", RECORD)]);
    let output = gaps(&root, &[]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stdout(&output),
        "milestone Early\n\
         step 2 fail Later on: second\n\
         step 3 skip Early: third\n\
         budget run_ms 2000 of 1000 Run\n\
         budget boot_ms none of 150 Boot\n\
         promise A: Zulu.\n\
         promise B: Alpha.\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn json_carries_the_same_list() {
    let root = repository("json", &[("harness/ledger/3.toml", RECORD)]);
    let output = gaps(&root, &["--json"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stdout(&output),
        "{\"milestone\":\"Early\",\
         \"steps\":[{\"id\":2,\"name\":\"second\",\"milestone\":\"Later on\",\"state\":\"fail\"},\
         {\"id\":3,\"name\":\"third\",\"milestone\":\"Early\",\"state\":\"skip\"}],\
         \"budgets\":[{\"key\":\"run_ms\",\"name\":\"Run\",\"target\":1000,\"value\":2000},\
         {\"key\":\"boot_ms\",\"name\":\"Boot\",\"target\":150,\"value\":null}],\
         \"promises\":[{\"heading\":\"A\",\"sentence\":\"Zulu.\"},\
         {\"heading\":\"B\",\"sentence\":\"Alpha.\"}]}\n"
    );
}

/// The milestone to work on is the first in roadmap order with a step that
/// doesn't pass. When every step passes, there is none.
#[cfg(target_os = "linux")]
#[test]
fn no_milestone_is_named_once_every_step_passes() {
    let root = repository(
        "all-pass",
        &[
            ("harness/ledger/3.toml", RECORD),
            ("harness/journey/bad.sh", "exit 0\n"),
        ],
    );
    let text = stdout(&gaps(&root, &[]));
    assert!(!text.contains("milestone"), "{text}");
    assert!(!text.contains("step "), "{text}");
    let json = stdout(&gaps(&root, &["--json"]));
    assert!(
        json.starts_with("{\"milestone\":null,\"steps\":[],"),
        "{json}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_waived_sentence_is_not_a_gap() {
    let root = repository(
        "waived",
        &[
            ("harness/ledger/3.toml", RECORD),
            ("harness/waived.txt", "A\tZulu.\tnot a promise\n"),
        ],
    );
    let output = stdout(&gaps(&root, &[]));
    assert!(!output.contains("Zulu"), "{output}");
    assert!(output.contains("promise B: Alpha."), "{output}");
}

#[cfg(target_os = "linux")]
#[test]
fn without_a_record_every_budget_with_a_target_is_missed() {
    let root = repository("no-record", &[]);
    let output = stdout(&gaps(&root, &[]));
    for line in [
        "budget version_ms none of 5 Version\n",
        "budget run_ms none of 1000 Run\n",
        "budget boot_ms none of 150 Boot\n",
    ] {
        assert!(output.contains(line), "{output}");
    }
    assert!(!output.contains("binary_bytes"), "{output}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_broken_quote_fails_as_it_does_in_score() {
    let root = repository(
        "broken-quote",
        &[(
            "crates/demo/src/lib.rs",
            "// spec(A): Nope.\n#[test]\nfn nope() {}\n",
        )],
    );
    for args in [&[][..], &["--json"][..]] {
        let output = gaps(&root, args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(String::from_utf8_lossy(&output.stderr).contains("spec: "));
        assert!(stdout(&output).contains("Zulu."), "{args:?}");
    }
}

#[test]
fn a_stray_argument_exits_2() {
    let root = repository("stray", &[]);
    let output = gaps(&root, &["--wat"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("`gaps` takes"));
}

/// `gaps` runs no step that spends, so the nightly job's last run, in the
/// details it wrote, says whether one passes.
#[cfg(target_os = "linux")]
#[test]
fn a_step_that_spends_passes_when_the_nightly_job_passed_it() {
    let root = repository("paid-pass", &[("harness/journey.toml", PAID)]);
    // An edit on the website saves its line ends as `\r\n`. A step that
    // doesn't spend is one that `gaps` runs, so its own result counts.
    let details = "### 1. Paid\r\n\r\nSteps:\r\n\r\n- [x] Step 1: first\r\n- [x] Step 2: second\r\n\r\n### 2. Later on\r\n\r\nSteps:\r\n\r\n- [x] Step 3: third\r\n";
    let output = gaps_with_details(&root, details);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.starts_with("milestone Later on\n"), "{text}");
    assert!(!text.contains("step 1 "), "{text}");
    assert!(!text.contains("step 2 "), "{text}");
    assert!(text.contains("step 3 fail Later on: third\n"), "{text}");
}

/// A step that spends, which the nightly job failed, skipped, or ran under
/// another id or name, still keeps its milestone current.
#[cfg(target_os = "linux")]
#[test]
fn a_step_that_spends_is_a_gap_unless_the_nightly_job_passed_it() {
    let root = repository("paid-gap", &[("harness/journey.toml", PAID)]);
    for details in [
        "",
        "- [ ] Step 1: first (fails)\n- [ ] Step 2: second (skipped)\n",
        "- [x] Step 1: first\n- [ ] Step 2: second (fails)\n",
        "- [x] Step 1: renamed\n- [x] Step 2: second\n",
        "- [x] Step 9: first\n- [x] Step 2: second\n",
    ] {
        let text = stdout(&gaps_with_details(&root, details));
        assert!(text.starts_with("milestone Paid\n"), "{details:?}\n{text}");
    }
}

/// Only the open issue titled `Roadmap details` is the nightly job's record,
/// and a repository without one has no step that spends passing.
#[cfg(target_os = "linux")]
#[test]
fn only_the_details_issue_says_a_step_that_spends_passed() {
    let root = repository("paid-other", &[("harness/journey.toml", PAID)]);
    let ticked = "- [x] Step 1: first\n- [x] Step 2: second\n";
    for issues in [&[][..], &[(3, "Something else", ticked)][..]] {
        let output = gaps_with_issues(&root, issues);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = stdout(&output);
        assert!(text.starts_with("milestone Paid\n"), "{issues:?}\n{text}");
    }
}
