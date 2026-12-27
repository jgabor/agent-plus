use super::*;

#[test]
fn a_tool_just_written_can_run_while_other_threads_start_processes() {
    let directory = tmp().join("merge/fresh-tool");
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    fs::create_dir_all(&directory).unwrap();
    thread::scope(|scope| {
        for worker in 0..16 {
            let directory = &directory;
            scope.spawn(move || {
                for round in 0..200 {
                    let tool = directory.join(format!("tool-{worker}-{round}"));
                    common::write_tool(&tool, "#!/bin/sh\nexit 0\n");
                    let status = Command::new(&tool).status().unwrap();
                    assert!(status.success());
                }
            });
        }
    });
}

impl Repo {
    /// `main` and the branch are where they were, and the PR is still open.
    #[track_caller]
    fn assert_unmerged(&self, output: &Output, main: &str, head: &str, why: &str) {
        assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
        assert!(stderr(output).contains(why), "{}", stderr(output));
        assert_eq!(self.origin(&["rev-parse", "refs/heads/main"]), main);
        let branch = format!("refs/heads/{BRANCH}");
        assert_eq!(self.origin(&["rev-parse", &branch]), head);
        assert!(!self.bin.join("merged-9").exists());
    }
}

/// GitHub's ruleset on `main` wants a branch that is up to date with it.
#[test]
fn the_fake_gh_refuses_to_squash_a_head_behind_main() {
    let repo = Repo::new("squash-behind");
    repo.advance_main("other.txt", "y\n");
    let (main, head) = (repo.origin(&["rev-parse", "refs/heads/main"]), repo.head());
    let output = repo.squash_at(&head);
    let why = "is not mergeable: the head branch is not up to date with the base branch";
    repo.assert_unmerged(&output, &main, &head, why);
}

/// `--match-head-commit` names the head that was proven.
#[test]
fn the_fake_gh_refuses_to_squash_a_head_that_moved() {
    let repo = Repo::new("squash-moved");
    let proven = repo.head();
    repo.change_branch("later.txt", "x\n");
    let (main, head) = (repo.origin(&["rev-parse", "refs/heads/main"]), repo.head());
    let output = repo.squash_at(&proven);
    repo.assert_unmerged(&output, &main, &head, "Head branch was modified");
}

impl Repo {
    /// Posts `state` as the `xtask/gate` of `head`, as `xtask` does.
    fn post_gate(&self, head: &str, state: &str) {
        let output = self.output(
            self.command(self.bin.join("gh"))
                .args(["api", "-X", "POST"])
                .arg(format!("repos/{{owner}}/{{repo}}/statuses/{head}"))
                .args(["-f", &format!("state={state}")])
                .args(["-f", "context=xtask/gate", "-f", "description=d"]),
        );
        assert!(output.status.success(), "{}", stderr(&output));
    }
}

/// GitHub's ruleset on `main` wants a green `xtask/gate` on the head, and
/// only its newest state counts.
#[test]
fn the_fake_gh_refuses_to_squash_a_head_whose_gate_is_not_green() {
    let repo = Repo::new("squash-not-green");
    let (main, head) = (repo.origin(&["rev-parse", "refs/heads/main"]), repo.head());
    let why = "is not mergeable: the base branch policy prohibits the merge";
    for posted in [&[][..], &["pending"], &["success", "failure"]] {
        for state in posted {
            repo.post_gate(&head, state);
        }
        repo.assert_unmerged(&repo.squash_at(&head), &main, &head, why);
    }
    repo.post_gate(&head, "success");
    let output = repo.squash_at(&head);
    assert!(output.status.success(), "{}", stderr(&output));
}

/// The ruleset allows no other merge method, and `gh` picks none by itself.
#[test]
fn the_fake_gh_refuses_to_merge_without_squash() {
    let repo = Repo::new("squash-only");
    let (main, head) = (repo.origin(&["rev-parse", "refs/heads/main"]), repo.head());
    repo.post_gate(&head, "success");
    for method in [&[][..], &["--merge"], &["--rebase"]] {
        let output = repo.merge_at(&head, method);
        repo.assert_unmerged(&output, &main, &head, "only `--squash` can merge");
    }
}
