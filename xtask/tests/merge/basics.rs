use super::*;

#[cfg(target_os = "linux")]
#[test]
fn a_merge_records_pushes_verifies_and_squashes() {
    let repo = Repo::new("happy");
    let output = repo.merge();
    assert_merged(&repo, &output);
    // It took the slot at once.
    assert!(!stderr(&output).contains(SLOT_WAIT), "{}", stderr(&output));

    let head = repo.head();
    let gated = repo.origin(&["rev-parse", &format!("{head}~1")]);
    assert_eq!(repo.commits_on_branch(), 2);
    assert_eq!(
        repo.origin(&["diff-tree", "--no-commit-id", "--name-only", "-r", &head]),
        "harness/ledger/7.toml"
    );
    let record = repo.origin(&["show", &format!("{head}:harness/ledger/7.toml")]);
    assert!(record.contains("issue = 7\npr = 9\n"), "{record}");
    assert!(
        record.contains(&format!("commit = \"{gated}\"")),
        "{record}"
    );
    assert!(
        record.contains("journey = { passing = 1, steps = 1 }"),
        "{record}"
    );

    let calls = repo.calls();
    assert!(
        calls.contains(&format!(
            "gh pr merge 9 -R o/r --squash --delete-branch --match-head-commit {head}"
        )),
        "{calls}"
    );
    assert!(
        calls.contains(&format!(
            "gh api -X POST repos/{{owner}}/{{repo}}/statuses/{head} -f state=success -f context=xtask/gate"
        )),
        "{calls}"
    );
}

/// A journey step that fetches the pinned OS layer into its store, and a file
/// into the download cache.
const FETCHES: &str = "#!/bin/sh\nmkdir -p \"$HOME/.local/share/ap/zstd-layers\" \"$XDG_CACHE_HOME/ap\"\necho os >\"$HOME/.local/share/ap/zstd-layers/0a0a\"\necho harness >\"$XDG_CACHE_HOME/ap/harness\"\n";
const OS_PIN: &str = "url = \"https://example.com/os\"\nsha256 = \"0a0a\"\n";
/// A library with one test, which no spec sentence names.
const ONE_TEST: &str = "#[test]\nfn one() {}\n";

#[cfg(target_os = "linux")]
#[test]
fn a_proof_records_and_prints_where_its_time_went_and_what_it_fetched() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "spent",
        &[
            ("harness/ledger/3.toml", base.as_str()),
            ("guest/os/pin.toml", OS_PIN),
            ("crates/demo/src/lib.rs", ONE_TEST),
        ],
        // A change to `demo`'s tests runs them, and no bench.
        &[
            ("harness/journey/one.sh", FETCHES),
            ("crates/demo/tests/two.rs", "#[test]\nfn two() {}\n"),
        ],
    );
    let output = repo.merge();
    assert_merged(&repo, &output);
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    let (_, spent) = record.split_once("\n[seconds]\n").expect(&record);
    let keys: Vec<&str> = spent
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(" = ").map(|(key, _)| key))
        .collect();
    assert_eq!(
        keys,
        [
            "slot",
            "place",
            "activity_lock",
            "start",
            "lint",
            "tests",
            "journey",
            "steps",
            "programs"
        ],
        "{record}"
    );
    assert!(spent.contains("\nsteps = { 1 = "), "{record}");
    let program = |name: &str| {
        let start = format!("{{ package = \"demo\", name = \"{name}\", seconds = ");
        let (_, rest) = spent.split_once(&start).expect(&record);
        let rest = rest.lines().next().unwrap_or_default();
        let rest = rest.strip_suffix(" }]").unwrap_or(rest);
        rest.split_once(" }, { ")
            .map_or(rest, |(program, _)| program)
    };
    let lib = program("unittests src/lib.rs");
    let (_, tests) = lib.split_once(", tests = ").expect(&record);
    let (longest, sum) = tests
        .strip_prefix("1, longest = { name = \"one\", seconds = ")
        .and_then(|longest| longest.split_once(" }, sum = "))
        .expect(&record);
    for seconds in [longest, sum] {
        assert!(seconds.parse::<f64>().is_ok(), "{record}");
    }
    assert!(
        program("doc-tests").ends_with(", tests = 0, sum = 0.0"),
        "{record}"
    );
    assert!(
        record.ends_with("\n\n[downloads]\nlayers = 1\nfiles = 1"),
        "{record}"
    );
    let printed = stdout(&output);
    for line in [
        "merge: where the proof's time went, in seconds:\n",
        "\n  start ",
        "\n  lint ",
        "\n  step 1 ",
        "\n  demo unittests src/lib.rs ",
        "\nmerge: the proof fetched 1 layer and 1 file\n",
    ] {
        assert!(printed.contains(line), "{line:?} in {printed}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_merge_leaves_the_callers_checkout_alone() {
    let repo = Repo::new("alone");
    let before = repo.git(&["rev-parse", "HEAD"]);
    assert_merged(&repo, &repo.merge());
    assert_eq!(repo.git(&["rev-parse", "HEAD"]), before);
    assert_eq!(repo.git(&["status", "--porcelain"]), "");
    assert!(repo.merge_trees().is_empty(), "{:?}", repo.merge_trees());
    assert_eq!(repo.git(&["worktree", "list"]).lines().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn a_merge_works_from_a_checkout_of_main() {
    let repo = Repo::new("from-main");
    repo.git(&["checkout", "-q", "main"]);
    assert_merged(&repo, &repo.merge());
}

#[cfg(target_os = "linux")]
#[test]
fn a_merge_rebases_onto_the_newest_main() {
    let repo = Repo::new("rebase");
    repo.advance_main("other.txt", "y\n");
    assert_merged(&repo, &repo.merge());
    // The `main` that the squash went onto.
    let main = repo.origin(&["rev-parse", "refs/heads/main~1"]);
    assert_eq!(repo.origin(&["merge-base", &main, &repo.head()]), main);
    assert_eq!(repo.commits_on_branch(), 2);
}

/// Two PRs merge against one origin, one after the other, as on GitHub. The
/// second is rebased onto the first one's squash, and `main` ends with a
/// squash of each, with the tree of the head that its PR recorded. A merge
/// of the second PR then finds it merged.
#[cfg(target_os = "linux")]
#[test]
fn a_second_merge_rebases_onto_the_first_ones_squash() {
    let repo = Repo::new("squashes");
    repo.other_pr(10, "8-y", &Pr::default());
    let before = repo.origin(&["rev-parse", "refs/heads/main"]);
    let merge = |number: &str| repo.output(standing_in(&repo).args(["merge", number]));
    for number in ["9", "10"] {
        let output = merge(number);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    let range = format!("{before}..refs/heads/main");
    let squashes = repo.origin(&["rev-list", "--reverse", &range]);
    let squashes: Vec<&str> = squashes.lines().collect();
    let heads = [repo.head(), repo.head_of("8-y")];
    assert_eq!(squashes.len(), heads.len(), "{squashes:?}");
    for (squash, head) in squashes.iter().zip(&heads) {
        assert_eq!(repo.tree(squash), repo.tree(head));
    }
    let below = repo.origin(&["rev-parse", &format!("{}~2", heads[1])]);
    assert_eq!(below, squashes[0]);

    let again = merge("10");
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    let out = stdout(&again);
    assert!(out.contains("merge: PR 10 is already merged"), "{out}");
}

/// No agent holds an issue once its PR merged, so the merge removes
/// `in-progress` from the issue that the PR closes, after the squash.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_removes_in_progress_from_the_issue_it_closes() {
    let repo = Repo::new("released");
    let output = repo.output(standing_in(&repo).args(["merge", "9"]));
    assert_merged(&repo, &output);
    let calls = repo.calls();
    let squash = calls.find("gh pr merge 9 ");
    let release = calls.find(&unlabels(7, "in-progress"));
    assert!(squash.is_some() && squash < release, "{calls}");
}

/// The PR merged all the same, so a label that can't be removed fails
/// nothing, and the merge says what it left.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_that_can_not_remove_in_progress_still_merges_and_says_so() {
    let repo = Repo::new("unreleased");
    fs::write(repo.bin.join("refuse-label-7"), "").unwrap();
    let output = repo.output(standing_in(&repo).args(["merge", "9"]));
    assert_merged(&repo, &output);
    let said = stderr(&output);
    assert!(
        said.contains("merge: PR 9 merged, but issue 7 keeps `in-progress`: "),
        "{said}"
    );
    assert!(
        repo.calls().contains(&unlabels(7, "in-progress")),
        "{}",
        repo.calls()
    );
}

/// `gh pr merge` can fail after GitHub has squashed the PR, as when deleting
/// the branch fails. The PR merged all the same, so the merge says so, prints
/// the error, exits 0, and removes `in-progress` from the issue.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_whose_squash_lands_before_gh_fails_still_merges_and_unclaims() {
    let repo = Repo::new("late-failure");
    fs::write(repo.bin.join("merge-fails-late"), "").unwrap();
    let output = repo.output(standing_in(&repo).args(["merge", "9"]));
    assert_merged(&repo, &output);
    let head = repo.head();
    let printed = stdout(&output);
    assert!(
        printed.contains(&format!("merge: PR 9 merged at {head}")),
        "{printed}"
    );
    assert_says_late_failure(&output, "merge", 9);
    let calls = repo.calls();
    let squash = calls.find("gh pr merge 9 ");
    let release = calls.find(&unlabels(7, "in-progress"));
    assert!(squash.is_some() && squash < release, "{calls}");
    assert_eq!(
        posts(&repo).pop().unwrap(),
        (head, "success spec 0 of 2, journey 1 of 1".to_string())
    );
}

#[test]
fn a_conflict_stops_the_merge_and_leaves_the_branch() {
    let repo = Repo::new("conflict");
    repo.advance_main(JOURNEY_READS, "from main\n");
    let before = repo.head();
    let output = repo.merge();
    assert_refused(&repo, &output, "rebase");
    assert_eq!(repo.head(), before);
    assert!(repo.merge_trees().is_empty(), "{:?}", repo.merge_trees());
    assert_eq!(repo.git(&["worktree", "list"]).lines().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn a_record_left_at_the_tip_is_replaced() {
    let repo = Repo::new("left-record");
    let old = record(0, 1, "");
    repo.change_branch("harness/ledger/7.toml", &old);
    assert_merged(&repo, &repo.merge());
    assert_eq!(repo.commits_on_branch(), 2);
    let record = repo.origin(&["show", &format!("{}:harness/ledger/7.toml", repo.head())]);
    assert!(record.contains("pr = 9\n"), "{record}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_without_auto_merge_needs_the_owner() {
    let repo = Repo::new("no-auto-merge");
    repo.set_issue(&[]);
    let output = repo.merge();
    assert_refused(&repo, &output, "auto:merge");
    assert!(stderr(&output).contains("prepare"), "{}", stderr(&output));
    assert_prepared(&repo, &repo.prepare());
}

#[cfg(target_os = "linux")]
#[test]
fn a_pr_with_both_auto_pr_and_auto_merge_needs_the_owner() {
    let repo = Repo::new("auto-pr-and-merge");
    repo.set_issue(&["auto:pr", "auto:merge"]);
    let output = repo.merge();
    assert_refused(&repo, &output, "auto:pr");
    assert!(stderr(&output).contains("prepare"), "{}", stderr(&output));
    assert_prepared(&repo, &repo.prepare());
}

#[test]
fn a_pr_must_close_exactly_one_issue_here() {
    let repo = Repo::new("no-issue");
    for (closes, elsewhere) in [
        (&[][..], &[][..]),
        (&[7, 8][..], &[][..]),
        (&[][..], &[7][..]),
    ] {
        repo.set_pr(&Pr {
            closes,
            elsewhere,
            ..Pr::default()
        });
        assert_refused(&repo, &repo.merge(), "Closes #");
    }
}

#[test]
fn a_standing_change_request_is_refused() {
    let repo = Repo::new("changes");
    for reviews in [
        &[("a", "CHANGES_REQUESTED")][..],
        &[("a", "CHANGES_REQUESTED"), ("a", "COMMENTED")][..],
        &[("a", "APPROVED"), ("a", "CHANGES_REQUESTED")][..],
        &[("a", "CHANGES_REQUESTED"), ("b", "APPROVED")][..],
    ] {
        repo.set_pr(&Pr {
            reviews,
            ..Pr::default()
        });
        assert_refused(&repo, &repo.prepare(), "changes");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_change_request_that_was_answered_does_not_block() {
    for (index, reviews) in [
        &[("a", "CHANGES_REQUESTED"), ("a", "APPROVED")][..],
        &[("a", "DISMISSED")][..],
    ]
    .into_iter()
    .enumerate()
    {
        let repo = Repo::new(&format!("answered-{index}"));
        repo.set_pr(&Pr {
            reviews,
            ..Pr::default()
        });
        assert_merged(&repo, &repo.merge());
    }
}

#[test]
fn a_pr_from_a_fork_is_refused() {
    let repo = Repo::new("fork");
    repo.set_pr(&Pr {
        fork: true,
        ..Pr::default()
    });
    assert_refused(&repo, &repo.prepare(), "fork");
}

#[test]
fn a_pr_against_another_branch_is_refused() {
    let repo = Repo::new("other-base");
    repo.set_pr(&Pr {
        base: "release",
        ..Pr::default()
    });
    assert_refused(&repo, &repo.merge(), "main");
}

#[test]
fn an_already_merged_pr_succeeds_without_merging_again() {
    let repo = Repo::new("merged");
    repo.set_pr(&Pr {
        state: "MERGED",
        ..Pr::default()
    });
    let output = repo.merge();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!repo.calls().contains("gh pr merge"));
}

#[test]
fn a_closed_pr_is_a_problem() {
    let repo = Repo::new("closed");
    repo.set_pr(&Pr {
        state: "CLOSED",
        ..Pr::default()
    });
    assert_eq!(repo.merge().status.code(), Some(2));
}

#[test]
fn bad_usage_is_a_problem() {
    let repo = Repo::new("usage");
    for args in [
        &["merge"][..],
        &["merge", "x"][..],
        &["merge", "1", "extra"][..],
    ] {
        let output = repo.xtask(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("`merge` takes"), "{args:?}");
    }
}

#[test]
fn a_failing_gate_stops_the_merge() {
    let repo = Repo::new("gate-fails");
    repo.change_branch("crates/demo/src/lib.rs", "pub  fn f( ) {}\n");
    let output = repo.merge();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("fail format"),
        "{}",
        stdout(&output)
    );
    assert!(!repo.calls().contains("git push"));
}

/// Binds a socket in its crate, which works only where the path is short.
const BINDS_A_SOCKET: &str = "#[test]\nfn binds() {\n    let path = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"s.sock\");\n    std::os::unix::net::UnixListener::bind(&path).unwrap();\n    std::fs::remove_file(&path).unwrap();\n}\n";

/// A worker's worktree is long, so a check that needs a short path must fail
/// in the merge too, even when the temporary directory is short.
#[test]
fn a_check_that_needs_a_short_path_fails_the_proof() {
    let mut repo = Repo::new("short-path");
    let short = env::temp_dir().join(format!("xm{}", std::process::id()));
    if short.exists() {
        fs::remove_dir_all(&short).unwrap();
    }
    fs::create_dir_all(&short).unwrap();
    repo.temp = short.clone();
    repo.change_branch("crates/demo/src/lib.rs", BINDS_A_SOCKET);
    let output = repo.prepare();
    fs::remove_dir_all(&short).unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("fail tests"),
        "{}",
        stdout(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_callers_cargo_settings_do_not_reach_the_merge() {
    let repo = Repo::new("caller-config");
    repo.write(
        ".cargo/config.toml",
        "[build]\nrustc-wrapper = \"/bin/false\"\n",
    );
    assert_merged(&repo, &repo.merge());
}

#[cfg(target_os = "linux")]
#[test]
fn a_record_commit_that_changes_more_is_not_merged() {
    let repo = Repo::new("sneaky");
    let hook = repo.root.join(".git/hooks/pre-commit");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    common::write_tool(
        &hook,
        "#!/bin/sh\necho x > sneaky.txt\ngit add sneaky.txt\n",
    );
    let output = repo.merge();
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("sneaky.txt"),
        "{}",
        stderr(&output)
    );
    assert!(!repo.calls().contains("gh pr merge"), "{}", repo.calls());
    // Its proof passed before the record commit changed more.
    assert_eq!(
        posts(&repo).pop().unwrap(),
        (
            repo.head(),
            "failure Proven, then stopped by an error".to_string()
        )
    );
}
