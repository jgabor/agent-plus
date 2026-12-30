use super::*;

#[cfg(target_os = "linux")]
#[test]
fn a_lowered_spec_count_needs_the_owner() {
    let repo = with_base("lower-spec", 1, 1);
    let output = repo.merge();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("fail hills"),
        "{}",
        stdout(&output)
    );
    assert!(!repo.calls().contains("git push"));
    assert_eq!(last_post(&repo), "failure Failed: hills");
    assert_prepared(&repo, &repo.prepare());
}

#[cfg(target_os = "linux")]
#[test]
fn a_lowered_journey_count_needs_the_owner() {
    let repo = with_base("lower-journey", 0, 2);
    assert_refused(&repo, &repo.merge(), "journey");
    assert_eq!(last_post(&repo), "failure Failed: journey");
    assert_prepared(&repo, &repo.prepare());
}

/// The base build is fast and the candidate sleeps, in the same run. The
/// sleep is the target, so the candidate always misses it, and the base has
/// all of it to spare.
#[cfg(target_os = "linux")]
#[test]
fn a_lowered_budget_count_needs_the_owner() {
    let budgets = "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\ntarget = 150.0\n";
    let base = record(0, 1, "version_ms = 1\n");
    let repo = Repo::with(
        "lower-budget",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets),
        ],
        &[("crates/ap/src/main.rs", SLOW)],
    );
    assert_refused(&repo, &repo.merge(), "budgets");
    assert_prepared(&repo, &repo.prepare());
}

/// Both builds miss a target that the base's record meets, as on a loaded
/// machine, so the base is counted from this run and the count holds.
#[cfg(target_os = "linux")]
#[test]
fn a_target_both_builds_miss_in_one_run_lowers_no_count() {
    let budgets = "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\ntarget = 0.000001\n";
    let base = record(0, 1, "version_ms = 0\n");
    let repo = Repo::with(
        "loaded-budget",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets),
        ],
        &[("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n")],
    );
    let output = repo.merge();
    assert!(
        stdout(&output).contains("bench: pass"),
        "{}",
        stdout(&output)
    );
    assert_merged(&repo, &output);
}

/// The base can't boot, so this run has no boot value for it, and its record's
/// value doesn't stand in. The candidate meets the target, so the count rises
/// and the PR needs no `Hill: none` line.
#[cfg(target_os = "linux")]
#[test]
fn a_budget_the_base_cant_be_measured_for_isnt_met_for_it() {
    let budgets = "[[budget]]\nkey = \"boot_ms\"\nname = \"boot\"\ntarget = 10000.0\nband_pct = 10.0\nband_abs = 25.0\n";
    let base = record(0, 1, "boot_ms = 1\n");
    let repo = Repo::with(
        "unmeasured-base",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets),
            ("crates/ap/src/main.rs", NO_BOOT),
        ],
        &[("crates/ap/src/main.rs", BOOTS)],
    );
    repo.set_pr(&Pr {
        body: "Closes #7.\n",
        ..Pr::default()
    });
    let output = repo.merge();
    assert!(
        stdout(&output).contains("no-comparison boot_ms"),
        "{}",
        stdout(&output)
    );
    assert_merged(&repo, &output);
}

/// With no bench, both counts come from the ledger, and the candidate's
/// record carries the base's values.
#[cfg(target_os = "linux")]
#[test]
fn without_a_bench_both_budget_counts_come_from_the_ledger() {
    let budgets = "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\ntarget = 0.000001\n";
    let base = record(0, 1, "version_ms = 0\n");
    let repo = Repo::with(
        "ledger-budget",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets),
        ],
        &[("docs.txt", "x\n")],
    );
    let output = repo.merge();
    assert!(!stdout(&output).contains("bench:"), "{}", stdout(&output));
    assert_merged(&repo, &output);
}

#[cfg(target_os = "linux")]
#[test]
fn a_change_that_raises_nothing_needs_a_hill_none_line() {
    let repo = Repo::new("no-hill");
    for body in ["Closes #7.\n", "Closes #7.\n\nHill: none,  \n"] {
        repo.set_pr(&Pr {
            body,
            ..Pr::default()
        });
        assert_refused(&repo, &repo.merge(), "Hill: none");
        assert_eq!(last_post(&repo), "failure Failed: hill-line");
    }
    // A count can come from what the journey reads, so the proof ran to find
    // out.
    assert!(repo.calls().contains("cargo fmt --all"), "{}", repo.calls());
}

/// No count comes from these paths, so a change only to them can't raise one,
/// and learns that it needs the line before the gate runs.
#[test]
fn a_change_no_count_comes_from_needs_a_hill_none_line_before_the_gate() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "no-hill-early",
        &[("harness/ledger/3.toml", base.as_str())],
        &[
            ("AGENTS.md", "# Rules\n"),
            ("HARNESS.md", "# Harness\n"),
            ("harness/tasks/worker.md", "# Worker\n"),
            (".github/workflows/x.yml", "# comment\n"),
            ("xtask/tests/x.rs", "// a helper\n"),
        ],
    );
    repo.set_pr(&Pr {
        body: "Closes #7.\n",
        ..Pr::default()
    });
    let output = repo.prepare();
    assert_refused(&repo, &output, "Hill: none");
    assert!(!repo.calls().contains("cargo fmt"), "{}", repo.calls());
    assert_eq!(last_post(&repo), "failure Failed: hill-line");
}

/// `BUDGETS`, with a target for the promises outside `Harnesses`, of which the
/// fixture's SPEC.md has two.
fn general_under(target: u32) -> String {
    format!(
        "{BUDGETS}\n[[budget]]\nkey = \"spec_general\"\nname = \"General\"\ntarget = {target}.0\n"
    )
}

/// The first `main` is under its target, and the second is past it.
#[test]
fn a_pr_that_adds_general_promises_fails_at_their_target_and_past_it() {
    for (name, target) in [("room-reached", 3), ("room-past", 1)] {
        let budgets = general_under(target);
        let repo = changing(
            name,
            &[("harness/budgets.toml", &budgets)],
            &[("SPEC.md", "# A\n\nOne. Two. Three.\n")],
        );
        let why = format!(
            "spec-room: the promises in SPEC.md outside `Harnesses` rise from 2 to 3, and `spec_general` has to stay under its target of {target}. Remove, merge, or move other promises first"
        );
        for output in [repo.merge(), repo.prepare()] {
            assert_refused(&repo, &output, &why);
            assert!(stdout(&output).contains("fail spec-room\n"));
            assert_eq!(last_post(&repo), "failure Failed: spec-room");
        }
        assert_eq!(proofs(&repo), 0, "{}", repo.calls());
        repo.set_held_issue(&["auto:merge", "in-progress"], HOLDER, LIVE);
        let output = repo.xtask(&["hand-over", "9", "--thread", HOLDER]);
        assert_refused(&repo, &output, &why);
        assert!(!repo.bin.join("comment-40").exists(), "handed over");
    }
}

/// A PR has room under the target. Past it, a promise under `Harnesses` takes
/// none, and a PR that removes a promise makes some, though not enough.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_adds_no_general_promise_passes_past_their_target() {
    for (name, target, command, spec) in [
        ("room-left", 4, "merge", "# A\n\nOne. Two. Three.\n"),
        (
            "room-level",
            1,
            "merge",
            "# A\n\nOne. Two.\n\n# Harnesses\n\nThree.\n",
        ),
        ("room-made", 1, "prepare", "# A\n\nOne.\n"),
    ] {
        let budgets = general_under(target);
        let repo = changing(
            name,
            &[("harness/budgets.toml", &budgets)],
            &[("SPEC.md", spec)],
        );
        let output = repo.output(standing_in(&repo).args([command, "9"]));
        if command == "merge" {
            assert_merged(&repo, &output);
        } else {
            assert_prepared(&repo, &output);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_change_that_raises_a_count_needs_no_hill_none_line() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "raises",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/demo/src/lib.rs", CHECK_ONE)],
    );
    repo.set_pr(&Pr {
        body: "Closes #7.\n",
        ..Pr::default()
    });
    assert_merged(&repo, &repo.merge());
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(
        record.contains("spec = { proven = 1, promises = 2, ran = [\"demo\"] }"),
        "{record}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_bench_runs_only_when_a_budget_can_be_affected() {
    let repo = Repo::new("no-bench");
    let output = repo.merge();
    assert_merged(&repo, &output);
    assert!(!stdout(&output).contains("bench:"), "{}", stdout(&output));

    let affecting = [
        ("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n"),
        (".cargo/config.toml", "[build]\n"),
        ("guest/kernel/pin.toml", "version = \"1\"\n"),
    ];
    for (index, (path, content)) in affecting.into_iter().enumerate() {
        let base = record(0, 1, "");
        let repo = Repo::with(
            &format!("bench-{index}"),
            &[("harness/ledger/3.toml", base.as_str())],
            &[(path, content)],
        );
        let output = repo.merge();
        assert_merged(&repo, &output);
        assert!(
            stdout(&output).contains("bench: pass"),
            "{path}: {}",
            stdout(&output)
        );
        let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
        assert!(record.contains("version_ms = "), "{path}: {record}");
    }
}

/// An integration test isn't part of the `ap` that the bench measures.
#[cfg(target_os = "linux")]
#[test]
fn a_change_only_to_the_tests_of_a_crate_runs_no_bench() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "bench-tests-only",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/ap/tests/a.rs", "#[test]\nfn a() {}\n")],
    );
    let output = repo.merge();
    assert_merged(&repo, &output);
    assert!(!stdout(&output).contains("bench:"), "{}", stdout(&output));
    assert!(!repo.calls().contains("Proving: bench"), "{}", repo.calls());
}

/// Neither change loosens a budget, so each merges.
#[cfg(target_os = "linux")]
#[test]
fn a_change_to_how_budgets_are_measured_runs_the_bench() {
    for (index, (path, content)) in [
        ("harness/budgets.toml", BUDGETS_EDITED),
        ("xtask/src/bench.rs", "// the boot measurer\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let base = record(0, 1, "");
        let repo = Repo::with(
            &format!("bench-protected-{index}"),
            &[("harness/ledger/3.toml", base.as_str())],
            &[(path, content)],
        );
        let output = repo.merge();
        assert_merged(&repo, &output);
        assert!(
            stdout(&output).contains("bench: pass"),
            "{path}: {}",
            stdout(&output)
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_slowdown_needs_a_reason_in_the_pr_body() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "slow",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/ap/src/main.rs", SLOW)],
    );
    let output = repo.merge();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("bench: fail"),
        "{}",
        stdout(&output)
    );
    assert!(!repo.calls().contains("git push"));
    assert_eq!(last_post(&repo), "failure Failed: bench");

    repo.set_pr(&Pr {
        body: "Closes #7.\n\nHill: none, tooling.\n\nBudget reason: worth it\n",
        ..Pr::default()
    });
    assert_merged(&repo, &repo.merge());
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(record.contains("reason = \"worth it\"\n"), "{record}");
}

/// A band of 1 on the promises that no passing check proves. The fixture's
/// two promises have no check.
const UNPROVEN_BUDGET: &str =
    "[[budget]]\nkey = \"spec_unproven\"\nname = \"Unproven promises\"\nband_abs = 1.0\n";

/// The record reads the count from its score, and its base's record says it
/// was 0, so it rose by 2, past its band.
#[cfg(target_os = "linux")]
#[test]
fn unproven_promises_that_rise_past_their_band_need_a_reason() {
    let base = record(0, 1, "spec_unproven = 0\n");
    let repo = Repo::with(
        "unproven-band",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", UNPROVEN_BUDGET),
        ],
        &[("docs.txt", "x\n")],
    );
    for output in [repo.merge(), repo.prepare()] {
        assert_refused(
            &repo,
            &output,
            "budgets: `spec_unproven` rose from 0 to 2, more than its band of 1 allows",
        );
        assert!(stdout(&output).contains("fail band"), "{}", stdout(&output));
    }
    repo.set_pr(&Pr {
        body: "Closes #7.\n\nHill: none, tooling.\n\nBudget reason: worth it\n",
        ..Pr::default()
    });
    let output = repo.merge();
    assert_merged(&repo, &output);
    assert!(stdout(&output).contains("pass band"), "{}", stdout(&output));
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(record.contains("reason = \"worth it\"\n"), "{record}");
    assert!(record.contains("\nspec_unproven = 2\n"), "{record}");
}

/// A base record without the count compares nothing, so the same rise passes.
#[cfg(target_os = "linux")]
#[test]
fn a_base_record_without_the_count_compares_nothing() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "unproven-unrecorded",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", UNPROVEN_BUDGET),
        ],
        &[("docs.txt", "x\n")],
    );
    let output = repo.merge();
    assert_merged(&repo, &output);
    assert!(stdout(&output).contains("pass band"), "{}", stdout(&output));
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(record.contains("reason = \"\"\n"), "{record}");
}

/// The bench measures `version_ms` for the base, and the base's count of the
/// promises comes from its record, so the target is met on both sides, no
/// count rises, and the PR needs a `Hill: none` line.
#[cfg(target_os = "linux")]
#[test]
fn a_spec_count_met_in_the_base_record_stays_met_when_the_bench_runs() {
    let budgets = format!(
        "{BUDGETS}\n[[budget]]\nkey = \"spec_promises\"\nname = \"Promises\"\ntarget = 100.0\n"
    );
    let base = record(0, 1, "spec_promises = 2\nversion_ms = 1\n");
    let repo = Repo::with(
        "spec-target-benched",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets.as_str()),
        ],
        &[("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n")],
    );
    repo.set_pr(&Pr {
        body: "Closes #7.\n",
        ..Pr::default()
    });
    let output = repo.merge();
    assert!(
        stdout(&output).contains("bench: pass"),
        "{}",
        stdout(&output)
    );
    assert!(!stdout(&output).contains(" band\n"), "{}", stdout(&output));
    assert_refused(&repo, &output, "hills: no count rose");
}

/// A PR that changes nothing the journey reads walks no step, and its record
/// keeps its base record's journey counts, though a walk would raise them.
#[cfg(target_os = "linux")]
#[test]
fn a_change_the_journey_does_not_read_walks_no_step() {
    let base = record(0, 0, "");
    let repo = Repo::with(
        "journey-unread",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("docs.txt", "x\n")],
    );
    let output = repo.output(standing_in(&repo).args(["merge", "9"]));
    assert_merged(&repo, &output);
    assert!(
        stderr(&output)
            .contains("journey: nothing it reads changed since the base's record, so no step ran"),
        "{}",
        stderr(&output)
    );
    assert!(
        !repo.calls().contains("Proving: journey"),
        "{}",
        repo.calls()
    );
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(
        record.contains("journey = { passing = 0, steps = 1, walked = false }"),
        "{record}"
    );
    // What a bench would have fetched is still counted.
    assert!(record.contains("\n[downloads]\n"), "{record}");
    assert_eq!(last_post(&repo), "success spec 0 of 2, journey 0 of 1");
}

/// A PR that changes the journey's definition or a step walks it, and so does
/// one whose base has moved by a change the journey reads that no record
/// counted.
#[cfg(target_os = "linux")]
#[test]
fn a_change_the_journey_reads_since_the_base_record_walks_it() {
    let base = record(0, 0, "");
    let changes = [
        (
            "journey-definition",
            "harness/journey.toml",
            format!("{JOURNEY}# edited\n"),
        ),
        (
            "journey-step",
            "harness/journey/one.sh",
            "#!/bin/sh\n# edited\nexit 0\n".to_string(),
        ),
        ("journey-unrecorded", "docs.txt", "x\n".to_string()),
    ];
    for (name, path, content) in changes {
        let repo = Repo::with(
            name,
            &[("harness/ledger/3.toml", base.as_str())],
            &[(path, content.as_str())],
        );
        if name == "journey-unrecorded" {
            repo.advance_main(JOURNEY_READS, "from main\n");
        }
        let output = repo.output(standing_in(&repo).args(["merge", "9"]));
        assert_merged(&repo, &output);
        assert!(
            repo.calls().contains("Proving: journey"),
            "{name}: {}",
            repo.calls()
        );
        let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
        assert!(
            record.contains("journey = { passing = 1, steps = 1 }\n"),
            "{name}: {record}"
        );
    }
}

/// A PR that changes only what no test reads runs no test, and its record
/// keeps its base record's spec counts, though the tests would prove none. No
/// test fetched the pinned kernel, so the record keeps its base record's size
/// of it too.
#[cfg(target_os = "linux")]
#[test]
fn a_change_no_test_reads_runs_no_test() {
    let base = record(1, 0, "kernel_bytes = 21\nspec_unproven = 7\n");
    let budgets = format!(
        "{BUDGETS}\n[[budget]]\nkey = \"kernel_bytes\"\nname = \"Kernel\"\n\n{UNPROVEN_BUDGET}"
    );
    let pin = "version = \"1\"\nsha256 = \"083c89b4717f7e0be368ddf18af5cc26fb24ccd6c4e7f070226d37225b35b1b2\"\n";
    let repo = Repo::with(
        "tests-unread",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets.as_str()),
            ("guest/kernel/pin.toml", pin),
        ],
        &[("AGENTS.md", "# Rules\n")],
    );
    let output = repo.output(standing_in(&repo).args(["merge", "9"]));
    assert_merged(&repo, &output);
    assert!(
        stderr(&output).contains(
            "tests: nothing a test reads changed since the base's record, so no test ran"
        ),
        "{}",
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("skip tests\n"),
        "{}",
        stdout(&output)
    );
    let calls = repo.calls();
    assert!(
        !calls.contains("Proving: tests") && !calls.contains("cargo test"),
        "{calls}"
    );
    // The floors, the lint, and the spec checks that need no test result ran.
    for check in [
        "pass floors",
        "pass lint",
        "pass spec",
        "pass checks-kept",
        "pass hills",
    ] {
        assert!(
            stdout(&output).contains(check),
            "{check}: {}",
            stdout(&output)
        );
    }
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(
        record.contains("spec = { proven = 1, promises = 2, tested = false }\n"),
        "{record}"
    );
    assert!(record.contains("\nkernel_bytes = 21\n"), "{record}");
    assert!(record.contains("\nspec_unproven = 7\n"), "{record}");
    assert_eq!(last_post(&repo), "success spec 1 of 2, journey 0 of 1");
}

/// A package whose tests don't run counts each check that a run would run as
/// passed, and none that a run ignores, so its spec count is a run's.
#[cfg(target_os = "linux")]
#[test]
fn a_package_whose_tests_do_not_run_keeps_the_count_that_a_run_earns() {
    let base = record(1, 1, "");
    let checks = format!(
        "{CHECK_ONE}\n// spec(A): Two.\n#[test]\n#[ignore = \"a run leaves it out\"]\nfn two() {{}}\n"
    );
    let repo = Repo::with(
        "listed",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("crates/ap/tests/checks.rs", checks.as_str()),
        ],
        &[("crates/demo/tests/two.rs", "#[test]\nfn two() {}\n")],
    );
    let output = repo.merge();
    assert_merged(&repo, &output);
    assert!(
        stdout(&output).contains("skip tests ap\n"),
        "{}",
        stdout(&output)
    );
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(
        record.contains("spec = { proven = 1, promises = 2, ran = [\"demo\"] }\n"),
        "{record}"
    );
}

/// A PR that changes a path just off the list, which a test reads, runs the
/// tests, and so does one whose base has moved by a change that no record
/// counted. `demo`'s tests read both, and `ap`'s neither.
#[cfg(target_os = "linux")]
#[test]
fn a_change_a_test_reads_since_the_base_record_runs_the_tests() {
    let base = record(0, 0, "");
    let reads =
        "#[test]\nfn reads() {\n    assert_eq!([\"HARNESS.md\", \"docs.txt\"].len(), 2);\n}\n";
    for (name, path) in [
        ("tests-read", "HARNESS.md"),
        ("tests-unrecorded", "AGENTS.md"),
    ] {
        let repo = Repo::with(
            name,
            &[
                ("harness/ledger/3.toml", base.as_str()),
                ("crates/demo/tests/reads.rs", reads),
            ],
            &[(path, "# Text\n")],
        );
        if name == "tests-unrecorded" {
            repo.advance_main("docs.txt", "from main\n");
        }
        let output = repo.output(standing_in(&repo).args(["merge", "9"]));
        assert_merged(&repo, &output);
        let calls = repo.calls();
        assert!(
            calls.contains("Proving: tests") && calls.contains("cargo test"),
            "{name}: {calls}"
        );
        let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
        assert!(
            record.contains("spec = { proven = 0, promises = 2, ran = [\"demo\"] }\n"),
            "{name}: {record}"
        );
    }
}

/// Reads `data.txt` at the root while it runs, from the package's directory,
/// which it reads at run time, so that its bytes are the same in every tree.
/// No string in it names the file, so only a declaration can.
const READS_DATA: &str = "#[test]\nfn reads() {\n    let manifest = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n    let name = [\"data\", \"txt\"].join(\".\");\n    let data = std::path::Path::new(&manifest).join(\"../..\").join(name);\n    assert_eq!(std::fs::read_to_string(data).unwrap().lines().count(), 1);\n}\n";

/// A proof records each test program with its digests. A gate whose base
/// holds that record runs only the programs whose bytes, or the files that
/// they declare, changed, and names the others with the proof's commit. A
/// program that reads a file it doesn't declare fails. The guest programs that
/// a package's tests run are built before they start, and are among the bytes of
/// each. A worker's worktree, whose Cargo settings no proof's tree has, keeps
/// the same results.
#[cfg(target_os = "linux")]
#[test]
fn a_test_program_keeps_its_proofs_result_until_what_it_declares_changes() {
    /// The `landlock` package, whose `confine` holds a test program to what it
    /// declares, with a manifest that needs no workspace settings.
    const LANDLOCK: [(&str, &str); 3] = [
        (
            "crates/landlock/Cargo.toml",
            "[package]\nname = \"landlock\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[[bin]]\nname = \"confine\"\npath = \"src/main.rs\"\n",
        ),
        (
            "crates/landlock/src/lib.rs",
            include_str!("../../../crates/landlock/src/lib.rs"),
        ),
        (
            "crates/landlock/src/main.rs",
            include_str!("../../../crates/landlock/src/main.rs"),
        ),
    ];
    let base = record(0, 0, "");
    let reads = format!("//! Its tests read `data.txt`.\n\n{READS_DATA}");
    // As the real workspace does, so no debug info holds the tree's path.
    let manifest = "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n\n[profile.dev]\ndebug = false\n\n[workspace.metadata.guest-programs]\ndemo = { tool = \"musl\" }\n";
    let tool = common::manifest("tool");
    // Names no package in a string, so only the root manifest says what it
    // runs.
    let runs = "#[test]\nfn runs() {\n    let built = std::env::var_os(\"XTASK_GUEST_PROGRAMS\").unwrap();\n    let built: Vec<_> = std::env::split_paths(&built).collect();\n    assert_eq!(built.len(), 1, \"{built:?}\");\n    let output = std::process::Command::new(&built[0]).output().unwrap();\n    assert!(output.stdout.starts_with(b\"hello\"), \"{output:?}\");\n}\n";
    let on_main = [
        ("Cargo.toml", manifest),
        // The script too, so that no checkout below removes it.
        (
            ".gitignore",
            "/target\n/.cargo/worktree.toml\n/scripts/worktree-cargo.sh\n",
        ),
        (
            ".cargo/config.toml",
            "include = [{ path = \"worktree.toml\", optional = true }]\n",
        ),
        ("harness/ledger/3.toml", base.as_str()),
        ("data.txt", "one\n"),
        ("crates/demo/tests/reads.rs", reads.as_str()),
        ("crates/demo/tests/runs.rs", runs),
        ("crates/tool/Cargo.toml", tool.as_str()),
        (
            "crates/tool/src/main.rs",
            "fn main() {\n    println!(\"hello\");\n}\n",
        ),
        // The gate builds none for it, and tells its tests so.
        (
            "crates/tool/tests/none.rs",
            "#[test]\nfn none() {\n    let built = std::env::var_os(\"XTASK_GUEST_PROGRAMS\").unwrap();\n    assert!(built.is_empty(), \"{built:?}\");\n}\n",
        ),
    ];
    let plain = "#[test]\nfn plain() {\n    let file = std::env::temp_dir().join(format!(\"kept-result-{}\", std::process::id()));\n    std::fs::write(&file, \"ok\").unwrap();\n    assert_eq!(std::fs::read_to_string(&file).unwrap(), \"ok\");\n    let _ = std::fs::remove_file(&file);\n}\n";
    let repo = Repo::with(
        "kept-result",
        &[&on_main[..], &LANDLOCK[..]].concat(),
        &[("crates/demo/tests/plain.rs", plain)],
    );
    let output = repo.merge();
    assert_merged(&repo, &output);
    let proven = repo.head();
    let record = repo.origin(&["show", &format!("{proven}:harness/ledger/7.toml")]);
    for name in [
        "src/lib.rs",
        "tests/plain.rs",
        "tests/reads.rs",
        "tests/runs.rs",
    ] {
        let entry = format!("{{ package = \"demo\", name = \"{name}\", bytes = \"");
        assert!(record.contains(&entry), "{name}: {record}");
    }

    // A worker's branch from the proven head, in a tree at another path.
    repo.origin(&["update-ref", "refs/heads/main", &proven]);
    repo.git(&["fetch", "-q", "origin"]);
    repo.git(&["checkout", "-q", "-B", "8-y", "origin/main"]);
    let gate = |change: &str, content: &str| {
        repo.write(change, content);
        repo.commit();
        // As a gate that a worker starts through `cargo xtask` inherits it.
        let mut command = repo.command(env!("CARGO_BIN_EXE_xtask"));
        let output = repo.output(command.arg("gate").env("XTASK_STARTED", "1"));
        (output.status.code(), stdout(&output), stderr(&output))
    };
    let keeps_each = |(code, out, err): (Option<i32>, String, String)| {
        assert_eq!(code, Some(0), "{out}{err}");
        for name in [
            "src/lib.rs",
            "tests/plain.rs",
            "tests/reads.rs",
            "tests/runs.rs",
        ] {
            assert!(
                out.contains(&format!("reuse tests demo {name}\n")),
                "{name}: {out}{err}"
            );
        }
        err
    };
    let err = keeps_each(gate("crates/demo/notes.txt", "notes\n"));
    let tested = (record.lines())
        .find_map(|line| line.strip_prefix("commit = "))
        .unwrap()
        .trim_matches('"');
    let from = format!(
        "tests: demo tests/reads.rs and what it reads are as they were in the proof of {tested}"
    );
    assert!(err.contains(&from), "{err}");

    // As scripts/setup-worktree.sh sets a worker's worktree up.
    let wrapper = repo.root.join("scripts/worktree-cargo.sh");
    fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
    common::write_tool(&wrapper, include_str!("../../../scripts/worktree-cargo.sh"));
    let wrapper = wrapper.display();
    repo.write(
        ".cargo/worktree.toml",
        &format!(
            "[build]\nrustc-wrapper = \"{wrapper}\"\n\n[target.'cfg(target_os = \"linux\")']\nrunner = [\"{wrapper}\"]\n"
        ),
    );
    keeps_each(gate("crates/demo/notes.txt", "more notes\n"));

    // From the proven head again, so only the declared file differs from the
    // base, and no string in the package names it.
    repo.git(&["checkout", "-q", "-B", "8-y", "origin/main"]);
    let (code, out, err) = gate("data.txt", "two\n");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("reuse tests demo tests/plain.rs\n"), "{out}");
    assert!(!out.contains("reuse tests demo tests/reads.rs"), "{out}");
    assert!(err.contains("Running tests/reads.rs"), "{err}");

    repo.git(&["checkout", "-q", "-B", "8-y", "origin/main"]);
    let (code, out, err) = gate(
        "crates/tool/src/main.rs",
        "fn main() {\n    println!(\"hello again\");\n}\n",
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!out.contains("reuse tests demo tests/runs.rs"), "{out}");
    assert!(err.contains("Running tests/runs.rs"), "{err}");

    let (code, out, err) = gate("crates/demo/tests/sneaky.rs", READS_DATA);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("fail tests\n"), "{out}");
    assert!(err.contains("kind: PermissionDenied"), "{err}");
}
