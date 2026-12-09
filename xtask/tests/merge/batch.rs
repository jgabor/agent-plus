//! Batches: the merge that holds the slot proves up to 3 queued merges with
//! its own PR, in one proof, and squashes each in queue order, as HARNESS.md's
//! merge sequence says.

use super::*;

/// `xtask`, whose proof stands in for cargo's work, for each run of a test.
fn xtask(repo: &Repo) -> impl Fn() -> Command + '_ {
    move || standing_in(repo)
}

/// How many proofs ran. Each runs the format check once.
fn proofs(repo: &Repo) -> usize {
    repo.calls().matches("cargo fmt --all").count()
}

/// Each commit on the origin's `main` after `before`, oldest first.
fn squashes(repo: &Repo, before: &str) -> Vec<String> {
    let range = format!("{before}..refs/heads/main");
    let listed = repo.origin(&["rev-list", "--reverse", &range]);
    listed.lines().map(String::from).collect()
}

/// What each commit on `main` after `before` says, as `Squash PR 9`.
fn squashed(repo: &Repo, before: &str) -> Vec<String> {
    let range = format!("{before}..refs/heads/main");
    let listed = repo.origin(&["log", "--reverse", "--format=%s", &range]);
    listed.lines().map(String::from).collect()
}

/// The record that the head of `branch` adds, for `issue`.
fn record_on(repo: &Repo, branch: &str, issue: u64) -> String {
    let head = repo.head_of(branch);
    let path = format!("harness/ledger/{issue}.toml");
    let added = repo.origin(&["diff-tree", "--no-commit-id", "--name-only", "-r", &head]);
    assert_eq!(
        added, path,
        "the head of {branch} adds more than its record"
    );
    repo.origin(&["show", &format!("{head}:{path}")])
}

/// What was posted on `commit`, in order.
fn posted_on(repo: &Repo, commit: &str) -> Vec<String> {
    let posts = posts(repo).into_iter();
    posts
        .filter(|(on, _)| on == commit)
        .map(|(_, said)| said)
        .collect()
}

/// Two merges wait for the slot behind a third, each of a PR that passes
/// alone, and each with its own issue, which its own thread holds. The one in
/// the slot proves the three PRs in one proof, and squashes each in queue
/// order, each with its own record over its own level, rebased onto the
/// squash before it. The two that waited find their PRs merged, and end with
/// 0.
#[cfg(target_os = "linux")]
#[test]
fn queued_merges_are_proven_with_the_merge_in_the_slot_and_squashed_in_order() {
    let repo = Repo::new("batch");
    let held = ["auto:merge", "in-progress"];
    repo.set_held_issue(&held, "a", LIVE);
    let joining = [(10, "8-y", "b"), (11, "6-w", "c")];
    for (number, branch, thread) in joining {
        let closes = [number];
        repo.other_pr(
            number,
            branch,
            &Pr {
                closes: &closes,
                ..Pr::default()
            },
        );
        repo.set_issue_of(number, &held, Some(thread));
    }
    let before = repo.origin(&["rev-parse", "refs/heads/main"]);
    let fetched: Vec<String> = joining
        .iter()
        .map(|(_, branch, _)| repo.head_of(branch))
        .collect();
    let (first, then) = during_with(
        &repo,
        &xtask(&repo),
        &["merge", "9", "--thread", "a"],
        &[
            &["merge", "10", "--thread", "b"],
            &["merge", "11", "--thread", "c"],
        ],
        || {},
    );
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    for (output, (number, _, _)) in then.iter().zip(joining) {
        assert_eq!(output.status.code(), Some(0), "{}", stderr(output));
        let merged = format!("merge: PR {number} is already merged");
        assert!(stdout(output).contains(&merged), "{}", stdout(output));
    }
    let calls = repo.calls();
    assert_eq!(proofs(&repo), 1, "{calls}");
    assert_eq!(
        squashed(&repo, &before),
        ["Squash PR 9", "Squash PR 10", "Squash PR 11"]
    );
    let squashes = squashes(&repo, &before);
    let levels = [(BRANCH, 7), ("8-y", 10), ("6-w", 11)];
    let mut tops = Vec::new();
    let mut commit = String::new();
    for (at, (branch, issue)) in levels.into_iter().enumerate() {
        let head = repo.head_of(branch);
        assert_eq!(repo.tree(&squashes[at]), repo.tree(&head), "{branch}");
        let below = if at == 0 { &before } else { &squashes[at - 1] };
        let record = record_on(&repo, branch, issue);
        commit = repo.origin(&["rev-parse", &format!("{head}~1")]);
        assert_eq!(repo.origin(&["rev-parse", &format!("{commit}~1")]), *below);
        for field in [
            format!("commit = \"{commit}\""),
            format!("base = \"{below}\""),
            "prs = [9, 10, 11] }".to_string(),
        ] {
            assert!(record.contains(&field), "{field}\n{record}");
        }
        let top = record.split("batch = { top = \"").nth(1).unwrap();
        tops.push(top[..top.find('"').unwrap()].to_string());
        let green = posted_on(&repo, &head);
        assert!(
            green
                .last()
                .is_some_and(|said| said.starts_with("success spec ")),
            "{branch}: {green:?}"
        );
    }
    // The head that was gated is the top level, which the last PR's commit
    // is, rebased onto the squashes, with the records of the PRs before it.
    assert!(tops.iter().all(|top| *top == tops[0]), "{tops:?}");
    let differs = repo.git(&["diff", "--name-only", &tops[0], &commit]);
    assert_eq!(
        differs.trim_end(),
        "harness/ledger/10.toml\nharness/ledger/7.toml"
    );
    for head in &fetched {
        let said = posted_on(&repo, head);
        assert!(
            said.contains(&"pending Proving: in PR 9's batch".to_string()),
            "{said:?}\n{calls}"
        );
    }
}

/// A batch whose proof fails splits. The merge in the slot proves its own PR
/// alone, and merges it. Each of the others is proven alone by its own run,
/// which merges the one that passes, and fails the one that removed a check,
/// with its own reason. Neither joins a batch again at that head.
#[cfg(target_os = "linux")]
#[test]
fn a_batch_whose_proof_fails_proves_each_pr_alone() {
    let repo = changing(
        "batch-split",
        &[("crates/demo/src/lib.rs", CHECK_ONE)],
        &[(JOURNEY_READS, "x\n")],
    );
    let failing = Pr {
        closes: &[10],
        ..Pr::default()
    };
    let removed = [("crates/demo/src/lib.rs", NO_CHECK)];
    repo.other_pr_with(10, "8-y", &failing, &removed);
    repo.other_pr(
        11,
        "6-w",
        &Pr {
            closes: &[11],
            ..Pr::default()
        },
    );
    for number in [10, 11] {
        repo.set_issue_of(number, &["auto:merge"], None);
    }
    let before = repo.origin(&["rev-parse", "refs/heads/main"]);
    let fetched = [repo.head_of("8-y"), repo.head_of("6-w")];
    let (first, then) = during_with(
        &repo,
        &xtask(&repo),
        &["merge", "9"],
        &[&["merge", "10"], &["merge", "11"]],
        || {},
    );
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let [failed, passed] = &then[..] else {
        panic!("two waited")
    };
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(failed));
    assert!(
        stdout(failed).contains("fail checks-kept"),
        "{}",
        stdout(failed)
    );
    assert_eq!(passed.status.code(), Some(0), "{}", stderr(passed));
    let calls = repo.calls();
    // The batch's, and then each PR's alone.
    assert_eq!(proofs(&repo), 4, "{calls}");
    assert_eq!(squashed(&repo, &before), ["Squash PR 9", "Squash PR 11"]);
    for (branch, issue) in [(BRANCH, 7), ("6-w", 11)] {
        let record = record_on(&repo, branch, issue);
        assert!(!record.contains("batch ="), "{record}");
    }
    assert_eq!(repo.head_of("8-y"), fetched[0]);
    for head in &fetched {
        let said = posted_on(&repo, head);
        let split = [
            "pending Proving: in PR 9's batch".to_string(),
            "pending Waiting: the merge slot".to_string(),
        ];
        assert!(said.windows(2).any(|two| two == split), "{said:?}\n{calls}");
    }
    let said = posted_on(&repo, &fetched[0]);
    assert_eq!(said.last().unwrap(), "failure Failed: checks-kept");
}

/// A PR that waits for the owner never merges in a batch. The merge in the
/// slot passes over a queued `prepare`, and over a queued `merge` whose branch
/// came to wait for the owner after its check before the slot, and takes the
/// next `merge` into its batch. That `prepare` proves its PR alone, and the
/// `merge` of the PR that waits fails it with `fail owner`.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_waits_for_the_owner_never_merges_in_a_batch() {
    let repo = Repo::new("batch-owner");
    let others = [(10, "8-y"), (11, "6-w"), (12, "5-v")];
    for (number, branch) in others {
        let closes = [number];
        repo.other_pr(
            number,
            branch,
            &Pr {
                closes: &closes,
                ..Pr::default()
            },
        );
        repo.set_issue_of(number, &["auto:merge"], None);
    }
    let before = repo.origin(&["rev-parse", "refs/heads/main"]);
    let (first, then) = during_with(
        &repo,
        &xtask(&repo),
        &["merge", "9"],
        &[&["prepare", "10"], &["merge", "11"], &["merge", "12"]],
        || repo.change_other("6-w", ".github/workflows/x.yml", "name: x\n"),
    );
    assert_eq!(first.status.code(), Some(0), "{}", stderr(&first));
    let [prepared, waits, joined] = &then[..] else {
        panic!("three waited")
    };
    assert_eq!(prepared.status.code(), Some(0), "{}", stderr(prepared));
    assert!(
        stdout(prepared).contains("prepare: PR 10 is ready to merge"),
        "{}",
        stdout(prepared)
    );
    assert_eq!(waits.status.code(), Some(1), "{}", stderr(waits));
    assert!(stdout(waits).contains("fail owner"), "{}", stdout(waits));
    assert_eq!(joined.status.code(), Some(0), "{}", stderr(joined));
    let calls = repo.calls();
    assert_eq!(squashed(&repo, &before), ["Squash PR 9", "Squash PR 12"]);
    // The batch's, and then the `prepare`'s.
    assert_eq!(proofs(&repo), 2, "{calls}");
    let record = record_on(&repo, "5-v", 12);
    assert!(record.contains("prs = [9, 12] }"), "{record}");
    for branch in ["8-y", "6-w"] {
        let said = posted_on(&repo, &repo.head_of(branch));
        assert!(
            !said.iter().any(|said| said.contains("batch")),
            "{branch}: {said:?}"
        );
    }
}
