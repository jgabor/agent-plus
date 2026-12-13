//! The `## Score` section that a passing proof writes in the PR's body.

use super::*;

/// A body as a worker wrote it before `merge` and `prepare` wrote the
/// section, with lines that programs read in the section and after it.
const WRITTEN: &str = "## Problem\nP.\n\n## Change\nC.\n\n## Score\nspec 1082, level\n\nHill: none, tooling.\nBudget reason: none.\n\n## Decisions\nD.\n\n<details>\n<summary>Proof and review</summary>\n\n## Proof\nR.\n\n</details>\n\nCloses #7.\n\nCreated with a model in a harness.\n";

/// `main`'s record proves no promise, and meets its one budget with a target.
/// The branch adds a check of a promise, where no budget is measured.
fn raising(name: &str) -> Repo {
    let base = record(0, 1, "version_ms = 1\n");
    let budgets = "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\ntarget = 150.0\nband_pct = 20.0\nband_abs = 25.0\n";
    let repo = Repo::with(
        name,
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets),
        ],
        &[
            (JOURNEY_READS, "x\n"),
            ("crates/demo/tests/one.rs", CHECK_ONE),
        ],
    );
    repo.set_pr(&Pr {
        body: WRITTEN,
        ..Pr::default()
    });
    repo
}

/// It goes in before the green, so that a green PR always has it.
#[track_caller]
fn assert_scored_before_green(repo: &Repo, scored: &str) {
    assert_eq!(
        repo.edited_body(9).as_deref(),
        Some(scored),
        "{}",
        repo.calls()
    );
    let calls = repo.calls();
    let edited = calls.find("gh pr edit 9 --body-file -");
    assert!(edited.is_some(), "{calls}");
    assert!(edited < calls.find("state=success"), "{calls}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_passing_proof_writes_the_score_in_place_of_what_was_there() {
    let scored = WRITTEN.replace(
        "spec 1082, level",
        "spec 0 -> 1 of 2, journey 1 of 1, budgets 1 of 1",
    );
    for command in ["merge", "prepare"] {
        let repo = raising(&format!("score-{command}"));
        let output = repo.xtask(&[command, "9"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_scored_before_green(&repo, &scored);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_body_without_a_score_gets_one_after_the_change() {
    let repo = Repo::new("score-added");
    let body = "## Problem\nP.\n\n## Change\nC.\n\n## Decisions\nD.\n\nHill: none, tooling.\n\nCloses #7.\n";
    repo.set_pr(&Pr {
        body,
        ..Pr::default()
    });
    assert_prepared(&repo, &repo.prepare());
    let scored = body.replace(
        "## Decisions",
        "## Score\nspec 0 -> 0 of 2, journey 1 of 1, budgets 0 of 0\n\n## Decisions",
    );
    assert_scored_before_green(&repo, &scored);
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_proof_leaves_the_body_as_it_was() {
    let repo = Repo::new("score-failed");
    repo.set_pr(&Pr {
        body: WRITTEN,
        ..Pr::default()
    });
    repo.change_branch("crates/demo/src/lib.rs", "pub  fn f( ) {}\n");
    let output = repo.prepare();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        last_post(&repo).starts_with("failure Failed: "),
        "{}",
        repo.calls()
    );
    assert_eq!(repo.edited_body(9), None, "{}", repo.calls());
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_whose_body_changed_during_the_ledger_push_is_refused() {
    for command in ["merge", "prepare"] {
        let repo = Repo::new(&format!("body-changed-during-push-{command}"));
        repo.set_next_pr(&Pr {
            body: "Closes #7.\n\nHill: none, something else.\n",
            ..Pr::default()
        });
        let swap = format!("cp '{0}/pr-next.json' '{0}/pr.json'", repo.bin.display());
        let output = repo.output(
            repo.command(env!("CARGO_BIN_EXE_xtask"))
                .args([command, "9"])
                .env("RUN_ON", "git push")
                .env("RUN_COMMAND", &swap),
        );
        let calls = repo.calls();
        assert_eq!(
            output.status.code(),
            Some(1),
            "stdout: {}\nstderr: {}",
            stdout(&output),
            stderr(&output)
        );
        let why =
            "PR 9 changed during the merge, and the checks read what it said before. Run it again";
        assert!(stderr(&output).contains(why), "{}", stderr(&output));
        assert!(calls.contains("git push"), "{calls}");
        assert!(!calls.contains("state=success"), "{calls}");
        assert!(!calls.contains("gh pr merge"), "{calls}");
        assert_eq!(repo.edited_body(9), None, "{calls}");
        assert_eq!(
            posts(&repo).pop().unwrap(),
            (repo.head(), format!("failure {why}"))
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_body_that_already_has_the_score_the_merge_writes_is_accepted() {
    let repo = Repo::new("body-has-score-on-retry");
    let scored = format!(
        "{}\n## Score\nspec 0 -> 0 of 2, journey 1 of 1, budgets 0 of 0\n",
        Pr::default().body
    );
    repo.set_next_pr(&Pr {
        body: &scored,
        ..Pr::default()
    });
    let swap = format!("cp '{0}/pr-next.json' '{0}/pr.json'", repo.bin.display());
    let output = repo.merge_running("git push", &swap);
    assert_merged(&repo, &output);
    assert_eq!(repo.edited_body(9), None, "{}", repo.calls());
}
