//! What the nightly job does when `main` fails the gate: finds the first bad
//! commit, and opens a revert PR for the owner to merge.

use crate::forge::{Forge, Gh};
use crate::limit::Deadline;
use crate::lock::{self, Hold};
use crate::merge::Tree;
use crate::refresh::{self, Gated};
use crate::work::LAND_NEEDED;
use crate::{Problem, base};
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

const ISSUE_TITLE: &str = "`main` fails the gate";
const LEDGER: &str = "harness/ledger";
/// Starts a comment that says how a response ended.
const RESPONDED: &str = "<!-- nightly response -->";
/// How many commits to ask GitHub about, looking for a passing nightly.
const REACH: usize = 200;
/// Names the throwaway tree. An issue or PR never has this number.
const TREE: u64 = 0;

/// A response that has its issue, and a commit to bisect from, which
/// [`Response::run`] does.
pub struct Response {
    issue: u64,
    good: String,
    slot: Hold,
}

/// Files the one issue that a response reports to. An issue that says how an
/// earlier night ended stops this, until the owner closes it. One with no such
/// comment is from a run that died, so this picks it up. With no commit to
/// bisect from, it tells the issue so, and there is nothing to run.
pub fn respond(root: &Path, head: &str, status: &str) -> Result<Option<Response>, Problem> {
    let slot = lock::response_slot(root)?;
    let gh = Gh::new(root);
    let open = gh
        .open_issues()?
        .into_iter()
        .find(|issue| issue.title == ISSUE_TITLE);
    let issue = match open {
        Some(issue) => {
            let owner = gh.owner()?;
            let responded = gh
                .issue(issue.number)?
                .comments
                .iter()
                .any(|comment| comment.author == owner && comment.body.starts_with(RESPONDED));
            if responded {
                println!("nightly: #{} already covers the failing gate", issue.number);
                return Ok(None);
            }
            println!("nightly: picking up #{}", issue.number);
            issue.number
        }
        None => {
            let issue = gh.create_issue(ISSUE_TITLE, &issue_body(head))?;
            println!("nightly: filed #{issue}");
            issue
        }
    };
    let outcome = match newest_passing(root, &gh, head, status) {
        Ok(Some(good)) => return Ok(Some(Response { issue, good, slot })),
        Ok(None) => format!(
            "Found no passing `{status}` in the {REACH} commits before `{head}`, so nothing was bisected."
        ),
        Err(problem) => failed(problem),
    };
    tell(&gh, issue, &outcome)?;
    Ok(None)
}

/// Tells the issue how the response ended.
fn tell(gh: &Gh, issue: u64, outcome: &str) -> Result<(), Problem> {
    gh.post_comment(issue, &format!("{RESPONDED}\n{outcome}"))?;
    Ok(())
}

fn failed(Problem(message): Problem) -> String {
    format!("Couldn't bisect or revert: {message}")
}

impl Response {
    /// Tries to open one revert PR, and tells the issue how that ended. The
    /// bisect and the wait for the revert's `prepare` stop at `deadline`. Each
    /// gate and `prepare` takes the activity lock in its own right, and waiting
    /// for it under a hold of the caller's can deadlock against a pending
    /// bench, so the caller has none.
    pub fn run(self, root: &Path, head: &str, deadline: Deadline) -> Result<(), Problem> {
        let Response { issue, good, slot } = self;
        let gh = Gh::new(root);
        let tree = Tree::create(root, TREE, head)?;
        let (outcome, revert) = bisect_and_revert(root, &gh, &tree, head, &good, issue, deadline)
            .unwrap_or_else(|problem| (failed(problem), None));
        tell(&gh, issue, &outcome)?;
        drop((tree, slot));
        let Some(pr) = revert else {
            return Ok(());
        };
        let told = match prepare(root, pr, deadline) {
            Prepared::Passed => return gh.apply_label(issue, LAND_NEEDED),
            Prepared::Failed => format!(
                "Couldn't prepare #{pr}, so it isn't ready to merge. Run `cargo xtask prepare {pr}`."
            ),
            Prepared::Late => format!(
                "Couldn't prepare #{pr} before the night's limit. Run `cargo xtask prepare {pr}`, which waits for the night's own run if that still goes on. Once it passes, add `{LAND_NEEDED}` to this issue."
            ),
        };
        gh.post_comment(issue, &told).map(|_| ())
    }
}

/// How the revert's `prepare` ended.
enum Prepared {
    Passed,
    Failed,
    /// The time was up before it ended, or before it could start.
    Late,
}

/// Runs `cargo xtask prepare` on this PR, and waits for it until `deadline`.
/// Its results go to stderr, because stdout carries the nightly job's own. One
/// that has held the merge slot goes on by itself after that, and the next run
/// of it for the PR waits for that one.
fn prepare(root: &Path, pr: u64, deadline: Deadline) -> Prepared {
    let Ok(left) = deadline.limit(u64::MAX) else {
        return Prepared::Late;
    };
    let ended = refresh::this_program().and_then(|program| {
        let mut command = Command::new(program);
        command
            .args(["prepare", &pr.to_string()])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(io::stderr()));
        refresh::within(&mut command, left, |_| {}).map_err(|e| Problem(e.to_string()))
    });
    match ended {
        Ok((status, _)) if status.success() => Prepared::Passed,
        Ok((_, true)) => Prepared::Late,
        Ok(_) => Prepared::Failed,
        Err(Problem(message)) => {
            eprintln!("nightly: couldn't run `prepare`: {message}");
            Prepared::Failed
        }
    }
}

fn issue_body(head: &str) -> String {
    format!(
        "`cargo xtask nightly` found that `{head}` fails the gate.\n\n## Goal\n`main` passes the gate again.\n\n## Definition of done\n`cargo xtask gate` passes on `main`.\n\n## Touches\n`xtask/src/gate.rs`, and whatever the first bad commit touched.\n"
    )
}

/// What to tell the issue, when nothing went wrong with the bisect itself, and
/// any revert PR it opened.
fn bisect_and_revert(
    root: &Path,
    gh: &Gh,
    tree: &Tree,
    head: &str,
    good: &str,
    issue: u64,
    deadline: Deadline,
) -> Result<(String, Option<u64>), Problem> {
    let range = format!("{good}..{head}");
    let listing = base::git_text(root, &["rev-list", "--first-parent", "--reverse", &range])?;
    let commits: Vec<&str> = listing.lines().collect();
    let bad = match first_bad(tree, &commits, deadline)? {
        [bad] => bad,
        left => {
            let outcome = format!(
                "The bisect ran out of time, so nothing was reverted. It started from `{good}`, and the first bad commit is one of the {} from `{}` to `{}`. Once this issue is closed, the next night that fails the gate bisects again.",
                left.len(),
                left[0],
                left[left.len() - 1]
            );
            return Ok((outcome, None));
        }
    };
    let pr = open_revert(root, gh, tree, head, bad, good, issue)?;
    let outcome =
        format!("Bisected from `{good}`. The first bad commit is `{bad}`, and #{pr} reverts it.");
    Ok((outcome, Some(pr)))
}

fn newest_passing(
    root: &Path,
    gh: &Gh,
    head: &str,
    status: &str,
) -> Result<Option<String>, Problem> {
    let reach = REACH.to_string();
    let args = [
        "rev-list",
        "--first-parent",
        "--skip=1",
        "--max-count",
        &reach,
        head,
    ];
    for commit in base::git_text(root, &args)?.lines() {
        if gh.status_passed(commit, status)? {
            return Ok(Some(commit.to_string()));
        }
    }
    Ok(None)
}

/// The first commit that fails, given that the last one does, or each commit
/// that it can still be when `deadline` ends the bisect. A commit that can't
/// be tested counts as failing, as it does in the nightly job.
fn first_bad<'a, 'b>(
    tree: &Tree,
    commits: &'b [&'a str],
    deadline: Deadline,
) -> Result<&'b [&'a str], Problem> {
    let (mut low, mut high) = (0, commits.len() - 1);
    while low < high {
        let middle = (low + high) / 2;
        let commit = commits[middle];
        base::git_text(&tree.path, &["checkout", "-q", "-f", "--detach", commit])?;
        let Ok(left) = deadline.limit(u64::MAX) else {
            break;
        };
        match refresh::gate_within(&tree.path, left, None)? {
            Gated::Passed => low = middle + 1,
            Gated::Failed(why) => {
                eprintln!("nightly: {commit}: {why}");
                high = middle;
            }
            Gated::TimedOut => break,
        }
    }
    Ok(&commits[low..=high])
}

/// Reverts `bad` on top of `head`, keeping the ledger as it is, because a
/// record says what was measured, and that doesn't stop being true.
fn open_revert(
    root: &Path,
    gh: &Gh,
    tree: &Tree,
    head: &str,
    bad: &str,
    good: &str,
    issue: u64,
) -> Result<u64, Problem> {
    let path = tree.path.as_path();
    base::git_text(path, &["checkout", "-q", "-f", "--detach", head])?;
    base::git_text(path, &["revert", "--no-commit", bad])?;
    if !base::git_text(path, &["ls-tree", "--name-only", head, LEDGER])?
        .trim()
        .is_empty()
    {
        base::git_text(path, &["reset", "-q", head, "--", LEDGER])?;
        base::git_text(path, &["checkout", "-q", head, "--", LEDGER])?;
    }
    let subject = base::git_text(root, &["show", "-s", "--format=%s", bad])?;
    let title = format!("Revert \"{}\"", subject.trim());
    let message = format!("This reverts commit {bad}.");
    base::git_text(path, &["commit", "-q", "-m", &title, "-m", &message])?;
    let short = base::git_text(root, &["rev-parse", "--short", bad])?;
    let branch = format!("{issue}-revert-{}", short.trim());
    let target = format!("HEAD:refs/heads/{branch}");
    // The name is this issue's, so all that can be there is a killed run's work.
    base::git_text(path, &["push", "-q", "--force", "origin", &target])?;
    let body = format!(
        "## Problem\n`main` fails the gate at `{head}`.\n\n## Change\nReverts `{bad}`, apart from its ledger record. It is the first bad commit between `{good}`, the newest with a passing nightly, and `{head}`.\n\n## Proof\n`cargo xtask nightly` ran the gate at each step of the bisect, and took `{head}` as bad from its own run. If the bisect blames only the newest commit, that run may have hit a flaky check.\n\n## Decisions\nThe owner merges this. Once `xtask/gate` is green, a comment on this PR says what merging accepts.\n\nHill: none, this is a revert.\n\nCloses #{issue}.\n\nCreated by `cargo xtask nightly`.\n"
    );
    gh.create_pr(&branch, &title, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_issue_names_a_path_it_touches() {
        assert_eq!(
            crate::work::touches(&issue_body("abc123")),
            ["xtask/src/gate.rs"]
        );
    }
}
