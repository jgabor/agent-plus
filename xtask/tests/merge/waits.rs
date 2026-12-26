use super::*;

/// `merge` refuses the PR and names why. A worker's `prepare` says that
/// merging accepts it, and proves nothing.
#[track_caller]
fn assert_waits(repo: &Repo, reason: &str) {
    let output = repo.merge();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("fail owner"),
        "{}",
        stdout(&output)
    );
    assert!(stderr(&output).contains(reason), "{}", stderr(&output));
    assert!(!repo.calls().contains("gh pr merge"), "{}", repo.calls());
    assert_eq!(last_post(repo), "failure Failed: owner");
    repo.forget_calls();
    assert_unproven(repo, &repo.prepare_held(), reason);
    // Without a thread, as the refresh runs it, `prepare` proves the PR, and
    // the proof lists the reason too.
    repo.set_issue(&[]);
    assert_prepared(repo, &repo.prepare());
    let comments = repo.pr_comments();
    let heading = format!("Merging this PR at `{}` accepts:", repo.head());
    let proven = comments.find(&heading).map(|at| &comments[at..]);
    let proven = proven.unwrap_or_else(|| panic!("{comments}"));
    assert!(proven.contains(&format!("\n- {reason}\n")), "{comments}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_rewrites_a_spec_sentence_waits() {
    let repo = changing("waits-spec", &[], &[("SPEC.md", "# A\n\nOne. Three.\n")]);
    assert_waits(
        &repo,
        "it changes or removes this sentence of SPEC.md under `A`: Two.",
    );
}

/// A marked sentence isn't a promise, and changing or removing it waits too.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_rewrites_a_marked_spec_sentence_waits() {
    let base = "# A\n\nOne.\n\n**Planned.** Two.\n";
    for (case, spec) in [
        ("changes", "# A\n\nOne.\n\n**Planned.** Three.\n"),
        ("removes", "# A\n\nOne.\n"),
    ] {
        let repo = changing(
            &format!("waits-marked-{case}"),
            &[("SPEC.md", base)],
            &[("SPEC.md", spec)],
        );
        assert_waits(
            &repo,
            "it changes or removes this sentence of SPEC.md under `A`: **Planned.** Two.",
        );
    }
}

/// A marker covers its whole paragraph, so adding one beside a promise takes
/// the promise away and leaves its text as it was.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_marks_a_promise_waits() {
    let spec = "# A\n\nOne. Two. **Planned.** Three.\n";
    let repo = changing("waits-marks", &[], &[("SPEC.md", spec)]);
    assert_waits(
        &repo,
        "it changes or removes this sentence of SPEC.md under `A`: Two.",
    );
}

/// A waiver leaves its sentence's text as it was, so only this reason names
/// it. A new sentence that comes waived waits too, and one that was waived
/// already doesn't, whatever its kind.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_waives_a_promise_waits() {
    let base = "# A\n\nOne. Two.\n\n<!-- waived: why -->\nFour.\n";
    let spec = "# A\n\nOne. <!-- waived: term -->Two.\n\n<!-- waived: intro -->\nThree.\n\n<!-- waived: term -->\nFour.\n";
    let repo = changing("waits-waiver", &[("SPEC.md", base)], &[("SPEC.md", spec)]);
    assert_waits(
        &repo,
        "it waives this sentence of SPEC.md under `A` as `term`: Two.",
    );
    let comments = repo.pr_comments();
    let new = "\n- it waives this sentence of SPEC.md under `A` as `intro`: Three.\n";
    assert!(comments.contains(new), "{comments}");
    assert!(!comments.contains("changes or removes"), "{comments}");
    assert!(!comments.contains("Four."), "{comments}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_widens_a_band_waits() {
    let wider = BUDGETS.replace("band_pct = 20.0", "band_pct = 30.0");
    let repo = changing("waits-band", &[], &[("harness/budgets.toml", &wider)]);
    assert_waits(
        &repo,
        "it widens the band of `version_ms` from 20% and 25 to 30% and 25",
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_widens_only_the_absolute_part_of_a_band_waits() {
    let wider = BUDGETS.replace("band_abs = 25.0", "band_abs = 50.0");
    let repo = changing("waits-band-abs", &[], &[("harness/budgets.toml", &wider)]);
    assert_waits(
        &repo,
        "it widens the band of `version_ms` from 20% and 25 to 20% and 50",
    );
}

/// A budget with no band can't fail the bench.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_removes_a_band_waits() {
    let bare = BUDGETS.replace("band_pct = 20.0\nband_abs = 25.0\n", "");
    let repo = changing("waits-no-band", &[], &[("harness/budgets.toml", &bare)]);
    assert_waits(&repo, "it removes the band of `version_ms`");
}

/// A budget with a target and no band.
#[cfg(target_os = "linux")]
const TARGET: &str = "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\ntarget = 1000.0\n";

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_raises_a_target_waits() {
    let loose = TARGET.replace("1000.0", "2000.0");
    let repo = changing(
        "waits-target",
        &[("harness/budgets.toml", TARGET)],
        &[("harness/budgets.toml", &loose)],
    );
    assert_waits(
        &repo,
        "it raises the target of `version_ms` from 1000 to 2000",
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_removes_a_target_waits() {
    let bare = TARGET.replace("target = 1000.0\n", "");
    let repo = changing(
        "waits-no-target",
        &[("harness/budgets.toml", TARGET)],
        &[("harness/budgets.toml", &bare)],
    );
    assert_waits(&repo, "it removes the target of `version_ms`");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_removes_a_budget_waits() {
    let repo = changing("waits-budget", &[], &[("harness/budgets.toml", "")]);
    assert_waits(&repo, "it removes the budget `version_ms`");
}

/// The owner rule reads the budgets as the bench does, so a file the bench
/// can't read stops a merge before its proof, at the base or at the head. At
/// the head, a misspelled field can't widen a band unseen.
#[cfg(target_os = "linux")]
#[test]
fn a_budget_file_the_bench_cant_read_stops_a_merge_before_its_proof() {
    let misspelled = BUDGETS.replace("band_pct", "band");
    for (side, on_main, on_branch) in [
        ("head", BUDGETS, misspelled.as_str()),
        ("base", misspelled.as_str(), BUDGETS),
    ] {
        let repo = changing(
            &format!("budgets-{side}"),
            &[("harness/budgets.toml", on_main)],
            &[("harness/budgets.toml", on_branch)],
        );
        let output = repo.merge();
        assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
        let error = format!("error: harness/budgets.toml at the {side}, ");
        assert!(stderr(&output).contains(&error), "{}", stderr(&output));
        let field = "a budget has an unknown field `band`";
        assert!(stderr(&output).contains(field), "{}", stderr(&output));
        assert!(!stdout(&output).contains("gate:"), "{}", stdout(&output));
        assert!(!repo.calls().contains("gh pr merge"), "{}", repo.calls());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_audits_a_build_script_waits() {
    let repo = changing(
        "waits-build-script",
        &[],
        &[(
            "harness/build-scripts.txt",
            "# Audited.\nfoo 1.0.0 Sets one cfg.\n",
        )],
    );
    assert_waits(&repo, "it adds `foo 1.0.0` to harness/build-scripts.txt");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_lowers_the_number_of_gate_tests_waits() {
    let repo = changing(
        "waits-gate-tests",
        &[("xtask/tests/a.rs", TWO_GATE_TESTS)],
        &[("xtask/tests/a.rs", "#[test]\nfn one() {}\n")],
    );
    assert_waits(&repo, "the number of tests under `xtask/` fell from 2 to 1");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_github_waits() {
    let repo = changing(
        "waits-github",
        &[],
        &[(".github/workflows/x.yml", "name: x\n")],
    );
    assert_waits(&repo, "it changes `.github/workflows/x.yml`");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_what_waits_waits() {
    let repo = changing(
        "waits-defines",
        &[],
        &[("xtask/src/waits.rs", "// fewer\n")],
    );
    assert_waits(
        &repo,
        "it changes `xtask/src/waits.rs`, which decides what waits for the owner",
    );
}

/// How a fallen count is found decides what a merge accepts.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_how_a_fallen_count_is_found_waits() {
    let repo = changing(
        "waits-counts",
        &[],
        &[("xtask/src/accepts.rs", "// a count that fell\n")],
    );
    assert_waits(
        &repo,
        "it changes `xtask/src/accepts.rs`, which decides what waits for the owner",
    );
}

/// Which tests earn no score decides what a count is.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_which_tests_earn_no_score_waits() {
    let path = defining("packages");
    let repo = changing("waits-fake", &[], &[(&path, "// a fake that scores\n")]);
    assert_waits(
        &repo,
        &format!("it changes `{path}`, which decides what waits for the owner"),
    );
}

/// The file under `xtask/src/` that defines the function `name`, in the tree
/// of this xtask.
fn defining(name: &str) -> String {
    let found = sources_where(|text| {
        text.lines().any(|line| {
            let line = line.trim_start();
            let line = line.strip_prefix("pub ").unwrap_or(line);
            [format!("fn {name}("), format!("fn {name}<")]
                .iter()
                .any(|start| line.starts_with(start))
        })
    });
    assert_eq!(found.len(), 1, "`fn {name}` is defined in {found:?}");
    found[0].clone()
}

/// Each file under `xtask/src/`, in the tree of this xtask, whose text
/// `matches`.
fn sources_where(matches: impl Fn(&str) -> bool) -> Vec<String> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    for entry in fs::read_dir(source).unwrap() {
        let path = entry.unwrap().path();
        if matches(&fs::read_to_string(&path).unwrap()) {
            let file = path.file_name().unwrap().to_string_lossy();
            found.push(format!("xtask/src/{file}"));
        }
    }
    found.sort();
    found
}

/// The owner's approval covers the lists that the owner's account posted
/// before arming auto-merge, on every page of the PR's comments, and that
/// didn't change after. A review's change request stands until the reviewer
/// decides again, and stops a merge. Reading another field in place of one of
/// these, fewer pages, another login, or other reviews weakens them, so each
/// file that names one of the fields, or reads the rest, decides.
/// `autoMergeRequest` isn't one, since `forge.rs` reads it only to pick the PRs
/// that a refresh looks at, and the approval reads it again.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_what_the_approval_is_read_from_waits() {
    let fields = [".user.login", ".created_at", ".updated_at", "\"enabledAt\""];
    let mut paths = sources_where(|text| fields.iter().any(|field| text.contains(field)));
    for field in fields {
        let named = sources_where(|text| text.contains(field));
        assert!(
            !named.is_empty(),
            "no file under `xtask/src/` names `{field}`"
        );
    }
    paths.extend(["comments_through", "read_owner", "has_standing_request"].map(defining));
    paths.sort();
    paths.dedup();
    let changes: Vec<(&str, &str)> = paths.iter().map(|path| (&**path, "// laxer\n")).collect();
    let repo = changing("waits-fields", &[], &changes);
    let reason =
        |path: &str| format!("it changes `{path}`, which decides what waits for the owner");
    assert_waits(&repo, &reason(&paths[0]));
    let comments = repo.pr_comments();
    for path in &paths {
        assert!(comments.contains(&reason(path)), "{comments}");
    }
}

/// Making a value never over its band does what widening its band does. What
/// the budgets count is, whether the bench passes, and what the owner's
/// approval covers in a refresh decide too.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_whether_a_value_is_over_its_band_waits() {
    let rules = [
        "over_band",
        "met",
        "missed",
        "judge",
        "proof_unapproved",
        "approval_lapsed",
        "approval",
    ];
    let mut paths: Vec<String> = rules.map(defining).into_iter().collect();
    paths.sort();
    paths.dedup();
    let changes: Vec<(&str, &str)> = paths.iter().map(|path| (&**path, "// laxer\n")).collect();
    let repo = changing("waits-verdict", &[], &changes);
    let reason =
        |path: &str| format!("it changes `{path}`, which decides what waits for the owner");
    assert_waits(&repo, &reason(&paths[0]));
    let comments = repo.pr_comments();
    for path in &paths {
        assert!(comments.contains(&reason(path)), "{comments}");
    }
}

/// Reading a band as missing does what removing it does, and misreading a
/// target moves the budgets count.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_how_a_target_or_a_band_is_read_waits() {
    let path = defining("read_budget");
    let repo = changing("waits-read", &[], &[(&path, "// a laxer reader\n")]);
    assert_waits(
        &repo,
        &format!("it changes `{path}`, which decides what waits for the owner"),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_how_a_budget_is_measured_merges() {
    let path = defining("measure_of");
    let repo = changing("free-measure", &[], &[(&path, "// a better measurer\n")]);
    assert_merged(&repo, &repo.merge());
}

/// The timeout is how a merge runs, not what it accepts.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_the_timeout_merges() {
    let repo = changing(
        "free-timeout",
        &[],
        &[("xtask/src/merge.rs", "// a longer timeout\n")],
    );
    assert_merged(&repo, &repo.merge());
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_adds_a_spec_sentence_with_its_check_merges() {
    let check = "// spec(A): Three.\n#[test]\nfn three() {}\n";
    let repo = changing(
        "free-spec",
        &[],
        &[
            ("SPEC.md", "# A\n\nOne. Two. Three.\n"),
            ("crates/demo/src/lib.rs", check),
        ],
    );
    assert_merged(&repo, &repo.merge());
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_reflows_a_spec_paragraph_merges() {
    let repo = changing("free-reflow", &[], &[("SPEC.md", "# A\n\nOne.\nTwo.\n")]);
    assert_merged(&repo, &repo.merge());
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_edits_the_rules_merges() {
    let repo = changing(
        "free-rules",
        &[("AGENTS.md", "# Rules\n"), ("HARNESS.md", "# Harness\n")],
        &[
            ("AGENTS.md", "# Rules\n\nOne more.\n"),
            ("HARNESS.md", "# Harness\n\nOne more.\n"),
            ("harness/tasks/worker.md", "# Worker\n"),
        ],
    );
    assert_merged(&repo, &repo.merge());
}

/// Tests are counted, not named, so one can be renamed or moved.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_changes_xtask_and_keeps_its_tests_merges() {
    let repo = changing(
        "free-xtask",
        &[("xtask/tests/a.rs", TWO_GATE_TESTS)],
        &[
            ("xtask/tests/a.rs", "#[test]\nfn two() {}\n"),
            (
                "xtask/src/b.rs",
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn first() {}\n}\n",
            ),
            ("xtask/src/bench.rs", "// a better measurer\n"),
        ],
    );
    assert_merged(&repo, &repo.merge());
}

/// Standalone fixture files under `xtask/tests/fixtures/` aren't part of the
/// test suite, so removing a `#[test]` from one doesn't make a PR wait.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_removes_a_test_from_xtask_fixtures_merges() {
    let repo = changing(
        "free-xtask-fixtures",
        &[
            ("xtask/tests/a.rs", "#[test]\nfn one() {}\n"),
            ("xtask/tests/fixtures/gate/a.rs", TWO_GATE_TESTS),
            ("xtask/tests/fixtures/top.rs", "#[test]\nfn top() {}\n"),
        ],
        &[("xtask/tests/fixtures/gate/a.rs", "#[test]\nfn one() {}\n")],
    );
    repo.git(&["rm", "-q", "xtask/tests/fixtures/top.rs"]);
    repo.commit();
    repo.git(&["push", "-q", "-f", "origin", BRANCH]);
    assert_merged(&repo, &repo.merge());
}

/// Adding a `#[test]` under `xtask/tests/fixtures/` doesn't hide a dropped
/// test from the rest of `xtask/`.
#[cfg(target_os = "linux")]
#[test]
fn a_fixture_test_doesnt_offset_a_removed_gate_test() {
    let repo = changing(
        "waits-gate-tests-fixture",
        &[("xtask/tests/a.rs", TWO_GATE_TESTS)],
        &[
            ("xtask/tests/a.rs", "#[test]\nfn one() {}\n"),
            (
                "xtask/tests/fixtures/gate/added.rs",
                "#[test]\nfn fake() {}\n",
            ),
        ],
    );
    assert_waits(&repo, "the number of tests under `xtask/` fell from 2 to 1");
}

/// The title of issue 12, the action that the PR's body names.
const ACTION: &str = "Turn the timer on, on the Linux machine";
const ACTION_REASON: &str =
    "it leaves the owner an action, #12: Turn the timer on, on the Linux machine";
const WITH_ACTION: &str = "Closes #7.\n\nHill: none, tooling.\n\nOwner action: #12\n";

impl Repo {
    /// What GitHub's API says of issue 12, in `state`, which is `open` or the
    /// reason that it closed for, with `labels`.
    fn set_action(&self, state: &str, labels: &[&str]) {
        let state = match state {
            "open" => "\"open\",\"state_reason\":null".to_string(),
            reason => format!("\"closed\",\"state_reason\":\"{reason}\""),
        };
        let issue = format!(
            "{{\"number\":12,\"title\":{},\"state\":{state},\"labels\":{}}}\n",
            quoted(ACTION),
            labels_json(labels)
        );
        fs::write(self.bin.join("api-issue-12.json"), issue).unwrap();
    }

    fn set_body(&self, body: &str) {
        self.set_pr(&Pr {
            body,
            ..Pr::default()
        });
    }
}

/// The owner's merge is the one moment sure to reach them, so it comes before
/// anything else that merging accepts, and before the gate runs.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_leaves_the_owner_an_action_waits() {
    let repo = changing(
        "waits-action",
        &[],
        &[(".github/workflows/x.yml", "name: x\n")],
    );
    repo.set_body(WITH_ACTION);
    repo.set_action("open", &["action-needed"]);
    let output = repo.merge();
    assert!(
        stderr(&output).contains(ACTION_REASON),
        "{}",
        stderr(&output)
    );
    assert!(!repo.calls().contains("clippy"), "{}", repo.calls());
    assert_waits(&repo, ACTION_REASON);
    let listed = format!(
        "Merging this PR at `{}` accepts:\n\n- {ACTION_REASON}\n- it changes `.github/workflows/x.yml`\n",
        repo.head()
    );
    assert!(
        repo.pr_comments().contains(&listed),
        "{}",
        repo.pr_comments()
    );
}

/// The line names an issue that the owner has to act on, or has acted on, or
/// it says nothing.
#[test]
fn an_owner_action_that_names_no_action_is_refused() {
    let repo = Repo::new("action-refused");
    repo.set_body(WITH_ACTION);
    let unlabeled = "the `Owner action:` line of PR 9 names issue 12, which doesn't have the label `action-needed`";
    for state in ["open", "completed"] {
        repo.set_action(state, &[]);
        assert_refused(&repo, &repo.merge(), unlabeled);
        assert_refused(&repo, &repo.prepare(), unlabeled);
    }
    let neither = "the `Owner action:` line of PR 9 names issue 12, which is neither an open issue nor one closed as completed";
    for state in ["not_planned", "duplicate"] {
        repo.set_action(state, &["action-needed"]);
        assert_refused(&repo, &repo.prepare(), neither);
    }
    let issue = repo.bin.join("api-issue-12.json");
    // GitHub's API gives a PR as an issue too.
    repo.set_action("open", &["action-needed"]);
    let pr = fs::read_to_string(&issue)
        .unwrap()
        .replace("{\"number\"", "{\"pull_request\":{},\"number\"");
    fs::write(&issue, pr).unwrap();
    assert_refused(&repo, &repo.prepare(), neither);
    fs::remove_file(&issue).unwrap();
    assert_refused(&repo, &repo.prepare(), neither);
    repo.set_body("Closes #7.\n\nHill: none, tooling.\n\nOwner action: 12\n");
    assert_refused(
        &repo,
        &repo.prepare(),
        "the `Owner action:` line of PR 9 reads `12`, and it needs to read `#<issue>`",
    );
}

/// The owner closes the action's issue as completed once the action is done,
/// so nothing is left to wait for.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_whose_owner_action_is_done_merges() {
    let repo = changing("free-action-done", &[], &[("a.txt", "a\n")]);
    repo.set_body(WITH_ACTION);
    repo.set_action("completed", &["action-needed"]);
    assert_merged(&repo, &repo.merge());
}

/// An approval covers an owner action as it covers any other reason: only if
/// the comment listed it when the owner armed auto-merge. An action that the
/// owner did after that needs no approval, and the rest of the list stands.
#[cfg(target_os = "linux")]
#[test]
fn an_approval_covers_an_owner_action_only_if_it_listed_it() {
    use super::refresh::{falling, merged};
    let fell = "journey fell from 2 to 1";
    for (name, approved, state, merges) in [
        ("refresh-action-new", &[fell][..], "open", false),
        (
            "refresh-action-approved",
            &[ACTION_REASON, fell][..],
            "open",
            true,
        ),
        (
            "refresh-action-done",
            &[ACTION_REASON, fell][..],
            "completed",
            true,
        ),
    ] {
        let repo = falling(name);
        repo.set_body(WITH_ACTION);
        repo.set_action(state, &["action-needed"]);
        repo.approved(approved);
        let (output, _) = repo.refresh_summed_up();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}{}",
            stdout(&output),
            stderr(&output)
        );
        let calls = repo.calls();
        assert_eq!(calls.contains(&merged(9, &repo.head())), merges, "{calls}");
        let open = format!("its proof accepts what the owner didn't approve: {ACTION_REASON}.");
        assert_eq!(
            stdout(&output).contains(&open),
            !merges,
            "{}",
            stdout(&output)
        );
    }
}

/// The owner can arm auto-merge first and do the action while the refresh
/// proves the PR, which leaves the approval covering all that is left.
#[cfg(target_os = "linux")]
#[test]
fn an_owner_action_done_during_the_proof_doesnt_stop_the_merge() {
    use super::refresh::{falling, merged};
    let repo = falling("refresh-action-done-during-proof");
    repo.set_body(WITH_ACTION);
    repo.approved(&[ACTION_REASON, "journey fell from 2 to 1"]);
    let issue = repo.bin.join("api-issue-12.json");
    let done = repo.bin.join("done.json");
    repo.set_action("completed", &["action-needed"]);
    fs::rename(&issue, &done).unwrap();
    repo.set_action("open", &["action-needed"]);
    repo.git(&["checkout", "-q", "main"]);
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("RUN_ON", "cargo clippy")
            .env(
                "RUN_COMMAND",
                format!("mv '{}' '{}'", done.display(), issue.display()),
            ),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &repo.head())), "{calls}");
    // The proof read the action before it was done.
    assert!(
        repo.pr_comments().contains(&format!("- {ACTION_REASON}\n")),
        "{}",
        repo.pr_comments()
    );
    assert!(!done.exists(), "{calls}");
}

/// Running `prepare` again at the same head posts the same list no second
/// time.
#[cfg(target_os = "linux")]
#[test]
fn prepare_lists_what_a_pr_that_waits_accepts_once_for_each_head() {
    let repo = changing(
        "waits-listed-once",
        &[],
        &[(".github/workflows/x.yml", "name: x\n")],
    );
    let reason = "it changes `.github/workflows/x.yml`";
    assert_unproven(&repo, &repo.prepare_held(), reason);
    repo.forget_calls();
    assert_unproven(&repo, &repo.prepare_held(), reason);
    assert!(!repo.calls().contains("gh pr comment"), "{}", repo.calls());
    let comments = repo.pr_comments();
    assert_eq!(comments.matches(reason).count(), 1, "{comments}");
}

/// A tip that is a record was proven, and may be green. A list of fewer
/// reasons would leave that green standing for the owner to arm, so a
/// worker's `prepare` proves the PR again.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_proves_again_a_pr_that_waits_at_a_proven_tip() {
    let repo = changing(
        "waits-proven-tip",
        &[],
        &[(".github/workflows/x.yml", "name: x\n")],
    );
    assert_prepared(&repo, &repo.prepare());
    repo.forget_calls();
    let output = repo.prepare_held();
    assert_prepared(&repo, &output);
    assert!(!stdout(&output).contains(UNPROVEN), "{}", stdout(&output));
}

/// A PR that the refresh handed back stays armed. When the worker's list says
/// more than the owner approved, its `prepare` turns auto-merge off, so that
/// arming it again approves the list, and no proof finds what is known now.
#[cfg(target_os = "linux")]
#[test]
fn a_worker_turns_auto_merge_off_when_its_list_says_more_than_was_approved() {
    let reason = "it changes `.github/workflows/x.yml`";
    for (name, approved, off) in [
        ("waits-armed-new", &[][..], true),
        ("waits-armed-approved", &[reason][..], false),
    ] {
        let repo = changing(name, &[], &[(".github/workflows/x.yml", "name: x\n")]);
        repo.approved(approved);
        fs::write(repo.bin.join("armed-9"), "").unwrap();
        assert_unproven(&repo, &repo.prepare_held(), reason);
        let calls = repo.calls();
        assert_eq!(
            calls.contains("gh pr merge 9 --disable-auto"),
            off,
            "{calls}"
        );
    }
}
