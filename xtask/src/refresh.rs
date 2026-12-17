//! `cargo xtask refresh`: proves each `land-needed` PR that the owner approved
//! by arming auto-merge on the newest `main`, and merges it. What the owner's
//! approval covers is for `accepts.rs` to say.

use crate::forge::{Gh, OpenPr};
use crate::lock::Hold;
use crate::work::{IN_PROGRESS, LAND_NEEDED};
use crate::{Problem, Verdict, accepts, base, group, limit, lock, merge, workspace};
use std::collections::BTreeSet;
use std::env;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub fn run() -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    if !root.join(".git").exists() {
        return Err(Problem(
            "`refresh` works on a repository, so run it at the top of a git checkout".to_string(),
        ));
    }
    let Some(_running) = lock::refresh_slot(&root)? else {
        println!("refresh: another refresh runs, so this one proves nothing");
        return Ok(Verdict::Pass);
    };
    let gh = Gh::new(&root);
    let waiting = land_needed(&gh)?;
    let mut prs = gh.open_prs()?;
    prs.retain(|pr| pr.auto_merge && closes_one(pr, &waiting));
    // GitHub numbers PRs in the order they were opened.
    prs.sort_by_key(|pr| pr.number);

    let mut verdict = Verdict::Pass;
    let mut rows = Vec::new();
    let mut ready = Vec::new();
    let mut count = 0;
    // Every PR to prove goes yellow first, because the proofs run one at a time.
    for pr in prs {
        let mut row = Row {
            number: pr.number,
            verdict: "not proven",
            said: String::new(),
            took: None,
        };
        match needs_proof(&root, &gh, &pr) {
            Ok((head, true)) => {
                merge::post_gate(&gh, &head, "pending", &queued(count));
                count += 1;
                ready.push((rows.len(), pr, Some(head)));
            }
            Ok((_, false)) => ready.push((rows.len(), pr, None)),
            Err(Problem(message)) => {
                eprintln!("refresh: PR {}: {message}", pr.number);
                row.said = message;
                verdict = Verdict::Fail;
            }
        }
        rows.push(row);
    }
    let mut proofs = 0;
    // Found at the first PR that fails, and only then.
    let mut main_proof: Option<Result<(), String>> = None;
    for (at, pr, queued) in &ready {
        let row = &mut rows[*at];
        // One lock orders this PR's proof and squash with every other merge.
        // The turn keeps its place while its `prepare` holds the slot. A
        // batch passes over its ticket.
        let waiter = lock::Waiter {
            command: "refresh".to_string(),
            pr: pr.number,
            thread: None,
        };
        let mut slot = lock::merge_slot(&root, Some(&waiter), || {
            if let Some(head) = queued {
                merge::post_gate(&gh, head, "pending", merge::SLOT_WAIT);
            }
            eprintln!(
                "refresh: PR {} waits for the merge slot, which another run holds",
                pr.number
            );
        })?;
        let turn = lock::merge_turn(&root)?;
        // Another run can merge the PR while this one waits for the slot, and
        // the owner can take the approval or the issue back.
        let armed = match changed(&gh, pr) {
            Ok(Ok(armed)) => armed,
            Ok(Err(why)) => {
                println!("refresh: PR {} is left as it is, because {why}", pr.number);
                continue;
            }
            Err(Problem(message)) => {
                eprintln!("refresh: PR {}: {message}", pr.number);
                row.said = message;
                verdict = Verdict::Fail;
                continue;
            }
        };
        // A merge earlier in this run can leave this PR behind.
        let (seen, stale) = match needs_proof(&root, &gh, pr) {
            Ok(seen) => seen,
            Err(Problem(message)) => {
                eprintln!("refresh: PR {}: {message}", pr.number);
                row.said = message;
                verdict = Verdict::Fail;
                continue;
            }
        };
        let mut proven = true;
        let mut head = seen.clone();
        // Whether GitHub failed to say where the proof left the PR.
        let mut unread = false;
        let ceilings = limit::ceilings_reached();
        if stale {
            proofs += 1;
            count = count.max(proofs);
            let place = format!("PR {} ({proofs} of {count})", pr.number);
            println!("refresh: proving {place}");
            let started = Instant::now();
            // It takes the slot ahead, in this turn.
            drop(slot);
            let prepared = prepare(&root, pr.number, &turn);
            row.took = Some(started.elapsed());
            slot = lock::merge_slot(&root, None, || {})?;
            proven = prepared?;
            match current_head(&root, &gh, pr) {
                Some(now) => head = now,
                None => unread = true,
            }
        }
        let result = if stale {
            read_result(&gh, &head)
        } else {
            gh.described_status(&head, merge::GATE)
        };
        unread |= result.is_err();
        if let Ok(Some((state, said))) = &result {
            row.said.clone_from(said);
            if state == "success" {
                row.verdict = "proven";
                if !proven {
                    verdict = Verdict::Fail;
                }
                let merged = match accepts::proof_unapproved(&gh, pr.number, &head, stale, armed) {
                    Ok(None) => merge_if_armed(&gh, pr, &head, &slot),
                    Ok(Some(why)) => Ok(Landed::Open(why)),
                    Err(problem) => Err(problem),
                };
                match merged {
                    Ok(Landed::Merged(left)) => {
                        row.verdict = "merged";
                        // The next run lists only open PRs, so it can't retry.
                        for undone in left {
                            eprintln!("refresh: PR {} merged, but {undone}", pr.number);
                            verdict = Verdict::Fail;
                        }
                    }
                    Ok(Landed::Open(why)) => {
                        println!("refresh: PR {} stays open, because {why}", pr.number);
                    }
                    Err(Problem(message)) => {
                        eprintln!("refresh: PR {} wasn't merged: {message}", pr.number);
                        verdict = Verdict::Fail;
                    }
                }
                continue;
            }
        }
        // Nothing after this merges, and the proof of `main` can take long.
        drop((slot, turn));
        if proven {
            // Someone pushed after the proof, so its green is on an older head.
            row.verdict = "proven";
            continue;
        }
        eprintln!("refresh: PR {} wasn't proven", pr.number);
        verdict = Verdict::Fail;
        // A `prepare` that fails a PR says why on its head. One that was
        // stopped early, or that refused the PR before the fetch, left no result.
        let why = match &result {
            Ok(Some((state, said))) if state == "failure" => said.clone(),
            _ => {
                match &result {
                    // What `prepare` left may be there, so nothing goes over it.
                    Err(Problem(message)) => eprintln!("refresh: PR {}: {message}", pr.number),
                    Ok(_) => merge::post_gate(&gh, &head, "failure", NOT_PROVEN),
                }
                row.said = NOT_PROVEN.to_string();
                NOT_PROVEN.to_string()
            }
        };
        if why == merge::MAIN_MOVED {
            println!(
                "refresh: `main` moved during the proof of PR {}, so the next run proves it again",
                pr.number
            );
            continue;
        }
        // What stops a proof after it passed isn't taken as the change's.
        // `prepare` pushes only then, or before the proof when it publishes
        // the compositor's layer, so a head that moved says so even when
        // GitHub took no status. A head that someone else pushed during the
        // proof moved too, and nothing proved it. A read that failed may
        // have hidden either.
        if why == merge::PROVEN_THEN_STOPPED || head != seen || unread {
            println!(
                "refresh: PR {} keeps `{LAND_NEEDED}`, because its proof passed, its head moved, or GitHub didn't say, so the next run proves it again",
                pr.number
            );
            continue;
        }
        // The kernel picks what to kill from everything under the ceiling,
        // and `main` can pass once the rest of it has ended.
        if machine_could_cause(&why) && limit::ceilings_reached() > ceilings {
            println!(
                "refresh: PR {} keeps `{LAND_NEEDED}`, because a memory ceiling was reached during its proof, so the next run proves it again",
                pr.number
            );
            continue;
        }
        // A machine that can't prove `main` says nothing about the PR.
        if machine_could_cause(&why) && main_proof.get_or_insert_with(|| prove_main(&root)).is_err()
        {
            println!(
                "refresh: PR {} keeps `{LAND_NEEDED}`, because `main` can't be proven on this machine either",
                pr.number
            );
            continue;
        }
        if let Err(Problem(message)) = hand_back(&gh, pr, &head, &why, &waiting) {
            eprintln!("refresh: PR {}: {message}", pr.number);
        }
    }
    if let Some(Err(why)) = &main_proof {
        eprintln!("refresh: `main` can't be proven on this machine: {why}");
    }
    // A timer starts a run every few minutes, and most find no PR.
    if !rows.is_empty() {
        print!("{}", summary(&rows));
    }
    Ok(verdict)
}

/// What `merge_if_armed` did with a proven PR.
enum Landed {
    /// It left the PR open, for this reason.
    Open(String),
    /// The PR merged, and each of these steps after the squash failed.
    Merged(Vec<String>),
}

/// Squashes a proven PR, if the owner's approval still stands for the head
/// that was proven. The caller holds the slot, from the proof on.
fn merge_if_armed(gh: &Gh, pr: &OpenPr, head: &str, slot: &Hold) -> Result<Landed, Problem> {
    let number = pr.number;
    let now = gh.armed(number)?;
    // GitHub's own auto-merge can get there first, and then GitHub closes
    // the PR's issues itself.
    let mut close = false;
    if now.state != "MERGED" {
        if let Some(why) = accepts::approval_lapsed(gh, pr, head, &now)? {
            return Ok(Landed::Open(why));
        }
        if let Err(problem) = gh.merge_pr(number, head, slot)
            && gh.armed(number)?.state != "MERGED"
        {
            return Err(problem);
        }
        println!("refresh: PR {number} merged at {head}");
        // `gh` doesn't say whose merge landed the PR. It succeeds when
        // GitHub's auto-merge got there during the call, and it can fail
        // after its own squash. So the issues are closed either way, and one
        // that GitHub closed stays as it is.
        close = true;
    }
    // Every step gets a try, so this doesn't stop at the first failure.
    let mut left = Vec::new();
    // So that the merge waits for no `mirror-labels` run, and, as after a
    // merge, leaves no issue that looks held once its PR merged.
    let labeled = pr
        .closing_issues
        .iter()
        .flat_map(|n| [LAND_NEEDED, IN_PROGRESS].map(|label| ("issue", *n, label)));
    for (kind, number, label) in labeled.chain([("PR", number, LAND_NEEDED)]) {
        if let Err(Problem(message)) = gh.remove_label(number, label) {
            left.push(format!("{kind} {number} keeps `{label}`: {message}"));
        }
    }
    // Nor for GitHub to close the issues of the PR, which it may not.
    if close {
        for number in &pr.closing_issues {
            if let Err(Problem(message)) = gh.close_issue(*number) {
                left.push(format!("issue {number} is still open: {message}"));
            }
        }
    }
    Ok(Landed::Merged(left))
}

/// The open issues that have `land-needed`.
fn land_needed(gh: &Gh) -> Result<BTreeSet<u64>, Problem> {
    Ok(gh
        .open_issues()?
        .into_iter()
        .filter(|issue| issue.labels.iter().any(|label| label == LAND_NEEDED))
        .map(|issue| issue.number)
        .collect())
}

/// Whether the PR closes one of these issues.
fn closes_one(pr: &OpenPr, issues: &BTreeSet<u64>) -> bool {
    pr.closing_issues.iter().any(|n| issues.contains(n))
}

/// Why the run should leave a PR it listed, now that it holds the slot: the
/// PR merged or closed, its auto-merge was turned off, or its issue lost
/// `land-needed`. When the PR is still one to prove or merge, when the owner
/// armed it.
fn changed(gh: &Gh, pr: &OpenPr) -> Result<Result<i64, String>, Problem> {
    let armed = accepts::approval(&gh.armed(pr.number)?);
    if armed.is_ok() && !closes_one(pr, &land_needed(gh)?) {
        return Ok(Err(format!("its issue no longer has `{LAND_NEEDED}`")));
    }
    Ok(armed)
}

/// Lets the dispatcher restart the PR's issue, and tells the PR why, once for
/// each head. The comment comes last, so it says only what was done. Its
/// auto-merge stays armed, so the owner's approval stands for the fix.
fn hand_back(
    gh: &Gh,
    pr: &OpenPr,
    head: &str,
    why: &str,
    waiting: &BTreeSet<u64>,
) -> Result<(), Problem> {
    let mut failed = Vec::new();
    let mut unlabel = |number: u64| match gh.remove_label(number, LAND_NEEDED) {
        Ok(()) => true,
        Err(Problem(message)) => {
            failed.push(message);
            false
        }
    };
    unlabel(pr.number);
    let issues: Vec<u64> = pr
        .closing_issues
        .iter()
        .copied()
        .filter(|n| waiting.contains(n))
        .collect();
    // Every issue gets a try, so this doesn't stop at the first failure.
    let unlabeled = issues
        .iter()
        .map(|n| unlabel(*n))
        .filter(|done| !done)
        .count()
        == 0;
    let mark = format!("<!-- refresh {head} -->");
    let commented = gh.comment_bodies(pr.number).and_then(|bodies| {
        if bodies.contains(&mark) {
            return Ok(());
        }
        let issue = if unlabeled {
            format!("Its issue no longer has `{LAND_NEEDED}`, so a worker takes it up again. ")
        } else {
            String::new()
        };
        let body = format!(
            "The refresh couldn't prove this PR: {why}\n\n{issue}Auto-merge stays armed, and the refresh merges the PR once its fix is proven.\n\n{mark}\n"
        );
        gh.comment_on_pr(pr.number, &body)
    });
    if let Err(Problem(message)) = commented {
        failed.push(message);
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Problem(failed.join("\n")))
    }
}

const NOT_PROVEN: &str = "Not proven";
/// How long `refresh` waits before reading a lagging commit status again.
const STATUS_AGAIN: Duration = Duration::from_secs(2);
/// How many extra reads `refresh` makes while GitHub's status still lags.
const STATUS_RETRIES: usize = 3;

/// Reads `xtask/gate` on `head` right after `prepare` ran. GitHub's combined
/// status can still show an older `pending` or no status for a moment after
/// `prepare` posts, so this tries again until it sees `success`, `failure`, or
/// an error.
fn read_result(gh: &Gh, head: &str) -> Result<Option<(String, String)>, Problem> {
    read_result_with(
        || gh.described_status(head, merge::GATE),
        |delay| {
            #[expect(
                clippy::disallowed_methods,
                reason = "GitHub's combined status can lag a moment behind a post, so the next read waits that moment"
            )]
            thread::sleep(delay);
        },
    )
}

fn read_result_with(
    mut read: impl FnMut() -> Result<Option<(String, String)>, Problem>,
    mut wait: impl FnMut(Duration),
) -> Result<Option<(String, String)>, Problem> {
    let mut result = read()?;
    for _ in 0..STATUS_RETRIES {
        if matches!(&result, Some((state, _)) if state == "success" || state == "failure") {
            return Ok(result);
        }
        wait(STATUS_AGAIN);
        result = read()?;
    }
    Ok(result)
}

/// Whether a fault of this machine or of `main` could have failed the proof,
/// by what `xtask/gate` says: a check failed, an error or the timeout stopped
/// the proof, or it ended without a result. Anything else is a refusal that `prepare` gave
/// in words, from the PR and git, which `refresh` takes as the change's.
fn machine_could_cause(why: &str) -> bool {
    why.starts_with("Failed: ")
        || why.starts_with("Failed in its own xtask: ")
        || why == "Stopped by an error"
        || why == merge::STOPPED_AT_THE_TIMEOUT
        || why == NOT_PROVEN
}

/// What happened to one PR, as a row of the run's summary.
struct Row {
    number: u64,
    verdict: &'static str,
    /// The PR's `xtask/gate` description.
    said: String,
    /// How long its proof took, if it ran one.
    took: Option<Duration>,
}

/// A Markdown table with a row per PR, which ends the run's output.
fn summary(rows: &[Row]) -> String {
    let mut table = String::from("\n| PR | Verdict | Status | Took |\n|---|---|---|---|\n");
    for row in rows {
        let took = row.took.map(took).unwrap_or_default();
        let said = row.said.replace('|', "\\|").replace('\n', " ");
        let cells = [
            format!("#{}", row.number),
            row.verdict.to_string(),
            said,
            took,
        ];
        table.push('|');
        for cell in cells {
            if cell.is_empty() {
                table.push_str(" |");
            } else {
                table.push_str(&format!(" {cell} |"));
            }
        }
        table.push('\n');
    }
    table
}

/// A length of time, to the second, such as a proof's or a wait's.
pub fn took(length: Duration) -> String {
    let seconds = length.as_secs();
    match seconds / 60 {
        0 => format!("{seconds}s"),
        minutes => format!("{minutes}m {:02}s", seconds % 60),
    }
}

/// Where a PR stands, by how many are proven before it.
fn queued(ahead: usize) -> String {
    match ahead {
        0 => "Queued, next".to_string(),
        1 => "Queued, 1 PR ahead".to_string(),
        more => format!("Queued, {more} PRs ahead"),
    }
}

/// The PR's head, and whether it needs a proof: when it is behind the newest
/// `main`, or has no green. A fork's branch isn't here to compare, and
/// `prepare` refuses it anyway.
fn needs_proof(root: &Path, gh: &Gh, pr: &OpenPr) -> Result<(String, bool), Problem> {
    if pr.from_fork {
        return Ok((pr.head.clone(), true));
    }
    let fetched = merge::fetch(root, &pr.head_ref)?;
    let args = [
        "merge-base",
        "--is-ancestor",
        &fetched.main,
        &fetched.branch,
    ];
    let behind = base::exit_code(root, &args)? != 0;
    let green = !behind && gh.status_passed(&fetched.branch, merge::GATE)?;
    Ok((fetched.branch, !green))
}

/// A `prepare` that failed may have pushed a new head before it stopped. One
/// that passed leaves the PR to GitHub's auto-merge, which can squash it and
/// delete its branch first, and GitHub keeps the head of a PR whose branch is
/// gone. `None` when the head can't be read.
fn current_head(root: &Path, gh: &Gh, pr: &OpenPr) -> Option<String> {
    if pr.from_fork {
        return Some(pr.head.clone());
    }
    match merge::remote_commit(root, &format!("refs/heads/{}", pr.head_ref)) {
        Ok(Some(head)) => Some(head),
        Ok(None) => gh.armed(pr.number).ok().map(|now| now.head),
        Err(_) => None,
    }
}

/// Runs the gate on the newest `main`, in a tree of its own, and says what
/// failed if it didn't pass.
fn prove_main(root: &Path) -> Result<(), String> {
    println!("refresh: proving `main`, to tell a fault of this machine from the PR's");
    gate_main(root)
        .and_then(|why| why.map_or(Ok(()), |why| Err(Problem(why))))
        .map_err(|Problem(why)| why)
}

/// How long the gate of `main` may run, which is the merge timeout. A PR's
/// proof stops there, and a gate that hangs would otherwise hold the refresh,
/// and every refresh after it, for good.
const MAIN_SECONDS: u64 = 30 * 60;
/// Replaces the merge timeout, and this one with it.
const MAIN_SECONDS_OVERRIDE: &str = "XTASK_MERGE_TIMEOUT_SECONDS";

/// What failed in the gate of `main`, if anything did.
fn gate_main(root: &Path) -> Result<Option<String>, Problem> {
    let main = merge::fetch_main(root)?;
    let tree = merge::Tree::of_main(root, &main)?;
    let seconds = env::var(MAIN_SECONDS_OVERRIDE)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(MAIN_SECONDS);
    Ok(match gate_within(&tree.path, seconds)? {
        Gated::Passed => None,
        Gated::Failed(why) => Some(why),
        Gated::TimedOut => Some(format!("its gate ran past the {seconds} second timeout")),
    })
}

/// How a gate with a time limit ended.
pub enum Gated {
    Passed,
    /// Why, as the checks that failed.
    Failed(String),
    TimedOut,
}

/// Runs the gate of `tree`, for at most `seconds`, which count its wait for a
/// place.
pub fn gate_within(tree: &Path, seconds: u64) -> Result<Gated, Problem> {
    let mut command = Command::new(this_program()?);
    command
        .arg("gate")
        .current_dir(tree)
        // Rustup sets this for its children, and it would outrank the
        // toolchain file of `tree`.
        .env_remove("RUSTUP_TOOLCHAIN")
        .stdout(Stdio::piped());
    let mut failed = Vec::new();
    let (status, timed_out) = within(&mut command, seconds, |line| {
        println!("{line}");
        if let Some(check) = line.strip_prefix("fail ") {
            failed.push(check.to_string());
        }
    })
    .map_err(|e| Problem(format!("couldn't run the gate: {e}")))?;
    Ok(match (status.success(), failed.is_empty()) {
        // A gate that passed just as the timer fired did pass.
        (true, _) => Gated::Passed,
        (false, _) if timed_out => Gated::TimedOut,
        (false, false) => Gated::Failed(format!("Failed: {}", failed.join(", "))),
        (false, true) => Gated::Failed(format!("its gate stopped: {status}")),
    })
}

/// Runs `command` in a process group of its own, which everything it starts
/// joins, and stops the group once it has run for `seconds`. Gives `said` each
/// line of its output, if that is piped. Returns how it ended, and whether
/// the time was up.
pub fn within(
    command: &mut Command,
    seconds: u64,
    mut said: impl FnMut(&str),
) -> io::Result<(ExitStatus, bool)> {
    let (mut child, watcher) = group::start(command)?;
    let group = watcher.group();
    let (ended, end) = mpsc::channel::<()>();
    let timer = thread::spawn(move || {
        let late =
            end.recv_timeout(Duration::from_secs(seconds)) == Err(mpsc::RecvTimeoutError::Timeout);
        if late {
            group::stop(group);
        }
        late
    });
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            said(&line);
        }
    }
    let status = child.wait();
    // Until the watcher is reaped, the group is the command's, so the timer
    // and this stop nothing else. This stops what the command left running,
    // and the watcher, before the caller goes on.
    drop(ended);
    let timed_out = timer.join().unwrap_or(false);
    watcher.stop();
    Ok((status?, timed_out))
}

/// This binary, to run as a process of its own.
pub fn this_program() -> Result<PathBuf, Problem> {
    env::current_exe().map_err(|e| Problem(format!("couldn't find this program: {e}")))
}

/// Its own process, so that one PR's timeout or crash ends only that PR. It
/// runs in the refresh's `turn`, with no thread, so it proves a PR that waits
/// for the owner. It keeps the budgets of a record at the tip of the branch.
/// A PR that waits has none, because the worker's `prepare` didn't prove it,
/// so its bench runs.
fn prepare(root: &Path, number: u64, turn: &Hold) -> Result<bool, Problem> {
    let mut command = Command::new(this_program()?);
    turn.pass_turn_to(&mut command);
    let status = command
        .args(["prepare", &number.to_string(), "--keep-budgets"])
        .current_dir(root)
        .status()
        .map_err(|e| Problem(format!("couldn't start `prepare`: {e}")))?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::{
        NOT_PROVEN, Row, STATUS_AGAIN, STATUS_RETRIES, machine_could_cause, queued,
        read_result_with, summary, took,
    };
    use crate::{Problem, merge};
    use std::collections::VecDeque;
    use std::time::Duration;

    #[test]
    fn a_queue_position_counts_the_prs_ahead() {
        assert_eq!(queued(0), "Queued, next");
        assert_eq!(queued(1), "Queued, 1 PR ahead");
        assert_eq!(queued(2), "Queued, 2 PRs ahead");
    }

    #[test]
    fn only_a_check_or_an_error_can_be_the_machines_fault() {
        for why in [
            "Failed: lint, tests",
            "Failed in its own xtask: journey",
            "Stopped by an error",
            merge::STOPPED_AT_THE_TIMEOUT,
            NOT_PROVEN,
        ] {
            assert!(machine_could_cause(why), "{why}");
        }
        for why in [
            "the branch doesn't rebase onto `main`. Rebase it by hand, and push it",
            "PR 9 changed during the merge, and the checks read what it said before",
            "Failed",
            merge::MAIN_MOVED,
        ] {
            assert!(!machine_could_cause(why), "{why}");
        }
    }

    #[test]
    fn a_proof_takes_seconds_and_then_minutes() {
        assert_eq!(took(Duration::from_millis(999)), "0s");
        assert_eq!(took(Duration::from_secs(59)), "59s");
        assert_eq!(took(Duration::from_secs(60)), "1m 00s");
        assert_eq!(took(Duration::from_secs(605)), "10m 05s");
    }

    #[test]
    fn a_summary_cell_keeps_to_its_row() {
        let row = Row {
            number: 3,
            verdict: "not proven",
            said: "a | b\nc".to_string(),
            took: None,
        };
        assert!(summary(&[row]).ends_with("\n| #3 | not proven | a \\| b c | |\n"));
    }

    #[test]
    fn a_lagging_status_is_read_again_until_a_final_state_arrives() {
        let mut answers = VecDeque::from([
            Ok(Some(("pending".to_string(), "Queued, next".to_string()))),
            Ok(None),
            Ok(Some(("failure".to_string(), "no rebase".to_string()))),
        ]);
        let mut waits = Vec::new();
        let result = read_result_with(|| answers.pop_front().unwrap(), |delay| waits.push(delay));
        assert_eq!(
            result.unwrap(),
            Some(("failure".to_string(), "no rebase".to_string()))
        );
        assert_eq!(waits, [STATUS_AGAIN, STATUS_AGAIN]);
    }

    #[test]
    fn a_final_status_or_error_is_not_retried() {
        let mut waits = 0;
        let result = read_result_with(
            || Ok(Some(("success".to_string(), "green".to_string()))),
            |_| waits += 1,
        );
        assert_eq!(
            result.unwrap(),
            Some(("success".to_string(), "green".to_string()))
        );
        assert_eq!(waits, 0);

        let mut answers = VecDeque::from([
            Ok(Some(("pending".to_string(), "Queued, next".to_string()))),
            Err(Problem("no status".to_string())),
        ]);
        let mut waits = 0;
        let result = read_result_with(|| answers.pop_front().unwrap(), |_| waits += 1);
        assert_eq!(result.unwrap_err().0, "no status");
        assert_eq!(waits, 1);
    }

    #[test]
    fn a_status_that_stays_pending_stops_after_the_retries() {
        let mut reads = 0;
        let mut waits = 0;
        let result = read_result_with(
            || {
                reads += 1;
                Ok(Some(("pending".to_string(), "Queued, next".to_string())))
            },
            |_| waits += 1,
        );
        assert_eq!(
            result.unwrap(),
            Some(("pending".to_string(), "Queued, next".to_string()))
        );
        assert_eq!(reads, STATUS_RETRIES + 1);
        assert_eq!(waits, STATUS_RETRIES);
    }
}
