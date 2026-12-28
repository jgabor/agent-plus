//! PRs that their workers handed over: the hand-over, and the refresh that
//! merges them in its turn, as HARNESS.md's refresh says.

use super::refresh::{listed, unarmed};
use super::*;

/// A PR that a worker handed over, and the issue that it closes.
#[derive(Clone, Copy)]
struct Handed {
    pr: u64,
    branch: &'static str,
    issue: u64,
}

/// PR 9, as [`Repo::new`] makes it.
const NINE: Handed = Handed {
    pr: 9,
    branch: BRANCH,
    issue: 7,
};

const HELD: [&str; 2] = ["auto:merge", "in-progress"];

impl Repo {
    /// Another PR, whose branch writes `file`, a path and its content.
    fn another(&self, pr: u64, branch: &'static str, issue: u64, file: (&str, &str)) -> Handed {
        let says = Pr {
            closes: &[issue],
            ..Pr::default()
        };
        self.other_pr_with(pr, branch, &says, &[file]);
        Handed { pr, branch, issue }
    }

    /// Another PR that passes alone, as `another` makes it.
    fn passing(&self, pr: u64, branch: &'static str, issue: u64) -> Handed {
        self.another(pr, branch, issue, (&format!("{branch}.txt"), "x\n"))
    }

    /// Another PR, which fails alone on a `main` with [`CHECK_ONE`], because
    /// it removes that check.
    fn failing(&self, pr: u64, branch: &'static str, issue: u64) -> Handed {
        self.another(pr, branch, issue, ("crates/demo/src/lib.rs", NO_CHECK))
    }

    /// The owner changed the label of a handed-over PR's issue to `auto:pr`.
    #[cfg(target_os = "linux")]
    fn label_became_auto_pr(&self, one: Handed) {
        let issue = self.bin.join(format!("issue-{}.json", one.issue));
        let text = fs::read_to_string(&issue).unwrap();
        fs::write(&issue, text.replace("auto:merge", "auto:pr")).unwrap();
    }

    /// A commit on GitHub that `main` can move to, as another run's merge
    /// moves it.
    fn next_main(&self) -> String {
        let commit = self.git(&["commit-tree", "-p", "main", "-m", "moved", "main^{tree}"]);
        let commit = commit.trim();
        self.git(&[
            "push",
            "-q",
            "origin",
            &format!("{commit}:refs/heads/spare"),
        ]);
        commit.to_string()
    }

    /// What GitHub says once `handed` were handed over in this order, a
    /// second apart, and the owner armed `armed`, written to files whose names
    /// end in `suffix`. The rows of `gh pr list` are in the order of numbers.
    fn waits_in(&self, suffix: &str, handed: &[Handed], armed: &[Handed]) {
        let mut issues = Vec::new();
        let mut prs = Vec::new();
        for (at, one) in handed.iter().enumerate() {
            let Handed { pr, branch, issue } = *one;
            let body = format!(
                "<!-- status -->\n**State:** handed over\n**Handed over:** #{pr} at 2026-01-01T00:00:{at:02}Z\n**Thread:** {HOLDER}\n**Branch:** `{branch}`\n**Lease until:** 2026-01-01T12:00Z\n**Done:** all of it\n"
            );
            let comment = format!(
                "{{\"url\":\"https://github.com/o/r/issues/{issue}#issuecomment-{issue}00\",\"author\":{{\"login\":\"o\"}},\"body\":{}}}",
                quoted(&body)
            );
            let text = format!(
                "{{\"number\":{issue},\"state\":\"OPEN\",\"body\":\"\",\"labels\":{},\"comments\":[{comment}],\"subIssuesSummary\":{{\"total\":0}}}}\n",
                labels_json(&HELD)
            );
            fs::write(self.bin.join(format!("issue-{issue}.json")), text).unwrap();
            issues.push((issue, &HELD[..]));
            prs.push(unarmed(&listed(
                pr,
                branch,
                &self.head_of(branch),
                issue,
                false,
            )));
        }
        for one in armed {
            self.set_issue_of(one.issue, &["auto:merge", "land-needed"], None);
            issues.push((one.issue, &["auto:merge", "land-needed"]));
            prs.push(listed(
                one.pr,
                one.branch,
                &self.head_of(one.branch),
                one.issue,
                false,
            ));
            fs::write(self.bin.join(format!("armed-{}", one.pr)), "").unwrap();
        }
        let issues: Vec<String> = issues
            .iter()
            .map(|(number, labels)| {
                format!(
                    "{{\"number\":{number},\"title\":\"t\",\"labels\":{},\"isPinned\":false}}",
                    labels_json(labels)
                )
            })
            .collect();
        prs.sort();
        for (name, rows) in [("issues", issues), ("prs", prs)] {
            fs::write(
                self.bin.join(format!("{name}{suffix}.json")),
                format!("[{}]\n", rows.join(",")),
            )
            .unwrap();
        }
        // The fake says of a PR with no branch of its own what it says of PR 9.
        fs::write(self.bin.join("branch-9"), BRANCH).unwrap();
    }

    fn waits(&self, handed: &[Handed], armed: &[Handed]) {
        self.waits_in("", handed, armed);
    }

    /// A hook's command that makes GitHub say what [`Repo::waits_in`] wrote
    /// for this suffix.
    fn lists(&self, suffix: &str) -> String {
        let bin = self.bin.display();
        format!(
            "mv '{bin}/prs{suffix}.json' '{bin}/prs.json'; mv '{bin}/issues{suffix}.json' '{bin}/issues.json'"
        )
    }

    /// A refresh from a checkout of `main`, whose proofs stand in for cargo.
    fn refreshed(&self, on: &str, command: &str) -> Output {
        self.git(&["checkout", "-q", "main"]);
        self.output(
            standing_in(self)
                .arg("refresh")
                .env("RUN_ON", on)
                .env("RUN_COMMAND", command),
        )
    }

    fn refreshed_once(&self) -> Output {
        self.refreshed("", "")
    }

    /// The status comment of `issue`, as the last edit left it.
    fn status_comment(&self, issue: u64) -> Option<String> {
        fs::read_to_string(self.bin.join(format!("comment-{issue}00"))).ok()
    }

    /// The numbers of the PRs squashed onto `main` after `before`, in order.
    fn squashed(&self, before: &str) -> Vec<u64> {
        let range = format!("{before}..refs/heads/main");
        self.origin(&["log", "--reverse", "--format=%s", &range])
            .lines()
            .map(|said| said.strip_prefix("Squash PR ").unwrap().parse().unwrap())
            .collect()
    }

    fn main(&self) -> String {
        self.origin(&["rev-parse", "refs/heads/main"])
    }

    /// How many proofs of PRs ran. Each runs the format check once, and so
    /// does the gate of `main`.
    fn proofs(&self, output: &Output) -> usize {
        self.calls().matches("cargo fmt --all").count() - mains(output)
    }
}

/// How often the refresh proved `main`.
fn mains(output: &Output) -> usize {
    stdout(output).matches("refresh: proving `main`").count()
}

#[track_caller]
fn assert_code(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}{}",
        stdout(output),
        stderr(output)
    );
}

/// The issue went back to a worker: it isn't in progress, and its status
/// comment says why, and names the branch.
#[track_caller]
fn assert_handed_back(repo: &Repo, one: Handed, why: &str) {
    let calls = repo.calls();
    assert!(
        calls.contains(&unlabels(one.issue, "in-progress")),
        "{calls}"
    );
    assert!(!calls.contains(&closes(one.issue)), "{calls}");
    let status = repo.status_comment(one.issue).expect(&calls);
    assert!(status.contains("**State:** parked\n"), "{status}");
    let said = format!("**Handed back:** #{}: {why}", one.pr);
    assert!(status.contains(&said), "{status}");
    assert!(!status.contains("**Handed over:**"), "{status}");
    let branch = format!("**Branch:** `{}`\n", one.branch);
    assert!(status.contains(&branch), "{status}");
    assert!(status.contains("**Done:** all of it\n"), "{status}");
}

/// The issue is still handed over.
#[track_caller]
fn assert_keeps_its_place(repo: &Repo, one: Handed) {
    let calls = repo.calls();
    assert!(
        !calls.contains(&format!("/issues/{}/labels", one.issue)),
        "{calls}"
    );
    assert_eq!(repo.status_comment(one.issue), None, "{calls}");
}

fn closes(issue: u64) -> String {
    format!("gh api -X PATCH repos/{{owner}}/{{repo}}/issues/{issue} -f state=closed")
}

/// Five PRs, which is one more than a batch holds, so they take 2 proofs, as
/// five queued merges do in `batch.rs`.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_handed_over_prs_in_batches_in_the_order_they_came() {
    let repo = Repo::new("handed-order");
    let order = [
        repo.passing(13, "4-u", 4),
        NINE,
        repo.passing(12, "5-v", 5),
        repo.passing(10, "8-y", 8),
        repo.passing(11, "6-w", 6),
    ];
    repo.waits(&order, &[]);
    let (before, ahead) = (repo.main(), repo.head_of("8-y"));
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [13, 9, 12, 10, 11]);
    assert_eq!(repo.proofs(&output), 2, "{}", repo.calls());
    assert_eq!(mains(&output), 0);
    let calls = repo.calls();
    for one in order {
        assert!(
            calls.contains(&unlabels(one.issue, "in-progress")),
            "{calls}"
        );
        assert!(calls.contains(&closes(one.issue)), "{calls}");
        let row = format!("| #{} | merged | ", one.pr);
        assert_eq!(
            stdout(&output).matches(&row).count(),
            1,
            "{}",
            stdout(&output)
        );
    }
    let place = (ahead, "pending Queued, 3 PRs ahead".to_string());
    assert!(posts(&repo).contains(&place), "{calls}");
    assert!(!calls.contains("gh pr comment"), "{calls}");
}

/// The batch splits, and then each PR is proven alone, so three PRs take 4
/// proofs, as three queued merges do in `batch.rs`. Only the one that fails
/// goes back to a worker.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_pr_that_fails_goes_back_to_a_worker() {
    let repo = changing(
        "handed-fails",
        &[("crates/demo/src/lib.rs", CHECK_ONE)],
        &[(JOURNEY_READS, "x\n")],
    );
    let failing = repo.failing(10, "8-y", 8);
    let last = repo.passing(11, "6-w", 6);
    repo.waits(&[NINE, failing, last], &[]);
    let (before, head) = (repo.main(), repo.head_of("8-y"));
    let output = repo.refreshed_once();
    assert_code(&output, 1);
    assert_eq!(repo.squashed(&before), [9, 11]);
    assert_eq!(repo.proofs(&output), 4, "{}", repo.calls());
    assert_eq!(mains(&output), 1);
    assert_handed_back(&repo, failing, "Failed: checks-kept");
    assert_eq!(repo.head_of("8-y"), head);
    let comments = repo.pr_comments();
    assert!(comments.contains("Failed: checks-kept"), "{comments}");
    assert!(
        comments.contains("a worker takes it up again"),
        "{comments}"
    );
    for one in [NINE, last] {
        assert_eq!(repo.status_comment(one.issue), None);
    }
}

/// The machine can have failed since `main` passed, so a pass counts only
/// until `main` moves.
#[cfg(target_os = "linux")]
#[test]
fn a_failure_after_a_merge_proves_main_again() {
    let repo = changing(
        "handed-main-again",
        &[("crates/demo/src/lib.rs", CHECK_ONE)],
        &[(JOURNEY_READS, "x\n")],
    );
    let (ten, twelve) = (repo.failing(10, "8-y", 8), repo.failing(12, "5-v", 5));
    repo.waits(&[ten, NINE, twelve], &[]);
    let before = repo.main();
    let output = repo.refreshed_once();
    assert_code(&output, 1);
    assert_eq!(repo.squashed(&before), [9]);
    assert_eq!(mains(&output), 2, "{}", stdout(&output));
    for one in [ten, twelve] {
        assert_handed_back(&repo, one, "Failed: checks-kept");
    }
}

/// A `main` that failed says nothing about the newer `main` that a merge made,
/// so the next failure can be the change's. Until then, one proof of `main`
/// is enough for every PR that fails.
#[cfg(target_os = "linux")]
#[test]
fn a_failure_after_a_merge_proves_a_main_that_failed_again() {
    let repo = changing(
        "handed-main-failed-again",
        &[("crates/demo/src/lib.rs", CHECK_ONE)],
        &[(JOURNEY_READS, "x\n")],
    );
    let five = repo.passing(5, "3-a", 3);
    let ten = repo.passing(10, "8-y", 8);
    let twelve = repo.failing(12, "5-v", 5);
    repo.waits(&[ten, twelve], &[five, NINE]);
    // It needs no proof, so it merges while every proof fails.
    repo.set_green(&repo.head());
    let before = repo.main();
    let bin = repo.bin.display();
    let fails = format!("if [ ! -f '{bin}/merges' ]; then rm '{bin}/ran'; exit 1; fi");
    let output = repo.refreshed("cargo fmt --all", &fails);
    assert_code(&output, 1);
    assert_eq!(repo.squashed(&before), [9]);
    assert_eq!(mains(&output), 2, "{}", stdout(&output));
    assert_keeps_its_place(&repo, ten);
    assert_handed_back(&repo, twelve, "Failed: checks-kept");
}

/// Another run can merge a PR whenever the refresh doesn't hold the slot, as
/// while it proves `main`.
#[cfg(target_os = "linux")]
#[test]
fn a_failure_after_another_run_moved_main_proves_main_again() {
    let repo = Repo::new("handed-main-moved-again");
    let five = repo.passing(5, "3-a", 3);
    repo.waits(&[], &[five, NINE]);
    let elsewhere = repo.next_main();
    // Every proof fails, and `main` moves during the second, which is its own.
    let bin = repo.bin.display();
    let fails = format!(
        "rm '{bin}/ran'; echo >> '{bin}/proofs'; if [ $(wc -l < '{bin}/proofs') = 2 ]; then {}; fi; exit 1",
        repo.update_ref("refs/heads/main", &elsewhere)
    );
    let output = repo.refreshed("cargo fmt --all", &fails);
    assert_code(&output, 1);
    assert_eq!(repo.main(), elsewhere);
    assert_eq!(mains(&output), 2, "{}", stdout(&output));
}

/// A batch of handed-over PRs is one turn, and so is one PR that the owner
/// armed.
#[cfg(target_os = "linux")]
#[test]
fn armed_and_handed_over_prs_take_turns() {
    let repo = Repo::new("handed-turns");
    let armed = [repo.passing(5, "3-a", 3), repo.passing(6, "2-b", 2)];
    let handed = [
        NINE,
        repo.passing(10, "8-y", 8),
        repo.passing(11, "6-w", 6),
        repo.passing(12, "5-v", 5),
        repo.passing(13, "4-u", 4),
    ];
    repo.waits(&handed, &armed);
    let before = repo.main();
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [5, 9, 10, 11, 12, 6, 13]);
    let calls = repo.calls();
    assert!(
        calls.contains(&super::refresh::merged(5, &repo.head_of("3-a"))),
        "{calls}"
    );
}

/// PR 10 is handed over while the first of two armed PRs is proven, so only
/// the PR ahead of it, and the one in the slot, merge before it.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_handed_over_during_a_run_waits_only_for_those_ahead() {
    let repo = Repo::new("handed-during");
    let armed = [repo.passing(5, "3-a", 3), repo.passing(6, "2-b", 2)];
    let ten = repo.passing(10, "8-y", 8);
    repo.waits_in("-later", &[NINE, ten], &armed);
    repo.waits(&[NINE], &armed);
    let before = repo.main();
    let output = repo.refreshed("cargo fmt --all", &repo.lists("-later"));
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [5, 9, 10, 6]);
}

/// PR 10 is handed over while the run waits for the slot with PR 9, so it
/// joins PR 9's batch, as a queued merge did.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_handed_over_before_the_slot_is_free_joins_the_batch() {
    let repo = Repo::new("handed-joins");
    let ten = repo.passing(10, "8-y", 8);
    repo.waits(&[NINE], &[]);
    repo.waits_in("-later", &[NINE, ten], &[]);
    let before = repo.main();
    // It posts the PR's place after it lists it, and before its turn.
    let output = repo.refreshed("state=pending", &repo.lists("-later"));
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [9, 10]);
    assert_eq!(repo.proofs(&output), 1, "{}", repo.calls());
}

/// PR 9 goes back, and is fixed and handed over again while PR 10 is proven.
/// It waits only for those ahead of it, and so goes before PR 11. Its second
/// turn ends well, so the run also takes PR 12, which comes during it.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_handed_over_again_during_a_run_gets_its_turn() {
    let repo = Repo::new("handed-again");
    let (ten, eleven) = (repo.passing(10, "8-y", 8), repo.passing(11, "6-w", 6));
    let twelve = repo.passing(12, "5-v", 5);
    repo.waits_in("-last", &[ten, NINE, eleven, twelve], &[]);
    repo.waits_in("-later", &[ten, NINE, eleven], &[]);
    let bin = repo.bin.display();
    fs::copy(repo.bin.join("pr.json"), repo.bin.join("pr-fixed.json")).unwrap();
    fs::copy(
        repo.bin.join("issue-7.json"),
        repo.bin.join("issue-7-later.json"),
    )
    .unwrap();
    repo.waits_in("-between", &[ten], &[]);
    repo.waits(&[NINE, ten], &[]);
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    // PR 9's issue loses its label first, then PR 10's, once it merged, and
    // then PR 9's again.
    let changes = format!(
        "if [ -f '{bin}/twice' ]; then {}; elif [ -f '{bin}/once' ]; then : > '{bin}/twice'; rm '{bin}/ran'; {}; mv '{bin}/pr-fixed.json' '{bin}/pr.json'; mv '{bin}/issue-7-later.json' '{bin}/issue-7.json'; else : > '{bin}/once'; rm '{bin}/ran'; {}; fi",
        repo.lists("-last"),
        repo.lists("-later"),
        repo.lists("-between")
    );
    let before = repo.main();
    let output = repo.refreshed("labels/in-progress", &changes);
    assert_code(&output, 1);
    let comments = repo.pr_comments();
    let back = "The refresh couldn't merge this PR: a review of PR 9 requested changes";
    assert!(comments.contains(back), "{comments}");
    assert_eq!(repo.squashed(&before), [10, 9, 11, 12]);
}

/// A merge that a worker waits in when no other handed-over PR waits joins the
/// batch of the one that the refresh merges, as it joined another merge's.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_that_waits_behind_the_refresh_joins_its_batch() {
    let repo = Repo::new("handed-queued");
    repo.passing(10, "8-y", 8);
    repo.set_issue_of(8, &HELD, Some("b"));
    repo.waits(&[NINE], &[]);
    let before = repo.main();
    repo.git(&["checkout", "-q", "main"]);
    let merge: &[&str] = &["merge", "10", "--thread", "b"];
    let (refresh, then) = during_with(&repo, &|| standing_in(&repo), &["refresh"], &[merge], || {});
    assert_code(&refresh, 0);
    assert_code(&then[0], 0);
    let merged = "merge: PR 10 is already merged";
    assert!(stdout(&then[0]).contains(merged), "{}", stdout(&then[0]));
    assert_eq!(repo.squashed(&before), [9, 10]);
    assert_eq!(repo.proofs(&refresh), 1, "{}", repo.calls());
}

/// A proof that is killed splits no batch, so the first PR is proven alone
/// before anything is taken as its fault.
#[cfg(target_os = "linux")]
#[test]
fn a_batch_whose_proof_is_stopped_blames_no_pr() {
    let repo = Repo::new("handed-stopped");
    let ten = repo.passing(10, "8-y", 8);
    repo.waits(&[NINE, ten], &[]);
    let before = repo.main();
    let output = repo.refreshed("cargo fmt --all", "kill -9 \"$PPID\"; exit 9");
    assert_code(&output, 0);
    let alone = "refresh: the batch of PR 9 was stopped, so the PR is proven alone";
    assert!(stdout(&output).contains(alone), "{}", stdout(&output));
    assert_eq!(repo.squashed(&before), [9, 10]);
    assert_eq!(mains(&output), 0);
    assert_eq!(repo.proofs(&output), 3, "{}", repo.calls());
}

/// PR 9's issue refuses to lose its label, so the PR still waits. A PR that is
/// handed over later isn't taken before it, so that the run ends.
#[test]
fn a_run_whose_hand_back_failed_takes_no_later_pr() {
    let repo = Repo::new("handed-back-keeps");
    let ten = repo.passing(10, "8-y", 8);
    repo.waits(&[NINE], &[]);
    repo.waits_in("-later", &[NINE, ten], &[]);
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    fs::write(repo.bin.join("refuse-label-7"), "").unwrap();
    let output = repo.refreshed("labels/in-progress", &repo.lists("-later"));
    assert_code(&output, 1);
    assert_eq!(repo.proofs(&output), 0);
    assert_keeps_its_place(&repo, ten);
}

/// PR 9 keeps its place, and then the owner arms PR 11. It takes the next turn,
/// before PR 10, which the run knew. PR 12 is handed over at the same time, and
/// waits for the next run, so it isn't in PR 10's batch either.
#[cfg(target_os = "linux")]
#[test]
fn a_run_takes_a_pr_armed_after_another_kept_its_place() {
    let repo = Repo::new("handed-armed-later");
    let (ten, eleven) = (repo.passing(10, "8-y", 8), repo.passing(11, "6-w", 6));
    let twelve = repo.passing(12, "5-v", 5);
    repo.waits(&[NINE, ten], &[]);
    repo.waits_in("-later", &[NINE, ten, twelve], &[eleven]);
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    fs::write(repo.bin.join("refuse-label-7"), "").unwrap();
    let before = repo.main();
    let output = repo.refreshed("labels/in-progress", &repo.lists("-later"));
    assert_code(&output, 1);
    assert_eq!(repo.squashed(&before), [11, 10]);
    assert_eq!(repo.proofs(&output), 2, "{}", repo.calls());
    assert_keeps_its_place(&repo, twelve);
}

/// PR 9 is handed over again while the run waits for the slot with it, so it
/// goes after PR 10 now, in the same run.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_handed_over_again_before_the_slot_is_free_gets_its_new_turn() {
    let repo = Repo::new("handed-moved");
    let ten = repo.passing(10, "8-y", 8);
    repo.waits(&[NINE, ten], &[]);
    let issue = repo.bin.join("issue-7.json");
    let again = format!("sed -i 's/00:00:00Z/00:00:09Z/' '{}'", issue.display());
    let before = repo.main();
    let output = repo.refreshed("state=pending", &again);
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [10, 9]);
}

/// The next run starts with a PR that keeps its place, so this one takes no
/// PR that was handed over after it, which would then go first.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_pr_keeps_its_place_when_main_moves_during_its_proof() {
    let repo = Repo::new("handed-main-moves");
    let ten = repo.passing(10, "8-y", 8);
    repo.waits(&[NINE], &[]);
    repo.waits_in("-later", &[NINE, ten], &[]);
    let elsewhere = repo.next_main();
    let moves = format!(
        "{}; {}",
        repo.update_ref("refs/heads/main", &elsewhere),
        repo.lists("-later")
    );
    let output = repo.refreshed("cargo fmt --all", &moves);
    assert_code(&output, 1);
    let calls = repo.calls();
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert_keeps_its_place(&repo, NINE);
    assert_keeps_its_place(&repo, ten);
    assert!(!calls.contains("gh pr comment"), "{calls}");
    assert_eq!(mains(&output), 0);

    // The next run proves it first, with the one that came after it.
    fs::remove_file(repo.bin.join("ran")).unwrap();
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&elsewhere), [9, 10]);
}

/// A machine that can't prove `main` either says nothing about the PR.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_pr_keeps_its_place_when_main_can_not_be_proven() {
    let repo = Repo::new("handed-main-fails");
    repo.waits(&[NINE], &[]);
    let fails = format!("rm '{}'; exit 1", repo.bin.join("ran").display());
    let output = repo.refreshed("cargo fmt --all", &fails);
    assert_code(&output, 1);
    assert_eq!(mains(&output), 1);
    let kept = "refresh: PR 9 keeps its place, because `main` can't be proven on this machine";
    assert!(stdout(&output).contains(kept), "{}", stdout(&output));
    assert_keeps_its_place(&repo, NINE);
}

/// It leaves the PR as a worker's `prepare` does: unproven, with the list of
/// what merging it accepts, and the issue parked with `land-needed`.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_pr_that_came_to_wait_for_the_owner_is_parked() {
    let repo = Repo::new("handed-owner");
    let waits = repo.another(10, "8-y", 8, (".github/workflows/x.yml", "x\n"));
    repo.waits(&[waits, NINE], &[]);
    let (before, head) = (repo.main(), repo.head_of("8-y"));
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [9]);
    assert_eq!(repo.proofs(&output), 1);
    assert_handed_back(&repo, waits, "it waits for the owner: ");
    let calls = repo.calls();
    let labels = "gh api -X POST repos/{owner}/{repo}/issues/8/labels -f labels[]=land-needed";
    assert!(calls.contains(labels), "{calls}");
    let comments = repo.pr_comments();
    let list = format!("Merging this PR at `{head}` accepts:");
    assert!(comments.contains(&list), "{comments}");
    let last = posts(&repo).into_iter().rfind(|(on, _)| *on == head);
    assert_eq!(last.unwrap().1, "pending Waiting: the owner");
}

/// The owner merges a PR whose issue has `auto:pr`, so the refresh proves it
/// and leaves the merge to them.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_pr_whose_label_became_auto_pr_is_proven_and_parked() {
    let repo = Repo::new("handed-auto-pr");
    repo.waits(&[NINE], &[]);
    repo.label_became_auto_pr(NINE);
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    assert_left_prepared(&repo);
    assert_handed_back(&repo, NINE, "it waits for the owner: ");
    assert!(last_post(&repo).starts_with("success "));
}

/// The proof of `main` can take long, and nothing merges after a parked PR's
/// `prepare` failed, so other merges can go on.
#[cfg(target_os = "linux")]
#[test]
fn a_parked_pr_that_fails_holds_no_turn_while_main_is_proven() {
    let repo = Repo::new("handed-park-turn");
    repo.waits(&[NINE], &[]);
    repo.label_became_auto_pr(NINE);
    let states = repo.bin.join("states");
    // Every proof fails, and says first whether the turn is free. The first is
    // the PR's, and the second is `main`'s.
    let fails = format!(
        "if flock -n '{}' true; then echo free; else echo held; fi >> '{}'; rm '{}'; exit 1",
        repo.root.join(".git/xtask/turn.lock").display(),
        states.display(),
        repo.bin.join("ran").display()
    );
    let output = repo.refreshed("cargo fmt --all", &fails);
    assert_code(&output, 1);
    assert_eq!(mains(&output), 1, "{}", stdout(&output));
    assert_eq!(fs::read_to_string(&states).unwrap(), "held\nfree\n");
    assert_keeps_its_place(&repo, NINE);
}

/// A refusal that needs no proof is the change's, so it costs no proof of
/// `main` either.
#[test]
fn a_handed_over_pr_that_merge_would_refuse_goes_back_without_a_proof() {
    for (name, says, why) in [
        (
            "handed-review",
            Pr {
                reviews: &[("a", "CHANGES_REQUESTED")],
                ..Pr::default()
            },
            "a review of PR 9 requested changes",
        ),
        (
            "handed-hill",
            Pr {
                body: "Closes #7.\n\nHill: none\n",
                ..Pr::default()
            },
            "Failed: hill-line",
        ),
    ] {
        let repo = Repo::new(name);
        repo.set_pr(&says);
        repo.waits(&[NINE], &[]);
        let head = repo.head();
        let output = repo.refreshed_once();
        assert_code(&output, 1);
        assert_eq!(repo.proofs(&output), 0);
        assert_eq!(mains(&output), 0);
        assert_handed_back(&repo, NINE, why);
        let (on, said) = posts(&repo).pop().unwrap();
        assert_eq!(on, head);
        assert!(said.starts_with(&format!("failure {why}")), "{said}");
    }
}

/// The PR's comment says only what was done.
#[test]
fn a_failed_hand_back_does_not_say_that_the_issue_is_free() {
    let repo = Repo::new("handed-back-fails");
    repo.waits(&[NINE], &[]);
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    fs::write(repo.bin.join("refuse-label-7"), "").unwrap();
    let output = repo.refreshed_once();
    assert_code(&output, 1);
    let comments = repo.pr_comments();
    assert!(comments.contains("couldn't merge this PR"), "{comments}");
    assert!(!comments.contains("handed over any more"), "{comments}");
}

/// The branch was stacked on a change that `main` has now. A plain merge
/// conflicts, and the rebase drops the commit that `main` has.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_pr_whose_rebase_ends_its_conflict_merges() {
    let repo = Repo::new("handed-stacked");
    repo.change_branch(JOURNEY_READS, "y\n");
    // So that `main` has the same change in a commit of its own.
    repo.advance_main("later.txt", "x\n");
    repo.advance_main(JOURNEY_READS, "x\n");
    let merge = ["merge-tree", "--write-tree", "main", BRANCH];
    let merge = repo.command(real("git")).args(merge).output().unwrap();
    assert_eq!(merge.status.code(), Some(1), "{}", stdout(&merge));
    repo.waits(&[NINE], &[]);
    let before = repo.main();
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [9]);
}

/// Its merge would leave the issue that handed it over in progress.
#[test]
fn a_handed_over_pr_that_closes_another_issue_now_goes_back() {
    let repo = Repo::new("handed-closes");
    repo.waits(&[NINE], &[]);
    let prs = repo.bin.join("prs.json");
    let text = fs::read_to_string(&prs).unwrap();
    let another = text.replace("References\":[{\"number\":7", "References\":[{\"number\":8");
    assert_ne!(another, text);
    fs::write(&prs, another).unwrap();
    let output = repo.refreshed_once();
    assert_code(&output, 1);
    assert_eq!(repo.proofs(&output), 0);
    assert_handed_back(&repo, NINE, "PR 9 doesn't close #7 any more");
}

/// A PR that someone closed goes back, even while the run waits with it.
#[test]
fn a_handed_over_pr_that_was_closed_goes_back() {
    let repo = Repo::new("handed-closed");
    let bin = repo.bin.display();
    let closes = format!(": > '{bin}/closed-9'; echo '[]' > '{bin}/prs.json'");
    for (on, command) in [("state=pending", closes.as_str()), ("", "")] {
        repo.waits(&[NINE], &[]);
        if command.is_empty() {
            fs::write(repo.bin.join("prs.json"), "[]\n").unwrap();
        }
        let _ = fs::remove_file(repo.bin.join("comment-700"));
        let output = repo.refreshed(on, command);
        assert_code(&output, 1);
        assert_eq!(repo.proofs(&output), 0);
        assert_handed_back(&repo, NINE, "it was closed");
    }
}

/// A refresh that was stopped just after a squash leaves the issue handed
/// over. The next run ends it.
#[test]
fn a_handed_over_pr_that_merged_ends_its_hand_over() {
    let repo = Repo::new("handed-merged");
    repo.waits(&[NINE], &[]);
    fs::write(repo.bin.join("prs.json"), "[]\n").unwrap();
    fs::write(repo.bin.join("merged-9"), "").unwrap();
    let output = repo.refreshed_once();
    assert_code(&output, 0);
    let calls = repo.calls();
    assert!(calls.contains(&unlabels(7, "in-progress")), "{calls}");
    assert!(calls.contains(&closes(7)), "{calls}");
    assert_eq!(repo.proofs(&output), 0);
}

/// Someone merged it by hand once it closed another issue, so its own issue
/// isn't done.
#[test]
fn a_merged_pr_that_closed_another_issue_gives_its_own_back() {
    let repo = Repo::new("handed-merged-other");
    repo.waits(&[NINE], &[]);
    repo.set_pr(&Pr {
        closes: &[8],
        ..Pr::default()
    });
    fs::write(repo.bin.join("prs.json"), "[]\n").unwrap();
    fs::write(repo.bin.join("merged-9"), "").unwrap();
    let output = repo.refreshed_once();
    assert_code(&output, 1);
    assert_handed_back(&repo, NINE, "it merged, but it doesn't close #7");
    assert_eq!(repo.pr_comments(), "");
}

/// The owner takes PR 10 back while the run waits for the slot with PR 9, so
/// it doesn't merge in PR 9's batch.
#[cfg(target_os = "linux")]
#[test]
fn a_pr_that_is_taken_back_before_the_slot_is_free_joins_no_batch() {
    let repo = Repo::new("handed-taken-from-batch");
    let ten = repo.passing(10, "8-y", 8);
    repo.waits(&[NINE, ten], &[]);
    let issue = repo.bin.join("issue-8.json");
    let back = format!("sed -i 's/in-progress/x/' '{}'", issue.display());
    let before = repo.main();
    let output = repo.refreshed("state=pending", &back);
    assert_code(&output, 0);
    assert_eq!(repo.squashed(&before), [9]);
    assert_keeps_its_place(&repo, ten);
}

/// The owner can take a handed-over PR back while the run waits for the slot.
#[test]
fn a_pr_whose_issue_is_not_handed_over_any_more_is_left_as_it_is() {
    let repo = Repo::new("handed-taken-back");
    repo.waits(&[NINE], &[]);
    let issue = repo.bin.join("issue-7.json");
    let back = format!("sed -i 's/in-progress/x/' '{}'", issue.display());
    // It posts the PR's place after it lists it, and before its turn.
    let output = repo.refreshed("state=pending", &back);
    assert_code(&output, 0);
    let left = "refresh: PR 9 is left as it is, because this hand-over of it was taken back";
    assert!(stdout(&output).contains(left), "{}", stdout(&output));
    assert_keeps_its_place(&repo, NINE);
    assert_eq!(repo.proofs(&output), 0);
}

const HAND_OVER: [&str; 4] = ["hand-over", "9", "--thread", HOLDER];

#[test]
fn a_hand_over_records_its_place_and_runs_no_proof() {
    let repo = Repo::new("hand-over");
    repo.set_held_issue(&HELD, HOLDER, LIVE);
    let head = repo.head();
    let output = repo.xtask(&HAND_OVER);
    assert_code(&output, 0);
    let status = fs::read_to_string(repo.bin.join("comment-40")).unwrap();
    assert!(status.contains("**State:** handed over\n"), "{status}");
    assert!(status.contains("**Handed over:** #9 at 20"), "{status}");
    assert!(
        status.contains(&format!("**Thread:** {HOLDER}\n")),
        "{status}"
    );
    let calls = repo.calls();
    for call in ["--package xtask", "cargo fmt", "git push", "/labels"] {
        assert!(!calls.contains(call), "{call}:\n{calls}");
    }
    let waits = "pending Queued: the refresh merges it in its turn";
    assert_eq!(posts(&repo), [(head, waits.to_string())]);
}

/// The worker still fixes these itself, or parks, so nothing is handed over.
#[test]
fn a_hand_over_refuses_what_its_worker_still_has_to_do() {
    let refused = |name: &str, change: &dyn Fn(&Repo), args: &[&str], why: &str| {
        let repo = Repo::new(name);
        repo.set_held_issue(&HELD, HOLDER, LIVE);
        change(&repo);
        let output = repo.xtask(args);
        assert_code(&output, 1);
        let said = stdout(&output) + &stderr(&output);
        assert!(said.contains(why), "{name}: {said}");
        assert!(!repo.bin.join("comment-40").exists(), "{name}");
        assert_eq!(posts(&repo), [], "{name}");
    };
    refused(
        "hand-over-owner",
        &|repo| repo.change_branch(".github/workflows/x.yml", "name: x\n"),
        &HAND_OVER,
        "fail owner",
    );
    refused(
        "hand-over-hill",
        &|repo| {
            repo.set_pr(&Pr {
                body: "Closes #7.\n\nHill: none\n",
                ..Pr::default()
            });
        },
        &HAND_OVER,
        "fail hill-line",
    );
    refused(
        "hand-over-conflict",
        &|repo| repo.advance_main(JOURNEY_READS, "from main\n"),
        &HAND_OVER,
        "the branch conflicts with `main`",
    );
    refused(
        "hand-over-auto-pr",
        &|repo| repo.set_held_issue(&["auto:pr", "in-progress"], HOLDER, LIVE),
        &HAND_OVER,
        "cargo xtask prepare 9",
    );
    refused(
        "hand-over-thread",
        &|_| {},
        &["hand-over", "9", "--thread", "other"],
        HOLDER,
    );
}

#[test]
fn hand_over_and_batch_reject_bad_arguments() {
    let repo = Repo::new("hand-over-args");
    for args in [
        &["hand-over"][..],
        &["hand-over", "9"],
        &["hand-over", "nine", "--thread", "t"],
        &["merge", "9", "--batch"],
        &["merge", "9", "--batch", "10,"],
        &["merge", "9", "--batch", "10", "--thread", "t"],
    ] {
        assert_code(&repo.xtask(args), 2);
    }
}
