//! Runs `cargo xtask gaps` against throwaway repositories.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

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
    let demo = common::manifest("demo");
    let files = [
        ("SPEC.md", SPEC),
        ("crates/demo/Cargo.toml", &demo),
        ("crates/demo/src/lib.rs", CHECK_YANKEE),
        ("harness/budgets.toml", BUDGETS),
        ("harness/journey.toml", JOURNEY),
        ("harness/journey/ok.sh", "exit 0\n"),
        ("harness/journey/bad.sh", "exit 1\n"),
    ];
    common::workspace(&root, "fn main() {}\n", files.iter().chain(extra));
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
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "start"]);
    root
}

fn gaps(root: &Path, args: &[&str]) -> Output {
    gaps_env(root, args, &[])
}

fn gaps_env(root: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .arg("gaps")
        .args(args)
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("XTASK_ACTIVITY_HELD")
        .env_remove("XTASK_GAPS_TIMING");
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().unwrap()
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
    gaps_with_issues_env(root, issues, &[])
}

fn gaps_with_issues_env(
    root: &Path,
    issues: &[(u64, &str, &str)],
    extra_env: &[(&str, &str)],
) -> Output {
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
                "{{\"number\":{number},\"state\":\"OPEN\",\"title\":\"{title}\",\"body\":\"{body}\",\"labels\":[],\"url\":\"https://github.com/o/r/issues/{number}\",\"parent\":null,\"createdAt\":\"2026-01-01T00:00:00Z\",\"subIssuesSummary\":{{\"total\":0,\"completed\":0}}}}"
            )
        })
        .collect();
    fs::write(bin.join("issues.json"), format!("[{}]\n", rows.join(","))).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .arg("gaps")
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[&bin]))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("XTASK_ACTIVITY_HELD")
        .env_remove("XTASK_GAPS_TIMING");
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().unwrap()
}

fn gaps_with_details(root: &Path, body: &str) -> Output {
    gaps_with_issues(root, &[(7, "Roadmap details", body)])
}

fn gaps_with_details_env(root: &Path, body: &str, extra_env: &[(&str, &str)]) -> Output {
    gaps_with_issues_env(root, &[(7, "Roadmap details", body)], extra_env)
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn timing_lines(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter(|line| line.starts_with("gaps timing: "))
        .map(str::to_string)
        .collect()
}

fn assert_seconds(token: &str, context: &str) {
    let number = token.strip_suffix('s').unwrap_or_else(|| {
        panic!("expected seconds token ending in 's', got {token:?} in {context:?}")
    });
    let value: f64 = number
        .parse()
        .unwrap_or_else(|e| panic!("invalid seconds {token:?} in {context:?}: {e}"));
    assert!(
        value.is_finite() && value >= 0.0,
        "non-negative finite seconds expected in {context:?}, got {value}"
    );
}

fn assert_phase_line(lines: &[String], phase: &str) -> String {
    let prefix = format!("gaps timing: {phase} ");
    let line = lines
        .iter()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("missing `{prefix}...` in {lines:#?}"));
    let rest = &line[prefix.len()..];
    let first = rest.split_whitespace().next().unwrap_or("");
    assert_seconds(first, line);
    line.clone()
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
    let spec = SPEC.replace("Zulu.", "<!-- waived: term -->\nZulu.");
    let root = repository(
        "waived",
        &[("harness/ledger/3.toml", RECORD), ("SPEC.md", &spec)],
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

#[cfg(target_os = "linux")]
#[test]
fn phase_timing_keeps_stdout_and_json_identical_and_reports_phases() {
    let root = repository("timing", &[("harness/ledger/3.toml", RECORD)]);

    let plain_off = gaps(&root, &[]);
    assert_eq!(plain_off.status.code(), Some(0), "{}", stderr(&plain_off));
    assert!(
        timing_lines(&plain_off).is_empty(),
        "unexpected timing lines when unset:\n{}",
        stderr(&plain_off)
    );

    let plain_zero = gaps_env(&root, &[], &[("XTASK_GAPS_TIMING", "0")]);
    assert_eq!(plain_zero.status.code(), Some(0), "{}", stderr(&plain_zero));
    assert_eq!(plain_zero.stdout, plain_off.stdout);
    assert!(
        timing_lines(&plain_zero).is_empty(),
        "unexpected timing lines when set to 0:\n{}",
        stderr(&plain_zero)
    );

    let plain_on = gaps_env(&root, &[], &[("XTASK_GAPS_TIMING", "1")]);
    assert_eq!(plain_on.status.code(), Some(0), "{}", stderr(&plain_on));
    assert_eq!(plain_on.stdout, plain_off.stdout);

    let json_off = gaps(&root, &["--json"]);
    assert_eq!(json_off.status.code(), Some(0), "{}", stderr(&json_off));
    assert!(
        timing_lines(&json_off).is_empty(),
        "unexpected timing lines on --json when unset:\n{}",
        stderr(&json_off)
    );

    let json_on = gaps_env(&root, &["--json"], &[("XTASK_GAPS_TIMING", "1")]);
    assert_eq!(json_on.status.code(), Some(0), "{}", stderr(&json_on));
    assert_eq!(json_on.stdout, json_off.stdout);

    for output in [&plain_on, &json_on] {
        let lines = timing_lines(output);
        assert_phase_line(&lines, "github");
        assert_phase_line(&lines, "place_wait");
        assert_phase_line(&lines, "activity_lock_wait");
        let tests_line = assert_phase_line(&lines, "tests");
        let summary = tests_line
            .split_once(" (")
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("expected test summary in {tests_line:?}"));
        let parts: Vec<&str> = summary.split(", ").collect();
        assert_eq!(parts.len(), 3, "unexpected test summary in {tests_line:?}");
        let packages: usize = parts[0]
            .strip_prefix("packages ")
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("expected package count in {tests_line:?}"));
        let programs: usize = parts[1]
            .strip_prefix("programs ")
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("expected program count in {tests_line:?}"));
        assert!(
            packages >= 1,
            "expected at least 1 package in {tests_line:?}"
        );
        assert!(
            programs >= 1,
            "expected at least 1 program in {tests_line:?}"
        );
        let program_sum = parts[2]
            .strip_prefix("program_sum ")
            .unwrap_or_else(|| panic!("expected program_sum in {tests_line:?}"));
        assert_seconds(program_sum, &tests_line);
        let package_line = lines
            .iter()
            .find(|line| line.starts_with("gaps timing: test_package demo "))
            .unwrap_or_else(|| panic!("missing demo test_package line in {lines:#?}"));
        let package_seconds = package_line["gaps timing: test_package demo ".len()..]
            .split_whitespace()
            .next()
            .unwrap_or("");
        assert_seconds(package_seconds, package_line);
        let program_line = lines
            .iter()
            .find(|line| line.starts_with("gaps timing: test_program demo "))
            .unwrap_or_else(|| panic!("missing demo test_program line in {lines:#?}"));
        let program_seconds = program_line.split_whitespace().last().unwrap_or("");
        assert_seconds(program_seconds, program_line);
        assert_phase_line(&lines, "scoring");
        assert_phase_line(&lines, "journey");
        assert_phase_line(&lines, "journey_setup");
        assert_phase_line(&lines, "journey_step 1 pass");
        assert_phase_line(&lines, "journey_step 2 fail");
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("gaps timing: journey_step 3 ")),
            "skipped step 3 should not have a timing line: {lines:#?}"
        );
        assert_phase_line(&lines, "ledger");
        assert_phase_line(&lines, "total");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn phase_timing_reports_github_lookup_when_paid_steps_exist() {
    let root = repository("timing-paid", &[("harness/journey.toml", PAID)]);
    let details = "### 1. Paid\n\nSteps:\n\n- [x] Step 1: first\n- [x] Step 2: second\n";

    let off = gaps_with_details(&root, details);
    assert_eq!(off.status.code(), Some(0), "{}", stderr(&off));
    assert!(timing_lines(&off).is_empty(), "{}", stderr(&off));

    let on = gaps_with_details_env(&root, details, &[("XTASK_GAPS_TIMING", "1")]);
    assert_eq!(on.status.code(), Some(0), "{}", stderr(&on));
    assert_eq!(on.stdout, off.stdout);

    let lines = timing_lines(&on);
    assert_phase_line(&lines, "github");
    assert_phase_line(&lines, "place_wait");
    assert_phase_line(&lines, "activity_lock_wait");
    assert_phase_line(&lines, "tests");
    assert_phase_line(&lines, "scoring");
    assert_phase_line(&lines, "journey");
    assert_phase_line(&lines, "journey_setup");
    assert_phase_line(&lines, "journey_step 3 fail");
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("gaps timing: journey_step 1 ")
                || line.starts_with("gaps timing: journey_step 2 ")),
        "skipped paid steps should not have timing lines: {lines:#?}"
    );
    assert_phase_line(&lines, "ledger");
    assert_phase_line(&lines, "total");
}

#[cfg(target_os = "linux")]
#[test]
fn phase_timing_preserves_exit_code_and_findings_on_broken_quote() {
    let root = repository(
        "timing-broken-quote",
        &[(
            "crates/demo/src/lib.rs",
            "// spec(A): Nope.\n#[test]\nfn nope() {}\n",
        )],
    );
    let off = gaps(&root, &[]);
    assert_eq!(off.status.code(), Some(1), "{}", stderr(&off));
    assert!(timing_lines(&off).is_empty(), "{}", stderr(&off));

    let on = gaps_env(&root, &[], &[("XTASK_GAPS_TIMING", "1")]);
    assert_eq!(on.status.code(), Some(1), "{}", stderr(&on));
    assert_eq!(on.stdout, off.stdout);
    assert!(stderr(&on).contains("spec: "), "{}", stderr(&on));
    let lines = timing_lines(&on);
    assert_phase_line(&lines, "scoring");
    assert_phase_line(&lines, "total");
}
