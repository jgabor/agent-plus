use super::*;

/// One row of `gh pr list`.
/// A row of `gh pr list` for a PR whose auto-merge is armed.
pub(super) fn listed(number: u64, branch: &str, head: &str, closes: u64, fork: bool) -> String {
    format!(
        "{{\"number\":{number},\"title\":\"t\",\"labels\":[],\"url\":\"https://github.com/o/r/pull/{number}\",\"isCrossRepository\":{fork},\"headRefName\":{},\"headRefOid\":{},\"closingIssuesReferences\":[{{\"number\":{closes},\"url\":\"https://github.com/o/r/issues/{closes}\"}}],\"autoMergeRequest\":{ARMED}}}",
        quoted(branch),
        quoted(head)
    )
}

const ARMED: &str = "{\"mergeMethod\":\"SQUASH\"}";

/// The same row, for a PR the owner hasn't approved by arming auto-merge.
pub(super) fn unarmed(row: &str) -> String {
    row.replace(ARMED, "null")
}

/// The table that ends a refresh's output, or nothing if there is none.
fn summed_up(out: &str) -> &str {
    out.find("| PR | Verdict |").map_or("", |at| &out[at..])
}

pub(super) fn merged(number: u64, head: &str) -> String {
    format!("gh pr merge {number} -R o/r --squash --delete-branch --match-head-commit {head}")
}

/// The call that closes an issue as completed.
fn closed(number: u64) -> String {
    format!(
        "gh api -X PATCH repos/{{owner}}/{{repo}}/issues/{number} -f state=closed -f state_reason=completed\n"
    )
}

fn unlabeled(number: u64) -> String {
    unlabels(number, "land-needed")
}

const KEPT: &str = "version_ms = 12.5\n";
const GREEN: &str = "spec 0 of 2, journey 1 of 1";

fn status(head: &str, state: &str) -> String {
    format!(
        "gh api -X POST repos/{{owner}}/{{repo}}/statuses/{head} -f state={state} -f context=xtask/gate"
    )
}

impl Repo {
    /// The fake `gh pr view` reads each PR's head from its branch, and whether
    /// its auto-merge is armed from its row.
    fn set_open_prs(&self, rows: &[String]) {
        for row in rows {
            let field = |name: &str, end: char| {
                let start = row.find(name).unwrap() + name.len();
                row[start..].split(end).next().unwrap().to_string()
            };
            let number = field("\"number\":", ',');
            let branch = field("\"headRefName\":\"", '"');
            fs::write(self.bin.join(format!("branch-{number}")), branch).unwrap();
            if row.contains(ARMED) {
                fs::write(self.bin.join(format!("armed-{number}")), "").unwrap();
            }
        }
        fs::write(self.bin.join("prs.json"), format!("[{}]\n", rows.join(","))).unwrap();
    }

    /// A green `xtask/gate` on this commit, as a proof leaves it.
    pub(super) fn set_green(&self, head: &str) {
        let status = format!(
            "{{\"statuses\":[{{\"context\":\"xtask/gate\",\"state\":\"success\",\"description\":\"{GREEN}\"}}]}}\n"
        );
        fs::write(self.bin.join(format!("status-{head}")), status).unwrap();
    }

    /// Which open issues have `land-needed`. Issue 2 has another label.
    fn set_land_needed(&self, issues: &[u64]) {
        let mut rows = vec![
            "{\"number\":2,\"title\":\"t\",\"labels\":[{\"name\":\"auto:pr\"}],\"isPinned\":false}"
                .to_string(),
        ];
        rows.extend(issues.iter().map(|number| {
            format!("{{\"number\":{number},\"title\":\"t\",\"labels\":[{{\"name\":\"land-needed\"}}],\"isPinned\":false}}")
        }));
        fs::write(
            self.bin.join("issues.json"),
            format!("[{}]\n", rows.join(",")),
        )
        .unwrap();
    }

    /// Adds the record that an earlier `prepare` leaves at the tip of a branch.
    fn prepared(&self, branch: &str, issue: u64, reason: &str) {
        self.git(&["checkout", "-q", branch]);
        let measured = self.git(&["rev-parse", "HEAD"]);
        let record = record(0, 1, KEPT)
            .replace(
                "commit = \"c\"",
                &format!("commit = {}", quoted(measured.trim())),
            )
            .replace("reason = \"\"", &format!("reason = {}", quoted(reason)));
        self.write(&format!("harness/ledger/{issue}.toml"), &record);
        self.commit();
        self.git(&["push", "-q", "origin", branch]);
        self.git(&["checkout", "-q", BRANCH]);
    }

    /// From a checkout of `main`, as the workflow runs it.
    fn refresh(&self) -> Output {
        self.git(&["checkout", "-q", "main"]);
        self.xtask(&["refresh"])
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_and_merges_each_armed_land_needed_pr_oldest_first() {
    let repo = Repo::new("refresh");
    repo.other_pr(
        5,
        "8-y",
        &Pr {
            closes: &[8],
            ..Pr::default()
        },
    );
    repo.other_pr(
        6,
        "2-z",
        &Pr {
            closes: &[2],
            ..Pr::default()
        },
    );
    repo.prepared(BRANCH, 7, "");
    repo.prepared("8-y", 8, "");
    repo.advance_main("later.txt", "x\n");
    // Cut from the new `main`, so it isn't behind, and never proven.
    repo.other_pr(
        4,
        "6-up",
        &Pr {
            closes: &[6],
            ..Pr::default()
        },
    );
    repo.prepared("6-up", 6, "");
    let before: Vec<String> = [BRANCH, "8-y", "2-z", "6-up"]
        .iter()
        .map(|branch| repo.head_of(branch))
        .collect();
    repo.set_open_prs(&[
        listed(9, BRANCH, &before[0], 7, false),
        unarmed(&listed(4, "6-up", &before[3], 6, false)),
        listed(6, "2-z", &before[2], 2, false),
        listed(5, "8-y", &before[1], 8, false),
    ]);
    repo.set_land_needed(&[6, 7, 8]);
    repo.forget_calls();

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    let at = |text: &str| {
        calls
            .find(text)
            .unwrap_or_else(|| panic!("no `{text}` in:\n{calls}"))
    };
    let green_five = at(&status(&repo.head_of("8-y"), "success"));
    let green_nine = at(&status(&repo.head_of(BRANCH), "success"));
    assert!(at(&status(&before[1], "pending")) < at(&status(&before[0], "pending")));
    at(&format!(
        "{} -f description=Queued, next\n",
        status(&before[1], "pending")
    ));
    at(&format!(
        "{} -f description=Queued, 1 PR ahead\n",
        status(&before[0], "pending")
    ));
    assert!(at(&status(&before[0], "pending")) < green_five, "{calls}");
    let merged_five = at(&merged(5, &repo.head_of("8-y")));
    assert!(
        green_five < merged_five && merged_five < green_nine,
        "{calls}"
    );
    assert!(
        green_nine < at(&merged(9, &repo.head_of(BRANCH))),
        "{calls}"
    );
    // Its `mirror-labels` run doesn't start for a merge by the workflow.
    for number in [5, 8, 9, 7] {
        assert!(merged_five < at(&unlabeled(number)), "{calls}");
    }
    // Nor does GitHub close the issue of a PR that the workflow merged. No
    // other issue is closed, or changed in any other way.
    for issue in [8, 7] {
        assert!(at(&unlabeled(issue)) < at(&closed(issue)), "{calls}");
    }
    let to_issues: String = calls
        .lines()
        .filter(|call| {
            call.starts_with("gh api -X ") && call.contains("/issues/") && !call.contains("/labels")
        })
        .map(|call| format!("{call}\n"))
        .collect();
    assert_eq!(to_issues, closed(8) + &closed(7), "{calls}");
    for (number, branch, head) in [(6, "2-z", &before[2]), (4, "6-up", &before[3])] {
        assert_eq!(&repo.head_of(branch), head);
        assert!(!calls.contains(&format!("statuses/{head}")), "{calls}");
        assert!(!calls.contains(&format!("gh pr merge {number}")), "{calls}");
        assert!(!calls.contains(&unlabeled(number)), "{calls}");
    }
    assert!(!calls.contains("pr comment"), "{calls}");
    let out = stdout(&output);
    let line = |text: &str| {
        out.find(&format!("{text}\n"))
            .unwrap_or_else(|| panic!("no `{text}` in:\n{out}"))
    };
    assert!(line("refresh: proving PR 5 (1 of 2)") < line("refresh: proving PR 9 (2 of 2)"));
    // Every PR was proven, so `main` needn't be.
    assert!(!out.contains("proving `main`"), "{out}");
}

/// The run ends with a row per PR, in its own output, in Actions as anywhere.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_sums_up_each_pr_in_its_own_output() {
    let repo = Repo::new("refresh-sums-up");
    repo.other_pr(
        5,
        "8-y",
        &Pr {
            closes: &[8],
            reviews: &[("a", "CHANGES_REQUESTED")],
            ..Pr::default()
        },
    );
    repo.prepared(BRANCH, 7, "");
    repo.prepared("8-y", 8, "");
    repo.advance_main("later.txt", "x\n");
    repo.other_pr(
        4,
        "6-up",
        &Pr {
            closes: &[6],
            ..Pr::default()
        },
    );
    let (nine, five, four) = (
        repo.head_of(BRANCH),
        repo.head_of("8-y"),
        repo.head_of("6-up"),
    );
    repo.set_open_prs(&[
        listed(5, "8-y", &five, 8, false),
        listed(9, BRANCH, &nine, 7, false).replace("\"title\":\"t\"", "\"title\":\"Nine\""),
        listed(4, "6-up", &four, 6, false),
    ]);
    repo.set_land_needed(&[6, 7, 8]);
    repo.set_green(&four);
    let page = repo.temp.join("summary.md");
    repo.git(&["checkout", "-q", "main"]);
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_STEP_SUMMARY", &page),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    let line = |text: &str| {
        out.find(&format!("{text}\n"))
            .unwrap_or_else(|| panic!("no `{text}` in:\n{out}"))
    };
    let proving = line("refresh: proving PR 9 (2 of 2)");
    let proved = out.find("prepare: PR 9 is ready to merge").expect(&out);
    assert!(line("refresh: proving PR 5 (1 of 2)") < proving, "{out}");
    assert!(proving < proved, "{out}");
    // PR 5 failed, so `main` was proven before PR 9.
    assert!(
        line("refresh: proving PR 5 (1 of 2)")
            < line("refresh: proving `main`, to tell a fault of this machine from the PR's"),
        "{out}"
    );
    assert!(!out.contains("::"), "{out}");
    assert!(!page.exists());

    let summary = summed_up(&out);
    assert!(proved < out.find(summary).unwrap(), "{out}");
    let rows: Vec<&str> = summary.lines().collect();
    assert_eq!(
        rows[..2],
        ["| PR | Verdict | Status | Took |", "|---|---|---|---|"]
    );
    assert_eq!(rows[2], format!("| #4 | merged | {GREEN} | |"), "{summary}");
    assert!(
        rows[3].starts_with("| #5 | not proven | Not proven | "),
        "{summary}"
    );
    assert!(rows[4].starts_with("| #9 | merged | spec "), "{summary}");
    let calls = repo.calls();
    // A green head on the newest `main` needs no proof.
    assert!(calls.contains(&merged(4, &four)), "{calls}");
    assert!(!calls.contains(&format!("statuses/{four}")), "{calls}");
    for row in &rows[3..] {
        assert!(row.ends_with("s |"), "{summary}");
    }
    assert_eq!(rows.len(), 5, "{summary}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_refresh_turns_that_pr_red_and_goes_on_to_the_next() {
    let repo = Repo::new("refresh-fails");
    repo.other_pr(
        5,
        "8-y",
        &Pr {
            closes: &[8],
            reviews: &[("a", "CHANGES_REQUESTED")],
            ..Pr::default()
        },
    );
    repo.prepared(BRANCH, 7, "");
    repo.prepared("8-y", 8, "");
    repo.advance_main("later.txt", "x\n");
    let (nine, five) = (repo.head_of(BRANCH), repo.head_of("8-y"));
    repo.set_open_prs(&[
        listed(5, "8-y", &five, 8, false),
        listed(9, BRANCH, &nine, 7, false),
    ]);
    repo.set_land_needed(&[7, 8]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    // Its `prepare` refused it before the fetch, and so said nothing.
    let unproven = format!("{} -f description=Not proven\n", status(&five, "failure"));
    assert!(calls.contains(&unproven), "{calls}");
    assert_eq!(repo.head_of("8-y"), five);
    assert!(!calls.contains("gh pr merge 5"), "{calls}");
    // The dispatcher restarts its issue, and its auto-merge stays armed.
    assert!(calls.contains("gh pr comment 5 --body-file -"), "{calls}");
    assert!(
        repo.pr_comments().contains("Not proven"),
        "{}",
        repo.pr_comments()
    );
    assert!(calls.contains(&unlabeled(8)), "{calls}");
    assert!(calls.contains(&unlabeled(5)), "{calls}");
    assert!(!calls.contains("--disable-auto"), "{calls}");
    assert!(
        calls.contains(&status(&repo.head_of(BRANCH), "success")),
        "{calls}"
    );
    assert!(calls.contains(&merged(9, &repo.head_of(BRANCH))), "{calls}");
    // `main` was proven, and was sound, so the PR was handed back.
    let out = stdout(&output);
    assert_eq!(out.matches("refresh: proving `main`").count(), 1, "{out}");
}

/// A machine that can't prove `main` either says nothing about the PR, so the
/// refresh hands no PR back, and the next run proves them again.
#[test]
fn a_refresh_that_can_not_prove_main_hands_no_pr_back() {
    let repo = Repo::new("refresh-main-fails");
    repo.other_pr(
        5,
        "8-y",
        &Pr {
            closes: &[8],
            reviews: &[("a", "CHANGES_REQUESTED")],
            ..Pr::default()
        },
    );
    repo.prepared(BRANCH, 7, "");
    repo.prepared("8-y", 8, "");
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    repo.advance_main("crates/demo/src/lib.rs", "pub fn f(  ) {}\n");
    let (nine, five) = (repo.head_of(BRANCH), repo.head_of("8-y"));
    repo.set_open_prs(&[
        listed(5, "8-y", &five, 8, false),
        listed(9, BRANCH, &nine, 7, false),
    ]);
    repo.set_land_needed(&[7, 8]);
    repo.git(&["checkout", "-q", "main"]);
    let output = repo.output(repo.command(env!("CARGO_BIN_EXE_xtask")).arg("refresh"));
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    // Once until `main` moves, however many PRs fail.
    assert_eq!(out.matches("refresh: proving `main`").count(), 1, "{out}");
    let said = stderr(&output);
    let why = "refresh: `main` can't be proven on this machine: Failed: format";
    assert!(said.contains(why), "{said}");
    let calls = repo.calls();
    for number in [5, 8, 9, 7] {
        assert!(!calls.contains(&unlabeled(number)), "{calls}");
    }
    assert!(!calls.contains("pr comment"), "{calls}");
    assert!(!calls.contains("--disable-auto"), "{calls}");
}

/// A gate of `main` that hangs would hold the refresh, and every refresh after
/// it, for good. It stops at the merge timeout, with what it started, and that is
/// a `main` the machine can't prove.
#[test]
fn a_refresh_whose_gate_of_main_hangs_stops_it_at_the_timeout() {
    let repo = Repo::new("refresh-main-hangs");
    repo.prepared(BRANCH, 7, "");
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    repo.advance_main("later.txt", "x\n");
    let head = repo.head_of(BRANCH);
    repo.set_open_prs(&[listed(9, BRANCH, &head, 7, false)]);
    repo.set_land_needed(&[7]);
    repo.git(&["checkout", "-q", "main"]);
    // The timeout can run out before a gate on a busy machine has done
    // anything. So once the refresh has made the tree of `main`, a `kill` waits
    // until the gate hangs, and then runs the real one.
    let bin = repo.bin.display();
    common::write_tool(
        &repo.bin.join("kill"),
        &format!(
            r#"#!/bin/sh
if grep -q 'git worktree add' '{bin}/calls'; then
  n=0; until [ -f '{bin}/hung' ] || [ $n -ge {tenths} ]; do sleep 0.1; n=$((n+1)); done
fi
exec '{kill}' "$@"
"#,
            tenths = HUNG.as_secs() * 10,
            kill = external("kill"),
        ),
    );
    // `prepare` refuses the PR before the fetch, so only the gate of `main`
    // needs a tree, and asks for the formatter, which is the first thing it
    // does. That call starts the stray, and then hangs past `HUNG`, so a
    // refresh that the timeout didn't stop fails the test however loaded the
    // machine is.
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("RUN_ON", "cargo fmt --version")
            .env("RUN_COMMAND", stray(&repo))
            .env("HANG_ON", "cargo fmt --version")
            .env("HANG_FOR", (2 * HUNG.as_secs()).to_string())
            .env("XTASK_MERGE_TIMEOUT_SECONDS", "1"),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let said = stderr(&output);
    let why =
        "refresh: `main` can't be proven on this machine: its gate ran past the 1 second timeout";
    assert!(said.contains(why), "{said}");
    // The timeout stopped the hang, and not a gate that was only slow.
    assert!(repo.bin.join("hung").exists(), "{said}");
    assert_stray_stopped(&repo);
    let calls = repo.calls();
    for number in [9, 7] {
        assert!(!calls.contains(&unlabeled(number)), "{calls}");
    }
    assert!(!calls.contains("pr comment"), "{calls}");
}

/// The gate of `main` waits for its place ahead of the queue, and then runs in
/// the one that the refresh took, because there is no other.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_whose_gate_of_main_waits_for_a_place_still_proves_it() {
    let repo = Repo::armed_behind("refresh-main-place");
    // `prepare` refuses the PR before it needs a place.
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    let queue = repo.root.join(".git/xtask/nightly-place.lock");
    let mut ahead = false;
    let (output, _) = repo.refresh_waiting_for_a_place(
        standing_in(&repo).env("CARGO_HOME", own_cargo_home(&repo)),
        || ahead = common::locked(&queue),
    );
    let said = stderr(&output);
    assert!(!said.contains("can't be proven on this machine"), "{said}");
    // `main` passes, so the failure is the PR's.
    let calls = repo.calls();
    assert!(calls.contains(&unlabeled(9)), "{calls}{said}");
    assert!(ahead, "the refresh waited in the queue");
}

/// The limit on the gate of `main` starts once the gate has its place. The test
/// holds the one place for longer than the limit, so a limit that counts the
/// wait has run out by then. The gate hangs, so only the limit ends it, and a
/// refresh that ends sooner than a whole limit after the wait counted some of
/// it. A slow machine only makes the refresh end later.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_gives_its_gate_of_main_the_whole_limit_after_the_wait_for_a_place() {
    const LIMIT: Duration = Duration::from_secs(10);
    let repo = Repo::armed_behind("refresh-main-limit");
    // `prepare` refuses the PR before it needs a place.
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    let (output, had_it_for) = repo.refresh_waiting_for_a_place(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .env("HANG_ON", "cargo fmt --version")
            .env("HANG_FOR", (2 * HUNG.as_secs()).to_string())
            .env("XTASK_MERGE_TIMEOUT_SECONDS", LIMIT.as_secs().to_string()),
        || {
            // The limit is what the test is about, so it waits for it to pass.
            #[expect(clippy::disallowed_methods, reason = "the wait outlasts the limit")]
            thread::sleep(LIMIT + Duration::from_secs(1));
        },
    );
    let said = stderr(&output);
    let why = "its gate ran past the 10 second timeout";
    assert!(said.contains(why), "{said}");
    assert!(
        had_it_for >= LIMIT,
        "the refresh ended {had_it_for:?} after its gate could have the place\n{said}"
    );
}

/// A token that can't write issues can still unlabel the PR, and the comment
/// says only what was done, once for each failed head.
#[test]
fn a_refresh_that_can_not_unlabel_the_issue_unlabels_the_pr_and_comments_once() {
    let repo = Repo::new("refresh-refused");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    fs::write(repo.bin.join("refuse-label-7"), "").unwrap();

    for run in 1..=2 {
        let output = repo.refresh();
        assert_eq!(
            output.status.code(),
            Some(1),
            "run {run}: {}{}",
            stdout(&output),
            stderr(&output)
        );
        let said = stderr(&output);
        assert!(
            said.contains(&format!("`{}` failed", unlabeled(7))),
            "{said}"
        );
        assert!(said.contains("HTTP 403"), "{said}");
    }
    let calls = repo.calls();
    assert_eq!(calls.matches("gh pr comment 9").count(), 1, "{calls}");
    let line = |call: &str| {
        calls
            .find(call)
            .unwrap_or_else(|| panic!("{call}: {calls}"))
    };
    assert!(line(&unlabeled(9)) < line("gh pr comment 9"), "{calls}");
    assert!(line(&unlabeled(7)) < line("gh pr comment 9"), "{calls}");
    let comments = repo.pr_comments();
    assert!(comments.contains("Not proven"), "{comments}");
    assert!(!comments.contains("no longer has"), "{comments}");
}

/// A comment that can't be posted hides none of the labels' failures.
#[test]
fn a_refresh_names_each_failure_of_a_hand_back() {
    let repo = Repo::new("refresh-refused-all");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    for name in ["refuse-label-7", "refuse-label-9", "comment-fails"] {
        fs::write(repo.bin.join(name), "").unwrap();
    }

    let output = repo.refresh();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    for call in [unlabeled(9), unlabeled(7)] {
        assert!(said.contains(&format!("`{call}` failed")), "{said}");
    }
    assert!(said.contains("no comment (HTTP 403)"), "{said}");
}

/// A fork's branch isn't in this repository, and `prepare` refuses it.
#[test]
fn a_refresh_runs_nothing_from_a_fork() {
    let repo = Repo::new("refresh-fork");
    repo.set_pr(&Pr {
        fork: true,
        ..Pr::default()
    });
    let head = "a".repeat(40);
    repo.set_open_prs(&[listed(9, "patch", &head, 7, true)]);
    repo.set_land_needed(&[7]);
    repo.forget_calls();

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains(&status(&head, "pending")), "{calls}");
    let unproven = format!("{} -f description=Not proven\n", status(&head, "failure"));
    assert!(calls.contains(&unproven), "{calls}");
    // Only `main` is checked out, to tell the machine's faults from the PR's.
    let added: Vec<&str> = calls
        .lines()
        .filter(|l| l.contains("worktree add"))
        .collect();
    assert_eq!(added.len(), 1, "{calls}");
    assert!(added[0].contains("xtask-main-"), "{calls}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_the_branchs_budgets_and_runs_no_bench() {
    let base = record(0, 1, "version_ms = 99\n");
    let repo = Repo::with(
        "refresh-budgets",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/ap/src/main.rs", SLOW)],
    );
    repo.prepared(BRANCH, 7, "worth it");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(!stdout(&output).contains("bench:"), "{}", stdout(&output));
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(record.contains(KEPT.trim_end()), "{record}");
    assert!(record.contains("reason = \"worth it\"\n"), "{record}");
    // The `main` that the squash went onto.
    let main = repo.origin(&["rev-parse", "refs/heads/main~1"]);
    assert!(record.contains(&format!("base = \"{main}\"\n")), "{record}");
}

/// A branch that can change a budget, with its record at its tip. The record
/// has the bench's results on the `main` that the branch was cut from.
fn benched_earlier(name: &str) -> Repo {
    let base = record(0, 1, KEPT);
    let repo = Repo::with(
        name,
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n")],
    );
    repo.prepared(BRANCH, 7, "earlier");
    repo
}

/// The refresh merges the branch, whose new record has what a bench measured
/// in this run, and none of `stale`.
fn assert_benched_again(repo: &Repo, stale: &[&str]) {
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let (output, _) = repo.refresh_standing_in();
    let (out, head) = (stdout(&output), repo.head());
    let record = repo.origin(&["show", &format!("{head}:harness/ledger/7.toml")]);
    for budgets in stale {
        assert!(!record.contains(budgets), "{record}");
    }
    assert!(record.contains("\n[budgets]\nversion_ms = "), "{record}");
    assert!(record.contains("reason = \"\"\n"), "{record}");
    assert!(out.contains("bench: pass"), "{out}");
    assert_eq!(output.status.code(), Some(0), "{out}{}", stderr(&output));
    assert!(repo.calls().contains(&merged(9, &head)), "{}", repo.calls());
}

/// The bench measured the branch on an older `main`, so keeping its results
/// would wind the ledger back past what `main` has merged since.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_no_budgets_from_before_main_could_change_one() {
    let repo = benched_earlier("refresh-wound-back");
    let newest = "version_ms = 5\n";
    repo.advance_main("crates/ap/src/later.rs", "// later\n");
    repo.advance_main("harness/ledger/3.toml", &record(0, 1, newest));
    assert_benched_again(&repo, &[KEPT, newest]);
}

/// Nothing says what `main` has merged since a commit that the repository
/// doesn't have, as after a rebase by hand.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_no_budgets_of_a_commit_that_is_gone() {
    let repo = benched_earlier("refresh-commit-gone");
    repo.change_branch("harness/ledger/7.toml", &record(0, 1, KEPT));
    repo.advance_main("later.txt", "x\n");
    assert_benched_again(&repo, &[KEPT]);
}

/// A record at the tip of a branch that can't change a budget only carried over
/// the budgets of the `main` it was proven on, so the refresh takes those of
/// the `main` it merges onto, and no count falls.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_of_a_pr_that_can_not_change_a_budget_records_those_of_the_newest_main() {
    let budgets = BUDGETS.replace("name = \"v\"\n", "name = \"v\"\ntarget = 10.0\n");
    let base = record(0, 1, KEPT);
    let repo = Repo::with(
        "refresh-main-budgets",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets.as_str()),
        ],
        &[("docs.txt", "x\n")],
    );
    repo.prepared(BRANCH, 7, "earlier");
    // What another PR's bench measured, which meets the target.
    let newest = "version_ms = 5\n";
    repo.advance_main("harness/ledger/3.toml", &record(0, 1, newest));
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    let (out, calls) = (stdout(&output), repo.calls());
    let head = repo.head();
    let record = repo.origin(&["show", &format!("{head}:harness/ledger/7.toml")]);
    assert!(
        record.contains(&format!("\n[budgets]\n{newest}")),
        "{record}"
    );
    assert!(record.contains("reason = \"\"\n"), "{record}");
    for said in [&out, &repo.pr_comments()] {
        assert!(!said.contains("budgets fell"), "{said}");
    }
    assert_eq!(output.status.code(), Some(0), "{out}{}", stderr(&output));
    assert!(calls.contains(&merged(9, &head)), "{calls}");
}

/// A kernel that the fixture's tests fetch where a record reads it.
fn fetching(kernel: &str) -> String {
    format!(
        "#[test]\nfn fetch() {{\n    let guest = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../target/guest\");\n    std::fs::create_dir_all(guest).unwrap();\n    std::fs::write(format!(\"{{guest}}/vmlinux\"), {kernel:?}).unwrap();\n}}\n"
    )
}

/// A pinned size is the same on every machine, so it follows the rebased tree.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_after_main_pins_another_kernel_records_its_size_and_runs_the_bench() {
    let (old, new) = ("an old kernel\n", "a new kernel, larger\n");
    let pin = |sha256: &str| format!("version = \"1\"\nsha256 = \"{sha256}\"\n");
    let budgets = format!("{BUDGETS}\n[[budget]]\nkey = \"kernel_bytes\"\nname = \"Kernel\"\n");
    let base = record(0, 1, "");
    let (old_pin, old_fetch) = (
        pin("cb0e1c77d92bf650037e5a22dd2e52e8776a5aa30aab83ff2caa6774fc6ba764"),
        fetching(old),
    );
    let repo = Repo::with(
        "prepare-pinned-since",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("harness/budgets.toml", budgets.as_str()),
            ("guest/kernel/pin.toml", old_pin.as_str()),
            ("crates/demo/tests/fetch.rs", old_fetch.as_str()),
        ],
        &[("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n")],
    );
    repo.prepared(BRANCH, 7, "");
    repo.advance_main(
        "guest/kernel/pin.toml",
        &pin("083c89b4717f7e0be368ddf18af5cc26fb24ccd6c4e7f070226d37225b35b1b2"),
    );
    // It can't change a budget, so only the pin makes the bench run.
    repo.advance_main("crates/demo/tests/fetch.rs", &fetching(new));

    let output = repo.xtask(&["prepare", "9", "--keep-budgets"]);
    assert_prepared(&repo, &output);
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    let budgets = format!("\n[budgets]\nkernel_bytes = {}\nversion_ms = ", new.len());
    assert!(record.contains(&budgets), "{record}");
    assert!(!record.contains(KEPT), "{record}");
    assert!(stdout(&output).contains("bench: pass"), "{output:?}");
}

/// Commits after the record mean that it doesn't describe this branch, so
/// the refresh keeps none of its reason, and proves the branch as `prepare`
/// would.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_no_record_that_is_not_at_the_tip() {
    let repo = Repo::new("refresh-no-record");
    repo.prepared(BRANCH, 7, "earlier");
    repo.change_branch("more.txt", "x\n");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &head)), "{calls}");
    let record = repo.origin(&["show", &format!("{head}:harness/ledger/7.toml")]);
    assert!(record.contains("reason = \"\"\n"), "{record}");
}

/// A `main` that can't be proven excuses only the PRs that a check or an
/// error failed. One that `prepare` refused in words is handed back.
#[test]
fn a_refresh_that_can_not_prove_main_still_hands_back_a_pr_refused_in_words() {
    let repo = Repo::new("refresh-main-fails-in-words");
    repo.other_pr(
        5,
        "8-y",
        &Pr {
            closes: &[8],
            reviews: &[("a", "CHANGES_REQUESTED")],
            ..Pr::default()
        },
    );
    repo.prepared(BRANCH, 7, "");
    repo.prepared("8-y", 8, "");
    // It conflicts with `main`.
    repo.change_branch("crates/demo/src/lib.rs", "pub fn g() {}\n");
    repo.advance_main("crates/demo/src/lib.rs", "pub fn f(  ) {}\n");
    let (nine, five) = (repo.head_of(BRANCH), repo.head_of("8-y"));
    repo.set_open_prs(&[
        listed(5, "8-y", &five, 8, false),
        listed(9, BRANCH, &nine, 7, false),
    ]);
    repo.set_land_needed(&[7, 8]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    assert_eq!(out.matches("refresh: proving `main`").count(), 1, "{out}");
    let said = stderr(&output);
    let why = "refresh: `main` can't be proven on this machine: Failed: format";
    assert!(said.contains(why), "{said}");
    let calls = repo.calls();
    for number in [5, 8] {
        assert!(!calls.contains(&unlabeled(number)), "{calls}");
    }
    for number in [9, 7] {
        assert!(calls.contains(&unlabeled(number)), "{calls}");
    }
    let comments = repo.pr_comments();
    assert!(comments.contains(NO_REBASE), "{comments}");
    assert!(!comments.contains("Not proven"), "{comments}");
}

/// A `prepare` that was stopped after it posted the green did prove the PR.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_leaves_a_green_that_its_prepare_posted() {
    let repo = Repo::new("refresh-green");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.git(&["checkout", "-q", "main"]);

    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("KILL_ON", "state=success")
            .env("KILL_WHEN", "after"),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(repo.bin.join("killed").exists());
    assert_eq!(
        posts(&repo).pop().unwrap(),
        (
            repo.head(),
            "success spec 0 of 2, journey 1 of 1".to_string()
        )
    );
    let out = stdout(&output);
    let row = "| #9 | merged | spec 0 of 2, journey 1 of 1 | ";
    assert!(summed_up(&out).contains(row), "{out}");
    assert!(
        repo.calls().contains(&merged(9, &repo.head())),
        "{}",
        repo.calls()
    );
}

/// The queue position only says what is happening, as any `pending` does.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_a_pr_whose_queue_position_can_not_be_posted() {
    let repo = Repo::new("refresh-no-pending");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    fs::write(repo.bin.join("pending-fails"), "").unwrap();

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(last_post(&repo), "success spec 0 of 2, journey 1 of 1");
}

/// Nothing proves a waiting PR before the owner approves it by arming
/// auto-merge.
#[test]
fn a_refresh_leaves_a_pr_alone_until_its_auto_merge_is_armed() {
    let repo = Repo::new("refresh-unarmed");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    let head = repo.head();
    repo.set_open_prs(&[unarmed(&listed(9, BRANCH, &head, 7, false))]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(repo.head(), head);
    assert_eq!(posts(&repo), []);
    let calls = repo.calls();
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
}

/// An armed PR on the newest `main` that was never proven, or whose proof
/// failed, is proven again.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_an_armed_pr_that_is_up_to_date_but_not_green() {
    let repo = Repo::new("refresh-not-green");
    repo.prepared(BRANCH, 7, "");
    let head = repo.head();
    repo.set_open_prs(&[listed(9, BRANCH, &head, 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(last_post(&repo), format!("success {GREEN}"));
    assert!(
        repo.calls().contains(&merged(9, &repo.head())),
        "{}",
        repo.calls()
    );
}

impl Repo {
    /// A refresh of PR 9, behind `main` and armed, with its issue waiting.
    fn armed_behind(name: &str) -> Repo {
        let repo = Repo::new(name);
        repo.prepared(BRANCH, 7, "");
        repo.advance_main("later.txt", "x\n");
        repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
        repo.set_land_needed(&[7]);
        repo.git(&["checkout", "-q", "main"]);
        repo
    }

    /// Runs `refresh` with `xtask` on a machine with one place, which the test
    /// holds until the refresh waits for it and `meanwhile` has run. Also
    /// gives how long the refresh ran after that.
    #[cfg(target_os = "linux")]
    fn refresh_waiting_for_a_place(
        &self,
        xtask: &mut Command,
        meanwhile: impl FnOnce() + Send,
    ) -> (Output, Duration) {
        let place = self.hold("place-0.lock");
        let lock = self.root.join(".git/xtask/place-0.lock");
        thread::scope(|scope| {
            let holder = scope.spawn(move || {
                common::wait_for_a_waiter(&lock);
                meanwhile();
                let released = Instant::now();
                place.unlock().unwrap();
                released
            });
            let output = self.output(xtask.arg("refresh").env("XTASK_PLACES", "1"));
            let ended = Instant::now();
            let released = holder.join().unwrap();
            (output, ended.saturating_duration_since(released))
        })
    }

    /// A refresh that waits for the merge slot, which another run holds while
    /// `meanwhile` runs.
    fn refresh_waiting(&self, meanwhile: impl FnOnce()) -> Output {
        let held = self.hold("merge.lock");
        let said = self.temp.join("refresh.err");
        let child = self
            .command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .stdout(Stdio::piped())
            .stderr(fs::File::create(&said).unwrap())
            .spawn()
            .unwrap();
        let waits = "refresh: PR 9 waits for the merge slot, which another run holds\n";
        let deadline = Instant::now() + Duration::from_secs(60);
        while !fs::read_to_string(&said).unwrap().contains(waits) {
            assert!(Instant::now() < deadline, "{}", self.calls());
            #[expect(
                clippy::disallowed_methods,
                reason = "polls for the condition it waits for"
            )]
            thread::sleep(Duration::from_millis(10));
        }
        meanwhile();
        held.unlock().unwrap();
        let mut output = self.ended(child);
        output.stderr = fs::read(&said).unwrap();
        output
    }
}

/// What a queued PR shows once the refresh waits for the merge slot.
fn waited_on(head: &str) -> [(String, String); 2] {
    ["pending Queued, next", "pending Waiting: the merge slot"]
        .map(|text| (head.to_string(), text.to_string()))
}

/// The refresh takes the merge slot before it proves a PR, as a worker's merge
/// does, so one lock orders both.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_waits_for_the_merge_slot() {
    let repo = Repo::armed_behind("refresh-slot");
    let head = repo.head();
    let output = repo.refresh_waiting(|| {
        // It says so before it waits.
        common::wait_for_a_waiter(&repo.root.join(".git/xtask/merge.lock"));
        let calls = repo.calls();
        assert!(!calls.contains("gh pr view"), "{calls}");
        assert!(!calls.contains("git worktree add"), "{calls}");
        assert_eq!(posts(&repo), waited_on(&head));
    });
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &repo.head())), "{calls}");
}

/// A PR that changed while the refresh waited for the slot is left as it is,
/// and the run still passes.
fn assert_left(repo: &Repo, output: &Output, head: &str, why: &str) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(output),
        stderr(output)
    );
    let line = format!("refresh: PR 9 is left as it is, because {why}\n");
    assert!(stdout(output).contains(&line), "{}", stdout(output));
    let calls = repo.calls();
    // Only the read before the wait fetched the branch.
    assert_eq!(calls.matches("refs/heads/7-x:").count(), 1, "{calls}");
    for call in [
        "git worktree add",
        "gh pr merge",
        "/labels/",
        "gh pr comment",
    ] {
        assert!(!calls.contains(call), "{calls}");
    }
    assert_eq!(posts(repo), waited_on(head));
}

/// A worker's `prepare` can merge the PR while the refresh waits, and GitHub
/// deletes its branch.
#[test]
fn a_refresh_leaves_a_pr_that_merged_while_it_waited() {
    let repo = Repo::armed_behind("refresh-merged-meanwhile");
    let head = repo.head();
    let output = repo.refresh_waiting(|| {
        fs::write(repo.bin.join("merged-9"), "").unwrap();
        repo.origin(&["update-ref", "-d", "refs/heads/7-x"]);
    });
    assert_left(&repo, &output, &head, "it is MERGED");
}

/// The owner can take the PR's issue back while the refresh waits.
#[test]
fn a_refresh_leaves_a_pr_whose_issue_lost_land_needed_while_it_waited() {
    let repo = Repo::armed_behind("refresh-unlabeled-meanwhile");
    let head = repo.head();
    let output = repo.refresh_waiting(|| repo.set_land_needed(&[]));
    assert_left(
        &repo,
        &output,
        &head,
        "its issue no longer has `land-needed`",
    );
}

/// A worker's merge that comes during the refresh's proof waits until the
/// refresh has squashed the PR it proved, so no merge moves `main` between the
/// proof and its squash.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_the_merge_slot_from_its_proof_to_its_squash() {
    let repo = Repo::armed_behind("refresh-turn");
    repo.other_pr(10, "8-y", &Pr::default());
    repo.git(&["checkout", "-q", "main"]);
    let (refreshed, merged_ten, heard) = merge_ten_during(&repo, &["refresh"]);
    assert_eq!(
        refreshed.status.code(),
        Some(0),
        "{}{}",
        stdout(&refreshed),
        stderr(&refreshed)
    );
    assert_eq!(merged_ten.status.code(), Some(0), "{heard:?}");
    assert_merged_after(&repo.calls(), 9);
}

/// A timer can start a refresh while the last one still proves, and so can the
/// owner. The second one leaves everything to the first.
#[test]
fn a_refresh_that_starts_while_another_runs_proves_nothing() {
    let repo = Repo::armed_behind("refresh-twice");
    let _held = repo.hold("refresh.lock");
    repo.forget_calls();
    let output = repo.xtask(&["refresh"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert_eq!(
        out, "refresh: another refresh runs, so this one proves nothing\n",
        "{out}"
    );
    let calls = repo.calls();
    assert!(!calls.contains("gh "), "{calls}");
    assert!(!calls.contains("fetch"), "{calls}");
}

/// A timer runs the refresh often, so a run with nothing to prove costs only
/// what it reads from GitHub, and adds no table to the log.
#[test]
fn a_refresh_with_no_pr_to_prove_proves_nothing() {
    let repo = Repo::new("refresh-none");
    repo.set_open_prs(&[]);
    repo.set_land_needed(&[]);
    repo.git(&["checkout", "-q", "main"]);
    repo.forget_calls();
    let output = repo.xtask(&["refresh"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let calls = repo.calls();
    for call in ["cargo build", "cargo test", "fetch", "worktree", "statuses"] {
        assert!(!calls.contains(call), "{calls}");
    }
    assert_eq!(stdout(&output), "", "{}", stdout(&output));
    assert_eq!(stderr(&output), "", "{}", stderr(&output));
}

/// The owner can take the approval back during the proof.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_no_pr_whose_auto_merge_was_turned_off() {
    let repo = Repo::new("refresh-disarmed");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.git(&["checkout", "-q", "main"]);
    let disarm = format!(": > '{}'", repo.bin.join("disarmed-9").display());

    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("RUN_ON", "state=success")
            .env("RUN_COMMAND", &disarm),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(last_post(&repo), format!("success {GREEN}"));
    let calls = repo.calls();
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
}

/// Before the fake `gh` says the owner armed the PR.
const BEFORE_ARMING: &str = "2025-12-31T00:00:00Z";

impl Repo {
    /// The comment that a proof of an earlier head left, which the owner
    /// approved by arming auto-merge.
    pub(super) fn approved(&self, reasons: &[&str]) {
        self.listed_before_arming("o", BEFORE_ARMING, reasons);
    }

    /// A list of `reasons` that `author` posted before the owner armed the
    /// PR, and that last changed `edited`.
    fn listed_before_arming(&self, author: &str, edited: &str, reasons: &[&str]) {
        let lines: Vec<String> = reasons.iter().map(|reason| format!("- {reason}")).collect();
        let body = format!(
            "Merging this PR at `0123456789abcdef0123456789abcdef01234567` accepts:\n\n{}\n",
            lines.join("\n")
        );
        fs::write(self.bin.join("pr-comments"), format!("{body}\n")).unwrap();
        let posted = format!(
            "[\"{author}\",\"{BEFORE_ARMING}\",\"{edited}\",{}]\n",
            quoted(&body)
        );
        fs::write(self.bin.join("pr-acceptances"), posted).unwrap();
    }

    /// A refresh, and the table that ends its output.
    pub(super) fn refresh_summed_up(&self) -> (Output, String) {
        self.git(&["checkout", "-q", "main"]);
        let output = self.output(self.command(env!("CARGO_BIN_EXE_xtask")).arg("refresh"));
        let summary = summed_up(&stdout(&output)).to_string();
        (output, summary)
    }
}

/// A PR whose journey count falls from 2 to 1, armed and behind `main`.
pub(super) fn falling(name: &str) -> Repo {
    let repo = with_base(name, 0, 2);
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.forget_calls();
    repo
}

/// A PR whose branch changes `.github/` and `ap`, so that it waits for the
/// owner and its proof runs the bench, with `passing` steps on `main`'s
/// record. The worker's `prepare` lists what merging it accepts and proves
/// nothing. Then `main` moves, and the owner arms the PR.
fn waiting_then_armed(name: &str, passing: u32) -> Repo {
    let base = record(0, passing, "");
    let repo = Repo::with(
        name,
        &[("harness/ledger/3.toml", base.as_str())],
        &[
            (".github/workflows/x.yml", "name: x\n"),
            ("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n"),
        ],
    );
    let output = repo.prepare_held();
    assert_unproven(&repo, &output, "it changes `.github/workflows/x.yml`");
    // The worker parks the issue.
    repo.set_issue(&[]);
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.arm_again(9);
    repo.set_land_needed(&[7]);
    repo.forget_calls();
    repo
}

impl Repo {
    /// A refresh whose proofs stand in for cargo's work, and the table that
    /// ends its output.
    fn refresh_standing_in(&self) -> (Output, String) {
        self.git(&["checkout", "-q", "main"]);
        let output = self.output(standing_in(self).arg("refresh"));
        let summary = summed_up(&stdout(&output)).to_string();
        (output, summary)
    }
}

/// `prepare` didn't prove a PR that waits for the owner, so its tip has no
/// record whose budgets the refresh could keep, and its proof runs the bench.
/// The list that the owner armed it after covers what it accepts.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_a_pr_that_waits_once_with_its_bench() {
    let repo = waiting_then_armed("refresh-waits-once", 1);

    let (output, summary) = repo.refresh_standing_in();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("bench: pass"),
        "{}",
        stdout(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert!(!calls.contains("--disable-auto"), "{calls}");
    assert!(calls.contains(&merged(9, &head)), "{calls}");
    // The proof posted the only green, on the head it pushed.
    let greens: Vec<String> = posts(&repo)
        .into_iter()
        .filter(|(_, said)| said.starts_with("success"))
        .map(|(commit, _)| commit)
        .collect();
    assert_eq!(greens, std::slice::from_ref(&head));
    assert!(summary.contains("| #9 | merged | "), "{summary}");
    let record = repo.origin(&["show", &format!("{head}:harness/ledger/7.toml")]);
    assert!(record.contains("version_ms = "), "{record}");
}

/// What only a proof finds reaches the owner after they armed the PR, so the
/// refresh lists it, turns auto-merge off before its green, and merges
/// nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_leaves_open_a_pr_that_waits_whose_proof_finds_more() {
    let repo = waiting_then_armed("refresh-waits-more", 2);

    let (output, summary) = repo.refresh_standing_in();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    let off = calls
        .find("gh pr merge 9 --disable-auto")
        .unwrap_or_else(|| panic!("auto-merge stayed on:\n{calls}"));
    let green = calls.find(&status(&head, "success")).expect(&calls);
    assert!(off < green, "{calls}");
    assert!(!calls.contains(&merged(9, &head)), "{calls}");
    let listed = format!(
        "Merging this PR at `{head}` accepts:\n\n- it changes `.github/workflows/x.yml`\n- journey fell from 2 to 1\n"
    );
    let comments = repo.pr_comments();
    assert!(comments.contains(&listed), "{comments}");
    let why = "its proof accepts what the owner didn't approve: journey fell from 2 to 1.";
    assert!(stdout(&output).contains(why), "{}", stdout(&output));
    assert!(summary.contains("| #9 | proven | "), "{summary}");
}

/// The owner's approval covers only what the comment listed when they armed
/// the PR, so a refresh that finds more turns auto-merge off before the green
/// that GitHub's auto-merge would act on.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_leaves_open_a_pr_whose_proof_accepts_something_new() {
    let repo = falling("refresh-new-reason");
    repo.approved(&["it changes `.github/workflows/x.yml`"]);

    let (output, summary) = repo.refresh_summed_up();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    let off = calls
        .find("gh pr merge 9 --disable-auto")
        .unwrap_or_else(|| panic!("auto-merge stayed on:\n{calls}"));
    let green = calls.find(&status(&head, "success")).expect(&calls);
    assert!(off < green, "{calls}");
    assert!(!calls.contains(&merged(9, &head)), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
    assert!(!calls.contains("/issues/7 "), "{calls}");
    let comments = repo.pr_comments();
    let listed = format!("Merging this PR at `{head}` accepts:\n\n- journey fell from 2 to 1\n");
    assert!(comments.contains(&listed), "{comments}");
    let why = "PR 9 stays open, because its proof accepts what the owner didn't approve: journey fell from 2 to 1. Arming its auto-merge again approves it";
    let out = stdout(&output);
    // Once, where it happened, and not again under the table.
    assert_eq!(out.matches(why).count(), 1, "{out}");
    assert!(out.contains(&format!("refresh: {why}\n")), "{out}");
    assert!(
        summary.contains("| #9 | proven | spec 0 of 2, journey 1 of 1 | "),
        "{summary}"
    );
}

/// Only a list that the owner's account posted can be one the owner approved.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_leaves_open_a_pr_whose_list_someone_else_posted() {
    let repo = falling("refresh-other-author");
    repo.listed_before_arming("mallory", BEFORE_ARMING, &["journey fell from 2 to 1"]);

    assert_left_open(&repo);
}

/// A list edited after the owner armed the PR isn't the one they read.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_leaves_open_a_pr_whose_list_was_edited_after_arming() {
    let repo = falling("refresh-edited-list");
    repo.listed_before_arming("o", "2026-01-01T00:00:01Z", &["journey fell from 2 to 1"]);

    assert_left_open(&repo);
}

/// Asserts that a refresh proved the PR, found its fall unapproved, and left
/// it open with auto-merge off.
fn assert_left_open(repo: &Repo) {
    let (output, summary) = repo.refresh_summed_up();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains("gh pr merge 9 --disable-auto"), "{calls}");
    assert!(!calls.contains(&merged(9, &repo.head())), "{calls}");
    let why = "PR 9 stays open, because its proof accepts what the owner didn't approve: journey fell from 2 to 1.";
    let out = stdout(&output);
    assert!(out.contains(why), "{out}");
    assert!(summary.contains("| #9 | proven | "), "{summary}");
}

/// A fall no bigger than the one approved is the same reason, whatever head
/// or `main` it was measured on.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_a_pr_whose_proof_accepts_what_was_approved() {
    let repo = falling("refresh-same-reason");
    repo.approved(&[
        "journey fell from 3 to 2",
        "it changes `.github/workflows/x.yml`",
    ]);

    let (output, summary) = repo.refresh_summed_up();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(!calls.contains("--disable-auto"), "{calls}");
    assert!(calls.contains(&merged(9, &repo.head())), "{calls}");
    assert!(calls.contains(&closed(7)), "{calls}");
    assert!(summary.contains("| #9 | merged | "), "{summary}");
    assert!(!summary.contains("stays open"), "{summary}");
}

const SOMETHING_WENT_WRONG: &str =
    "echo 'GraphQL: Something went wrong while executing your query' >&2; exit 1";

impl Repo {
    /// A refresh that runs `command` in place of the first call that
    /// matches `on`.
    fn refresh_running(&self, on: &str, command: &str) -> Output {
        self.git(&["checkout", "-q", "main"]);
        self.output(
            self.command(env!("CARGO_BIN_EXE_xtask"))
                .arg("refresh")
                .env("RUN_ON", on)
                .env("RUN_COMMAND", command),
        )
    }

    /// A refresh where the first call that matches `on` fails, as GitHub's
    /// GraphQL did for PR 855.
    fn refresh_failing_once(&self, on: &str) -> Output {
        self.refresh_running(on, SOMETHING_WENT_WRONG)
    }

    /// A refresh where every call that matches `on` fails.
    fn refresh_failing(&self, on: &str) -> Output {
        let again = format!(
            "rm '{}'; {SOMETHING_WENT_WRONG}",
            self.bin.join("ran").display()
        );
        self.refresh_running(on, &again)
    }

    /// Runs `command` at each read of where `main` is after the proof, which
    /// `main`'s xtask makes. The merge reads it under the slot before it runs
    /// that xtask, and that read goes through.
    fn after_the_proof(&self, command: &str) -> String {
        format!(
            "if [ $(grep -c '{MAIN_UNDER_THE_SLOT}' '{}') -lt 2 ]; then rm '{}'; else {command}; fi",
            self.bin.join("calls").display(),
            self.bin.join("ran").display()
        )
    }
}

/// Asserts that a refresh failed the PR, and kept it for the next run.
fn assert_kept(output: &Output, calls: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(output),
        stderr(output)
    );
    assert!(!calls.contains("/labels/"), "{calls}");
    assert!(!calls.contains("gh pr merge"), "{calls}");
    let out = stdout(output);
    assert!(!out.contains("refresh: proving `main`"), "{out}");
    let kept = "refresh: PR 9 keeps `land-needed`, because its proof passed, its head moved, or GitHub didn't say, so the next run proves it again";
    assert!(out.contains(kept), "{out}");
}

/// A GitHub call that fails after the proof passed gets a second try, so the
/// PR merges in the same run, with one comment.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_a_pr_whose_comment_fails_once_after_its_proof() {
    let repo = falling("refresh-comment-once");
    repo.approved(&["journey fell from 2 to 1"]);

    let output = repo.refresh_failing_once("gh pr comment 9");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(repo.bin.join("ran").exists());
    let head = repo.head();
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &head)), "{calls}");
    assert!(calls.contains(&closed(7)), "{calls}");
    let comments = repo.pr_comments();
    let listed = format!("Merging this PR at `{head}` accepts:");
    assert_eq!(comments.matches(&listed).count(), 1, "{comments}");
    assert!(!comments.contains("takes it up"), "{comments}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_a_pr_whose_green_fails_once_after_its_proof() {
    let repo = Repo::new("refresh-green-once");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh_failing_once("state=success");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(repo.bin.join("ran").exists());
    assert_eq!(last_post(&repo), format!("success {GREEN}"));
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &repo.head())), "{calls}");
    assert!(!calls.contains("gh pr comment"), "{calls}");
}

/// `prepare` pushes only a head it proved, so whatever stops it after the
/// push is never the change's. The PR keeps `land-needed`, and the next run
/// finishes it.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_a_pr_that_github_fails_after_its_proof() {
    let repo = falling("refresh-comment-fails");
    repo.approved(&["journey fell from 2 to 1"]);
    fs::write(repo.bin.join("comment-fails"), "").unwrap();

    let output = repo.refresh();
    let calls = repo.calls();
    assert_kept(&output, &calls);
    // The comment and its second try. The refresh posts none of its own.
    assert_eq!(calls.matches("gh pr comment 9").count(), 2, "{calls}");
    assert_eq!(
        posts(&repo).pop().unwrap(),
        (
            repo.head(),
            "failure Proven, then stopped by an error".to_string()
        )
    );

    fs::remove_file(repo.bin.join("comment-fails")).unwrap();
    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &repo.head())), "{calls}");
    assert!(calls.contains(&closed(7)), "{calls}");
}

/// A call can fail after the proof and before the push, and then the
/// status says so.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_a_pr_that_github_fails_before_its_push() {
    let repo = Repo::new("refresh-read-fails");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    let head = repo.head();
    repo.set_open_prs(&[listed(9, BRANCH, &head, 7, false)]);
    repo.set_land_needed(&[7]);

    let fails = format!(
        "rm '{}'; {SOMETHING_WENT_WRONG}",
        repo.bin.join("ran").display()
    );
    let output = repo.refresh_running(MAIN_UNDER_THE_SLOT, &repo.after_the_proof(&fails));
    let calls = repo.calls();
    assert_kept(&output, &calls);
    // Once under the slot, and twice after the proof.
    assert_eq!(calls.matches(MAIN_UNDER_THE_SLOT).count(), 3, "{calls}");
    assert_eq!(repo.head(), head);
    assert_eq!(
        posts(&repo).pop().unwrap(),
        (head, "failure Proven, then stopped by an error".to_string())
    );
    assert!(!calls.contains("gh pr comment"), "{calls}");
}

/// A status that `prepare` posted can fail to read back, and then the
/// refresh posts nothing over it.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_a_pr_whose_status_it_can_not_read_after_the_proof() {
    let repo = Repo::new("refresh-status-unread");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    let head = repo.head();
    repo.set_open_prs(&[listed(9, BRANCH, &head, 7, false)]);
    repo.set_land_needed(&[7]);
    let unreadable = format!(
        ": > '{}'; rm '{}'; {SOMETHING_WENT_WRONG}",
        repo.bin.join("status-read-fails").display(),
        repo.bin.join("ran").display()
    );

    let output = repo.refresh_running(MAIN_UNDER_THE_SLOT, &repo.after_the_proof(&unreadable));
    let calls = repo.calls();
    assert_kept(&output, &calls);
    assert!(stderr(&output).contains("no status to read"));
    assert_eq!(repo.head(), head);
    assert_eq!(
        posts(&repo).pop().unwrap(),
        (head, "failure Proven, then stopped by an error".to_string())
    );
}

/// GitHub can fail the refresh's read of where the proof left the PR too.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_a_pr_whose_head_it_can_not_read_after_the_proof() {
    let repo = falling("refresh-head-unread");
    repo.approved(&["journey fell from 2 to 1"]);
    fs::write(repo.bin.join("comment-fails"), "").unwrap();

    let output = repo.refresh_failing_once("ls-remote origin refs/heads/7-x");
    assert!(repo.bin.join("ran").exists());
    let calls = repo.calls();
    assert_kept(&output, &calls);
    assert_eq!(calls.matches("gh pr comment 9").count(), 2, "{calls}");
}

/// GitHub's auto-merge squashes an armed PR seconds after `prepare` posts its
/// green, and deletes the branch, as this repository has it do. That is
/// before the refresh reads where the proof left the PR, and GitHub still
/// says what its head was.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_unlabels_a_pr_that_github_merged_after_its_proof() {
    let repo = Repo::armed_behind("refresh-auto-merged");
    // The green is posted first, by the call that this runs in place of.
    let auto_merge = r#""$0" "$@" || exit
squash 9 --squash --delete-branch --match-head-commit "${4##*/}"; exit"#;

    let output = repo.refresh_running("state=success", auto_merge);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(repo.bin.join("ran").exists());
    let out = stdout(&output);
    let row = format!("| #9 | merged | {GREEN} | ");
    assert!(summed_up(&out).contains(&row), "{out}");
    let calls = repo.calls();
    for number in [9, 7] {
        assert!(calls.contains(&unlabeled(number)), "{calls}");
    }
    // GitHub merged it, and closes its issue itself.
    assert!(!calls.contains("gh pr merge 9 -R"), "{calls}");
    assert!(!calls.contains(&closed(7)), "{calls}");
}

/// A proof that accepts something new turns auto-merge off, and that call
/// gets a second try too.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_turns_auto_merge_off_when_the_first_try_fails() {
    let repo = falling("refresh-disarm-once");
    repo.approved(&["it changes `.github/workflows/x.yml`"]);

    let output = repo.refresh_failing_once("--disable-auto");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert_eq!(
        calls.matches("gh pr merge 9 --disable-auto").count(),
        2,
        "{calls}"
    );
    assert!(repo.bin.join("disarmed-9").exists());
    let off = calls.rfind("gh pr merge 9 --disable-auto").unwrap();
    assert!(
        off < calls.find(&status(&head, "success")).expect(&calls),
        "{calls}"
    );
    assert!(!calls.contains(&merged(9, &head)), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
}

/// A call that turned auto-merge off can fail all the same, and the second
/// try finds it off.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_reads_auto_merge_again_before_it_turns_it_off_again() {
    let repo = falling("refresh-disarmed-anyway");
    repo.approved(&["it changes `.github/workflows/x.yml`"]);
    let disarmed = format!(
        ": > '{}'; {SOMETHING_WENT_WRONG}",
        repo.bin.join("disarmed-9").display()
    );

    let output = repo.refresh_running("--disable-auto", &disarmed);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert_eq!(
        calls.matches("gh pr merge 9 --disable-auto").count(),
        1,
        "{calls}"
    );
    assert_eq!(last_post(&repo), format!("success {GREEN}"));
    assert!(!calls.contains(&merged(9, &head)), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
}

impl Repo {
    /// The owner arms auto-merge on the PR again, after every comment so far.
    fn arm_again(&self, number: u64) {
        let armed = self.bin.join(format!("armed-{number}"));
        fs::write(armed, self.tick()).unwrap();
        let _ = fs::remove_file(self.bin.join(format!("disarmed-{number}")));
    }
}

/// A proof can post its comment and then fail to turn auto-merge off. The
/// owner armed the PR before that comment, so they didn't approve it, and
/// the next proof doesn't take it as approved.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_nothing_listed_after_the_owner_armed_it_until_they_arm_it_again() {
    let repo = falling("refresh-listed-after-arming");
    repo.approved(&["it changes `.github/workflows/x.yml`"]);

    let output = repo.refresh_failing("--disable-auto");
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert_eq!(
        calls.matches("gh pr merge 9 --disable-auto").count(),
        2,
        "{calls}"
    );
    assert!(!calls.contains(&merged(9, &repo.head())), "{calls}");
    let listed = format!("Merging this PR at `{}` accepts:", repo.head());
    assert!(repo.pr_comments().contains(&listed));

    repo.forget_calls();
    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert!(!calls.contains(&merged(9, &head)), "{calls}");
    assert!(repo.bin.join("disarmed-9").exists(), "{calls}");
    let why = "PR 9 stays open, because its proof accepts what the owner didn't approve: journey fell from 2 to 1. Arming its auto-merge again approves it";
    let out = stdout(&output);
    assert!(out.contains(&format!("refresh: {why}\n")), "{out}");

    repo.arm_again(9);
    repo.forget_calls();
    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains(&merged(9, &head)), "{calls}");
    assert!(calls.contains(&closed(7)), "{calls}");
}

/// A comment call can fail after GitHub took the comment.
#[cfg(target_os = "linux")]
#[test]
fn a_comment_that_was_posted_is_not_posted_again() {
    let repo = falling("refresh-comment-posted");
    repo.approved(&["journey fell from 2 to 1"]);
    let posted = format!("post_comment; {SOMETHING_WENT_WRONG}");

    let output = repo.refresh_running("gh pr comment 9", &posted);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert_eq!(calls.matches("gh pr comment 9").count(), 1, "{calls}");
    assert!(calls.contains(&merged(9, &head)), "{calls}");
    let listed = format!("Merging this PR at `{head}` accepts:");
    let comments = repo.pr_comments();
    assert_eq!(comments.matches(&listed).count(), 1, "{comments}");
}

/// A head that someone pushed during the proof wasn't proven, so it isn't
/// the change's failure either.
#[test]
fn a_refresh_keeps_a_pr_whose_head_someone_moved_during_its_proof() {
    let repo = Repo::new("refresh-pushed-during");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    // Its commit before the record, as a person would push it.
    let pushed = repo.origin(&["rev-parse", "refs/heads/7-x~1"]);
    let push = repo.update_ref("refs/heads/7-x", &pushed);

    let output = repo.refresh_running("cargo fmt", &push);
    assert!(repo.bin.join("ran").exists());
    let calls = repo.calls();
    assert_kept(&output, &calls);
    assert_eq!(repo.head(), pushed);
    assert!(!calls.contains("gh pr comment"), "{calls}");
}

/// A check that fails on a `main` that passes is the change's, so a worker
/// takes it up again.
#[test]
fn a_refresh_hands_back_a_pr_whose_check_fails() {
    let repo = Repo::new("refresh-check-fails");
    repo.change_branch("crates/demo/src/lib.rs", "pub  fn f( ) {}\n");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(last_post(&repo), "failure Failed: format");
    let calls = repo.calls();
    assert!(calls.contains(&unlabeled(7)), "{calls}");
    assert!(calls.contains(&unlabeled(9)), "{calls}");
    assert!(!calls.contains("gh pr merge"), "{calls}");
    let out = stdout(&output);
    assert_eq!(out.matches("refresh: proving `main`").count(), 1, "{out}");
    let comments = repo.pr_comments();
    assert!(comments.contains("Failed: format"), "{comments}");
    assert!(
        comments.contains("so a worker takes it up again"),
        "{comments}"
    );
}

/// The kernel picks what to kill from everything under a shared memory ceiling,
/// so a proof that failed while one was reached says nothing about the PR, even
/// when `main` would pass after it.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_a_pr_whose_proof_ran_out_of_shared_memory() {
    let repo = Repo::new("refresh-ceiling");
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap();
    let own = cgroup.lines().find_map(|line| line.strip_prefix("0::/"));
    let cgroups = repo.bin.join("cgroups");
    let slice = cgroups.join(own.unwrap()).parent().unwrap().to_path_buf();
    fs::create_dir_all(&slice).unwrap();
    let events = slice.join("memory.events.local");
    fs::write(&events, "max 2\noom 1\noom_kill 0\n").unwrap();
    repo.change_branch(
        "crates/demo/src/lib.rs",
        &format!(
            "#[test]\nfn one() {{\n    std::fs::write({events:?}, \"max 3\\noom 2\\noom_kill 0\\n\").unwrap();\n    panic!();\n}}\n"
        ),
    );
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.git(&["checkout", "-q", "main"]);

    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("XTASK_CGROUPS", &cgroups),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(last_post(&repo).starts_with("failure Failed: "));
    assert!(fs::read_to_string(&events).unwrap().contains("oom 2"));
    let calls = repo.calls();
    for number in [7, 9] {
        assert!(!calls.contains(&unlabeled(number)), "{calls}");
    }
    assert!(!calls.contains("pr comment"), "{calls}");
    let out = stdout(&output);
    assert!(out.contains("a memory ceiling was reached"), "{out}");
    assert!(!out.contains("refresh: proving `main`"), "{out}");
}

/// A head that a person pushed after the proof isn't the one it proved.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_merges_no_pr_whose_head_moved() {
    let repo = Repo::new("refresh-head-moved");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.git(&["checkout", "-q", "main"]);

    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            // A PR behind `main` has its status read first after the proof,
            // which is after the refresh read its head.
            .env("RUN_ON", "/commits/")
            .env(
                "RUN_COMMAND",
                repo.update_ref("refs/heads/7-x", "refs/heads/main"),
            ),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let out = stdout(&output);
    assert!(
        out.contains("refresh: PR 9 stays open, because its head moved from "),
        "{out}"
    );
    let calls = repo.calls();
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
}

/// `prepare` refuses a PR with a standing change request, so a green from
/// before the review doesn't merge it either.
#[test]
fn a_refresh_merges_no_green_pr_that_a_review_asked_to_change() {
    let repo = Repo::new("refresh-changes-requested");
    repo.prepared(BRANCH, 7, "");
    repo.set_pr(&Pr {
        reviews: &[("a", "CHANGES_REQUESTED")],
        ..Pr::default()
    });
    repo.set_green(&repo.head());
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("requested changes"),
        "{}",
        stdout(&output)
    );
    assert!(!repo.calls().contains("gh pr merge"), "{}", repo.calls());
}

/// The label goes from the issue that this run listed the PR with, and that
/// is the issue to close. A PR that has come to close another one waits for a
/// run that lists it so.
#[test]
fn a_refresh_merges_no_green_pr_that_came_to_close_another_issue() {
    let repo = Repo::new("refresh-issue-changed");
    repo.prepared(BRANCH, 7, "");
    repo.set_pr(&Pr {
        closes: &[8],
        ..Pr::default()
    });
    repo.set_green(&repo.head());
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(
        stdout(&output).contains("the issue it closes changed"),
        "{}",
        stdout(&output)
    );
    let calls = repo.calls();
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert!(!calls.contains("-X DELETE"), "{calls}");
    assert!(!calls.contains("-X PATCH"), "{calls}");
}

/// `gh pr merge` can fail after its squash, as when it can't delete the
/// branch. The PR merged all the same, so its issue is closed, and the
/// refresh prints the error.
#[test]
fn a_refresh_closes_the_issue_when_gh_fails_after_its_squash() {
    let repo = Repo::new("refresh-late-failure");
    repo.prepared(BRANCH, 7, "");
    repo.set_green(&repo.head());
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    fs::write(repo.bin.join("merge-fails-late"), "").unwrap();

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_says_late_failure(&output, "refresh", 9);
    let calls = repo.calls();
    let (unlabel, close) = (calls.find(&unlabeled(7)), calls.find(&closed(7)));
    assert!(unlabel.is_some() && unlabel < close, "{calls}");
}

/// A worker can stop before it parks, and the owner can set `land-needed`
/// on the PR. No agent holds an issue once its PR merged, so the refresh
/// removes `in-progress` from it, as a merge does.
#[test]
fn a_refresh_that_merges_removes_in_progress_from_the_issue() {
    let repo = Repo::new("refresh-released");
    repo.prepared(BRANCH, 7, "");
    let head = repo.head();
    repo.set_green(&head);
    repo.set_open_prs(&[listed(9, BRANCH, &head, 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    let squash = calls.find(&merged(9, &head));
    let release = calls.find(&unlabels(7, "in-progress"));
    assert!(squash.is_some() && squash < release, "{calls}");
}

/// The next run lists only open PRs, so a step after the squash that fails
/// can't be retried. The PR merged all the same, and the run names what is
/// left to do.
#[test]
fn a_refresh_that_merges_says_so_when_a_later_step_fails() {
    let repo = Repo::new("refresh-left-undone");
    repo.prepared(BRANCH, 7, "");
    repo.set_green(&repo.head());
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    for name in ["refuse-label-7", "refuse-close-7"] {
        fs::write(repo.bin.join(name), "").unwrap();
    }

    let (output, summary) = repo.refresh_summed_up();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(summary.contains("| #9 | merged | "), "{summary}");
    let said = stderr(&output);
    assert!(!said.contains("wasn't merged"), "{said}");
    for left in [
        "refresh: PR 9 merged, but issue 7 keeps `land-needed`: ",
        "refresh: PR 9 merged, but issue 7 keeps `in-progress`: ",
        "refresh: PR 9 merged, but issue 7 is still open: ",
    ] {
        assert!(said.contains(left), "{said}");
    }
    // Each step gets a try, so one that fails stops none of the others.
    let calls = repo.calls();
    assert!(calls.contains(&unlabeled(9)), "{calls}");
    assert!(calls.contains(&closed(7)), "{calls}");
}

/// Each merge moves `main`, so a PR that was green on the old one is proven
/// again before it merges.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_a_pr_that_an_earlier_merge_left_behind() {
    let repo = Repo::new("refresh-left-behind");
    repo.other_pr(
        4,
        "8-y",
        &Pr {
            closes: &[8],
            ..Pr::default()
        },
    );
    repo.prepared(BRANCH, 7, "");
    let (nine, four) = (repo.head(), repo.head_of("8-y"));
    repo.set_green(&nine);
    repo.set_green(&four);
    repo.set_open_prs(&[
        listed(4, "8-y", &four, 8, false),
        listed(9, BRANCH, &nine, 7, false),
    ]);
    repo.set_land_needed(&[7, 8]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains(&merged(4, &four)), "{calls}");
    assert!(
        stdout(&output).contains("refresh: proving PR 9 (1 of 1)\n"),
        "{}",
        stdout(&output)
    );
    assert_ne!(repo.head(), nine);
    // PR 9 went onto the squash of PR 4, which is below its own on `main`.
    let squash = repo.origin(&["rev-parse", &format!("{}~2", repo.head())]);
    assert_eq!(squash, repo.origin(&["rev-parse", "refs/heads/main~1"]));
    assert_eq!(repo.tree(&squash), repo.tree(&four));
    assert!(calls.contains(&merged(9, &repo.head())), "{calls}");
}

/// A proof that fails only because `main` moved says nothing about the
/// change, so the PR keeps waiting for the next run.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_keeps_a_pr_waiting_when_main_moved_during_its_proof() {
    let repo = Repo::new("refresh-main-moved");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);
    repo.git(&["checkout", "-q", "main"]);

    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("refresh")
            .env("RUN_ON", "cargo build --release")
            .env(
                "RUN_COMMAND",
                repo.update_ref("refs/heads/main", "refs/heads/7-x"),
            ),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(
        last_post(&repo),
        "failure `main` moved during the merge, so this head wasn't tested on it. Run it again"
    );
    let calls = repo.calls();
    assert!(!calls.contains("gh pr merge"), "{calls}");
    assert!(!calls.contains("/labels/"), "{calls}");
    assert_eq!(repo.pr_comments(), "");
}

/// Every `prepare` builds the xtask of the newest `main`, whatever `refresh`
/// was built from.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_built_from_an_older_main_proves_with_the_newest() {
    let repo = Repo::new("refresh-older-checks");
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.xtask(&["refresh"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(last_post(&repo), "success spec 0 of 2, journey 1 of 1");
}

/// It also waits for the owner, which a refresh proves like any other.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_a_change_to_xtask_with_its_own_xtask_too() {
    failing();
    let base = record(0, 1, "");
    let repo = Repo::with(
        "refresh-own-runner",
        &[("harness/ledger/3.toml", base.as_str())],
        &[
            ("xtask/src/journey.rs", "// variant: failing\n"),
            ("xtask/src/accepts.rs", "// what waits\n"),
        ],
    );
    repo.prepared(BRANCH, 7, "");
    repo.advance_main("later.txt", "x\n");
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.set_land_needed(&[7]);

    let output = repo.refresh();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(last_post(&repo), "success spec 0 of 2, journey 0 of 1");
    let comments = repo.pr_comments();
    assert!(comments.contains("journey fell from 1 to 0"), "{comments}");
    assert!(
        comments.contains("it changes `xtask/src/accepts.rs`, which decides"),
        "{comments}"
    );
}

/// The nightly prepares its revert PR and labels its issue `land-needed`.
/// Once the owner arms auto-merge, a refresh proves the revert on the newest
/// `main` and squashes it, even after `main` moved.
#[cfg(target_os = "linux")]
#[test]
fn a_refresh_proves_and_squashes_an_armed_revert_pr_behind_main() {
    let (repo, _) = revert_of_a_check("refresh-revert", None);
    repo.advance_main("harness/ledger/3.toml", &record(0, 1, KEPT));
    repo.set_pr(&Pr {
        body: "Hill: none, this is a revert.\n\nCloses #7.\n",
        ..Pr::default()
    });
    let prepared = repo.prepare();
    assert_prepared(&repo, &prepared);
    let comments = repo.pr_comments();
    assert!(comments.contains("exact revert"), "{comments}");
    // Another PR merges to `main`, leaving the revert PR behind. Its bench
    // measured what no proof of the revert does.
    let newest = "version_ms = 5\n";
    repo.advance_main("later.txt", "x\n");
    repo.advance_main("harness/ledger/3.toml", &record(0, 1, newest));
    repo.set_open_prs(&[listed(9, BRANCH, &repo.head(), 7, false)]);
    repo.arm_again(9);
    repo.set_land_needed(&[7]);
    repo.forget_calls();

    let (output, summary) = repo.refresh_summed_up();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    let head = repo.head();
    let calls = repo.calls();
    assert!(!calls.contains("--disable-auto"), "{calls}");
    assert!(!stdout(&output).contains("bench:"), "{}", stdout(&output));
    assert!(calls.contains(&status(&head, "success")), "{calls}");
    assert!(calls.contains(&merged(9, &head)), "{calls}");
    assert!(calls.contains(&unlabeled(7)), "{calls}");
    assert!(calls.contains(&unlabeled(9)), "{calls}");
    assert!(calls.contains(&closed(7)), "{calls}");
    assert!(summary.contains("| #9 | merged | "), "{summary}");
    let listed = format!("Merging this PR at `{head}` accepts:\n\n- an exact revert");
    assert!(
        repo.pr_comments().contains(&listed),
        "{}",
        repo.pr_comments()
    );
    // The revert kept `later.txt` from the newer `main`, undid the check, and
    // kept the reverted commit's ledger record.
    let main = repo.origin(&["rev-parse", "refs/heads/main"]);
    assert_eq!(
        repo.origin(&["show", &format!("{main}:crates/demo/src/lib.rs")]),
        NO_CHECK.trim_end()
    );
    assert_eq!(repo.origin(&["show", &format!("{main}:later.txt")]), "x");
    repo.origin(&["cat-file", "-e", &format!("{main}:harness/ledger/8.toml")]);
    let record = repo.origin(&["show", &format!("{main}:harness/ledger/7.toml")]);
    assert!(
        record.contains(&format!("\n[budgets]\n{newest}")),
        "{record}"
    );
}

/// GitHub's combined status can still show an older `pending` a moment after
/// `prepare` posts a failure. The refresh reads again, so it keeps the reason
/// `prepare` gave, posts no `Not proven`, and proves nothing on `main`.
#[test]
fn a_refresh_keeps_a_failed_prepares_reason_when_github_status_lags() {
    let repo = Repo::new("refresh-status-lags");
    repo.prepared(BRANCH, 7, "");
    // It conflicts with `main`, so `prepare` fails it in words.
    repo.change_branch("crates/demo/src/lib.rs", "pub fn g() {}\n");
    repo.advance_main("crates/demo/src/lib.rs", "pub fn h() {}\n");
    let head = repo.head();
    repo.set_open_prs(&[listed(9, BRANCH, &head, 7, false)]);
    repo.set_land_needed(&[7]);
    // The branch is behind `main`, so the first `/commits/` read comes right
    // after `prepare` fails. Give it the older `pending` once.
    let lagging = r#"printf '{"statuses":[{"context":"xtask/gate","state":"pending","description":"Queued, next"}]}\n'; exit 0"#;

    let output = repo.refresh_running("/commits/", lagging);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(repo.bin.join("ran").exists());
    let out = stdout(&output);
    assert!(!out.contains("proving `main`"), "{out}");
    let summary = summed_up(&out);
    assert!(
        summary.contains(&format!("| #9 | not proven | {NO_REBASE} | ")),
        "{summary}"
    );
    let calls = repo.calls();
    assert!(!calls.contains("Not proven"), "{calls}");
    assert_eq!(last_post(&repo), format!("failure {NO_REBASE}"));
    assert!(calls.contains(&unlabeled(9)), "{calls}");
    assert!(calls.contains(&unlabeled(7)), "{calls}");
    let comments = repo.pr_comments();
    assert!(comments.contains(NO_REBASE), "{comments}");
    assert!(!comments.contains("Not proven"), "{comments}");
}
