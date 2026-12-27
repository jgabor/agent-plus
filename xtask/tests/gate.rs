//! Runs the real `xtask` binary against throwaway workspaces.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const AT_ONCE_ENV: &str = "XTASK_PACKAGES_AT_ONCE";
const GOOD: &str = "pub fn answer() -> u32 {\n    42\n}\n";

/// A workspace with one crate, whose `lib.rs` holds `source`.
fn workspace(name: &str, source: &str) -> PathBuf {
    packages(name, &[("demo", source)])
}

/// A workspace of crates, each a name and the `lib.rs` it holds.
fn packages(name: &str, crates: &[(&str, &str)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("SPEC.md"), "# A\n").unwrap();
    common::crates(&root, crates);
    root
}

fn xtask(dir: &Path, args: &[&str]) -> Output {
    xtask_with(dir, args, &[])
}

/// Runs `xtask` with the variables of `env` set.
fn xtask_with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .current_dir(dir)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[]))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove(AT_ONCE_ENV)
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn clean_workspace_passes() {
    let root = workspace("clean", GOOD);
    common::write(&root, "README.md", "# Readme\n\nSee [the spec](SPEC.md).\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    for line in [
        "pass docs",
        "pass macos-tests",
        "pass shell",
        "pass format",
        "pass lint",
        "pass lint-macos",
        "pass lint-arm64",
        "pass tests",
        "gate: pass",
    ] {
        assert!(out.contains(line), "missing {line:?} in {out:?}");
    }
}

/// An em dash, which AGENTS.md rules out of the documents.
const DASH: char = '\u{2014}';

/// A line of `columns` columns: `start`, then a word repeated to fill it.
fn long(start: &str, columns: usize) -> String {
    let mut line = start.to_string();
    while line.len() < columns {
        line.push_str(" word");
    }
    line.truncate(columns);
    line
}

/// Each document that the `docs` check reads breaks one of its rules or
/// more, on lines beside those that keep them. A line of code, a table row,
/// and a link or URL alone on its line can't be broken, so they pass however
/// long they are, and so do links in code and to what the repository has. A
/// path that git ignores, or one outside the repository, isn't on GitHub.
#[test]
fn the_gate_fails_each_break_of_the_documents_rules() {
    let root = workspace("docs", GOOD);
    let wide = long("Prose", 81);
    let agents = [
        "# Agents",
        "",
        "## Kept heading",
        "",
        "## Kept heading",
        "",
        &wide,
        &format!("A dash {DASH} which AGENTS.md rules out."),
        "See [a file](gone.md), [an anchor](#nowhere), and [one](HARNESS.md#gone).",
        "See [the first](#kept-heading), [the second](#kept-heading-1), and [the",
        "other](HARNESS.md#other-heading), [a directory](harness/tasks/), [a",
        "brief](harness/tasks/brief.md#brief), and [a site](https://example.com/x).",
        "See [a note](notes/x.md), which git ignores, and [the parent](../).",
        "Code isn't read, as in `[a file](gone.md)` and ``[an anchor](#nowhere)``.",
        "",
        "```text",
        &long("[A fenced line](gone.md)", 90),
        "```",
        "",
        &long("    An indented line", 90),
        "",
        &long("| A table row |", 90),
        "|---|",
        "",
        &long("https://example.com/", 90).replace(' ', "/"),
        &format!(
            "- **[A link in a list]({})**",
            long("https://example.com/", 90).replace(' ', "/")
        ),
        &long("- A list item", 80),
        "",
    ]
    .join("\n");
    let brief = [
        "# Brief",
        "",
        "See [the rules](../../AGENTS.md#kept-heading), and [a file](../AGENTS.md).",
        "From [the root](/AGENTS.md#kept-heading), and [the root itself](/).",
        "",
    ]
    .join("\n");
    let documents = [
        ("SPEC.md", format!("# A\n\nOne {DASH} two.\n")),
        ("README.md", format!("# Readme\n\n{}\n", long("Prose", 85))),
        (
            "HARNESS.md",
            "# Harness\n\n## Other heading\n\nKept.\n".into(),
        ),
        ("AGENTS.md", agents),
        ("harness/tasks/brief.md", brief),
    ];
    for (file, text) in &documents {
        common::write(&root, file, text);
    }
    common::write(&root, ".gitignore", "notes/\n");
    common::write(&root, "notes/x.md", "# Note\n");
    formatted_repository(&root);
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("fail docs\n"), "{out:?}");
    let findings: Vec<&str> = err
        .lines()
        .filter_map(|line| line.strip_prefix("docs: "))
        .collect();
    assert_eq!(
        findings,
        [
            "SPEC.md:3: an em dash",
            "README.md:3: a line of 85 columns, over 80",
            "AGENTS.md:7: a line of 81 columns, over 80",
            "AGENTS.md:8: an em dash",
            "AGENTS.md:9: a link to `gone.md`, which isn't in the repository",
            "AGENTS.md:9: a link to `#nowhere`, which no heading in AGENTS.md makes",
            "AGENTS.md:9: a link to `HARNESS.md#gone`, which no heading in HARNESS.md makes",
            "AGENTS.md:13: a link to `notes/x.md`, which isn't in the repository",
            "AGENTS.md:13: a link to `../`, which isn't in the repository",
            "harness/tasks/brief.md:3: a link to `../AGENTS.md`, which isn't in the repository",
        ],
        "{err}"
    );
}

#[test]
fn a_tracked_shell_script_with_a_finding_fails_the_gate_and_passes_once_fixed() {
    let root = workspace("shell", GOOD);
    formatted_repository(&root);
    common::write(&root, ".shellcheckrc", "disable=SC2086\n");
    common::write(&root, "scripts/check.sh", "#!/bin/sh\necho $1\n");
    common::write(&root, "scripts/untracked.sh", "#!/bin/sh\necho $1\n");
    let added = Command::new("git")
        .args(["add", "scripts/check.sh"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(added.status.success(), "{}", stderr(&added));

    let output = xtask_with(&root, &["gate"], &[("SHELLCHECK_OPTS", "-e SC2086")]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("fail shell\n"), "{out:?}");
    assert!(out.contains("gate: fail\n"), "{out:?}");
    assert!(!out.contains("SC2086"), "{out:?}");
    assert!(
        err.contains("scripts/check.sh") && err.contains("SC2086"),
        "{err}"
    );
    assert!(!err.contains("scripts/untracked.sh"), "{err}");

    common::write(&root, "scripts/check.sh", "#!/bin/sh\necho \"$1\"\n");
    let output = xtask_with(&root, &["gate"], &[("SHELLCHECK_OPTS", "--bogus")]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(out.contains("pass shell\n"), "{out:?}");
    assert!(out.contains("gate: pass\n"), "{out:?}");
}

#[test]
fn bad_formatting_fails() {
    let root = workspace("format", "pub fn  answer( ) -> u32 { 42 }\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("fail format"), "{out:?}");
    assert!(out.contains("gate: fail"), "{out:?}");
}

#[test]
fn unformatted_rust_fixture_fails_format_unless_opted_out() {
    let root = workspace("fixture-format", GOOD);
    // Uses a Rust 2024 `let`-chain so `format` must pass `--edition 2024`.
    let edition_2024 = "pub fn answer(x: Option<u32>) -> u32 {\n    if let Some(n) = x\n        && n > 0\n    {\n        n\n    } else {\n        42\n    }\n}\n";
    common::write(
        &root,
        "xtask/tests/fixtures/unformatted/bad.rs",
        "pub fn  bad( ) -> u32 { 1 }\n",
    );
    common::write(
        &root,
        "xtask/tests/fixtures/unformatted/nested/also_bad.rs",
        "pub fn  also_bad( ) -> u32 { 2 }\n",
    );
    common::write(&root, "xtask/tests/fixtures/note.txt", "not rust\n");
    common::write(&root, "xtask/tests/fixtures/gate/good.rs", edition_2024);
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(out.contains("pass format\n"), "{out:?}");

    common::write(
        &root,
        "xtask/tests/fixtures/gate/bad.rs",
        "pub fn  bad( ) -> u32 { 1 }\n",
    );
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("fail format\n"), "{out:?}");
    assert!(out.contains("gate: fail\n"), "{out:?}");
    assert!(err.contains("xtask/tests/fixtures/gate/bad.rs"), "{err}");
    assert!(!out.contains("Diff in"), "{out:?}");
}

#[test]
fn a_lint_warning_fails() {
    let root = workspace("lint", "pub fn answer() {\n    let unused = 42;\n}\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).contains("fail lint"));
}

/// Only a host that isn't macOS passes the first lint.
#[test]
#[cfg(target_os = "linux")]
fn a_lint_warning_that_only_macos_builds_fails() {
    let source = "#[cfg(target_os = \"macos\")]\npub fn answer() {\n    let unused = 42;\n}\n";
    let root = workspace("lint-macos", source);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("pass lint\n"), "{out:?}");
    assert!(out.contains("fail lint-macos"), "{out:?}");
}

/// Only a host that isn't arm64 Linux passes the first lint.
#[test]
#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn a_lint_warning_that_only_arm64_linux_builds_fails() {
    let source = "#[cfg(all(target_os = \"linux\", target_arch = \"aarch64\"))]\npub fn answer() {\n    let unused = 42;\n}\n";
    let root = workspace("lint-arm64", source);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("pass lint\n"), "{out:?}");
    assert!(out.contains("pass lint-macos"), "{out:?}");
    assert!(out.contains("fail lint-arm64"), "{out:?}");
}

/// The config that clippy reads for each package of `repository`, which is
/// the nearest `.clippy.toml` or `clippy.toml` above its manifest. A package
/// is a manifest with a `[package]` that git tracks, or would.
fn clippy_configs(repository: &Path) -> BTreeSet<PathBuf> {
    let listed = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(repository)
        .output()
        .unwrap();
    assert!(listed.status.success(), "{}", stderr(&listed));
    let packages: Vec<PathBuf> = (String::from_utf8(listed.stdout).unwrap())
        .split_terminator('\0')
        .map(|path| repository.join(path))
        .filter(|path| path.file_name().is_some_and(|name| name == "Cargo.toml"))
        .filter(|manifest| fs::read_to_string(manifest).is_ok_and(|m| m.contains("[package]")))
        .map(|manifest| manifest.parent().unwrap().to_path_buf())
        .collect();
    assert!(!packages.is_empty());
    let nearest = |package: &PathBuf| {
        (package.ancestors())
            .take_while(|dir| dir.starts_with(repository))
            .flat_map(|dir| [".clippy.toml", "clippy.toml"].map(|name| dir.join(name)))
            .find(|config| config.is_file())
            .unwrap_or_else(|| panic!("{package:?} reads no clippy.toml"))
    };
    packages.iter().map(nearest).collect()
}

/// A test that waits for a set time fails the lint under the config each
/// package reads, which says to wait for the condition, as
/// HARNESS.md#check-tiers says.
#[test]
fn a_test_that_waits_for_a_set_time_fails_the_lint() {
    let waits =
        "#[test]\nfn waits() {\n    std::thread::sleep(std::time::Duration::from_millis(1));\n}\n";
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for (index, config) in clippy_configs(repository).iter().enumerate() {
        let root = workspace(&format!("sleeps-{index}"), GOOD);
        fs::copy(config, root.join("clippy.toml")).unwrap();
        common::write(&root, "demo/tests/waits.rs", waits);
        let output = xtask(&root, &["gate"]);
        let (out, err) = (stdout(&output), stderr(&output));
        assert_eq!(output.status.code(), Some(1), "{config:?}: {err}");
        assert!(out.contains("fail lint\n"), "{config:?}: {out}");
        assert!(
            err.contains("use of a disallowed method `std::thread::sleep`"),
            "{config:?}: {err}"
        );
        assert!(
            err.contains("`wait_until`") && err.contains("HARNESS.md#check-tiers"),
            "{config:?}: {err}"
        );
    }
}

#[test]
fn a_failing_test_fails() {
    let source = "#[test]\nfn planted() {\n    panic!(\"planted\");\n}\n";
    let root = workspace("tests", source);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).contains("fail tests"));
}

/// Starts a line on stderr, and ends it only after the other package wrote a
/// whole line of its own.
const STARTS: &str = include_str!("fixtures/gate/starts.rs");

const BETWEEN: &str = include_str!("fixtures/gate/between.rs");

#[test]
fn packages_run_side_by_side_and_keep_their_lines_whole() {
    let starts = format!("{}\n{STARTS}", common::MEET);
    let between = format!("{}\n{BETWEEN}", common::MEET);
    let root = packages("side-by-side", &[("a", &starts), ("b", &between)]);
    for fifo in ["half", "whole"] {
        common::fifo(&root.join(fifo));
    }
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    let lines: Vec<&str> = err.lines().collect();
    assert!(lines.contains(&"first half, second half"), "{err}");
    assert!(lines.contains(&"a whole line"), "{err}");
}

/// Two test programs of one package run side by side, so each meets the
/// other. One after another, the first would wait for the second until its
/// meeting timed out.
#[test]
fn one_packages_test_programs_run_side_by_side() {
    let root = packages("programs-side-by-side", &[("a", "pub fn f() {}\n")]);
    for (program, test) in [("starts", STARTS), ("between", BETWEEN)] {
        let source = format!("{}\n{test}", common::MEET);
        common::write(&root, &format!("a/tests/{program}.rs"), &source);
    }
    for fifo in ["half", "whole"] {
        common::fifo(&root.join(fifo));
    }
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    let lines: Vec<&str> = err.lines().collect();
    assert!(lines.contains(&"first half, second half"), "{err}");
    assert!(lines.contains(&"a whole line"), "{err}");
}

const FAILS: &str = "#[test]\nfn fails() {\n    panic!(\"planted\");\n}\n";

/// A package whose tests don't build fails the run, and the others' tests
/// still run.
#[test]
fn a_package_that_does_not_build_fails_the_run_and_the_others_run() {
    let root = packages("one-breaks", &[("a", "fn broken("), ("b", FINISHES)]);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).contains("fail tests"));
    assert!(root.join("finished").exists(), "{}", stderr(&output));
}

const FINISHES: &str = include_str!("fixtures/gate/finishes.rs");

/// One package at a time, so that the second waits for the first to fail.
#[test]
fn a_failing_package_fails_the_run_and_the_others_finish() {
    let root = packages("one-fails", &[("a", FAILS), ("b", FINISHES)]);
    let output = xtask_with(&root, &["gate"], &[(AT_ONCE_ENV, "1")]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).contains("fail tests"));
    assert!(root.join("finished").exists(), "{}", stderr(&output));
}

/// Writes its environment to `environment` in the target directory.
const SEES: &str = include_str!("fixtures/gate/sees.rs");

/// Runs the gate, which exits with `code`, for a caller with a home and XDG
/// directories of its own. The test that wrote its environment last had a
/// home in the target directory, and the caller's homes for cargo and rustup,
/// which find their toolchain there. Gives the gate's stdout.
fn assert_gate_gives_a_scratch_home(root: &Path, code: i32) -> String {
    let rustup = common::rustup_home();
    let mut env = common::caller(&root.join("caller"));
    env.push(("RUSTUP_HOME", rustup.display().to_string()));
    let env: Vec<(&str, &str)> = env.iter().map(|(name, value)| (*name, &**value)).collect();
    let output = xtask_with(root, &["gate"], &env);
    assert_eq!(output.status.code(), Some(code), "{}", stderr(&output));
    let target = root.join("target");
    let seen = fs::read_to_string(target.join("environment")).unwrap();
    common::assert_scratch_home(&seen, &target, &common::cargo_home(), &rustup);
    stdout(&output)
}

#[test]
fn the_tests_run_with_a_scratch_home() {
    let root = packages("scratch-home", &[("a", SEES)]);
    assert_gate_gives_a_scratch_home(&root, 0);
}

/// The pin is stale, so the gate stops before the rest of the tests, which
/// would write their environment over the pin check's.
#[test]
fn the_pin_check_runs_with_a_scratch_home() {
    let root = pin_workspace("pin-scratch-home", "old\n", "new\n");
    let out = assert_gate_gives_a_scratch_home(&root, 1);
    assert!(out.contains("fail pins\n"), "{out:?}");
    assert!(!out.contains(" tests\n"), "{out:?}");
}

/// Tests that take about 0, 4, and 7 seconds. In name order, `c` starts as
/// the first of `a` and `b` ends, so with two threads it starts with the
/// other running. As `a` ends, it holds the gate's xtask still for 0.6
/// seconds, so that the xtask reads a's line late, as a busy machine can. It
/// waits until the xtask has stopped, so that the xtask can't read the line
/// first.
const TIMED: &str = include_str!("fixtures/gate/timed.rs");

/// Runs the gate on `TIMED`, `threads` tests at once, and gives the seconds of
/// the longest test and of all three, from the line that names the slowest
/// program, which has no doc tests to be slower. A line that the xtask reads
/// late makes the tests that start with it look shorter, so each bound below
/// holds while no line is read more than 1.5 seconds late. With two threads,
/// a test timed from the line before its own would give `b` under 4 seconds
/// and `c` 3, so none would take 5, and all three would take 7.
fn times_of_tests(name: &str, threads: &str) -> (f64, f64) {
    let root = workspace(name, TIMED);
    let manifest = root.join("demo/Cargo.toml");
    let lib = fs::read_to_string(&manifest).unwrap() + "\n[lib]\ndoctest = false\n";
    fs::write(&manifest, lib).unwrap();
    let output = xtask_with(&root, &["gate"], &[("RUST_TEST_THREADS", threads)]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    let line = err
        .lines()
        .find_map(|line| line.strip_prefix("tests: demo unittests src/lib.rs took "))
        .unwrap_or_else(|| panic!("no line names the slowest program in {err}"));
    let (_, rest) = line
        .split_once(" s: 3 tests, the longest ")
        .unwrap_or_else(|| panic!("{line}"));
    let (longest, rest) = rest.split_once(" s (").unwrap_or_else(|| panic!("{line}"));
    let (_, rest) = rest.split_once("), ").unwrap_or_else(|| panic!("{line}"));
    let all = rest
        .strip_suffix(" s in all")
        .unwrap_or_else(|| panic!("{line}"));
    (longest.parse().unwrap(), all.parse().unwrap())
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_times_each_test_on_one_thread() {
    let (longest, all) = times_of_tests("timed-one", "1");
    assert!(longest >= 5.0, "{longest}");
    assert!(all >= 8.0, "{all}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_times_each_test_on_several_threads() {
    let (longest, all) = times_of_tests("timed-several", "2");
    assert!(longest >= 5.0, "{longest}");
    assert!(all >= 8.0, "{all}");
}

#[test]
fn every_check_runs_after_a_failure() {
    let root = workspace("all", "pub fn  answer( ) -> u32 { 42 }\n");
    let out = stdout(&xtask(&root, &["gate"]));
    assert!(out.contains("fail format"), "{out:?}");
    assert!(out.contains("pass lint\n"), "{out:?}");
    assert!(out.contains("pass lint-macos"), "{out:?}");
    assert!(out.contains("pass lint-arm64"), "{out:?}");
    assert!(out.contains("pass tests"), "{out:?}");
}

/// A test that quotes no sentence in the spec, and leaves a marker when it
/// runs.
const STALE: &str = include_str!("fixtures/gate/stale.rs");

#[test]
fn a_stale_quote_fails_the_gate_before_the_tests() {
    let root = workspace("stale-quote", STALE);
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(err.contains("demo/src/lib.rs:1"), "{err}");
    assert!(out.contains("pass lint\n"), "{out:?}");
    assert!(out.contains("fail spec\n"), "{out:?}");
    assert!(out.ends_with("gate: fail\n"), "{out:?}");
    assert!(!out.contains(" tests\n"), "{out:?}");
    assert!(!root.join("finished").exists(), "{err}");
}

/// The check that the gate runs first, by its name, as it runs the one that
/// says the compositor's layer holds the compositor built here. It holds
/// while the workspace's `sources` match its `pin`. Each time it runs, it adds
/// a line to `ran`, and writes its environment as `SEES` does.
const PIN_CHECK: &str = include_str!("fixtures/gate/pin_check.rs");

/// A repository whose `erofs` package has the pin check, and beside it in
/// its program a test that marks that it finished, as a test in the `demo`
/// package does. Its `pin` and `sources` hold what they're given.
fn pin_workspace(name: &str, pin: &str, sources: &str) -> PathBuf {
    let root = packages(name, &[("erofs", GOOD), ("demo", FINISHES)]);
    let program = format!("{PIN_CHECK}\n{SEES}\n{FINISHES}");
    common::write(&root, "erofs/tests/round_trip.rs", &program);
    fs::write(root.join("pin"), pin).unwrap();
    fs::write(root.join("sources"), sources).unwrap();
    formatted_repository(&root);
    root
}

#[test]
fn a_stale_pin_fails_the_gate_before_any_other_test_starts() {
    let root = pin_workspace("stale-pin", "old\n", "new\n");
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("pass lint\n"), "{out:?}");
    assert!(out.contains("fail pins\n"), "{out:?}");
    assert!(out.ends_with("gate: fail\n"), "{out:?}");
    assert!(!out.contains(" tests\n"), "{out:?}");
    assert_eq!(fs::read_to_string(root.join("ran")).unwrap(), "ran\n");
    assert!(!root.join("finished").exists(), "{err}");
}

/// The rest of the tests run the pin check again, so they alone would still
/// fail a stale pin.
#[test]
fn a_pin_that_holds_goes_on_to_the_tests_which_check_it_again() {
    let root = pin_workspace("fresh-pin", "same\n", "same\n");
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{err}");
    let pins = out.find("pass pins\n").unwrap_or_else(|| panic!("{out:?}"));
    let tests = out
        .find("pass tests\n")
        .unwrap_or_else(|| panic!("{out:?}"));
    assert!(pins < tests, "{out:?}");
    assert_eq!(fs::read_to_string(root.join("ran")).unwrap(), "ran\nran\n");
    assert!(root.join("finished").exists(), "{err}");
}

#[test]
fn check_output_stays_off_stdout() {
    let root = workspace("streams", GOOD);
    let out = stdout(&xtask(&root, &["gate"]));
    assert!(!out.contains("test result"), "{out:?}");
    assert!(!out.contains("Compiling"), "{out:?}");
}

#[test]
fn unknown_command_exits_2_and_names_the_choices() {
    let root = workspace("usage", GOOD);
    let output = xtask(&root, &["gaet"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("gate"), "{}", stderr(&output));
    assert!(stdout(&output).is_empty());
}

#[test]
fn no_command_exits_2() {
    let root = workspace("nothing", GOOD);
    assert_eq!(xtask(&root, &[]).status.code(), Some(2));
}

#[test]
fn stray_argument_exits_2() {
    let root = workspace("stray", GOOD);
    assert_eq!(xtask(&root, &["gate", "extra"]).status.code(), Some(2));
}

#[test]
fn help_exits_0_on_stdout() {
    let root = workspace("help", GOOD);
    let output = xtask(&root, &["--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(stdout(&output).contains("gate"));
}

#[test]
fn missing_formatter_is_an_environment_error() {
    let root = workspace("norustfmt", GOOD);
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gate")
        .current_dir(&root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[]))
        .env("RUSTFMT", "/nonexistent/rustfmt")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("rustfmt"), "{}", stderr(&output));
}

/// A `rustc` in `dir` whose sysroot holds every target of the caller's but
/// `missing`. It is the compiler the gate asks about a target.
/// `clippy-driver` still finds the caller's, because a compiler finds its
/// sysroot from where its library is, and that library is 160 MB to copy.
fn rustc_without(missing: &str, dir: &Path) {
    let rustc = common::toolchain().join("rustc");
    let output = Command::new(&rustc)
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let sysroot = String::from_utf8(output.stdout).unwrap();
    let real = Path::new(sysroot.trim()).join("lib/rustlib");
    let rustlib = dir.join("sysroot/lib/rustlib");
    fs::create_dir_all(&rustlib).unwrap();
    for entry in fs::read_dir(&real).unwrap() {
        let name = entry.unwrap().file_name();
        if name != missing {
            std::os::unix::fs::symlink(real.join(&name), rustlib.join(&name)).unwrap();
        }
    }
    let script = format!(
        "#!/bin/sh\nexec '{}' --sysroot '{}' \"$@\"\n",
        rustc.display(),
        dir.join("sysroot").display()
    );
    common::write_tool(&dir.join("rustc"), &script);
}

#[test]
fn missing_macos_target_is_an_environment_error() {
    assert_a_missing_target_is_an_environment_error("aarch64-apple-darwin", "nomacos");
}

#[test]
fn missing_arm64_linux_target_is_an_environment_error() {
    // In two parts, so that `macos-tests` doesn't read it as a build for musl.
    let target = ["aarch64-unknown-", "linux-musl"].concat();
    assert_a_missing_target_is_an_environment_error(&target, "noarm64");
}

#[track_caller]
fn assert_a_missing_target_is_an_environment_error(target: &str, name: &str) {
    let root = workspace(name, GOOD);
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-bin"));
    if bin.exists() {
        fs::remove_dir_all(&bin).unwrap();
    }
    rustc_without(target, &bin);
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gate")
        .current_dir(&root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[&bin]))
        .env_remove("RUSTC")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains(&format!("rustup target add {target}")),
        "{stderr}"
    );
}

#[test]
fn a_compiler_that_fails_is_an_environment_error() {
    let root = workspace("badrustc", GOOD);
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("badrustc-bin");
    fs::create_dir_all(&bin).unwrap();
    let rustc = bin.join("broken-rustc");
    common::write_tool(&rustc, "#!/bin/sh\necho planted >&2\nexit 1\n");
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gate")
        .current_dir(&root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[]))
        .env("RUSTC", &rustc)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("broken-rustc` can't run: planted"),
        "{stderr}"
    );
}

#[test]
fn a_git_older_than_a_test_needs_fails_before_any_check() {
    let lib = format!("//! Needs git 2.40.0 or later.\n\n{GOOD}");
    let root = workspace("oldgit", &lib);
    let tests = root.join("demo/tests");
    fs::create_dir_all(&tests).unwrap();
    fs::write(
        tests.join("oracle.rs"),
        "//! Needs git 2.52.0 or later.\n\n#[test]\nfn agrees() {}\n",
    )
    .unwrap();
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("oldgit-bin");
    fs::create_dir_all(&bin).unwrap();
    common::write_tool(&bin.join("git"), "#!/bin/sh\necho git version 2.43.0\n");
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gate")
        .current_dir(&root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[&bin]))
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("git version 2.43.0")
            && stderr.contains("demo/tests/oracle.rs")
            && stderr.contains("git 2.52.0 or later"),
        "{stderr}"
    );
}

#[test]
fn missing_cargo_is_an_environment_error() {
    let root = workspace("nocargo", GOOD);
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gate")
        .current_dir(&root)
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("cargo"), "{}", stderr(&output));
}

/// Runs the gate on a workspace of its own, with only the toolchain and the
/// tools the checks need on `PATH`, where `tool` is missing, or is the script
/// `broken` if there is one.
fn gate_without(tool: &str, broken: Option<&str>) -> Output {
    let name = format!("no{tool}-{}", broken.is_some());
    let root = workspace(&name, GOOD);
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-bin"));
    if bin.exists() {
        fs::remove_dir_all(&bin).unwrap();
    }
    fs::create_dir_all(&bin).unwrap();
    for (other, _) in TOOLS.iter().filter(|(other, _)| *other != tool) {
        common::write_tool(&bin.join(other), "#!/bin/sh\n");
    }
    if let Some(script) = broken {
        common::write_tool(&bin.join(tool), script);
    }
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("gate")
        .current_dir(&root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", env::join_paths([bin, common::toolchain()]).unwrap())
        .env_remove("RUSTC")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap()
}

/// The programs beside the toolchain and git that the gate's checks run, each
/// with the package it comes in.
const TOOLS: [(&str, &str); 5] = [
    ("shellcheck", "shellcheck"),
    ("dav1d", "dav1d"),
    ("ffmpeg", "ffmpeg"),
    ("ffprobe", "ffmpeg"),
    ("mkvinfo", "mkvtoolnix"),
];

#[test]
fn a_missing_tool_is_an_environment_error_that_names_it() {
    common::each(&TOOLS, |(tool, package)| {
        let output = gate_without(tool, None);
        assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
        assert!(stdout(&output).is_empty(), "{}", stdout(&output));
        let stderr = stderr(&output);
        assert!(
            stderr.contains(&format!("couldn't run `{tool}`"))
                && stderr.contains(&format!("Install `{package}`")),
            "{stderr}"
        );
    });
}

#[test]
fn a_tool_that_cant_run_is_an_environment_error_that_names_it() {
    common::each(&TOOLS, |(tool, _)| {
        let output = gate_without(tool, Some("#!/bin/sh\necho planted >&2\nexit 1\n"));
        assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
        assert!(stdout(&output).is_empty(), "{}", stdout(&output));
        let stderr = stderr(&output);
        assert!(
            stderr.contains(&format!("`{tool}` can't run: planted")),
            "{stderr}"
        );
    });
}

#[test]
fn a_missing_strace_that_a_test_runs_fails_before_any_check() {
    let root = workspace("nostrace", GOOD);
    let tests = root.join("demo/tests");
    fs::create_dir_all(&tests).unwrap();
    fs::write(
        tests.join("traced.rs"),
        "#[test]\nfn traces() {\n    let status = std::process::Command::new(\"strace\").status();\n    assert!(status.unwrap().success());\n}\n",
    )
    .unwrap();
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("nostrace-bin");
    if bin.exists() {
        fs::remove_dir_all(&bin).unwrap();
    }
    fs::create_dir_all(&bin).unwrap();
    common::write_tool(&bin.join("shellcheck"), "#!/bin/sh\n");
    let path = env::join_paths([&bin, &common::toolchain()]).unwrap();
    let output = xtask_with(&root, &["gate"], &[("PATH", path.to_str().unwrap())]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let missing = stderr(&output);
    assert!(
        missing.contains("demo/tests/traced.rs") && missing.contains("Install `strace`"),
        "{missing}"
    );

    common::write_tool(&bin.join("strace"), "#!/bin/sh\n");
    let path = common::path(&[&bin]);
    let output = xtask_with(&root, &["gate"], &[("PATH", path.to_str().unwrap())]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).ends_with("gate: pass\n"),
        "{}",
        stdout(&output)
    );
}

/// Allocates and touches 2 GiB, then stops, so that without a limit the test
/// passes instead of taking the machine with it.
const RUNAWAY: &str = include_str!("fixtures/gate/runaway.rs");

#[cfg(target_os = "linux")]
#[test]
fn a_test_over_the_memory_limit_is_killed_and_the_gate_fails() {
    let root = workspace("runaway", RUNAWAY);
    let output = xtask_with(&root, &["gate"], &[("XTASK_MEMORY_MAX", "512M")]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("SIGKILL"), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("fail tests"),
        "{}",
        stdout(&output)
    );
}

const KERNEL_DIGEST: &str = "a0c936696eb7d5ee3192bf53b9d281cecbb40ca9db520de72cb95817ad92ac72";

/// A repository whose pin names the digest of `kernel\n`, and whose test runs
/// `body` with `tree`, the path of the kernel that t1 fetches.
fn kernel_workspace(name: &str, body: &str) -> PathBuf {
    guest_workspace(name, "guest/kernel", KERNEL_DIGEST, "vmlinux", body)
}

/// A repository whose `<pins>/pin.toml` names `digest`, and whose test runs
/// `body` with `tree`, the path in `target/guest` that t1 fetches into.
fn guest_workspace(name: &str, pins: &str, digest: &str, tree: &str, body: &str) -> PathBuf {
    let source = format!(
        "#[test]\nfn guest() {{\n    let tree = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../target/guest/{tree}\");\n    {body}\n}}\n"
    );
    let root = workspace(name, &source);
    fs::create_dir_all(root.join(pins)).unwrap();
    fs::write(
        root.join(pins).join("pin.toml"),
        format!("version = \"1\"\nurl = \"https://example.com/guest\"\nsha256 = \"{digest}\"\n"),
    )
    .unwrap();
    formatted_repository(&root);
    root
}

/// Formats the workspace at `root`, and makes it a repository with no
/// commits. A long path in a test body would fail the gate's format check.
fn formatted_repository(root: &Path) {
    let output = Command::new("cargo")
        .args(["fmt", "--all"])
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[]))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let output = Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
}

fn kernel_store(root: &Path) -> PathBuf {
    root.join(".git/xtask/kernel/vmlinux")
}

fn store_kernel(root: &Path, content: &str) {
    let store = kernel_store(root);
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    fs::write(store, content).unwrap();
}

#[test]
fn a_tree_without_the_kernel_gets_it_from_the_store() {
    let body = "assert_eq!(std::fs::read_to_string(&tree).unwrap(), \"kernel\\n\");";
    let root = kernel_workspace("kernel-out", body);
    store_kernel(&root, "kernel\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn the_gate_keeps_the_kernel_that_the_tests_fetched() {
    let body = "std::fs::create_dir_all(tree.parent().unwrap()).unwrap();\n    std::fs::write(&tree, \"kernel\\n\").unwrap();";
    let root = kernel_workspace("kernel-in", body);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(kernel_store(&root)).unwrap(), "kernel\n");
}

#[test]
fn only_the_pinned_kernel_moves_between_the_store_and_a_tree() {
    let body = "assert!(!tree.exists());\n    std::fs::create_dir_all(tree.parent().unwrap()).unwrap();\n    std::fs::write(&tree, \"other\\n\").unwrap();";
    let root = kernel_workspace("kernel-wrong", body);
    store_kernel(&root, "wrong\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(kernel_store(&root)).unwrap(), "wrong\n");
}

/// An OS layer that a workspace's pin names: its name, and the digest of its
/// uncompressed copy.
type Layer = (&'static str, &'static str);

/// The `minimal` layer, at the top level of an OS workspace's pin, whose
/// uncompressed copy is `os\n`.
const MINIMAL: Layer = (
    "minimal",
    "6adc3cbcc7923c4ff9cbe6a1dd13e7f4cf99dd072363ce88feca9fdbf55c9f24",
);

/// The `desktop` layer, in a table of a layered workspace's pin, whose
/// uncompressed copy is `desktop\n`.
const DESKTOP: Layer = (
    "desktop",
    "e1eb72e080d8498fb7988921455ab4e66cc25cefd4b1a802446ed9e798e18b8b",
);

/// A repository whose OS pin names the `minimal` layer, and whose test runs
/// `body` with `tree`, the store in `target/guest` that t1 fetches the layer
/// into.
fn os_workspace(name: &str, body: &str) -> PathBuf {
    let (_, digest) = MINIMAL;
    guest_workspace(name, "guest/os", digest, &format!("os-{digest}"), body)
}

/// An OS workspace whose pin names the `desktop` layer too, in a table, as
/// `guest/os/pin.toml` names each layer above `minimal`.
fn layered_workspace(name: &str, body: &str) -> PathBuf {
    let root = os_workspace(name, body);
    let (layer, digest) = DESKTOP;
    let pin = root.join("guest/os/pin.toml");
    let text = fs::read_to_string(&pin).unwrap();
    fs::write(
        pin,
        format!("{text}\n[{layer}]\nversion = \"1\"\nurl = \"https://example.com/{layer}\"\nsha256 = \"{digest}\"\n"),
    )
    .unwrap();
    root
}

/// A test body for a layered workspace, which runs `minimal` with `tree` at
/// the `minimal` layer's store, then `desktop` with `tree` at the `desktop`
/// layer's, beside it.
fn each_layer(minimal: &str, desktop: &str) -> String {
    let (_, digest) = DESKTOP;
    format!("{minimal}\n    let tree = tree.with_file_name(\"os-{digest}\");\n    {desktop}")
}

/// The layer's two files in `tree`, as a test body names them: its frame in
/// `zstd-layers`, and its uncompressed copy in `plain-layers`.
fn os_tree((_, digest): Layer) -> [String; 2] {
    ["zstd-layers", "plain-layers"].map(|directory| format!("tree.join(\"{directory}/{digest}\")"))
}

/// A test body that writes the layer into `tree` as t1 fetches it, with a
/// frame of `frame\n` and an uncompressed copy of `plain\n`.
fn write_os(layer: Layer, plain: &str) -> String {
    let [zstd, uncompressed] = os_tree(layer);
    format!(
        "for directory in [\"zstd-layers\", \"plain-layers\"] {{\n        std::fs::create_dir_all(tree.join(directory)).unwrap();\n    }}\n    std::fs::write({zstd}, \"frame\\n\").unwrap();\n    std::fs::write({uncompressed}, \"{plain}\\n\").unwrap();"
    )
}

/// A test body that checks that `tree` holds the layer, with a frame of
/// `frame\n` and an uncompressed copy of `plain\n`.
fn read_os(layer: Layer, plain: &str) -> String {
    let [zstd, uncompressed] = os_tree(layer);
    format!(
        "assert_eq!(std::fs::read_to_string({zstd}).unwrap(), \"frame\\n\");\n    assert_eq!(std::fs::read_to_string({uncompressed}).unwrap(), \"{plain}\\n\");"
    )
}

/// The layer that the gate keeps in the shared git directory, at `os` for
/// `minimal` and at `os-<name>` for a layer above it: its frame, then its
/// uncompressed copy.
fn os_store(root: &Path, (layer, digest): Layer) -> [PathBuf; 2] {
    let store = match layer {
        "minimal" => root.join(".git/xtask/os"),
        above => root.join(format!(".git/xtask/os-{above}")),
    };
    ["zstd-layers", "plain-layers"].map(|directory| store.join(directory).join(digest))
}

/// Keeps the layer in the store with a frame of `frame\n` and an uncompressed
/// copy of `plain`.
fn store_os(root: &Path, layer: Layer, plain: &str) {
    let [zstd, plain_file] = os_store(root, layer);
    for file in [&zstd, &plain_file] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
    }
    fs::write(zstd, "frame\n").unwrap();
    fs::write(plain_file, plain).unwrap();
}

#[test]
fn a_tree_without_the_os_layer_gets_it_from_the_store() {
    let root = os_workspace("os-out", &read_os(MINIMAL, "os"));
    store_os(&root, MINIMAL, "os\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn the_gate_keeps_the_os_layer_that_the_tests_fetched() {
    let root = os_workspace("os-in", &write_os(MINIMAL, "os"));
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let [zstd, plain] = os_store(&root, MINIMAL);
    assert_eq!(fs::read_to_string(zstd).unwrap(), "frame\n");
    assert_eq!(fs::read_to_string(plain).unwrap(), "os\n");
}

#[test]
fn a_tree_without_the_os_layers_gets_each_from_the_store() {
    let body = each_layer(&read_os(MINIMAL, "os"), &read_os(DESKTOP, "desktop"));
    let root = layered_workspace("layers-out", &body);
    store_os(&root, MINIMAL, "os\n");
    store_os(&root, DESKTOP, "desktop\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn the_gate_keeps_each_os_layer_that_the_tests_fetched() {
    let body = each_layer(&write_os(MINIMAL, "os"), &write_os(DESKTOP, "desktop"));
    let root = layered_workspace("layers-in", &body);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for (layer, plain) in [(MINIMAL, "os\n"), (DESKTOP, "desktop\n")] {
        let [zstd, uncompressed] = os_store(&root, layer);
        assert_eq!(fs::read_to_string(zstd).unwrap(), "frame\n");
        assert_eq!(fs::read_to_string(uncompressed).unwrap(), plain);
    }
}

#[test]
fn only_the_pinned_os_layer_moves_between_the_store_and_a_tree() {
    let body = format!(
        "assert!(!tree.exists());\n    {}",
        write_os(MINIMAL, "other")
    );
    let root = os_workspace("os-wrong", &body);
    store_os(&root, MINIMAL, "wrong\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let [_, plain] = os_store(&root, MINIMAL);
    assert_eq!(fs::read_to_string(plain).unwrap(), "wrong\n");
}

#[test]
fn a_whole_os_layer_replaces_part_of_one_in_the_store() {
    // The store's uncompressed copy matches the pin, but its frame is gone,
    // so the tree doesn't get it, and the layer the tests fetch replaces it.
    let body = format!("assert!(!tree.exists());\n    {}", write_os(MINIMAL, "os"));
    let root = os_workspace("os-part", &body);
    store_os(&root, MINIMAL, "os\n");
    let [zstd, plain] = os_store(&root, MINIMAL);
    fs::remove_file(&zstd).unwrap();
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(zstd).unwrap(), "frame\n");
    assert_eq!(fs::read_to_string(plain).unwrap(), "os\n");
}

/// The digest of `harness\n`, a harness file that `harnesses.lock` pins.
const HARNESS_DIGEST: &str = "c7eacb8ccadb7a650ad4eac69aca2d8bbb57d759d785ee07de32526d7a69c93f";

/// A repository whose `crates/t2/harnesses.lock` pins a file with the digest
/// of `harness\n`, and whose `t2` package has a test that runs `body` with
/// `cached`, the path of that file in the download cache that T2 keeps.
fn harness_workspace(name: &str, body: &str) -> PathBuf {
    let source = format!(
        "#[test]\nfn harness() {{\n    let cached = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../target/tmp/t2-cache/ap/{HARNESS_DIGEST}\");\n    {body}\n}}\n"
    );
    let root = packages(name, &[("demo", GOOD), ("t2", &source)]);
    fs::create_dir_all(root.join("crates/t2")).unwrap();
    fs::write(
        root.join("crates/t2/harnesses.lock"),
        format!("# Pins.\nHARNESS codex 0.1.0 {HARNESS_DIGEST} -\n"),
    )
    .unwrap();
    formatted_repository(&root);
    root
}

fn harness_store(root: &Path) -> PathBuf {
    root.join(".git/xtask/harnesses").join(HARNESS_DIGEST)
}

fn store_harness(root: &Path, content: &str) {
    let store = harness_store(root);
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    fs::write(store, content).unwrap();
}

#[test]
fn a_tree_without_a_pinned_harness_gets_it_from_the_store() {
    let body = "assert_eq!(std::fs::read_to_string(&cached).unwrap(), \"harness\\n\");";
    let root = harness_workspace("harness-out", body);
    store_harness(&root, "harness\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stdout(&output).contains("pass t2"), "{}", stdout(&output));
}

#[test]
fn the_gate_keeps_the_harness_that_t2_downloaded() {
    let body = "std::fs::create_dir_all(cached.parent().unwrap()).unwrap();\n    std::fs::write(&cached, \"harness\\n\").unwrap();";
    let root = harness_workspace("harness-in", body);
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stdout(&output).contains("pass t2"), "{}", stdout(&output));
    assert_eq!(
        fs::read_to_string(harness_store(&root)).unwrap(),
        "harness\n"
    );
}

#[test]
fn only_a_pinned_harness_moves_between_the_store_and_a_tree() {
    let body = "assert!(!cached.exists());\n    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();\n    std::fs::write(&cached, \"other\\n\").unwrap();";
    let root = harness_workspace("harness-wrong", body);
    store_harness(&root, "wrong\n");
    let output = xtask(&root, &["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stdout(&output).contains("pass t2"), "{}", stdout(&output));
    assert_eq!(fs::read_to_string(harness_store(&root)).unwrap(), "wrong\n");
}

#[test]
fn gate_without_t2_and_only_t2_partition_plain_gate_without_overlap() {
    let root = packages(
        "t2-partition",
        &[
            (
                "demo",
                "#[test]\nfn demo_runs() {\n    std::fs::write(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../demo-ran\"), \"ok\").unwrap();\n}\n",
            ),
            (
                "t2",
                "#[test]\nfn t2_runs() {\n    std::fs::write(std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../t2-ran\"), \"ok\").unwrap();\n}\n",
            ),
        ],
    );
    formatted_repository(&root);

    let full = xtask(&root, &["gate"]);
    assert_eq!(full.status.code(), Some(0), "{}", stderr(&full));
    let full_out = stdout(&full);
    let full_passes: Vec<&str> = full_out
        .lines()
        .filter(|line| line.starts_with("pass "))
        .collect();
    assert!(full_passes.contains(&"pass tests"), "{full_passes:?}");
    assert!(full_passes.contains(&"pass t2"), "{full_passes:?}");

    fs::remove_file(root.join("demo-ran")).unwrap();
    fs::remove_file(root.join("t2-ran")).unwrap();

    let without = xtask(&root, &["gate", "--without-t2"]);
    assert_eq!(without.status.code(), Some(0), "{}", stderr(&without));
    let without_out = stdout(&without);
    assert!(without_out.contains("skip t2\n"), "{without_out:?}");
    assert!(without_out.ends_with("gate: pass\n"), "{without_out:?}");
    assert!(root.join("demo-ran").exists());
    assert!(!root.join("t2-ran").exists());

    let only = xtask(&root, &["gate", "--only-t2"]);
    assert_eq!(only.status.code(), Some(0), "{}", stderr(&only));
    let only_out = stdout(&only);
    assert_eq!(only_out, "pass t2\ngate: pass\n");
    assert!(root.join("t2-ran").exists());

    let without_passes: Vec<&str> = without_out
        .lines()
        .filter(|line| line.starts_with("pass "))
        .collect();
    let only_passes: Vec<&str> = only_out
        .lines()
        .filter(|line| line.starts_with("pass "))
        .collect();
    for step in &only_passes {
        assert!(
            !without_passes.contains(step),
            "step {step:?} ran in both --without-t2 and --only-t2"
        );
    }
    let combined: BTreeSet<&str> = without_passes.into_iter().chain(only_passes).collect();
    let expected: BTreeSet<&str> = full_passes.into_iter().collect();
    assert_eq!(combined, expected);

    // Combining mutually exclusive gate flags is a usage error.
    assert_eq!(
        xtask(&root, &["gate", "--without-t2", "--only-t2"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        xtask(&root, &["gate", "--sandbox", "--only-t2"])
            .status
            .code(),
        Some(2)
    );
}

/// The runner gate runs one harness's program in a job of its own, and the
/// rest of T2 in another, so each program runs in exactly one of the two.
#[test]
fn only_t2_with_a_harness_and_without_it_partition_the_t2_programs() {
    let root = packages("t2-harness-partition", &[("t2", "")]);
    let programs = ["src/lib.rs", "tests/alpha.rs", "tests/beta.rs"];
    for program in programs {
        let source = format!(
            "#[test]\nfn runs() {{\n    let ran = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../ran\");\n    std::fs::write(ran.join(\"{}\"), \"\").unwrap();\n}}\n",
            program.replace('/', "-")
        );
        common::write(&root, &format!("t2/{program}"), &source);
    }
    formatted_repository(&root);
    let ran = |args: &[&str]| {
        let directory = root.join("ran");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir(&directory).unwrap();
        let output = xtask(&root, &[&["gate", "--only-t2"], args].concat());
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stdout(&output), "pass t2\ngate: pass\n");
        let mut ran: Vec<String> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        ran.sort();
        ran
    };
    assert_eq!(ran(&[]), ["src-lib.rs", "tests-alpha.rs", "tests-beta.rs"]);
    assert_eq!(ran(&["alpha"]), ["tests-alpha.rs"]);
    assert_eq!(
        ran(&["--without", "alpha"]),
        ["src-lib.rs", "tests-beta.rs"]
    );

    // A name that no program has would otherwise pass with no test run, or
    // leave nothing out.
    for args in [&["gamma"][..], &["--without", "gamma"]] {
        let output = xtask(&root, &[&["gate", "--only-t2"], args].concat());
        assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
        let error = stderr(&output);
        assert!(error.contains("`gamma`"), "{error}");
        assert!(error.contains("alpha and beta"), "{error}");
    }
}

#[test]
fn gate_only_t2_syncs_guest_and_harness_stores_and_reports_t2_failures() {
    let body = "let kernel = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../target/guest/vmlinux\");\n    assert_eq!(std::fs::read_to_string(&kernel).unwrap(), \"kernel\\n\");\n    assert_eq!(std::fs::read_to_string(&cached).unwrap(), \"harness\\n\");";
    let root = harness_workspace("only-t2-stores", body);
    // Give `demo` bad formatting and a failing test to verify `--only-t2` runs
    // neither format/lint nor non-t2 tests.
    common::write(
        &root,
        "demo/src/lib.rs",
        "#[test]\nfn  demo_fails( ) { panic!(\"should not run\"); }\n",
    );
    fs::create_dir_all(root.join("guest/kernel")).unwrap();
    fs::write(
        root.join("guest/kernel/pin.toml"),
        format!(
            "version = \"1\"\nurl = \"https://example.com/kernel\"\nsha256 = \"{KERNEL_DIGEST}\"\n"
        ),
    )
    .unwrap();
    store_kernel(&root, "kernel\n");
    store_harness(&root, "harness\n");

    let output = xtask(&root, &["gate", "--only-t2"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "pass t2\ngate: pass\n");

    // A failing T2 test exits 1 and prints `fail t2` followed by `gate: fail`.
    // The store still gets what the tree holds.
    fs::remove_file(kernel_store(&root)).unwrap();
    fs::remove_file(harness_store(&root)).unwrap();
    common::write(&root, "t2/src/lib.rs", FAILS);
    let output = xtask(&root, &["gate", "--only-t2"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "fail t2\ngate: fail\n");
    assert_eq!(fs::read_to_string(kernel_store(&root)).unwrap(), "kernel\n");
    assert_eq!(
        fs::read_to_string(harness_store(&root)).unwrap(),
        "harness\n"
    );
}

/// Unguarded `/proc/`, `systemd-run`, and musl target triple references in
/// tests of cross-platform packages fail `macos-tests`, while Linux-only
/// packages and tests gated with `#[cfg(target_os = "linux")]` pass.
#[test]
fn unguarded_linux_only_primitives_in_tests_fail_and_linux_cfg_passes() {
    let proc_path = ["/pr", "oc/self/stat"].concat();
    let systemd = ["systemd", "-run"].concat();
    let musl = ["x86_64-unknown-", "linux-musl"].concat();
    let demo_lib = format!(
        "{GOOD}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn runs_systemd() {{\n        let _ = \"{systemd}\";\n    }}\n\n    #[test]\n    fn inner_linux_block_is_allowed() {{\n        #[cfg(target_os = \"linux\")]\n        {{\n            let _ = \"{proc_path}\";\n        }}\n    }}\n}}\n"
    );
    let t1_lib = format!("#[test]\nfn t1_reads_proc() {{\n    let _ = \"{proc_path}\";\n}}\n");
    let root = packages("macos-tests", &[("demo", &demo_lib), ("t1", &t1_lib)]);
    let proc_test = format!("#[test]\nfn reads_proc() {{\n    let _ = \"{proc_path}\";\n}}\n");
    let gated_file = format!(
        "#![cfg(target_os = \"linux\")]\n\n#[test]\nfn file_gated() {{\n    let _ = \"{proc_path}\";\n}}\n"
    );
    let musl_test = format!("#[test]\nfn builds_musl() {{\n    let _ = \"{musl}\";\n}}\n");
    common::write(&root, "demo/tests/proc.rs", &proc_test);
    common::write(&root, "demo/tests/gated.rs", &gated_file);
    common::write(&root, "demo/tests/musl.rs", &musl_test);
    formatted_repository(&root);

    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("fail macos-tests\n"), "{out:?}");
    let findings: Vec<&str> = err
        .lines()
        .filter_map(|line| line.strip_prefix("macos-tests: "))
        .collect();
    assert_eq!(findings.len(), 3, "{err}");
    assert!(
        findings
            .iter()
            .any(|f| f.contains("demo/src/lib.rs:") && f.contains("runs_systemd")),
        "{findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.contains("demo/tests/proc.rs:") && f.contains("reads_proc")),
        "{findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.contains("demo/tests/musl.rs:") && f.contains("builds_musl")),
        "{findings:?}"
    );

    // Gating each Linux-only test with `#[cfg(target_os = "linux")]` makes it pass.
    let gated_lib = demo_lib.replace(
        "    #[test]\n    fn runs_systemd()",
        "    #[cfg(target_os = \"linux\")]\n    #[test]\n    fn runs_systemd()",
    );
    common::write(&root, "demo/src/lib.rs", &gated_lib);
    common::write(
        &root,
        "demo/tests/proc.rs",
        &format!("#[cfg(target_os = \"linux\")]\n{proc_test}"),
    );
    common::write(
        &root,
        "demo/tests/musl.rs",
        &format!("#[cfg(target_os = \"linux\")]\n{musl_test}"),
    );
    formatted_repository(&root);
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(out.contains("pass macos-tests\n"), "{out:?}");
}

/// A test target that is split into modules is checked as if it were one
/// file: a topic's test that calls a Linux-only helper of `tests/common/`, of
/// `main.rs`, or of another topic fails `macos-tests`, unless it is gated or
/// calls a helper of its own file that has the same name.
#[test]
fn a_split_target_follows_linux_only_helpers_from_each_of_its_files() {
    let root = packages("macos-split-target", &[("demo", GOOD)]);
    let helper = |name: &str| {
        let proc_path = ["/pr", "oc/locks"].concat();
        format!("pub fn {name}() {{\n    let _ = \"{proc_path}\";\n}}\n")
    };
    let test = |name: &str, call: &str| format!("#[test]\nfn {name}() {{\n    {call}();\n}}\n");
    // Once each caller is gated, a helper has none on macOS.
    let main = "#![allow(dead_code)]\n#[path = \"../common/mod.rs\"]\nmod common;\nmod other;\nmod topic;\n";
    let own = "fn shadowed() {}\n";
    let common = [helper("in_common"), helper("shadowed")].concat();
    let other = [
        helper("in_other"),
        test("other_shadowed", "super::common::shadowed"),
    ]
    .concat();
    let main = [main, &helper("in_main")].concat();
    let calls = [
        ("calls_common", "super::common::in_common"),
        ("calls_main", "super::in_main"),
        ("calls_other", "super::other::in_other"),
    ];
    let topic = |gate: &str| {
        let tests = calls.map(|(name, call)| [gate, &test(name, call)].concat());
        [own, &test("calls_own", "shadowed"), &tests.concat()].concat()
    };
    let gate = "#[cfg(target_os = \"linux\")]\n";
    common::write(&root, "demo/tests/common/mod.rs", &common);
    common::write(&root, "demo/tests/split/main.rs", &main);
    common::write(&root, "demo/tests/split/other.rs", &other);
    common::write(&root, "demo/tests/split/topic.rs", &topic(""));
    formatted_repository(&root);

    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("fail macos-tests\n"), "{out:?}");
    let findings: Vec<&str> = err
        .lines()
        .filter_map(|line| line.strip_prefix("macos-tests: "))
        .collect();
    let expected = [
        ("other.rs", "other_shadowed", "shadowed"),
        ("topic.rs", "calls_common", "in_common"),
        ("topic.rs", "calls_main", "in_main"),
        ("topic.rs", "calls_other", "in_other"),
    ];
    assert_eq!(findings.len(), expected.len(), "{err}");
    for (file, name, helper) in expected {
        let test = format!("test `{name}` uses `{helper}`");
        assert!(
            findings
                .iter()
                .any(|f| f.contains(&format!("demo/tests/split/{file}:")) && f.contains(&test)),
            "{test}: {findings:?}"
        );
    }

    let other = other.replace("#[test]", &format!("{gate}#[test]"));
    common::write(&root, "demo/tests/split/other.rs", &other);
    common::write(&root, "demo/tests/split/topic.rs", &topic(gate));
    formatted_repository(&root);
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(out.contains("pass macos-tests\n"), "{out:?}");
}

/// An unguarded test under `xtask/tests/merge/` calling a full-proof helper
/// without a stand-in proof fails `macos-tests`, while a stand-in test and a
/// `#[cfg(target_os = "linux")]` test pass. A stand-in of another file in the
/// target excuses none of them.
#[test]
fn unguarded_merge_full_proof_helper_fails_and_linux_cfg_passes() {
    let root = packages("macos-merge-helpers", &[("xtask", GOOD)]);
    let helper = ["assert_", "merged"].concat();
    let stand_in = ["standing_", "in"].concat();
    let sample = format!(
        "fn {helper}() {{}}\nfn {stand_in}() {{}}\n\n#[test]\nfn full_proof() {{\n    super::runs(&|| {{}});\n    {helper}();\n}}\n\n#[test]\nfn stand_in_proof() {{\n    super::runs(&{stand_in});\n    {stand_in}();\n    {helper}();\n}}\n\n#[cfg(target_os = \"linux\")]\n#[test]\nfn gated_proof() {{\n    {helper}();\n}}\n"
    );
    // The parameter of `runs` has the name of a helper that stands in.
    let other = format!(
        "fn {stand_in}() {{}}\n\nfn proof() {{\n    {stand_in}();\n}}\n\n#[test]\nfn other_proof() {{\n    proof();\n}}\n"
    );
    let harness = "#[path = \"merge/other.rs\"]\nmod other;\n#[path = \"merge/sample.rs\"]\nmod sample;\n\nfn runs(proof: &dyn Fn()) {\n    proof();\n}\n";
    common::write(&root, "xtask/tests/merge/other.rs", &other);
    common::write(&root, "xtask/tests/merge/sample.rs", &sample);
    common::write(&root, "xtask/tests/merge_sample.rs", harness);
    formatted_repository(&root);

    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("fail macos-tests\n"), "{out:?}");
    let findings: Vec<&str> = err
        .lines()
        .filter_map(|line| line.strip_prefix("macos-tests: "))
        .collect();
    assert_eq!(findings.len(), 1, "{err}");
    assert!(
        findings[0].contains("xtask/tests/merge/sample.rs:") && findings[0].contains("full_proof"),
        "{findings:?}"
    );

    let gated = sample.replace(
        "#[test]\nfn full_proof()",
        "#[cfg(target_os = \"linux\")]\n#[test]\nfn full_proof()",
    );
    common::write(&root, "xtask/tests/merge/sample.rs", &gated);
    formatted_repository(&root);
    let output = xtask(&root, &["gate"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(out.contains("pass macos-tests\n"), "{out:?}");
}

#[track_caller]
fn git_isolated(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {}", stderr(&output));
}

/// A git repository with `origin/main` at the initial commit and a `work`
/// branch checked out from it, holding product crate `demo`, test crates `t1`
/// and `t2`, and non-product crate `fake-vm`.
fn mutation_warning_repo(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    common::write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
    );
    common::write(&root, ".gitignore", "/target\n");
    common::write(&root, "SPEC.md", "# A\n");
    for pkg in ["demo", "t1", "t2", "fake-vm"] {
        common::write(
            &root,
            &format!("crates/{pkg}/Cargo.toml"),
            &common::manifest(pkg),
        );
        common::write(&root, &format!("crates/{pkg}/src/lib.rs"), GOOD);
    }
    common::lockfile(&root);
    git_isolated(&root, &["init", "-q", "-b", "main"]);
    git_isolated(&root, &["add", "-A"]);
    git_isolated(
        &root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    git_isolated(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git_isolated(&root, &["checkout", "-q", "-b", "work"]);
    root
}

fn mutation_warnings(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter_map(|line| line.strip_prefix("mutation: "))
        .map(str::to_string)
        .collect()
}

/// Editing library code in a mutated product crate paired only with `t1` or
/// `t2` test edits prints a warning on stderr without failing the gate, while
/// non-product crates and edits without `t1`/`t2` test changes stay quiet.
#[test]
fn warns_when_mutated_crate_src_changes_with_only_t1_or_t2_tests() {
    let root = mutation_warning_repo("mutation-warn");
    let edited_lib = format!("{GOOD}\npub fn extra() -> u32 {{\n    7\n}}\n");
    let test_file = "#[test]\nfn checks_extra() {\n    assert_eq!(7, 7);\n}\n";

    // Product crate src/ edit paired only with a t1 test edit warns and passes,
    // even when committed and when git forces colored diff output.
    common::write(&root, "crates/demo/src/lib.rs", &edited_lib);
    common::write(&root, "crates/t1/tests/demo.rs", test_file);
    git_isolated(&root, &["add", "-A"]);
    git_isolated(
        &root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "t1 only",
        ],
    );
    let output = xtask_with(
        &root,
        &["gate"],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "color.diff"),
            ("GIT_CONFIG_VALUE_0", "always"),
        ],
    );
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        stdout(&output).contains("gate: pass\n"),
        "{}",
        stdout(&output)
    );
    let warnings = mutation_warnings(&output);
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(
        warnings[0].contains("`demo`") && warnings[0].contains("`t1`"),
        "{warnings:?}"
    );

    // Product crate src/ edit paired only with a t2 test edit also warns and passes.
    git_isolated(&root, &["reset", "-q", "--hard", "main"]);
    common::write(&root, "crates/demo/src/lib.rs", &edited_lib);
    common::write(&root, "crates/t2/tests/demo.rs", test_file);
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        stdout(&output).contains("gate: pass\n"),
        "{}",
        stdout(&output)
    );
    let warnings = mutation_warnings(&output);
    assert_eq!(warnings.len(), 1, "{err}");
    assert!(
        warnings[0].contains("`demo`") && warnings[0].contains("`t2`"),
        "{warnings:?}"
    );

    // Product crate src/ edit with no t1 or t2 test edit stays quiet.
    fs::remove_file(root.join("crates/t2/tests/demo.rs")).unwrap();
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(mutation_warnings(&output).is_empty(), "{err}");

    // Non-product crate (`fake-*`) src/ edit paired with a t1 test edit stays quiet.
    common::write(&root, "crates/demo/src/lib.rs", GOOD);
    common::write(&root, "crates/fake-vm/src/lib.rs", &edited_lib);
    common::write(&root, "crates/t1/tests/demo.rs", test_file);
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(mutation_warnings(&output).is_empty(), "{err}");
}

/// Adding or editing a local test in the mutated package itself, either under
/// `tests/` or in an inline `#[cfg(test)]` module under `src/`, keeps the
/// mutation warning quiet.
#[test]
fn stays_quiet_when_mutated_crate_own_tests_also_change() {
    let root = mutation_warning_repo("mutation-quiet");
    let edited_lib = format!("{GOOD}\npub fn extra() -> u32 {{\n    7\n}}\n");
    let test_file = "#[test]\nfn checks_extra() {\n    assert_eq!(7, 7);\n}\n";

    // Integration test under the package's own `tests/` directory silences the warning.
    common::write(&root, "crates/demo/src/lib.rs", &edited_lib);
    common::write(&root, "crates/demo/tests/extra.rs", test_file);
    common::write(&root, "crates/t1/tests/demo.rs", test_file);
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(mutation_warnings(&output).is_empty(), "{err}");

    // Inline `#[cfg(test)]` unit test inside `src/` also silences the warning.
    fs::remove_file(root.join("crates/demo/tests/extra.rs")).unwrap();
    let lib_with_unit_test = format!(
        "{edited_lib}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn checks_extra() {{\n        assert_eq!(super::extra(), 7);\n    }}\n}}\n"
    );
    common::write(&root, "crates/demo/src/lib.rs", &lib_with_unit_test);
    let output = xtask(&root, &["gate"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(mutation_warnings(&output).is_empty(), "{err}");
}

#[cfg(target_os = "linux")]
const T2_VM: &str = include_str!("fixtures/gate/t2_vm.rs");

#[cfg(target_os = "linux")]
fn names_in(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// Two concurrent `gate` runs of `t2` in two worktrees of one repository, each
/// with multiple integration test programs whose tests allocate and touch a
/// full 512 MiB VM's memory, must stay under the enclosing memory ceiling with
/// no process killed. Before the fix, both runs start every T2 program and
/// multiple tests at once and are OOM-killed inside the slice.
#[cfg(target_os = "linux")]
#[test]
fn two_t2_runs_at_once_stay_under_the_memory_ceiling() {
    use std::fs::File;
    use std::process::Stdio;

    let root = packages("t2-two-runs", &[("demo", GOOD), ("t2", GOOD)]);
    for program in ["alpha", "beta", "gamma"] {
        common::write(&root, &format!("t2/tests/{program}.rs"), T2_VM);
    }
    common::write(&root, ".gitignore", "/target\n");
    formatted_repository(&root);
    git_isolated(&root, &["add", "-A"]);
    git_isolated(
        &root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    let second = Path::new(env!("CARGO_TARGET_TMPDIR")).join("t2-two-runs-b");
    if second.exists() {
        fs::remove_dir_all(&second).unwrap();
    }
    git_isolated(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            second.to_str().unwrap(),
        ],
    );

    let sync = Path::new(env!("CARGO_TARGET_TMPDIR")).join("t2-two-runs-sync");
    if sync.exists() {
        fs::remove_dir_all(&sync).unwrap();
    }
    fs::create_dir_all(sync.join("started")).unwrap();
    fs::create_dir_all(sync.join("live")).unwrap();
    let release = File::create(sync.join("release.lock")).unwrap();
    release.lock().unwrap();

    // 2.5 GiB across 2 places allows 1 concurrent 512 MiB VM per run (1 GiB
    // total plus overhead), while starting 2+ programs or 2+ threads per run
    // reaches 4-6 GiB and is OOM-killed by the slice.
    let slice =
        common::Slice::with_properties("t2_memory", &["MemoryMax=2500M", "MemorySwapMax=0"]);
    // Confirm the memory controller is delegated and the slice's `memory.max`
    // is active in cgroupfs, so the test can't pass vacuously without a limit.
    let probe = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--slice={}", slice.name()))
        .args([
            "--",
            "sh",
            "-c",
            "cg=$(cut -d: -f3 /proc/self/cgroup); cat \"/sys/fs/cgroup$(dirname \"$cg\")/memory.max\"",
        ])
        .output()
        .unwrap();
    assert!(probe.status.success(), "{}", stderr(&probe));
    assert_eq!(
        stdout(&probe).trim(),
        (2500u64 << 20).to_string(),
        "slice memory.max was not enforced: {}",
        stderr(&probe)
    );

    let spawn_gate = |dir: &Path, label: &str| {
        Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--slice={}", slice.name()))
            .arg("--")
            .arg(env!("CARGO_BIN_EXE_xtask"))
            .arg("gate")
            .current_dir(dir)
            .env("CARGO_HOME", common::cargo_home())
            .env("PATH", common::path(&[]))
            .env("T2_SYNC_DIR", &sync)
            .env("T2_WORKTREE", label)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("XTASK_ACTIVITY_HELD")
            .env_remove("XTASK_PLACE_HELD")
            .env_remove("XTASK_PLACES")
            .env_remove("XTASK_MEMORY_MAX")
            .env_remove("XTASK_CGROUPS")
            .env_remove(AT_ONCE_ENV)
            .env_remove("RUST_TEST_THREADS")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };

    let mut gate_a = spawn_gate(&root, "a");
    let mut gate_b = spawn_gate(&second, "b");

    // Hold the barrier until both worktrees have live 512 MiB VMs and every
    // test that has started has finished touching all 512 MiB, or until either
    // gate exits early (as on OOM kill).
    let mut both_overlapped = false;
    common::wait_until(
        "both T2 runs should overlap with touched 512 MiB VMs",
        || {
            let a_done = gate_a.try_wait().unwrap().is_some();
            let b_done = gate_b.try_wait().unwrap().is_some();
            if a_done || b_done {
                return true;
            }
            let started = names_in(&sync.join("started"));
            let live = names_in(&sync.join("live"));
            let a_live = live.iter().any(|name| name.starts_with("a-"));
            let b_live = live.iter().any(|name| name.starts_with("b-"));
            if a_live && b_live && started.is_subset(&live) {
                both_overlapped = true;
                return true;
            }
            false
        },
    );
    drop(release);

    let out_a = gate_a.wait_with_output().unwrap();
    let out_b = gate_b.wait_with_output().unwrap();
    let (stdout_a, stderr_a) = (stdout(&out_a), stderr(&out_a));
    let (stdout_b, stderr_b) = (stdout(&out_b), stderr(&out_b));

    assert_eq!(out_a.status.code(), Some(0), "gate a failed:\n{stderr_a}");
    assert_eq!(out_b.status.code(), Some(0), "gate b failed:\n{stderr_b}");
    assert!(stdout_a.contains("pass t2\n"), "{stdout_a}");
    assert!(stdout_b.contains("pass t2\n"), "{stdout_b}");
    assert!(
        both_overlapped,
        "expected both T2 runs to overlap at peak memory"
    );
    assert_eq!(names_in(&sync.join("live")).len(), 12);
}

#[cfg(target_os = "linux")]
const LOCKFILE_CONFINED_TARGET: &str = "XTASK_LOCKFILE_CONFINED_TARGET";

/// Creates a scratch repository holding the real `landlock` crate (for
/// `confine`), `.cargo/config.toml`, `scripts/setup-worktree.sh`, and
/// `scripts/worktree-cargo.sh`, plus `extra` files, and returns the canonical
/// main checkout path. When `as_worktree` is true, adds a git worktree and
/// runs `scripts/setup-worktree.sh` there, returning that worktree's path.
#[cfg(target_os = "linux")]
fn landlock_workspace(name: &str, extra: &[(&str, &str)], as_worktree: bool) -> PathBuf {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if base.exists() {
        fs::remove_dir_all(&base).unwrap();
    }
    let main = base.join("main");
    fs::create_dir_all(&main).unwrap();
    let main = fs::canonicalize(&main).unwrap();
    let ours = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    common::write(
        &main,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
    );
    common::write(&main, ".gitignore", "/target\n/.cargo/worktree.toml\n");
    common::write(&main, "SPEC.md", "# A\n");
    common::write(
        &main,
        ".cargo/config.toml",
        &fs::read_to_string(ours.join(".cargo/config.toml")).unwrap(),
    );
    fs::create_dir_all(main.join("scripts")).unwrap();
    for script in ["scripts/setup-worktree.sh", "scripts/worktree-cargo.sh"] {
        common::write_tool(
            &main.join(script),
            &fs::read_to_string(ours.join(script)).unwrap(),
        );
    }
    common::write(
        &main,
        "crates/landlock/Cargo.toml",
        "[package]\nname = \"landlock\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[[bin]]\nname = \"confine\"\npath = \"src/main.rs\"\n",
    );
    for file in ["crates/landlock/src/lib.rs", "crates/landlock/src/main.rs"] {
        common::write(&main, file, &fs::read_to_string(ours.join(file)).unwrap());
    }
    for (path, content) in extra {
        common::write(&main, path, content);
    }
    common::lockfile(&main);
    git_isolated(&main, &["init", "-q", "-b", "main"]);
    git_isolated(&main, &["add", "-A"]);
    git_isolated(
        &main,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "base",
        ],
    );
    if !as_worktree {
        return main;
    }
    let worktree = base.join("worktree");
    git_isolated(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "work",
            worktree.to_str().unwrap(),
        ],
    );
    let setup = Command::new("sh")
        .arg("scripts/setup-worktree.sh")
        .current_dir(&worktree)
        .status()
        .unwrap();
    assert!(setup.success());
    let worktree = fs::canonicalize(&worktree).unwrap();
    assert!(worktree.join(".cargo/worktree.toml").is_file());
    worktree
}

#[cfg(target_os = "linux")]
#[test]
fn common_lockfile_succeeds_when_confine_blocks_worktree_cargo() {
    if let Some(target) = env::var_os(LOCKFILE_CONFINED_TARGET) {
        common::lockfile(Path::new(&target));
        return;
    }

    let canon = landlock_workspace("lockfile-confine-worktree", &[], true);
    fs::create_dir_all(common::cargo_home()).unwrap();

    let built = Command::new("cargo")
        .args([
            "build",
            "--locked",
            "--package",
            "landlock",
            "--bin",
            "confine",
        ])
        .current_dir(&canon)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[]))
        .env("XTASK_STARTED", "1")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(built.status.success(), "{}", stderr(&built));
    let confine = canon.join("target/debug/confine");

    let probe = Command::new(&confine)
        .arg(&canon)
        .args(["--", "true"])
        .output()
        .unwrap();
    if probe.status.code() == Some(2) {
        return;
    }
    assert!(probe.status.success(), "{}", stderr(&probe));

    let nested = canon.join("target/nested");
    common::write(
        &nested,
        "Cargo.toml",
        "[workspace]\n[package]\nname = \"nested\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    common::write(&nested, "src/lib.rs", "");

    // Runs `program` under `confine` allowing `.cargo`, `Cargo.toml`, and
    // `target`, while leaving `scripts/worktree-cargo.sh` blocked.
    let confined = |program: &std::ffi::OsStr| {
        let mut command = Command::new(&confine);
        command
            .arg(&canon)
            .arg(canon.join(".cargo"))
            .arg(canon.join("Cargo.toml"))
            .arg(canon.join("target"))
            .arg("--")
            .arg(program)
            .env("XTASK_STARTED", "1")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER");
        command
    };

    // Confirm Landlock confinement actually blocks `scripts/worktree-cargo.sh`.
    let blocked = confined(std::ffi::OsStr::new("cargo"))
        .arg("generate-lockfile")
        .current_dir(&nested)
        .env("CARGO_HOME", common::cargo_home())
        .env("PATH", common::path(&[]))
        .output()
        .unwrap();
    assert!(
        !blocked.status.success(),
        "expected Landlock to block scripts/worktree-cargo.sh"
    );
    let blocked_err = stderr(&blocked);
    assert!(
        blocked_err.contains("worktree-cargo.sh") && blocked_err.contains("Permission denied"),
        "{blocked_err}"
    );
    assert!(!nested.join("Cargo.lock").exists());

    // Under the same confinement (with `scripts/worktree-cargo.sh` blocked),
    // `common::lockfile` still succeeds.
    let exe = env::current_exe().unwrap();
    let child = confined(exe.as_os_str())
        .args([
            "--exact",
            "common_lockfile_succeeds_when_confine_blocks_worktree_cargo",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(&canon)
        .env(LOCKFILE_CONFINED_TARGET, &nested)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&child),
        stderr(&child)
    );
    assert!(nested.join("Cargo.lock").is_file());
}

#[cfg(target_os = "linux")]
#[test]
fn gate_passes_confined_cargo_tests_in_worker_worktree() {
    // An integration test with no `Its tests read` declaration runs under
    // Landlock `confine`. Running `cargo test` inside `target/` exercises both
    // `build.rustc-wrapper` and `target.'cfg(target_os = "linux")'.runner`
    // from `.cargo/worktree.toml`.
    let nested_cargo_test = r##"use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn runs_nested_cargo_inside_target() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../..")
        .join("target/nested-cargo");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\n[package]\nname = \"nested\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "#[test]\nfn ok() {}\n").unwrap();
    let output = Command::new("cargo")
        .arg("test")
        .current_dir(&root)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
"##;
    let demo_manifest = common::manifest("demo");
    let worktree = landlock_workspace(
        "gate-worker-worktree",
        &[
            ("crates/demo/Cargo.toml", demo_manifest.as_str()),
            ("crates/demo/src/lib.rs", GOOD),
            ("crates/demo/tests/nested_cargo.rs", nested_cargo_test),
        ],
        true,
    );

    let output = xtask_with(&worktree, &["gate"], &[("XTASK_STARTED", "1")]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{out}\nstderr:\n{err}"
    );
    assert!(out.contains("pass tests\n"), "{out}");
    assert!(out.contains("gate: pass\n"), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn gate_blocks_worktree_cargo_without_worktree_toml() {
    let reads_wrapper = r#"use std::fs;
use std::path::PathBuf;

#[test]
fn reads_worktree_wrapper_without_declaring_it() {
    let wrapper = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("../../scripts/worktree-cargo.sh");
    let _ = fs::read_to_string(wrapper).unwrap();
}
"#;
    let demo_manifest = common::manifest("demo");
    let main = landlock_workspace(
        "gate-blocks-worktree-cargo",
        &[
            ("crates/demo/Cargo.toml", demo_manifest.as_str()),
            ("crates/demo/src/lib.rs", GOOD),
            ("crates/demo/tests/reads_wrapper.rs", reads_wrapper),
        ],
        false,
    );
    assert!(!main.join(".cargo/worktree.toml").exists());

    let output = xtask_with(&main, &["gate"], &[("XTASK_STARTED", "1")]);
    let (out, err) = (stdout(&output), stderr(&output));
    if err.contains("`confine` can't hold a program here") {
        return;
    }
    assert_ne!(
        output.status.code(),
        Some(0),
        "expected confine denial:\n{out}\n{err}"
    );
    assert!(out.contains("fail tests\n"), "{out}");
    assert!(out.contains("gate: fail\n"), "{out}");
    assert!(
        err.contains("PermissionDenied") || err.contains("Permission denied"),
        "{err}"
    );
}
