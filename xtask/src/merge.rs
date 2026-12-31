//! `cargo xtask merge`: the merge sequence in HARNESS.md.
//!
//! Each step can die and be run again. Everything before the push happens in a
//! throwaway worktree, a rerun starts from a new fetch, and a record that an
//! earlier attempt pushed is dropped and written again.

use crate::accepts::{
    self, Decision, Mode, Proof, Scoring, acceptance, decide, fails_early, hold_back,
    leaves_unproven, prove,
};
use crate::forge::{Gh, PullRequest};
use crate::lock::{self, Hold};
use crate::work::IN_PROGRESS;
use crate::{
    Problem, Verdict, base, bench, group, journey, ledger, spec, testrun, waits, work, workspace,
};
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How a proof ends that passed, and then an error stopped, as GitHub can.
pub const PROVEN_THEN_STOPPED: &str = "Proven, then stopped by an error";
/// How a merge ends that its supervisor stopped at the timeout.
pub const STOPPED_AT_THE_TIMEOUT: &str = "Stopped at the timeout";
/// Why a proof failed when the change may be fine.
pub const MAIN_MOVED: &str =
    "`main` moved during the merge, so this head wasn't tested on it. Run it again";
/// What `merge` says of a PR that only the owner can merge, in the words of
/// `failing`.
pub const WAITS_FOR_THE_OWNER: &str = "Failed: owner";
/// How many PRs may join another's batch.
pub use batch::JOINING;
/// The one status that `main` requires.
pub const GATE: &str = "xtask/gate";
pub const MAIN: &str = "refs/remotes/origin/main";
/// `runner-gate.yml` repeats this limit, and no test reads that file.
const TIMEOUT_SECONDS: u64 = 45 * 60;
/// Replaces the timeout, so that a test doesn't wait for it.
const TIMEOUT_OVERRIDE: &str = "XTASK_MERGE_TIMEOUT_SECONDS";
/// Names a directory holding `tick` and `ack` FIFOs whose lines of seconds
/// move the merge timeout in place of real time, so that a test can move
/// the clock.
const TIMEOUT_CLOCK: &str = "XTASK_MERGE_TIMEOUT_CLOCK";
/// What the worker tells its supervisor: it holds the slot, which starts the
/// timeout again, it waits for other work to free the slot, a place, or the
/// activity lock, which stops it, or its bench's wait is over, which lets the
/// timeout go on from where it stopped.
pub const SLOT: u8 = b's';
pub const WAITING: u8 = b'w';
pub const GOING: u8 = b'g';
/// Written to the supervisor's own report pipe by the test clock reader so the
/// kernel orders each tick strictly after every report the worker has already
/// written.
const TICK: u8 = b't';
/// Set in the worker that a merge runs in, to the id of the worker's parent,
/// or of the xtask of `main` that the worker runs, which names itself.
const WORKER_OF: &str = "XTASK_MERGE_WORKER_OF";
/// What a PR shows on GitHub while its run waits for the merge slot, as
/// when a refresh queues it, or a batch gives it back.
pub const SLOT_WAIT: &str = "Waiting: the merge slot";
/// What a PR shows on GitHub from its hand-over until a refresh queues it.
const HANDED_OVER: &str = "Queued: the refresh merges it in its turn";
/// Set on the supervisor that a merge starts in a session of its own.
const SUPERVISOR: &str = "XTASK_MERGE_SUPERVISOR";
/// Set in a merge that runs the xtask of `main`, to that `main`.
const CHECKS_OF: &str = "XTASK_MERGE_CHECKS_OF";
/// Set in the xtask of `main` that a merge runs, to the head on which the
/// merge posted a `pending` that nothing has ended yet.
const POSTED: &str = "XTASK_MERGE_POSTED";
/// Set in the xtask of `main` that a merge runs, to the seconds that the
/// merge waited for each lock, as `slot=12.3 activity_lock=2.1`, which that
/// xtask's record counts.
const WAITED: &str = "XTASK_MERGE_WAITED";
/// Lock waits heard from `lock::watch`, by their key in a `Clock`.
pub const LOCK_WAITS: [&str; 2] = ["place", "activity_lock"];
/// What a merge can wait for, by its key in a record.
const WAITS: [&str; 3] = ["slot", LOCK_WAITS[0], LOCK_WAITS[1]];
/// The key in a record for how long the merge before this one kept the slot
/// after its verdict, when this one waited for it.
const HANDOFF: &str = "handoff";
/// The key in a record for the time from taking the slot to the lint.
const START: &str = "start";
/// Set in the xtask of `main` that a merge runs, to when the merge took the
/// slot, in seconds since 1970.
const TAKEN: &str = "XTASK_MERGE_TAKEN";
/// The file in the lock directory where the holder of the slot writes when it
/// posted its verdict, in seconds since 1970. The next to hold the slot reads
/// it, and removes it.
const VERDICT: &str = "merge-verdict";
/// How many test programs the record names, of those that took longest.
pub const SLOWEST: usize = 10;
/// Runs the xtask of `main` in the shell's own process, which it names in
/// `WORKER_OF`, as it would be named if this merge ran it with `exec`.
const AS_WORKER: &str = "export XTASK_MERGE_WORKER_OF=$$; exec \"$0\" \"$@\"";
/// Set in a PR's own xtask, to the id of the xtask of `main` that runs its
/// `prove` and reads its input.
const PROVING_FOR: &str = "XTASK_MERGE_PROVING_FOR";
/// Where a PR's own xtask, run in its rebased tree, finds the record whose
/// budgets it keeps, and leaves its result.
const OWN: &str = "target/xtask-own";

fn refuse(why: &str) -> Result<Verdict, Problem> {
    eprintln!("merge: {why}");
    Ok(Verdict::Fail)
}

/// The whole sequence, under the rules for an agent. The PRs in `batch`, such
/// as `12,15`, may join this one's batch, in that order, in place of the
/// queued merges, as when a refresh merges what workers handed over.
pub fn run(pr: &str, thread: Option<&str>, batch: Option<&str>) -> Result<Verdict, Problem> {
    let queued = batch.map(queued_in).transpose()?;
    sequence(pr, Mode::Merge, false, thread, queued)
}

/// The merges that `--batch` names, which no thread holds.
fn queued_in(batch: &str) -> Result<Vec<lock::Waiter>, Problem> {
    let read = |pr: &str| {
        Ok(lock::Waiter {
            command: Mode::Merge.command().to_string(),
            pr: pr.parse().map_err(|_| {
                Problem(format!(
                    "`merge --batch` takes PR numbers, such as `12,15`, but got `{batch}`"
                ))
            })?,
            thread: None,
        })
    };
    batch.split(',').map(read).collect()
}

/// What the checks that need no proof say of a PR.
pub enum Checked {
    Merged,
    /// `merge` would fail it, for this reason.
    Fails(String),
    /// Only the owner can merge it, for this reason.
    Owner(String),
    /// `merge` would prove it, at this head.
    Goes(String),
    /// As `Goes`, but only if the rebase drops what conflicts with `main`.
    Conflicts(String),
}

/// Runs the checks of `merge` that need no proof, and so no slot. It writes
/// nothing.
pub fn check(root: &Path, gh: &Gh, number: u64, thread: Option<&str>) -> Result<Checked, Problem> {
    let (pr, issue, actions) = match decide(gh, number, Mode::Merge, thread)? {
        Decision::Merged => return Ok(Checked::Merged),
        Decision::Refused(why) => {
            // `prepare` takes it when only its issue's label is in the way.
            return Ok(match decide(gh, number, Mode::Prepare, thread)? {
                Decision::Ready { .. } => Checked::Owner(why),
                Decision::Refused(_) | Decision::Merged => Checked::Fails(why),
            });
        }
        Decision::Ready { pr, issue, actions } => (pr, issue, actions),
    };
    let fetched = Early::fetch(root, number, &pr.head_ref)?.ok_or_else(|| {
        Problem(format!(
            "couldn't fetch `main` and `{}`, the branch of PR {number}",
            pr.head_ref
        ))
    })?;
    let before = before_the_slot(root, &fetched, &pr, issue, &actions, Mode::Merge)?;
    Ok(match before {
        // `merge` fails a PR that waits for the owner for that alone.
        Before::Fails { waiting, .. } if !waiting.is_empty() => {
            Checked::Owner(format!("merging it accepts {}", waiting.join("; ")))
        }
        Before::Fails { failed, .. } => Checked::Fails(failing(&failed)),
        Before::Conflicts => Checked::Conflicts(fetched.branch.clone()),
        Before::Goes { .. } => Checked::Goes(fetched.branch.clone()),
    })
}

/// Hands a PR over to the refresh, which proves it and merges it in its turn,
/// so that the worker of `thread` can stop. It runs the checks that need no
/// proof first, because a PR that they fail is still the worker's.
pub fn hand_over(pr: &str, thread: &str) -> Result<Verdict, Problem> {
    let number: u64 = pr
        .parse()
        .map_err(|_| Problem(format!("`hand-over` takes a PR number, but got `{pr}`")))?;
    let refused = |why: &str| {
        eprintln!("hand-over: {why}");
        Ok(Verdict::Fail)
    };
    let root = workspace::root()?;
    let gh = Gh::new(&root);
    let head = match check(&root, &gh, number, Some(thread))? {
        Checked::Merged => return refused(&format!("PR {number} is merged already")),
        Checked::Fails(why) | Checked::Owner(why) => return refused(&why),
        Checked::Conflicts(_) => {
            return refused("the branch conflicts with `main`. Rebase it, and push it");
        }
        Checked::Goes(head) => head,
    };
    let [issue] = gh.pull_request(number)?.closing_issues[..] else {
        return refused(&format!("PR {number} came to close another issue"));
    };
    // So that no claim or status comes between the read and the edit.
    let slot = lock::claim_slot(&root)?;
    let handed = work::hand_over(&gh, issue, number, thread, work::now_seconds()?)?;
    drop(slot);
    if let Err(why) = handed {
        return refused(&why);
    }
    post_gate(&gh, &head, "pending", HANDED_OVER);
    println!("hand-over: PR {number} is handed over. The refresh proves it, and merges it");
    Ok(Verdict::Pass)
}

/// The sequence up to the squash, which is the owner's. It also takes what
/// only the owner can accept, and says so on the PR. With a `thread`, as a
/// worker runs it, a PR that waits for the owner before the slot isn't
/// proven. With `keep_budgets`, a branch whose tip is its record runs no
/// bench, and the new record keeps what that record measured, unless `main`
/// has since changed what can change a budget.
pub fn prepare(pr: &str, keep_budgets: bool, thread: Option<&str>) -> Result<Verdict, Problem> {
    sequence(pr, Mode::Prepare, keep_budgets, thread, None)
}

/// `prepare`, then the squash, in one hold of the merge slot. It stops short
/// of the squash if merging would accept something, so the owner reads it.
pub fn land(pr: &str) -> Result<Verdict, Problem> {
    sequence(pr, Mode::Land, false, None, None)
}

fn sequence(
    pr: &str,
    mode: Mode,
    keep_budgets: bool,
    thread: Option<&str>,
    queued: Option<Vec<lock::Waiter>>,
) -> Result<Verdict, Problem> {
    let command = mode.command();
    let number: u64 = pr
        .parse()
        .map_err(|_| Problem(format!("`{command}` takes a PR number, but got `{pr}`")))?;
    let root = workspace::root()?;
    if !root.join(".git").exists() {
        return Err(Problem(format!(
            "`{command}` works on a repository, so run it at the top of a git checkout"
        )));
    }
    if !is_worker() {
        supervise(&root, number, command);
    }
    let gh = Gh::new(&root);
    let status = Status::watched(&root, number);
    // `main`'s xtask, which the merge runs once it holds the slot, reads the
    // PR there, and does nothing before it.
    let outer = !runs_the_checks_of_main();
    let mut early = None;
    if outer && mode != Mode::Land {
        match decide(&gh, number, mode, thread)? {
            Decision::Refused(why) => return refuse(&why),
            Decision::Ready { pr, issue, actions } => {
                early = Early::fetch(&root, number, &pr.head_ref)?;
                if let Some(fetched) = &early {
                    match before_the_slot(&root, fetched, &pr, issue, &actions, mode)? {
                        Before::Fails { failed, .. } => {
                            post_gate(&gh, &fetched.branch, "failure", &failing(&failed));
                            return Ok(Verdict::Fail);
                        }
                        // The rebase under the slot reports it.
                        Before::Conflicts => {}
                        Before::Goes { waiting, recorded } => {
                            let head = &fetched.branch;
                            if leaves_unproven(&gh, number, thread, head, &waiting, recorded)? {
                                return Ok(Verdict::Pass);
                            }
                        }
                    }
                }
            }
            Decision::Merged => {}
        }
    }
    // The xtask of `main` takes the slot again, ahead of every other merge,
    // because the merge that runs it lets it go, and the timeout has started
    // by then. So does a merge that a refresh runs in its turn.
    tell_supervisor(WAITING)?;
    if outer {
        Tree::sweep(&root)?;
    }
    if let Some(fetched) = early {
        build_before_the_slot(&root, &fetched.main);
    }
    // A batch reads who waits, and passes over all but `merge`.
    let waiter = lock::Waiter {
        command: command.to_string(),
        pr: number,
        thread: thread.map(str::to_string),
    };
    let ahead = !outer || lock::has_turn(&root)?;
    let slot = lock::merge_slot(&root, (!ahead).then_some(&waiter), || {
        status.waits("the merge slot");
        eprintln!("{command}: PR {number} waits for the merge slot, which another run holds");
    })?;
    status.goes_on();
    status.took_slot();
    report_slot()?;
    if outer {
        let main = remote_commit(&root, "refs/heads/main")?
            .ok_or_else(|| Problem("`origin` has no `main`".to_string()))?;
        return run_the_checks_of(&root, &main, &status, slot);
    }
    let decided = decide(&gh, number, mode, thread);
    // A PR that merged meanwhile, as in a batch, gets no verdict, so the
    // verdict before it stays for the next to hold the slot.
    if !matches!(decided, Ok(Decision::Merged)) {
        status.holds_slot(&root)?;
    }
    let (pr, issue, actions) = match decided? {
        Decision::Merged => {
            status.close();
            println!("merge: PR {number} is already merged");
            return Ok(Verdict::Pass);
        }
        // The PR changed while it waited for the slot.
        Decision::Refused(why) => {
            status.stops(&why);
            return refuse(&why);
        }
        Decision::Ready { pr, issue, actions } => (pr, issue, actions),
    };

    let fetched = fetch(&root, &pr.head_ref)?;
    status.on(&fetched.branch);
    // After the slot and the fetch, because a merge during the wait can change
    // the checks.
    if env::var(CHECKS_OF).ok().as_deref() != Some(fetched.main.as_str()) {
        return run_the_checks_of(&root, &fetched.main, &status, slot);
    }
    let mut tree = Tree::create(&root, number, &fetched.branch)?;
    // Removing it takes seconds, so the merge that ran this xtask removes it
    // once the slot is free.
    tree.leave();
    // Nothing was pushed, so this is the head that the PR shows.
    let unproven = |why: &str| {
        status.failed(why);
        refuse(why)
    };
    // A tip that isn't a record, as of a PR that waits for the owner, has
    // nothing to keep, so the bench measures it.
    let kept = if keep_budgets && record_at(&tree.path, "HEAD", issue)? {
        Some(ledger::read(&tree.path, issue as usize)?)
    } else {
        None
    };
    drop_earlier_record(&tree.path, issue)?;
    if !rebase(&tree.path, &fetched.main)? {
        return unproven("the branch doesn't rebase onto `main`. Rebase it by hand, and push it");
    }
    let rebased = head(&tree.path)?;
    let leading = Scoring {
        number,
        issue,
        mode,
        thread,
        pr: &pr,
        actions: &actions,
        gated: &rebased,
        kept: kept.as_ref(),
        slot: Some(&slot),
    };
    if mode == Mode::Merge {
        let leader = batch::Leader {
            root: &root,
            tree: &tree.path,
            gh: &gh,
            status: &status,
            slot: &slot,
            main: &fetched.main,
            head: &fetched.branch,
            scoring: &leading,
            queued: queued.as_deref(),
        };
        if let Some(verdict) = leader.run()? {
            return Ok(verdict);
        }
    }
    let pushed = pin_the_layer(
        &tree.path,
        &gh,
        &status,
        &slot,
        &pr.head_ref,
        &fetched.branch,
    )?;
    // The layer's pin can add a commit.
    let gated = head(&tree.path)?;
    let scoring = Scoring {
        gated: &gated,
        ..leading
    };
    // The lint is the first check that takes long.
    status.proving("lint");
    let starting = |check: &str| status.proving(check);
    let mut proof = match prove(
        &tree.path,
        slice::from_ref(&scoring),
        &starting,
        &tell_supervisor,
    )? {
        Ok(mut proofs) => proofs.pop().expect("a stack of one PR has its proof"),
        Err(failed) => {
            status.failed(&failing(&failed));
            return Ok(Verdict::Fail);
        }
    };
    let place = proof.place.take();
    if accepts::proves_with_its_own(&tree.path, &fetched.main, mode)? {
        status.proving("its own xtask");
        match prove_with_its_own(&tree.path, &scoring, place, &status)? {
            Ok(own) => proof = own.after(proof),
            Err(failed) => {
                status.failed(&format!("Failed in its own xtask: {}", failed.join(", ")));
                return Ok(Verdict::Fail);
            }
        }
    } else {
        drop(place);
    }
    let Proof {
        mut record,
        accepted,
        ..
    } = proof;
    status.proven();
    let (seconds, downloads) = costs(command, &status);
    record.seconds = Some(seconds);
    record.downloads = Some(downloads);
    let score = score(&tree.path, &fetched.main, &record)?;

    if let Some(why) = again(|| changed_during_proof(&gh, &root, &scoring, &fetched.main))? {
        status.failed(&why);
        return refuse(&why);
    }

    let recorded = commit_record(&tree.path, &gated, &record)?;
    push(&tree.path, &pr.head_ref, &pushed)?;
    status.on(&recorded);
    // A squash takes this tree, and a bench whose base it is takes the `ap`.
    bench::keep_candidate(&tree.path, &gated, &fetched.main, &recorded);
    // The comment comes first, so that a green PR always has it.
    if !accepted.is_empty() {
        let body = acceptance(&recorded, &accepted);
        again(|| {
            // A call that failed can have posted it all the same.
            let posted = accepts::posted_lists(&gh, number)?;
            if posted.iter().any(|list| list.head == recorded) {
                return Ok(());
            }
            gh.comment_on_pr(number, &body)
        })?;
        // It only reads, and turns auto-merge off if it is on, so it can run
        // twice.
        again(|| hold_back(&gh, number, command, &accepted))?;
    }
    // The score comes first too.
    if let Some(why) = write_score(&gh, number, &pr.body, &score)? {
        status.failed(&why);
        return refuse(&why);
    }
    status.passed(&green(&record))?;
    if mode == Mode::Prepare {
        println!("prepare: PR {number} is ready to merge at {recorded}");
        return Ok(Verdict::Pass);
    }
    if !accepted.is_empty() {
        eprintln!("land: PR {number} is ready at {recorded}, but merging it accepts:");
        for item in &accepted {
            eprintln!("- {item}");
        }
        return refuse("read that, and use a merge button if you accept it");
    }
    squash(&gh, command, number, &recorded, &slot)?;
    batch::merged(&root, number);
    println!("{command}: PR {number} merged at {recorded}");
    release(&gh, command, number, issue);
    Ok(Verdict::Pass)
}

/// What `xtask/gate` says of a PR that failed these checks.
fn failing(failed: &[&str]) -> String {
    format!("Failed: {}", failed.join(", "))
}

/// Squash-merges PR `number` at `head`, for `command`. `gh pr merge` can fail
/// after GitHub has squashed the PR, as when deleting the branch fails, so a
/// failure reads the PR's state before giving up. If the PR merged, it only
/// prints the error.
pub fn squash(gh: &Gh, command: &str, number: u64, head: &str, slot: &Hold) -> Result<(), Problem> {
    if let Err(problem) = gh.merge_pr(number, head, slot) {
        match again(|| gh.armed(number)) {
            Ok(now) if now.state == "MERGED" => {
                eprintln!("{command}: PR {number} merged, but {}", problem.0);
            }
            Ok(_) => return Err(problem),
            Err(Problem(why)) => {
                return Err(Problem(format!(
                    "{}; couldn't check whether PR {number} merged: {why}",
                    problem.0
                )));
            }
        }
    }
    Ok(())
}

/// Removes `in-progress` from the issue that PR `number` closes, and closes
/// it, once the PR merged. No agent holds the issue then, and no worker waits
/// to see that GitHub closed it. The PR merged all the same, so a failure only
/// says what is left.
pub fn release(gh: &Gh, command: &str, number: u64, issue: u64) {
    if let Err(Problem(message)) = gh.remove_label(issue, IN_PROGRESS) {
        eprintln!(
            "{command}: PR {number} merged, but issue {issue} keeps `{IN_PROGRESS}`: {message}"
        );
    }
    if let Err(Problem(message)) = gh.close_issue(issue) {
        eprintln!("{command}: PR {number} merged, but issue {issue} is still open: {message}");
    }
}

/// Where the proof's time went, and what it fetched, which it prints. A proof
/// that walked no step can still have run the bench.
fn costs(command: &str, status: &Status) -> (ledger::Seconds, ledger::Downloads) {
    let (steps, downloads) = journey::walked().unzip();
    let mut downloads = downloads.unwrap_or(ledger::Downloads {
        layers: 0,
        files: 0,
    });
    let (layers, files) = bench::fetched();
    downloads.layers += layers;
    downloads.files += files;
    let seconds = ledger::Seconds {
        spent: status.spent(),
        steps: steps.unwrap_or_default(),
        programs: testrun::slowest(SLOWEST),
    };
    println!("{command}: {}", seconds.show());
    println!("{command}: {}", downloads.show());
    (seconds, downloads)
}

/// Commits `record` above the tree's head, `gated`, and gives the new head,
/// which may differ from `gated` only by the record.
fn commit_record(tree: &Path, gated: &str, record: &ledger::Record) -> Result<String, Problem> {
    let path = ledger::store(tree, record)?;
    base::git_text(tree, &["add", "--", &path])?;
    let message = format!("Record issue {} in the ledger", record.issue);
    base::git_text(tree, &["commit", "-q", "-m", &message])?;
    let recorded = head(tree)?;
    let changed = base::git_text(tree, &["diff", "--name-only", gated, &recorded])?;
    if changed.trim() != path {
        return Err(Problem(format!(
            "{recorded} should differ from the gated head {gated} only by {path}, but it changes:\n{}",
            changed.trim_end()
        )));
    }
    Ok(recorded)
}

/// What a green `xtask/gate` says of a proven record: its counts.
fn green(record: &ledger::Record) -> String {
    format!(
        "spec {} of {}, journey {} of {}",
        record.proven, record.promises, record.passing, record.steps
    )
}

/// The checks are those of the xtask that runs them, and the checkout this one
/// was built from can be anything. So this runs the merge again in the xtask
/// of `main`, which takes the slot again. It is built before the slot, and
/// again here only if `main` has moved since. This keeps the merge's turn
/// until that xtask ends, so no other merge takes the slot in between, and
/// ends as that xtask does. The xtask of `main` has its turn kept by the
/// merge that ran it, and a merge that a refresh runs has it kept by the
/// refresh. Once the turn is over, it removes the tree that the proof left.
fn run_the_checks_of(
    root: &Path,
    main: &str,
    status: &Status,
    slot: Hold,
) -> Result<Verdict, Problem> {
    let checks = Checks::of(root)?;
    let (main, program) = match checks.kept(main) {
        Some(program) => (main.to_string(), program),
        // `main` moved since the build before the slot.
        None => {
            let main = fetch_main(root)?;
            let program = checks.build(root, "", &main)?;
            (main, program)
        }
    };
    checks.sweep(&main);
    let outer = !runs_the_checks_of_main();
    let turn = if outer && !lock::has_turn(root)? {
        Some(lock::merge_turn(root)?)
    } else {
        None
    };
    drop(slot);
    let mut command = process::Command::new("sh");
    // That xtask ends what this one posted, and this one ends with no drop.
    // What an outer merge posted, as for a merge that the gate's tests run,
    // isn't this one's.
    match status.posted() {
        Some(head) => command.env(POSTED, head),
        None => command.env_remove(POSTED),
    };
    command.env(WAITED, status.waited());
    command.env(TAKEN, status.taken());
    // It is the xtask of `main`, which takes the slot ahead anyway.
    lock::keep_turn_from(&mut command);
    let mut xtask = command
        .args(["-c", AS_WORKER])
        .arg(program)
        .args(env::args_os().skip(1))
        .current_dir(root)
        // Rustup sets this for its children, and it would outrank the
        // toolchain file of the tree that the checks build.
        .env_remove("RUSTUP_TOOLCHAIN")
        .env(CHECKS_OF, &main)
        .spawn()
        .map_err(|e| Problem(format!("couldn't run the xtask of `main`: {e}")))?;
    let ended = xtask
        .wait()
        .map_err(|e| Problem(format!("couldn't wait for the xtask of `main`: {e}")))?;
    if outer {
        // The merge has its verdict, so the removal is off the timeout.
        let _ = tell_supervisor(WAITING);
        // Before the turn goes, so that the next proof takes it.
        if let Err(Problem(message)) = Tree::keep_left(root) {
            eprintln!("merge: couldn't keep what the proof built: {message}");
        }
    }
    drop(turn);
    if outer && let Err(Problem(message)) = Tree::sweep(root) {
        eprintln!("merge: couldn't remove the trees that merges left: {message}");
    }
    // The shell's own codes, when it couldn't run that xtask, which then
    // ended nothing this one posted. No xtask exits with either.
    if let Some(code @ (126 | 127)) = ended.code() {
        return Err(Problem(format!(
            "couldn't run the xtask of `main`: `sh` exited {code}"
        )));
    }
    end_as(ended)
}

/// Builds the xtask of `main` while the merge waits for the slot, from what it
/// fetched then, unless a copy for that `main` is kept already. It builds in
/// a tree and a target of its own, so the merge in the slot never waits for
/// it. If it can't, the merge builds under the slot.
fn build_before_the_slot(root: &Path, main: &str) {
    let built = Checks::of(root).and_then(|checks| match checks.kept(main) {
        Some(_) => Ok(()),
        None => checks.build(root, "early-", main).map(drop),
    });
    if let Err(Problem(message)) = built {
        eprintln!("merge: the xtask of `main` is built under the slot, because {message}");
    }
}

/// Where the xtask of `main` is built, and the copies of it that runs keep,
/// by the commit of `main`, which no later build replaces. The next merge
/// builds while this one runs, and the checks run their copy again by its
/// path.
struct Checks {
    directory: PathBuf,
    bin: PathBuf,
}

impl Checks {
    fn of(root: &Path) -> Result<Checks, Problem> {
        let name = format!("xtask-checks-{}", repository(root)?);
        Ok(Checks::at(bench::temp_outside(root)?.join(name)))
    }

    fn at(directory: PathBuf) -> Checks {
        let bin = directory.join("bin");
        Checks { directory, bin }
    }

    /// The copy kept for `main`, if there is one.
    fn kept(&self, main: &str) -> Option<PathBuf> {
        Some(self.bin.join(main)).filter(|kept| kept.is_file())
    }

    /// Builds `main` in the tree and the target that `prefix` names, and keeps
    /// a copy. Two runs that keep the same `main` each rename a whole copy to
    /// its name.
    fn build(&self, root: &Path, prefix: &str, main: &str) -> Result<PathBuf, Problem> {
        let tree = Tree::at(
            root,
            self.directory.join(format!("{prefix}tree")),
            main,
            false,
        )?;
        // Another run kept it while this one waited for the tree.
        if let Some(kept) = self.kept(main) {
            return Ok(kept);
        }
        let target = self.directory.join(format!("{prefix}target"));
        let built = build_xtask(&tree.path, &target, &lock::shared(&tree.path)?)?;
        drop(tree);
        self.keep(&built, main)
    }

    fn keep(&self, built: &Path, main: &str) -> Result<PathBuf, Problem> {
        let problem = |e: io::Error| Problem(format!("couldn't keep {}: {e}", built.display()));
        fs::create_dir_all(&self.bin).map_err(problem)?;
        let kept = self.bin.join(main);
        let partial = self.bin.join(format!("{main}.{}", process::id()));
        fs::copy(built, &partial).map_err(problem)?;
        fs::rename(&partial, &kept).map_err(problem)?;
        Ok(kept)
    }

    /// Removes the copies that no process runs, which a run leaves when it
    /// ends, except the one for `main`, which the merge in the slot runs
    /// next. Only a merge in the slot sweeps, so a copy that a merge keeps
    /// before the slot goes only if the slot's holder runs another `main`,
    /// and then that merge builds under the slot. It sees only the
    /// processes of its own PID namespace. Where the processes can't be
    /// listed, as on macOS, it keeps them all.
    fn sweep(&self, main: &str) {
        let Ok(processes) = fs::read_dir("/proc") else {
            return;
        };
        let running: Vec<(u64, u64)> = processes
            .filter_map(|entry| fs::metadata(entry.ok()?.path().join("exe")).ok())
            .map(|m| (m.dev(), m.ino()))
            .collect();
        let Ok(entries) = fs::read_dir(&self.bin) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(copy) = entry.metadata() else {
                continue;
            };
            if entry.file_name() != main && !running.contains(&(copy.dev(), copy.ino())) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Builds the xtask of a tree, and says where it is. The build runs under
/// `_shared`, a shared hold of the activity lock, so that it doesn't slow a
/// bench.
fn build_xtask(tree: &Path, target: &Path, _shared: &Hold) -> Result<PathBuf, Problem> {
    let target_dir = target.to_string_lossy();
    let output = process::Command::new("cargo")
        .args([
            "build",
            "--quiet",
            "--package",
            "xtask",
            "--target-dir",
            &target_dir,
        ])
        .current_dir(tree)
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .map_err(workspace::no_cargo)?;
    if !output.status.success() {
        return Err(Problem(format!(
            "couldn't build the xtask of {}: {}",
            tree.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(target.join("debug/xtask"))
}

/// The page of the GitHub Actions run that this is part of, if it is in one.
fn run_url() -> Option<String> {
    let set = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
    Some(format!(
        "{}/{}/actions/runs/{}",
        set("GITHUB_SERVER_URL")?,
        set("GITHUB_REPOSITORY")?,
        set("GITHUB_RUN_ID")?
    ))
}

/// Posts `xtask/gate`, saying what is happening or why a proof failed. One
/// that can't be posted leaves the verdict as it is.
pub fn post_gate(gh: &Gh, commit: &str, state: &str, said: &str) {
    let posted = gh.post_status(commit, GATE, state, Some(said), run_url().as_deref());
    // A supervisor whose caller has gone can have no stderr.
    if let Err(Problem(message)) = posted {
        let _ = writeln!(
            io::stderr(),
            "merge: couldn't post `{GATE}` on {commit}: {message}"
        );
    }
}

/// Posts a green `xtask/gate` that says `score` on `commit`. A green that
/// can't be posted is a problem, because the PR can't merge.
fn post_green(gh: &Gh, commit: &str, score: &str) -> Result<(), Problem> {
    let link = run_url();
    again(|| gh.post_status(commit, GATE, "success", Some(score), link.as_deref()))
}

/// The `xtask/gate` of one merge: what it waits for, what its proof is doing,
/// and then how it ended. A merge that posted a `pending`, and ends without
/// saying how, was stopped by an error. A wait for a lock reaches it from
/// `lock`, which tells it as the wait starts and ends.
struct Status {
    gh: Gh,
    number: u64,
    said: Mutex<Said>,
}

#[derive(Default)]
struct Said {
    /// The head that the PR shows, which the push replaces. Until the fetch,
    /// it is read from GitHub when a post first needs it.
    head: Option<String>,
    /// What the proof is doing, which it says again once a wait ends.
    phase: Option<String>,
    waiting: bool,
    /// Whether a `pending` went up that nothing has ended yet.
    open: bool,
    /// Whether the proof passed, so that what stops it after is no fault of
    /// the change.
    proven: bool,
    clock: Clock,
    /// When the merge took the slot, until its lint starts.
    taken: Option<f64>,
    /// How long the merge waited for the slot before the xtask of `main` ran.
    queued: f64,
    /// Where a verdict is written, once this holds the slot.
    verdicts: Option<PathBuf>,
}

/// Where a command's time goes: what it waits for, or what phase it is in.
pub struct Clock {
    now: Option<(&'static str, Instant)>,
    /// The active phase to return to when a wait ends.
    phase: Option<&'static str>,
    /// The seconds of each wait, and then of each phase in the order it began.
    spent: Vec<(&'static str, f64)>,
}

impl Default for Clock {
    fn default() -> Clock {
        Clock::new(&WAITS)
    }
}

impl Clock {
    /// A clock seeded with these keys at zero seconds.
    pub fn new(keys: &[&'static str]) -> Clock {
        Clock {
            now: None,
            phase: None,
            spent: keys.iter().map(|&key| (key, 0.0)).collect(),
        }
    }

    /// Counts what went before, and goes on with `what`, or stops.
    fn switch(&mut self, what: Option<&'static str>) {
        self.switch_at(what, Instant::now());
    }

    fn switch_at(&mut self, what: Option<&'static str>, at: Instant) {
        if let Some((name, start)) = self.now.take() {
            self.add(name, at.saturating_duration_since(start).as_secs_f64());
        }
        self.now = what.map(|name| (name, at));
    }

    /// Starts or clears the active phase, counting what went before.
    pub fn phase(&mut self, phase: Option<&'static str>) {
        self.phase_at(phase, Instant::now());
    }

    pub fn phase_at(&mut self, phase: Option<&'static str>, at: Instant) {
        self.phase = phase;
        self.switch_at(phase, at);
    }

    /// Records a lock wait from `lock::watch`, pausing the active phase until
    /// `None` resumes it.
    pub fn on_wait(&mut self, wait: Option<lock::Wait>) {
        self.on_wait_at(wait, Instant::now());
    }

    pub fn on_wait_at(&mut self, wait: Option<lock::Wait>, at: Instant) {
        let next = match wait {
            Some(wait) => Some(lock_wait(wait).1),
            None => self.phase,
        };
        self.switch_at(next, at);
    }

    /// Resumes the active phase after a wait ends.
    fn resume(&mut self) {
        self.switch(self.phase);
    }

    /// Credits any running timer up to `at` without stopping it.
    fn flush_at(&mut self, at: Instant) {
        let now = self.now.map(|(name, _)| name);
        self.switch_at(now, at);
    }

    /// The seconds recorded for `name` so far, crediting any running timer up
    /// to `at`.
    pub fn seconds_at(&mut self, name: &str, at: Instant) -> f64 {
        self.flush_at(at);
        self.spent
            .iter()
            .find(|(spent, _)| *spent == name)
            .map_or(0.0, |(_, seconds)| *seconds)
    }

    /// The seconds recorded for `name` so far.
    pub fn seconds(&mut self, name: &str) -> f64 {
        self.seconds_at(name, Instant::now())
    }

    /// Stops the clock and returns each recorded key and its seconds.
    pub fn finish(&mut self) -> Vec<(String, f64)> {
        self.phase(None);
        self.spent
            .iter()
            .map(|(name, seconds)| ((*name).to_string(), *seconds))
            .collect()
    }

    /// The seconds of each wait so far, and the handoff, as `WAITED` holds
    /// them.
    fn waited(&mut self) -> String {
        self.flush_at(Instant::now());
        let waited = self
            .spent
            .iter()
            .filter(|(name, _)| carried(name).is_some());
        let waited: Vec<String> = waited
            .map(|(name, seconds)| format!("{name}={seconds}"))
            .collect();
        waited.join(" ")
    }

    /// Adds what `waited` gave.
    fn add_waited(&mut self, waited: &str) {
        for (name, seconds) in waited
            .split_whitespace()
            .filter_map(|it| it.split_once('='))
        {
            if let (Some(name), Ok(seconds)) = (carried(name), seconds.parse()) {
                self.add(name, seconds);
            }
        }
    }

    pub fn add(&mut self, name: &'static str, seconds: f64) {
        match self.spent.iter_mut().find(|(spent, _)| *spent == name) {
            Some((_, total)) => *total += seconds,
            None => self.spent.push((name, seconds)),
        }
    }
}

/// What a lock wait is called in GitHub statuses and in a `Clock`.
fn lock_wait(wait: lock::Wait) -> (&'static str, &'static str) {
    match wait {
        // The target directory comes with the place.
        lock::Wait::Target | lock::Wait::Place => ("a place", LOCK_WAITS[0]),
        lock::Wait::Activity => ("the activity lock", LOCK_WAITS[1]),
    }
}

/// The key for `name`, if the xtask of `main` counts it from what the merge
/// that ran it counted.
fn carried(name: &str) -> Option<&'static str> {
    WAITS.into_iter().chain([HANDOFF]).find(|key| *key == name)
}

/// Seconds since 1970.
fn now() -> f64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0.0, |since| since.as_secs_f64())
}

/// The key in a record for what a status says the merge waits for, or what
/// the proof is doing.
fn spent_on(said: &str) -> Option<&'static str> {
    Some(match said {
        "the merge slot" => "slot",
        "a place" => "place",
        "the activity lock" => "activity_lock",
        "lint" => "lint",
        "tests" => "tests",
        "t2" => "t2",
        "journey" => "journey",
        "bench" => "bench",
        "its own xtask" => "own_xtask",
        _ => return None,
    })
}

impl Status {
    fn new(root: &Path, number: u64) -> Status {
        Status {
            gh: Gh::new(root),
            number,
            said: Mutex::default(),
        }
    }

    /// A status that hears this process's waits for a place and the activity
    /// lock. In the xtask of `main`, it goes on from what the merge posted.
    fn watched(root: &Path, number: u64) -> Arc<Status> {
        let status = Arc::new(Status::new(root, number));
        if runs_the_checks_of_main() {
            let mut said = status.said();
            if let Ok(head) = env::var(POSTED) {
                said.head = Some(head);
                said.open = true;
            }
            if let Ok(waited) = env::var(WAITED) {
                said.clock.add_waited(&waited);
            }
            said.queued = said.clock.seconds("slot");
            said.taken = env::var(TAKEN).ok().and_then(|taken| taken.parse().ok());
        }
        let watched = Arc::downgrade(&status);
        lock::watch(Box::new(move |wait| {
            let Some(status) = watched.upgrade() else {
                return;
            };
            match wait {
                Some(wait) => status.waits(lock_wait(wait).0),
                None => status.goes_on(),
            }
        }));
        status
    }

    fn said(&self) -> std::sync::MutexGuard<'_, Said> {
        locked(&self.said)
    }

    /// The head of a `pending` that nothing has ended yet.
    fn posted(&self) -> Option<String> {
        let said = self.said();
        said.head.clone().filter(|_| said.open)
    }

    /// The head that the PR shows from now on.
    fn on(&self, head: &str) {
        self.said().head = Some(head.to_string());
    }

    /// Says whether there was a head to post on.
    fn post(&self, said: &mut Said, state: &str, text: &str) -> bool {
        if said.head.is_none() {
            match self.gh.armed(self.number) {
                // A PR that merged or closed keeps what it ended with.
                Ok(now) if now.state != "OPEN" => return false,
                Ok(now) => said.head = Some(now.head),
                Err(Problem(message)) => {
                    let _ = writeln!(io::stderr(), "merge: couldn't post `{GATE}`: {message}");
                    return false;
                }
            }
        }
        if let Some(head) = &said.head {
            post_gate(&self.gh, head, state, text);
        }
        true
    }

    fn waits(&self, what: &str) {
        let mut said = self.said();
        said.waiting = true;
        said.clock.switch(spent_on(what));
        if self.post(&mut said, "pending", &format!("Waiting: {what}")) {
            said.open = true;
        }
    }

    /// Once a wait ends, the proof says again what it is doing, if it has
    /// begun.
    fn goes_on(&self) {
        let mut said = self.said();
        if !std::mem::take(&mut said.waiting) {
            return;
        }
        said.clock.resume();
        if let Some(phase) = said.phase.clone() {
            self.post(&mut said, "pending", &format!("Proving: {phase}"));
        }
    }

    fn proving(&self, phase: &str) {
        let mut said = self.said();
        if let Some(taken) = said.taken.take() {
            said.clock.add(START, now() - taken);
        }
        said.phase = Some(phase.to_string());
        said.waiting = false;
        said.open = true;
        said.clock.phase(spent_on(phase));
        self.post(&mut said, "pending", &format!("Proving: {phase}"));
    }

    fn proven(&self) {
        self.said().proven = true;
    }

    /// The seconds of each wait, and of each phase of the proof.
    fn spent(&self) -> Vec<(String, f64)> {
        self.said().clock.finish()
    }

    /// The seconds that this merge has waited for each lock, for `WAITED`.
    fn waited(&self) -> String {
        self.said().clock.waited()
    }

    /// Notes when the merge took the slot, unless the merge that ran this
    /// xtask did.
    fn took_slot(&self) {
        self.said().taken.get_or_insert_with(now);
    }

    /// When the merge took the slot, for `TAKEN`.
    fn taken(&self) -> String {
        self.said().taken.unwrap_or_else(now).to_string()
    }

    /// From now on, a verdict is written where the next to hold the slot
    /// reads it. If this merge waited for the slot, the newest verdict says
    /// how much of that wait came after it. A wait that began after the
    /// verdict, as behind a refresh's squash, counts from where it began.
    fn holds_slot(&self, root: &Path) -> Result<(), Problem> {
        let file = lock::directory(root)?.join(VERDICT);
        let verdict = fs::read_to_string(&file).ok();
        let _ = fs::remove_file(&file);
        let mut said = self.said();
        let verdict = verdict.and_then(|verdict| verdict.trim().parse::<f64>().ok());
        if let (Some(verdict), Some(taken)) = (verdict, said.taken)
            && said.queued > 0.0
        {
            let after = (taken - verdict).clamp(0.0, said.queued);
            said.clock.add(HANDOFF, after);
        }
        said.verdicts = Some(file);
        Ok(())
    }

    fn failed(&self, why: &str) {
        let mut said = self.said();
        said.open = false;
        self.post(&mut said, "failure", why);
        said.decided();
    }

    /// Ends a `pending` that a wait posted, saying why the merge stops.
    fn stops(&self, why: &str) {
        if self.said().open {
            self.failed(why);
        }
    }

    /// Leaves what is posted, as for a PR that merged meanwhile.
    fn close(&self) {
        self.said().open = false;
    }

    fn passed(&self, score: &str) -> Result<(), Problem> {
        let mut said = self.said();
        let head = said
            .head
            .clone()
            .ok_or_else(|| Problem("there is no head to post on".to_string()))?;
        post_green(&self.gh, &head, score)?;
        said.open = false;
        said.decided();
        Ok(())
    }

    /// Notes the verdict that a batch posted on another PR, as `passed` does
    /// on this one.
    fn decided(&self) {
        self.said().decided();
    }
}

impl Said {
    /// Writes when the holder of the slot posted its verdict.
    fn decided(&self) {
        if let Some(file) = &self.verdicts {
            let _ = fs::write(file, now().to_string());
        }
    }
}

impl Drop for Status {
    fn drop(&mut self) {
        let (open, proven) = {
            let said = self.said();
            (said.open, said.proven)
        };
        if open {
            self.failed(if proven {
                PROVEN_THEN_STOPPED
            } else {
                "Stopped by an error"
            });
        }
    }
}

/// How long a call that failed waits for its second try.
const AGAIN: Duration = Duration::from_secs(2);

/// GitHub can fail a call that it takes a moment later. Once the proof has
/// passed, each call that can fail this way gets a second try, and `update`
/// gives a fetch one. So the call must be safe to make twice.
fn again<T>(mut call: impl FnMut() -> Result<T, Problem>) -> Result<T, Problem> {
    call().or_else(|Problem(why)| {
        eprintln!("merge: {why}, so it is tried again");
        #[expect(
            clippy::disallowed_methods,
            reason = "GitHub can fail a call that it takes a moment later, so the second try waits that moment"
        )]
        thread::sleep(AGAIN);
        call()
    })
}

/// Whether this process is the worker that a supervisor started. The variable
/// names the worker's parent, or the xtask of `main` that the worker runs,
/// which names itself. So it means nothing to a merge that the worker's own
/// tests start.
fn is_worker() -> bool {
    let ids = [std::os::unix::process::parent_id(), process::id()];
    env::var(WORKER_OF).is_ok_and(|named| ids.iter().any(|id| named == id.to_string()))
}

/// Whether this process is the xtask of `main` that a merge runs, which names
/// itself in the variable, unlike a worker or a merge that its tests start.
fn runs_the_checks_of_main() -> bool {
    env::var(WORKER_OF).is_ok_and(|named| named == process::id().to_string())
}

/// Tells the supervisor that the worker holds the slot, so that the timeout
/// starts. The xtask of `main` says so again, and gets a new timeout, and
/// again before a PR's own xtask proves it.
fn report_slot() -> Result<(), Problem> {
    tell_supervisor(SLOT)
}

/// Tells the supervisor that the worker waits for a place, or has one. The
/// timeout stops during the wait, and starts again after it.
fn report_place(waiting: bool) -> Result<(), Problem> {
    tell_supervisor(if waiting { WAITING } else { SLOT })
}

fn tell_supervisor(report: u8) -> Result<(), Problem> {
    let couldnt = |e: io::Error| Problem(format!("couldn't tell the supervisor: {e}"));
    let fd = io::stdin().as_fd().try_clone_to_owned().map_err(couldnt)?;
    fs::File::from(fd).write_all(&[report]).map_err(couldnt)
}

/// Runs the merge under a supervisor, and ends as the merge does. A worker's
/// harness can stop the command that runs a merge, as Claude Code does at its
/// limit by killing each process in the command's session and each process
/// that descends from the command by parent. So the supervisor runs in a
/// session of its own and outside the command's process tree, through `setsid
/// --fork`, which comes with Linux, where a merge runs.
fn supervise(root: &Path, number: u64, command: &str) -> ! {
    if env::var_os(SUPERVISOR).is_some() {
        let Ok(fd) = io::stdin().as_fd().try_clone_to_owned() else {
            process::exit(2);
        };
        let mut caller = UnixStream::from(fd);
        // Wait for the caller to reap `setsid --fork`, so that the supervisor
        // is outside the caller's process tree before the merge can take the
        // slot. If the caller ended first, stop before starting the worker.
        if caller.read_exact(&mut [0; 1]).is_err() {
            process::exit(1);
        }
        let status = match Run::new(root, number, command) {
            Ok(run) => {
                let run = Arc::new(run);
                run.end(supervised(root, number, Some(Arc::clone(&run))))
            }
            Err(Problem(message)) => {
                // A supervisor whose caller has gone can have no stderr.
                let _ = writeln!(io::stderr(), "error: {message}");
                process::ExitStatus::from_raw(2 << 8)
            }
        };
        let _ = caller.write_all(&status.into_raw().to_ne_bytes());
        end_as(status);
    }
    let ended = detaches(root).and_then(|detaches| {
        if detaches {
            detach(root, number, command)
        } else {
            supervised(root, number, None)
        }
    });
    match ended {
        Ok(status) => end_as(status),
        Err(Problem(message)) => {
            let _ = writeln!(io::stderr(), "error: {message}");
            process::exit(2);
        }
    }
}

/// Whether the supervisor runs in a session of its own. A merge that another
/// merge's proof starts, as that proof's tests do, keeps it in its caller, so
/// that it ends with that proof. So does one that a refresh runs in its turn,
/// so that nothing it started outlives the turn.
fn detaches(root: &Path) -> Result<bool, Problem> {
    Ok(cfg!(target_os = "linux") && env::var_os(WORKER_OF).is_none() && !lock::has_turn(root)?)
}

/// Starts the supervisor in a session of its own and outside this process's
/// tree, waits for it, and ends as it does. If a run of the same command for
/// the PR goes on without the command that started it, this waits for that
/// run instead, and ends as it ended. Only this process holds the caller end
/// of the supervisor's socket, so the supervisor's input ends when this
/// process does, and the supervisor sends its exit status back over the same
/// socket.
fn detach(root: &Path, number: u64, command: &str) -> Result<process::ExitStatus, Problem> {
    if let Some(ended) = Run::join(root, number, command)? {
        return Ok(ended);
    }
    let couldnt = |what: &str, e: io::Error| Problem(format!("couldn't {what}: {e}"));
    let (mut caller, supervisor) = UnixStream::pair().map_err(|e| couldnt("make a socket", e))?;
    let program = env::current_exe().map_err(|e| couldnt("find this program", e))?;
    let mut start = process::Command::new("setsid")
        .arg("--fork")
        .arg(program)
        .args(env::args_os().skip(1))
        .env(SUPERVISOR, "1")
        .stdin(OwnedFd::from(supervisor))
        .spawn()
        .map_err(|e| couldnt("start the merge", e))?;
    let started = start.wait().map_err(|e| couldnt("start the merge", e))?;
    if !started.success() {
        return Err(Problem(format!(
            "couldn't start the merge: `setsid` exited {started}"
        )));
    }
    let _ = caller.write_all(&[1]);
    let mut status = Vec::new();
    caller
        .read_to_end(&mut status)
        .map_err(|e| couldnt("wait for the merge", e))?;
    let raw: [u8; 4] = status
        .try_into()
        .map_err(|_| Problem("the merge ended without saying how".to_string()))?;
    Ok(process::ExitStatus::from_raw(i32::from_ne_bytes(raw)))
}

/// Runs this merge again as a worker in a process group that its watcher
/// leads, which everything the merge starts joins, and stops the group when
/// the worker ends, however it ends. So nothing the merge started outlives it,
/// even a command that ignores its parent's exit. Only `gh pr merge` leaves
/// the group, so that it keeps the slot until it finishes, and the journey's
/// steps and the bench's runs, which run in groups of their own that their
/// watchers and `timeout` stop. In a `run`, the worker's output goes to the
/// caller and into the run, and the merge goes on once it holds the slot,
/// even if its caller ends.
fn supervised(
    root: &Path,
    number: u64,
    run: Option<Arc<Run>>,
) -> Result<process::ExitStatus, Problem> {
    let couldnt = |what: &str, e: io::Error| Problem(format!("couldn't {what}: {e}"));
    let (reports, report) = io::pipe().map_err(|e| couldnt("make a pipe", e))?;
    let clock = match timeout_clock() {
        Some(dir) => {
            for name in ["tick", "ack"] {
                if !dir.join(name).exists() {
                    return Err(Problem(format!(
                        "{TIMEOUT_CLOCK} is missing {}",
                        dir.join(name).display()
                    )));
                }
            }
            let mark = report
                .try_clone()
                .map_err(|e| couldnt("clone the report pipe", e))?;
            Some((dir, mark))
        }
        None => None,
    };
    let program = env::current_exe().map_err(|e| couldnt("find this program", e))?;
    let mut command = process::Command::new(program);
    command
        .args(env::args_os().skip(1))
        .env(WORKER_OF, process::id().to_string())
        .env_remove(SUPERVISOR)
        .env_remove(TIMEOUT_CLOCK)
        .stdin(report);
    let (told, teed) = mpsc::channel();
    if let Some(run) = &run {
        let (out, to_out) = io::pipe().map_err(|e| couldnt("make a pipe", e))?;
        let (err, to_err) = io::pipe().map_err(|e| couldnt("make a pipe", e))?;
        command.stdout(to_out).stderr(to_err);
        let kept = Arc::clone(run);
        tee(
            out,
            io::stdout(),
            move |said| kept.keep(&kept.out, said),
            told.clone(),
        );
        let kept = Arc::clone(run);
        tee(
            err,
            io::stderr(),
            move |said| kept.keep(&kept.err, said),
            told.clone(),
        );
    }
    drop(told);
    let started = group::start(&mut command);
    // The worker's ends of the pipes, so that only the worker's group holds
    // them.
    drop(command);
    let (mut worker, watcher) = started.map_err(|e| couldnt("start the merge", e))?;
    let group = watcher.group();
    let seconds = timeout_seconds();
    let watch = time_out(reports, group, seconds, run.clone(), clock);
    if run.is_some() {
        stop_before_the_slot(Arc::clone(&watch), group);
    }
    let status = worker.wait().map_err(|e| couldnt("wait for the merge", e));
    locked(&watch.state).ended = true;
    watcher.stop();
    let status = status?;
    // What the worker said reaches the caller and the run before this ends.
    // A process that left the group can keep its output open, so this waits
    // only a moment for it.
    let until = Instant::now() + Duration::from_secs(5);
    while teed
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .is_ok()
    {}
    if status.code().is_none() && watch.timed_out.load(Ordering::SeqCst) {
        let said =
            format!("merge: stopped at the {seconds} second timeout. Run it again to restart");
        match &run {
            Some(run) => run.say(&said),
            None => eprintln!("{said}"),
        }
        // The worker is gone, so this is the head that the PR shows.
        Status::new(root, number).failed(STOPPED_AT_THE_TIMEOUT);
        return Ok(process::ExitStatus::from_raw(1 << 8));
    }
    Ok(status)
}

/// The merge timeout.
pub fn timeout_seconds() -> u64 {
    env::var(TIMEOUT_OVERRIDE)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(TIMEOUT_SECONDS)
}

/// The directory of the test-moved timeout clock, if one is set.
fn timeout_clock() -> Option<PathBuf> {
    env::var_os(TIMEOUT_CLOCK)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Copies what the worker says to `to`, the caller's, while the caller is
/// there to read it, and to `keep`. Sends on `done` once nothing holds the
/// other end of `from`.
fn tee(
    mut from: io::PipeReader,
    mut to: impl Write + Send + 'static,
    keep: impl Fn(&[u8]) + Send + 'static,
    done: mpsc::Sender<()>,
) {
    thread::spawn(move || {
        let mut chunk = [0; 8192];
        loop {
            let read = match from.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => read,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let _ = to.write_all(&chunk[..read]).and_then(|()| to.flush());
            keep(&chunk[..read]);
        }
        let _ = done.send(());
    });
}

/// Stops the worker's group if its caller ends before the merge has held the
/// slot, as when the caller's command is stopped. Once it has held it, the
/// merge goes on to its verdict, because a merge that stopped then would wait
/// at the back of the queue again. Only the caller holds the other end of
/// this process's input, so the input ends when the caller does.
fn stop_before_the_slot(watch: Arc<Watch>, group: u32) {
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        let mut state = locked(&watch.state);
        if !state.ended && !state.held {
            state.stopped = true;
            group::stop(group);
        }
    });
}

/// A merge whose supervisor runs in a session of its own. Once the merge
/// holds the slot, the run holds a lock until it ends, and keeps what the
/// merge said and how it ends. So the next run of the same command for the PR
/// can wait for it, and end as it ended.
struct Run {
    path: PathBuf,
    out: Mutex<Log>,
    err: Mutex<Log>,
    held: Mutex<Option<fs::File>>,
}

/// What the merge says on one stream: in memory until the run holds the
/// slot, and then in a file.
enum Log {
    Said(Vec<u8>),
    Kept(fs::File),
}

impl Run {
    fn new(root: &Path, number: u64, command: &str) -> Result<Run, Problem> {
        Ok(Run {
            path: Run::path(root, number, command)?,
            out: Mutex::new(Log::Said(Vec::new())),
            err: Mutex::new(Log::Said(Vec::new())),
            held: Mutex::default(),
        })
    }

    /// Named by the command and the PR, among the locks that every worktree
    /// shares.
    fn path(root: &Path, number: u64, command: &str) -> Result<PathBuf, Problem> {
        Ok(lock::directory(root)?
            .join("merge-runs")
            .join(format!("{command}-{number}")))
    }

    /// Holds the run, once an earlier one has ended, and keeps what the merge
    /// said, and says from now on, in its files.
    fn claim(&self) -> Result<(), Problem> {
        let held = hold(&self.path, true)?.expect("a blocking lock is always taken");
        let _ = fs::remove_file(self.path.with_extension("end"));
        let couldnt =
            |file: &Path, e: io::Error| Problem(format!("couldn't write {}: {e}", file.display()));
        let create = |extension: &str| {
            let file = self.path.with_extension(extension);
            fs::File::create(&file)
                .map(|kept| (file.clone(), kept))
                .map_err(|e| couldnt(&file, e))
        };
        let files = [create("out")?, create("err")?];
        // Both at once, so that nothing said in between is lost. `keep` takes
        // one at a time, so it can't hold the other.
        let mut logs = [locked(&self.out), locked(&self.err)];
        let mut kept = Vec::new();
        for (log, (file, mut into)) in logs.iter().zip(files) {
            if let Log::Said(said) = &**log {
                into.write_all(said).map_err(|e| couldnt(&file, e))?;
            }
            kept.push(into);
        }
        for (log, into) in logs.iter_mut().zip(kept) {
            **log = Log::Kept(into);
        }
        drop(logs);
        *locked(&self.held) = Some(held);
        Run::sweep(&self.path);
        Ok(())
    }

    /// Removes what each other run kept, once none holds it and an hour has
    /// passed since it last changed, so that a command that waited for it has
    /// read it.
    fn sweep(path: &Path) {
        let Some(Ok(entries)) = path.parent().map(fs::read_dir) else {
            return;
        };
        let hour = Duration::from_secs(60 * 60);
        for entry in entries.flatten() {
            let lock = entry.path();
            let other = lock.with_extension("");
            if lock.extension() != Some("lock".as_ref()) || other == path {
                continue;
            }
            let Ok(Some(_held)) = hold(&other, false) else {
                continue;
            };
            let files = ["out", "err", "end", "lock"].map(|e| other.with_extension(e));
            let old = files.iter().all(|file| {
                fs::metadata(file)
                    .and_then(|m| m.modified())
                    .map_or(true, |at| at.elapsed().is_ok_and(|age| age > hour))
            });
            if old {
                for file in files {
                    let _ = fs::remove_file(file);
                }
            }
        }
    }

    /// Keeps `said` in `log`.
    fn keep(&self, log: &Mutex<Log>, said: &[u8]) {
        match &mut *locked(log) {
            Log::Said(kept) => kept.extend_from_slice(said),
            Log::Kept(file) => {
                let _ = file.write_all(said);
            }
        }
    }

    /// Says `text` on stderr, as the merge does. The caller's stderr can be
    /// gone.
    fn say(&self, text: &str) {
        let _ = writeln!(io::stderr(), "{text}");
        self.keep(&self.err, format!("{text}\n").as_bytes());
    }

    /// Keeps how the merge ended, as a code, which an error makes 2.
    fn end(&self, ended: Result<process::ExitStatus, Problem>) -> process::ExitStatus {
        let status = ended.unwrap_or_else(|Problem(message)| {
            self.say(&format!("error: {message}"));
            process::ExitStatus::from_raw(2 << 8)
        });
        if locked(&self.held).is_some() {
            let _ = fs::write(self.path.with_extension("end"), code(status).to_string());
        }
        status
    }

    /// Waits for a run of `command` for the PR that held the slot, then says
    /// what it said, and ends as it ended. `None` if no such run goes on, or
    /// if a sweep removed it while this waited.
    fn join(
        root: &Path,
        number: u64,
        command: &str,
    ) -> Result<Option<process::ExitStatus>, Problem> {
        let path = Run::path(root, number, command)?;
        if !lock_of(&path).exists() || hold(&path, false)?.is_some() {
            return Ok(None);
        }
        eprintln!(
            "{command}: PR {number} waits for the run that an earlier command started, and ends as that run ends"
        );
        let held = hold(&path, true)?;
        let read = |extension: &str| fs::read(path.with_extension(extension));
        let (Ok(out), Ok(err)) = (read("out"), read("err")) else {
            return Ok(None);
        };
        let ended = read("end")
            .ok()
            .and_then(|code| String::from_utf8_lossy(&code).trim().parse::<i32>().ok());
        drop(held);
        let mut stdout = io::stdout();
        let _ = stdout.write_all(&out).and_then(|()| stdout.flush());
        let _ = io::stderr().write_all(&err);
        let code = ended.ok_or_else(|| {
            Problem(format!(
                "the run of PR {number} that an earlier command started ended without saying how"
            ))
        })?;
        Ok(Some(process::ExitStatus::from_raw(code << 8)))
    }
}

/// The code that a shell gives for how a process ended.
fn code(status: process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(9))
}

/// Exits as a child did, and dies as it did if it was killed, so that a
/// killed merge looks killed.
fn end_as(status: process::ExitStatus) -> ! {
    if let Some(code) = status.code() {
        process::exit(code);
    }
    let signal = status.signal().unwrap_or(9);
    let _ = process::Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(process::id().to_string())
        .status();
    process::exit(128 + signal)
}

/// What the supervisor knows of the worker, from its reports and the timeout.
#[derive(Default)]
struct Watch {
    /// Whether the timeout stopped the worker's group.
    timed_out: AtomicBool,
    /// Taken by each thread that stops the group or claims the run, so that
    /// each sees what the others did.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Whether the merge has held the slot, in a run that a later command
    /// can wait for.
    held: bool,
    /// Whether its caller ended before that, which stopped the worker's
    /// group.
    stopped: bool,
    /// Whether the worker has ended, after which nothing stops its group or
    /// claims its run, because the group's id can be another's once its
    /// watcher is reaped.
    ended: bool,
}

enum TimeoutEvent {
    Report(u8),
    Tick(u64, mpsc::Sender<String>),
    ClockClosed,
}

/// Stops the worker's group once the worker has held the slot for the timeout,
/// because a stuck merge would hold it for every other merge. A wait for the
/// slot or a place doesn't count, because other work holds them, and neither
/// does a bench's wait for the activity lock, which other work holds. Says
/// whether it did. Only the caller exits, once the worker is reaped, because
/// this thread can be slow to go on after the kill lands, and the caller would
/// then see a killed worker and die as it did. When the worker first holds the
/// slot, the `run` claims it. When `clock` is set, seconds come from that
/// clock instead of real time, ordered through the same report pipe.
fn time_out(
    reports: io::PipeReader,
    group: u32,
    seconds: u64,
    run: Option<Arc<Run>>,
    clock: Option<(PathBuf, io::PipeWriter)>,
) -> Arc<Watch> {
    let watch = Arc::new(Watch::default());
    let heard = Arc::clone(&watch);
    let said = Arc::clone(&watch);
    let (events_tx, events_rx) = mpsc::channel();
    let clocked = clock.is_some();
    let ticks_rx = clock.map(|(dir, mark)| {
        let (ticks_tx, ticks_rx) = mpsc::channel();
        spawn_clock_reader(dir, mark, ticks_tx, events_tx.clone());
        ticks_rx
    });
    thread::spawn(move || {
        let mut reports = reports;
        let mut report = [0; 1];
        let mut claimed = false;
        loop {
            match reports.read(&mut report) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            if report[0] == TICK {
                if let Some(ticks) = &ticks_rx
                    && let Ok((seconds, reply)) = ticks.try_recv()
                    && events_tx.send(TimeoutEvent::Tick(seconds, reply)).is_err()
                {
                    break;
                }
                continue;
            }
            if report[0] == SLOT && !claimed {
                claimed = true;
                let mut state = locked(&heard.state);
                if !state.ended && !state.stopped {
                    state.held = run.as_ref().is_none_or(|run| match run.claim() {
                        Ok(()) => true,
                        Err(Problem(message)) => {
                            run.say(&format!(
                                "merge: it stops with its command, because {message}"
                            ));
                            false
                        }
                    });
                }
            }
            if events_tx.send(TimeoutEvent::Report(report[0])).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        run_timeout(events_rx, seconds, clocked, || {
            let state = locked(&said.state);
            if !state.ended {
                said.timed_out.store(true, Ordering::SeqCst);
                group::stop(group);
            }
        });
    });
    watch
}

/// Reads lines of seconds from `clock/tick`, queues each tick beside a `TICK`
/// marker written to the report pipe so the kernel orders it after prior
/// worker reports, and writes each `<state> <left>\n` reply to `clock/ack`.
/// Closing `clock/tick` ends the merge at the timeout so a failed test leaves
/// no detached merge running.
fn spawn_clock_reader(
    clock: PathBuf,
    mut mark: io::PipeWriter,
    ticks: mpsc::Sender<(u64, mpsc::Sender<String>)>,
    events: mpsc::Sender<TimeoutEvent>,
) {
    thread::spawn(move || {
        let Ok(tick) = fs::File::open(clock.join("tick")) else {
            let _ = events.send(TimeoutEvent::ClockClosed);
            return;
        };
        let Ok(mut ack) = fs::OpenOptions::new().write(true).open(clock.join("ack")) else {
            let _ = events.send(TimeoutEvent::ClockClosed);
            return;
        };
        let mut lines = io::BufReader::new(tick);
        let mut line = String::new();
        loop {
            line.clear();
            match lines.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            let Ok(seconds) = line.trim().parse::<u64>() else {
                break;
            };
            let (reply_tx, reply_rx) = mpsc::channel();
            if ticks.send((seconds, reply_tx)).is_err() || mark.write_all(&[TICK]).is_err() {
                break;
            }
            let Ok(reply) = reply_rx.recv() else {
                break;
            };
            if ack.write_all(reply.as_bytes()).is_err() || ack.flush().is_err() {
                break;
            }
        }
        let _ = events.send(TimeoutEvent::ClockClosed);
    });
}

/// Tracks remaining timeout seconds from worker reports and either real time
/// (`clocked == false`) or `TimeoutEvent::Tick` (`clocked == true`), calling
/// `on_timeout` once the timeout expires or the test clock closes.
fn run_timeout(
    events: mpsc::Receiver<TimeoutEvent>,
    seconds: u64,
    clocked: bool,
    on_timeout: impl FnOnce(),
) {
    let whole = Duration::from_secs(seconds);
    let mut last: Option<u8> = None;
    let mut left = whole;
    loop {
        let since = Instant::now();
        let next = match (clocked, last) {
            (false, Some(state)) if state != WAITING => events.recv_timeout(left),
            _ => events
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(TimeoutEvent::Report(report)) => {
                let spent = if clocked {
                    Duration::ZERO
                } else {
                    since.elapsed()
                };
                left = match last {
                    Some(prev) => left_after(prev, report, left, spent, whole),
                    None => whole,
                };
                last = Some(report);
                if clocked && report != WAITING && left.is_zero() {
                    break;
                }
            }
            Ok(TimeoutEvent::Tick(tick, reply)) => {
                let timed_out = if let Some(state) = last {
                    if state != WAITING {
                        left = left.saturating_sub(Duration::from_secs(tick));
                        left.is_zero()
                    } else {
                        false
                    }
                } else {
                    false
                };
                if timed_out {
                    on_timeout();
                    let _ = reply.send("t 0\n".to_string());
                    return;
                }
                let state = last.map_or('0', char::from);
                let _ = reply.send(format!("{state} {}\n", left.as_secs()));
            }
            Ok(TimeoutEvent::ClockClosed) | Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
    on_timeout();
}

/// What is left of the timeout once `report` follows `last`. The worker ran or
/// waited for `spent` since `last`, and had `left` then. Holding the slot gives
/// it the `whole` timeout again. Otherwise what it ran counts, and what it
/// waited doesn't, so a wait that ends goes on with what was left.
fn left_after(last: u8, report: u8, left: Duration, spent: Duration, whole: Duration) -> Duration {
    if report == SLOT {
        whole
    } else if last == WAITING {
        left
    } else {
        left.saturating_sub(spent)
    }
}

/// The commits the merge started from.
pub struct Fetched {
    pub main: String,
    pub branch: String,
}

/// Updates the two remote-tracking branches, and says where they are now.
/// Other worktrees can fetch too, so the merge doesn't read these refs again.
pub fn fetch(root: &Path, branch: &str) -> Result<Fetched, Problem> {
    let remote = format!("refs/remotes/origin/{branch}");
    let main = format!("+refs/heads/main:{MAIN}");
    let spec = format!("+refs/heads/{branch}:{remote}");
    update(root, &[&main, &spec])?;
    Ok(Fetched {
        main: resolve(root, MAIN)?,
        branch: resolve(root, &remote)?,
    })
}

/// The commit that the ref `name` names.
pub fn resolve(root: &Path, name: &str) -> Result<String, Problem> {
    Ok(base::git_text(root, &["rev-parse", name])?
        .trim()
        .to_string())
}

/// Updates `main`'s remote-tracking branch, and says where it is now.
pub fn fetch_main(root: &Path) -> Result<String, Problem> {
    let spec = format!("+refs/heads/main:{MAIN}");
    update(root, &[&spec])?;
    resolve(root, MAIN)
}

/// Fetches into refs that every worktree shares. Git fails a fetch when
/// another one moves a ref that it is about to move. The other one may have
/// read an older commit from GitHub, so this fetches again, and doesn't take
/// what the ref says.
fn update(root: &Path, specs: &[&str]) -> Result<(), Problem> {
    again(|| base::git_text(root, &[&["fetch", "-q", "origin"], specs].concat()))?;
    Ok(())
}

/// Where a ref is on GitHub now, or `None` if it isn't there.
pub fn remote_commit(root: &Path, name: &str) -> Result<Option<String>, Problem> {
    let listing = base::git_text(root, &["ls-remote", "origin", name])?;
    Ok(listing.split_whitespace().next().map(str::to_string))
}

/// The proof takes minutes, and meanwhile the PR or a review can change, or
/// an earlier merge that was killed can land. Nothing on GitHub enforces these
/// rules afterwards, so this checks before the push, and `write_score` checks
/// the body again before the green. Says why, if it must.
fn changed_during_proof(
    gh: &Gh,
    root: &Path,
    scoring: &Scoring,
    main: &str,
) -> Result<Option<String>, Problem> {
    let number = scoring.number;
    match decide(gh, number, scoring.mode, scoring.thread)? {
        Decision::Refused(why) => return Ok(Some(why)),
        Decision::Merged => {
            return Ok(Some(format!(
                "PR {number} was merged while this merge was running"
            )));
        }
        Decision::Ready { pr, issue, actions } => {
            let was = scoring.pr;
            // What the proof accepted covers an action that was done since.
            let new_action = actions.iter().any(|now| !scoring.actions.contains(now));
            if issue != scoring.issue
                || pr.head_ref != was.head_ref
                || pr.body != was.body
                || new_action
            {
                return Ok(Some(pr_changed(number)));
            }
        }
    }
    if remote_commit(root, "refs/heads/main")?.as_deref() != Some(main) {
        return Ok(Some(MAIN_MOVED.to_string()));
    }
    Ok(None)
}

fn pr_changed(number: u64) -> String {
    format!(
        "PR {number} changed during the merge, and the checks read what it said before. Run it again"
    )
}

/// What the `## Score` section of the PR's body says: the proven promises of
/// the base's record and of this proof's, and this proof's journey and
/// budgets, by the names that HARNESS.md gives its hills.
fn score(tree: &Path, main: &str, record: &ledger::Record) -> Result<String, Problem> {
    let proven = ledger::newest(tree, main)?.map_or(0, |base| base.proven);
    let (met, targets) = accepts::met(&bench::read_budgets(tree)?, &record.budgets);
    Ok(format!(
        "spec {proven} -> {} of {}, journey {} of {}, budgets {met} of {targets}",
        record.proven, record.promises, record.passing, record.steps
    ))
}

const SCORE: &str = "## Score";

/// Writes `score` in the `## Score` section of PR `number`'s body, unless the
/// body changed after the proof read `was`, apart from the Score this writes.
/// Says why, if it refuses the PR.
fn write_score(gh: &Gh, number: u64, was: &str, score: &str) -> Result<Option<String>, Problem> {
    let expected = with_score(was, score);
    again(|| {
        let body = gh.pull_request(number)?.body;
        if body != was && body != expected {
            return Ok(Some(pr_changed(number)));
        }
        if body == expected {
            return Ok(None);
        }
        gh.edit_pr(number, &expected)?;
        Ok(None)
    })
}

/// `body` with its `## Score` section saying `score`. A section runs from its
/// heading to the next heading, the fold, or a line that a program reads, so
/// a `Hill:` line that a worker wrote in it stays. A body without the section
/// gets it after its `## Change` section, as AGENTS.md shows, or at its end.
/// A line in a fenced code block neither ends a section nor starts one. No
/// other line changes.
fn with_score(body: &str, score: &str) -> String {
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let mut fenced = spec::fenced(&[&lines[..], &[""]].concat());
    // A fence that nothing closes hides no line, or a rerun would miss the
    // section that this writes below it, and add another.
    for hidden in fenced.iter_mut().rev().take_while(|hidden| **hidden) {
        *hidden = false;
    }
    let heading = |name: &str| (0..lines.len()).find(|&at| !fenced[at] && lines[at].trim() == name);
    let end = |start: usize| {
        (start + 1..lines.len())
            .find(|&at| !fenced[at] && ends_a_section(lines[at]))
            .unwrap_or(lines.len())
    };
    let (from, to) = match heading(SCORE) {
        Some(start) => (start, end(start)),
        None => {
            let at = heading("## Change").map_or(lines.len(), end);
            (at, at)
        }
    };
    let mut scored = lines[..from].concat();
    // A blank line comes before the heading, and after the section.
    while !scored.is_empty() && !scored.ends_with("\n\n") && !scored.ends_with("\n\r\n") {
        scored.push('\n');
    }
    scored.push_str(&format!("{SCORE}\n{score}\n"));
    if to < lines.len() {
        scored.push('\n');
    }
    scored.extend(lines[to..].iter().copied());
    scored
}

/// What starts a line of a PR's body that the merge reads.
const READ: [&str; 3] = ["Hill:", "Budget reason:", "Owner action:"];

/// The words that make GitHub close the issue named after them.
const CLOSING: [&str; 9] = [
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// Whether a line of a PR's body ends the section above it: a heading of the
/// first or second level, the fold, or a line that the merge or GitHub reads.
/// A `###` heading is part of its section.
fn ends_a_section(line: &str) -> bool {
    let line = line.trim();
    let words: Vec<&str> = line.split_whitespace().collect();
    let closes = words.windows(2).any(|pair| {
        let word = pair[0].trim_matches(|c: char| !c.is_ascii_alphabetic());
        let issue = pair[1].contains('#') || pair[1].contains("/issues/");
        issue && CLOSING.contains(&word.to_ascii_lowercase().as_str())
    });
    matches!(words.first(), Some(&("#" | "##")))
        || line.starts_with("<details")
        || READ.iter().any(|read| line.starts_with(read))
        || closes
}

/// A detached worktree for the rebase and the gate, so that the merge leaves
/// the caller's checkout alone. It goes away with the merge. It sits outside
/// the checkout, because Cargo reads `.cargo/config.toml` from every parent
/// directory, and the settings of the caller's checkout aren't this commit's.
pub struct Tree {
    root: PathBuf,
    pub path: PathBuf,
    /// Whether it stays when this drops, for a sweep to remove.
    left: bool,
    /// Says that a live run holds the tree. The kernel lets go when the run
    /// dies, so that the next merge can tell the tree was left behind.
    _held: fs::File,
}

impl Tree {
    /// Named by repository, so that a rerun from another of its worktrees
    /// finds and clears what an earlier attempt left.
    fn path(root: &Path, number: u64) -> Result<PathBuf, Problem> {
        let name = format!("xtask-merge-{}-{number}", repository(root)?);
        Ok(long(&bench::temp_outside(root)?, &name))
    }

    pub fn create(root: &Path, number: u64, commit: &str) -> Result<Tree, Problem> {
        Tree::at(root, Tree::path(root, number)?, commit, true)
    }

    /// For a proof of `main` alone, as long as a PR's, so that it fails where
    /// a PR's would.
    pub fn of_main(root: &Path, commit: &str) -> Result<Tree, Problem> {
        let name = format!("xtask-main-{}", repository(root)?);
        Tree::at(root, long(&bench::temp_outside(root)?, &name), commit, true)
    }

    /// Starts from a new worktree, because an earlier attempt may have died
    /// at any point in this one. A tree that `takes` starts with the `target/`
    /// that the last tree kept. It checks its files out after it takes that,
    /// so each is newer than whatever Cargo built there, and Cargo builds each
    /// of the workspace's crates again. Cargo trusts only a crate from a
    /// registry or git by what it is, and not by the time of its files.
    fn at(root: &Path, path: PathBuf, commit: &str, takes: bool) -> Result<Tree, Problem> {
        let held = hold(&path, true)?.expect("a blocking lock is always taken");
        Tree::clear(root, &path);
        let name = path.to_string_lossy();
        let add = [
            "worktree",
            "add",
            "-q",
            "--no-checkout",
            "--detach",
            &name,
            commit,
        ];
        let changing = changing_worktrees(root)?;
        base::git_text(root, &add)?;
        drop(changing);
        if takes && let Ok(kept) = kept_target(root) {
            // Nothing kept, or another tree took it first.
            let _ = fs::rename(kept, path.join("target"));
        }
        base::git_text(&path, &["reset", "-q", "--hard"])?;
        Ok(Tree {
            root: root.to_path_buf(),
            path,
            left: false,
            _held: held,
        })
    }

    /// Leaves the tree where it is when this drops. The next sweep removes
    /// it, once no live run holds it.
    fn leave(&mut self) {
        self.left = true;
    }

    /// Removes this repository's merge trees that no live run holds, which
    /// a killed run leaves. Nothing else would remove them until the same PR
    /// is proven again. The system's temp directory is swept too, for trees
    /// left there before `temp_outside` chose another place.
    fn sweep(root: &Path) -> Result<(), Problem> {
        for tree in Tree::left(root)? {
            if let Some(_held) = hold(&tree, false)? {
                Tree::clear(root, &tree);
                let _ = fs::remove_file(lock_of(&tree));
            }
        }
        Ok(())
    }

    /// Keeps the `target/` of each merge tree that no live run holds, which
    /// takes far less time than removing the tree.
    fn keep_left(root: &Path) -> Result<(), Problem> {
        let kept = kept_target(root)?;
        for tree in Tree::left(root)? {
            if let Some(_held) = hold(&tree, false)? {
                keep_target(&tree.join("target"), &kept, KEPT_TARGET_BYTES);
            }
        }
        Ok(())
    }

    /// This repository's merge trees, in either place, held or not.
    fn left(root: &Path) -> Result<Vec<PathBuf>, Problem> {
        let prefix = format!("xtask-merge-{}-", repository(root)?);
        let mut places = vec![bench::temp_outside(root)?];
        places.extend(fs::canonicalize(env::temp_dir()).ok());
        places.dedup();
        let mut trees = Vec::new();
        for place in places {
            let entries = fs::read_dir(&place)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", place.display())))?;
            trees.extend(entries.filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                let name = name.strip_suffix(".lock").unwrap_or(&name);
                name.starts_with(&prefix).then(|| place.join(name))
            }));
        }
        trees.sort();
        trees.dedup();
        Ok(trees)
    }

    /// Does what it can, and the next attempt clears the rest. `--force` twice
    /// is what removes a locked worktree, which a killed `git worktree add`
    /// leaves, and it removes one whose files are gone. First it keeps what
    /// Cargo built, for the next tree, and deletes the files, which takes
    /// seconds, before it changes the worktrees.
    fn clear(root: &Path, path: &Path) {
        if let Ok(kept) = kept_target(root) {
            keep_target(&path.join("target"), &kept, KEPT_TARGET_BYTES);
        }
        let _ = fs::remove_dir_all(path);
        let _changing = changing_worktrees(root);
        let name = path.to_string_lossy();
        let args = ["worktree", "remove", "--force", "--force", &name];
        let _ = base::git(root, &args);
        let _ = base::git(root, &["worktree", "prune"]);
    }
}

/// Holds the lock under which a run adds or removes this repository's
/// worktrees, and under which `remove` removes its own. Git makes
/// `.git/worktrees` for an add, and then the add's own directory in it. A
/// removal or a prune that leaves `.git/worktrees` empty removes it, and an
/// add whose directory it removed fails.
pub fn changing_worktrees(root: &Path) -> Result<fs::File, Problem> {
    let held = hold(&lock::directory(root)?.join("worktrees"), true)?;
    Ok(held.expect("a blocking lock is always taken"))
}

/// The most that a kept `target/` may hold. One proof's Cargo output, from
/// nothing, is about 6 GB. Cargo never deletes what it built before, so a
/// kept one grows with each proof, until it is over this and starts again.
const KEPT_TARGET_BYTES: u64 = 10_000_000_000;

/// Where a tree's `target/` waits for the next tree, beside the trees.
fn kept_target(root: &Path) -> Result<PathBuf, Problem> {
    let name = format!("xtask-target-{}", repository(root)?);
    Ok(bench::temp_outside(root)?.join(name))
}

/// Moves `target` to `kept`, unless it holds over `bound` bytes, or another
/// tree's is kept already. It keeps only Cargo's build directories, which
/// Cargo marks with its lock file, at most two levels down, as `debug/`,
/// `aarch64-apple-darwin/debug/`, and a target directory of a test's own
/// are. What a check or a test writes elsewhere in `target/` goes with the
/// tree. Cargo builds a crate again unless its fingerprint says it is fresh,
/// and it writes the fingerprint once the build is done, so what a killed
/// build left is built again.
fn keep_target(target: &Path, kept: &Path, bound: u64) {
    let Ok(entries) = fs::read_dir(target) else {
        return;
    };
    if kept.exists() {
        return;
    }
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = fs::remove_file(&path);
        } else if !builds_in(&path, 2) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    if bytes(target) <= bound {
        // Fails when another tree's is kept already.
        let _ = fs::rename(target, kept);
    }
}

/// Whether Cargo builds in `directory`, or in a directory up to `depth`
/// levels below it.
fn builds_in(directory: &Path, depth: usize) -> bool {
    if directory.join(".cargo-lock").is_file() {
        return true;
    }
    depth > 0
        && fs::read_dir(directory).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && builds_in(&entry.path(), depth - 1)
            })
        })
}

/// The bytes that the files under `path` hold, by their length.
fn bytes(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !metadata.is_dir() {
        return metadata.len();
    }
    fs::read_dir(path).map_or(0, |entries| {
        entries.flatten().map(|entry| bytes(&entry.path())).sum()
    })
}

/// How long a tree's path is, at least. A worker's worktree is longer than a
/// Unix socket path may be, so a check that needs a short path fails here
/// too. It stays under 256 bytes, where the kernel cuts a `#!` line.
const TREE_PATH: usize = 160;

/// `name` in `temp`, padded to `TREE_PATH` bytes.
fn long(temp: &Path, name: &str) -> PathBuf {
    let short = temp.join(name).as_os_str().len();
    let padding = "_".repeat(TREE_PATH.saturating_sub(short));
    temp.join(format!("{name}{padding}"))
}

/// Names the repository, whichever of its worktrees this is.
pub fn repository(root: &Path) -> Result<String, Problem> {
    let mut hasher = DefaultHasher::new();
    lock::directory(root)?.hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.left {
            return;
        }
        Tree::clear(&self.root, &self.path);
        let _ = fs::remove_file(lock_of(&self.path));
    }
}

fn lock_of(tree: &Path) -> PathBuf {
    let mut name = tree.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Locks the file beside a tree, a `Run`, or the worktrees, that says a run
/// holds it, or
/// says that one does when `wait` is false. Whoever removes the tree unlinks
/// the file while it holds the lock, so a lock on a file that is gone is taken
/// again.
fn hold(tree: &Path, wait: bool) -> Result<Option<fs::File>, Problem> {
    let path = lock_of(tree);
    let problem = |e: io::Error| Problem(format!("couldn't lock {}: {e}", path.display()));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(problem)?;
    }
    loop {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(problem)?;
        if wait {
            file.lock().map_err(problem)?;
        } else {
            match file.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(e)) => return Err(problem(e)),
            }
        }
        let held = file.metadata().map_err(problem)?;
        let current = fs::metadata(&path);
        if current.is_ok_and(|m| m.dev() == held.dev() && m.ino() == held.ino()) {
            return Ok(Some(file));
        }
    }
}

fn head(tree: &Path) -> Result<String, Problem> {
    Ok(base::git_text(tree, &["rev-parse", "HEAD"])?
        .trim()
        .to_string())
}

/// A record at the tip came from an earlier attempt. It describes a head that
/// is about to change, and the merge writes a new one.
fn drop_earlier_record(tree: &Path, issue: u64) -> Result<(), Problem> {
    if record_at(tree, "HEAD", issue)? {
        base::git_text(tree, &["reset", "-q", "--hard", "HEAD~1"])?;
    }
    Ok(())
}

/// Whether `commit` does nothing but write this issue's record.
fn record_at(root: &Path, commit: &str, issue: u64) -> Result<bool, Problem> {
    let args = ["diff-tree", "--no-commit-id", "--name-only", "-r", commit];
    let touched = base::git_text(root, &args)?;
    Ok(touched.trim() == ledger::path(issue as usize))
}

/// Whether the rebase worked. A failed one is left for the worktree's removal
/// to clean up, so the branch on GitHub never sees it. Where only the pin of
/// the compositor's layer conflicts, it takes `main`'s, which the merge
/// publishes again if it must, and skips a commit that only pinned the
/// branch's.
fn rebase(tree: &Path, main: &str) -> Result<bool, Problem> {
    let mut output = base::git(tree, &["rebase", "-q", main])?;
    while !output.status.success() && layer::take_mains_tables(tree)? {
        let unchanged = base::git(tree, &["diff", "--cached", "--quiet"])?;
        let step = if unchanged.status.success() {
            "--skip"
        } else {
            "--continue"
        };
        // It keeps the message of the commit it replays.
        output = process::Command::new("git")
            .args(["rebase", step])
            .current_dir(tree)
            .env("GIT_EDITOR", "true")
            .output()
            .map_err(|e| Problem(format!("couldn't run `git`: {e}")))?;
    }
    if !output.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(output.status.success())
}

/// Makes the rebased tree's pin of the compositor's layer hold the compositor
/// it builds, if it doesn't, as when `main` pinned another layer while the PR
/// waited. It publishes the layer from the rebased head, and pins it in a
/// commit above. The layer's build fetches that head from GitHub, so it is
/// pushed first, and the PR shows it from then on. The pin is pushed as soon
/// as it is made, so a merge that stops goes on from either. Gives the head
/// of the branch on GitHub, which `was` names until then.
fn pin_the_layer(
    tree: &Path,
    gh: &Gh,
    status: &Status,
    slot: &Hold,
    branch: &str,
    was: &str,
) -> Result<String, Problem> {
    let Some(sources) = wanted_layer(tree, slot)? else {
        return Ok(was.to_string());
    };
    let built = head(tree)?;
    push(tree, branch, was)?;
    status.on(&built);
    status.waits("the compositor's layer");
    layer::publish(gh, tree, &built, &sources)?;
    let pinned = head(tree)?;
    push(tree, branch, &built)?;
    status.on(&pinned);
    status.goes_on();
    Ok(pinned)
}

/// The `sources` that the check of the compositor's pin asks for, when the
/// tree pins a layer that doesn't hold the compositor it builds. The check
/// runs in a place, which the slot's holder gets ahead of every other run.
fn wanted_layer(tree: &Path, slot: &Hold) -> Result<Option<String>, Problem> {
    if !layer::pinned(tree) {
        return Ok(None);
    }
    report_place(true)?;
    let place = lock::place(tree, Some(slot))?.share()?;
    report_place(false)?;
    let sources = layer::wanted_sources(tree)?;
    drop(place);
    Ok(sources)
}

/// Pushes the tree's head to the PR's branch, unless the branch has moved
/// from `was`. A push that landed but failed all the same is up to date the
/// second time.
fn push(tree: &Path, branch: &str, was: &str) -> Result<(), Problem> {
    let lease = format!("--force-with-lease=refs/heads/{branch}:{was}");
    let target = format!("HEAD:refs/heads/{branch}");
    again(|| base::git_text(tree, &["push", "-q", &lease, "origin", &target]))?;
    Ok(())
}

/// What the check before the slot found.
enum Before {
    /// The proof would fail the PR, at these checks. Under `merge`, the PR
    /// can wait for the owner, for the reasons in `waiting`.
    Fails {
        failed: Vec<&'static str>,
        waiting: Vec<String>,
    },
    /// The branch conflicts with `main`, so its diff can't be read.
    Conflicts,
    /// The proof can go on. Under `prepare`, the PR can wait for the owner,
    /// for the reasons in `waiting`. `recorded` says whether the tip of its
    /// branch is a record.
    Goes {
        waiting: Vec<String>,
        recorded: bool,
    },
}

/// What the PR's diff and body decide, so that the merge needn't wait for the
/// slot: whether the proof would fail the PR before its gate, and whether it
/// waits for the owner. The xtask that starts a merge can be any, so `main`'s
/// checks again under the slot, and decides.
fn before_the_slot(
    root: &Path,
    fetched: &Early,
    pr: &PullRequest,
    issue: u64,
    actions: &[String],
    mode: Mode,
) -> Result<Before, Problem> {
    let Early {
        number,
        main,
        branch,
        ..
    } = fetched;
    let recorded = record_at(root, branch, issue)?;
    let Some(tree) = merged_tree(root, fetched, recorded)? else {
        return Ok(Before::Conflicts);
    };
    let waiting = waits::reasons(root, main, &tree, actions)?;
    let early = fails_early(root, main, &tree, &waiting, *number, &pr.body, mode)?;
    Ok(match early {
        Some(failed) => Before::Fails { failed, waiting },
        None => Before::Goes { waiting, recorded },
    })
}

/// The tree that merging the branch into `main` makes, without the record at
/// its tip, which is what the rebase under the slot makes unless they
/// conflict. `None` when they do, which is for that rebase to report, except
/// in the pin of the compositor's layer, which it can resolve. The tree has
/// the conflict in that file, which no check before the slot reads.
fn merged_tree(root: &Path, fetched: &Early, recorded: bool) -> Result<Option<String>, Problem> {
    let Early { main, branch, .. } = fetched;
    let head = if recorded {
        format!("{branch}~1")
    } else {
        branch.clone()
    };
    let args = ["merge-tree", "--write-tree", "--name-only", "--no-messages"];
    let merged = base::git(root, &[&args[..], &[main, &head]].concat())?;
    let text = String::from_utf8_lossy(&merged.stdout);
    let (tree, conflicted) = text.split_once('\n').unwrap_or_default();
    let merges = merged.status.success() || conflicted.trim_end() == layer::PIN;
    Ok(merges.then(|| tree.to_string()))
}

/// `main` and the branch, fetched before the slot into refs of this run's
/// own. So the fetch never holds a lock that the merge in the slot needs, and
/// it fetches no tags and starts no maintenance, which would take locks too.
/// It leaves the caller's `FETCH_HEAD` alone. A batch fetches a queued PR's
/// branch with it too, so that it moves no ref the PR's own run reads.
/// The refs go when this does.
struct Early<'a> {
    root: &'a Path,
    number: u64,
    refs: [String; 2],
    main: String,
    branch: String,
}

impl<'a> Early<'a> {
    /// `None` when it can't fetch, which the fetch under the slot reports.
    fn fetch(root: &'a Path, number: u64, branch: &str) -> Result<Option<Early<'a>>, Problem> {
        let name = format!("refs/xtask/early-{number}-{}", process::id());
        let mut early = Early {
            root,
            number,
            refs: [format!("{name}/main"), format!("{name}/branch")],
            main: String::new(),
            branch: String::new(),
        };
        let main = format!("+refs/heads/main:{}", early.refs[0]);
        let branch = format!("+refs/heads/{branch}:{}", early.refs[1]);
        let args = [
            "fetch",
            "-q",
            "--no-tags",
            "--no-auto-maintenance",
            "--no-write-fetch-head",
            // Without this, git also moves the refs that `remote.origin.fetch`
            // configures.
            "--refmap=",
            "origin",
            &main,
            &branch,
        ];
        if !base::git(root, &args)?.status.success() {
            return Ok(None);
        }
        early.main = resolve(root, &early.refs[0])?;
        early.branch = resolve(root, &early.refs[1])?;
        Ok(Some(early))
    }
}

impl Drop for Early<'_> {
    fn drop(&mut self) {
        for name in &self.refs {
            let _ = base::git(self.root, &["update-ref", "-d", name]);
        }
    }
}

/// Builds the xtask of the rebased tree, and proves the PR with it, in `place`
/// if `main`'s proof kept one. Its `prove` writes the record into the tree,
/// and its result into a file.
fn prove_with_its_own(
    tree: &Path,
    scoring: &Scoring,
    place: Option<Hold>,
    status: &Status,
) -> Result<Result<Proof, Vec<String>>, Problem> {
    // Each proof can take most of the timeout, so its own gets a new one once
    // it has a place. The PR's code can't renew the timeout, so the place it
    // tests in is taken here.
    // Its build waits for the activity lock too, which a bench can hold for
    // minutes.
    report_place(true)?;
    let place = match place {
        Some(place) => place,
        None => lock::place(tree, scoring.slot)?,
    };
    let building = place.share()?;
    report_place(false)?;
    let program = build_xtask(tree, &tree.join("target"), &building)?;
    let place = building.keep_place();
    let own = tree.join(OWN);
    let couldnt = |e: io::Error| Problem(format!("couldn't prepare {}: {e}", own.display()));
    if own.exists() {
        fs::remove_dir_all(&own).map_err(couldnt)?;
    }
    fs::create_dir_all(&own).map_err(couldnt)?;
    let (reports, report) =
        io::pipe().map_err(|e| Problem(format!("couldn't make a pipe: {e}")))?;
    let mut command = process::Command::new(program);
    // Its input reaches this xtask, not the supervisor, so that the PR's code
    // can't renew the timeout.
    command
        .args(["prove", &scoring.number.to_string(), scoring.mode.command()])
        .current_dir(tree)
        .env(PROVING_FOR, process::id().to_string())
        .stdin(report);
    place.pass_to(&mut command);
    if let Some(kept) = scoring.kept {
        let file = own.join("kept.toml");
        ledger::write_file(&file, kept)?;
        command.arg("--keep").arg(file);
    }
    let mut child = command
        .spawn()
        .map_err(|e| Problem(format!("couldn't run its own xtask: {e}")))?;
    drop(command);
    let ended = relay(&mut child, reports, tree, status)?;
    if !matches!(ended.code(), Some(0 | 1)) {
        return Err(Problem(format!("its own xtask stopped: {ended}")));
    }
    let result = own.join("result");
    let text = fs::read_to_string(&result)
        .map_err(|e| Problem(format!("couldn't read {}: {e}", result.display())))?;
    let mut failed = Vec::new();
    let mut accepted = Vec::new();
    for line in text.lines() {
        if let Some(item) = line.strip_prefix("accepted ") {
            accepted.push(item.to_string());
        } else if let Some(check) = line.strip_prefix("failed ") {
            failed.push(check.to_string());
        }
    }
    if !ended.success() {
        return Ok(Err(failed));
    }
    let record = ledger::read(tree, scoring.issue as usize)?;
    Ok(Ok(Proof {
        record,
        accepted,
        place: None,
    }))
}

/// Tells the supervisor and `status` that the bench of the PR's own xtask
/// waits for the activity lock, for as long as the PR's xtask says so and
/// this one sees for itself that the bench waits for work that shares it. The
/// PR's xtask can say nothing else to the supervisor. Returns once it exits.
/// On an error, it stops the PR's xtask, and the timeout runs again.
fn relay(
    child: &mut process::Child,
    reports: io::PipeReader,
    tree: &Path,
    status: &Status,
) -> Result<process::ExitStatus, Problem> {
    let mut stopped = false;
    let ended = listen(child, reports, tree, status, &mut stopped);
    if stopped {
        let told = tell_supervisor(GOING);
        if ended.is_ok() {
            told?;
            status.goes_on();
        }
    }
    if ended.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    ended
}

/// `relay` until the PR's xtask exits. `stopped` says whether the supervisor
/// last heard that the bench waits.
fn listen(
    child: &mut process::Child,
    reports: io::PipeReader,
    tree: &Path,
    status: &Status,
    stopped: &mut bool,
) -> Result<process::ExitStatus, Problem> {
    let directory = lock::directory(tree)?;
    let couldnt = |e: io::Error| Problem(format!("couldn't wait for its own xtask: {e}"));
    let (said, heard) = mpsc::channel();
    thread::spawn(move || {
        let mut reports = reports;
        let mut report = [0; 1];
        while reports.read(&mut report).is_ok_and(|read| read > 0) {
            if said.send(report[0]).is_err() {
                break;
            }
        }
    });
    let mut claimed = false;
    loop {
        let open = match heard.recv_timeout(Duration::from_secs(1)) {
            // Only the newest report counts.
            Ok(report) => {
                claimed = heard.try_iter().last().unwrap_or(report) == WAITING;
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout) => true,
            Err(mpsc::RecvTimeoutError::Disconnected) => false,
        };
        let waits = open && claimed && lock::bench_waits(&directory)?;
        if waits != *stopped {
            tell_supervisor(if waits { WAITING } else { GOING })?;
            if waits {
                status.waits("the activity lock");
            } else {
                status.goes_on();
            }
            *stopped = waits;
        }
        if !open {
            return child.wait().map_err(couldnt);
        }
        if let Some(status) = child.try_wait().map_err(couldnt)? {
            return Ok(status);
        }
    }
}

/// Tells the xtask of `main` that runs this `prove` when its bench starts to
/// wait for the activity lock, and when it stops, through this one's input.
/// A `prove` that another process runs, such as an older xtask of `main`,
/// says nothing.
fn tell_main(report: u8) -> Result<(), Problem> {
    let parent = std::os::unix::process::parent_id().to_string();
    if env::var(PROVING_FOR).ok() != Some(parent) {
        return Ok(());
    }
    let couldnt = |e: io::Error| Problem(format!("couldn't tell the xtask of `main`: {e}"));
    let fd = io::stdin().as_fd().try_clone_to_owned().map_err(couldnt)?;
    fs::File::from(fd).write_all(&[report]).map_err(couldnt)
}

/// `prove`, run in a PR's rebased tree by the xtask of `main`: proves the PR
/// with this xtask, as the merge sequence would, and writes the record into
/// the tree. Its result goes to `target/xtask-own/result`, a line per check
/// that failed or thing that merging accepts.
pub fn prove_here(pr: &str, mode: &str, keep: Option<&str>) -> Result<Verdict, Problem> {
    let number: u64 = pr
        .parse()
        .map_err(|_| Problem(format!("`prove` takes a PR number, but got `{pr}`")))?;
    let mode = match mode {
        "merge" => Mode::Merge,
        "prepare" => Mode::Prepare,
        "land" => Mode::Land,
        other => {
            return Err(Problem(format!(
                "`prove` takes `merge`, `prepare`, or `land`, but got `{other}`"
            )));
        }
    };
    let tree = workspace::root()?;
    let gh = Gh::new(&tree);
    let pr = gh.pull_request(number)?;
    let actions = waits::owner_actions(&gh, number, &pr.body)?.map_err(Problem)?;
    let [issue] = pr.closing_issues[..] else {
        return Err(Problem(format!(
            "PR {number} needs to close exactly one issue"
        )));
    };
    let kept = keep
        .map(|file| ledger::read_file(Path::new(file)))
        .transpose()?;
    let gated = head(&tree)?;
    let scoring = Scoring {
        number,
        issue,
        mode,
        thread: None,
        pr: &pr,
        actions: &actions,
        gated: &gated,
        kept: kept.as_ref(),
        slot: None,
    };
    let (lines, verdict) = match prove(&tree, slice::from_ref(&scoring), &|_| {}, &tell_main)? {
        Ok(mut proofs) => {
            let Proof {
                record, accepted, ..
            } = proofs.pop().expect("a stack of one PR has its proof");
            ledger::store(&tree, &record)?;
            let lines: Vec<String> = accepted.iter().map(|a| format!("accepted {a}\n")).collect();
            (lines, Verdict::Pass)
        }
        Err(failed) => {
            let lines: Vec<String> = failed.iter().map(|f| format!("failed {f}\n")).collect();
            (lines, Verdict::Fail)
        }
    };
    let result = tree.join(OWN).join("result");
    fs::create_dir_all(tree.join(OWN))
        .and_then(|()| fs::write(&result, lines.concat()))
        .map_err(|e| Problem(format!("couldn't write {}: {e}", result.display())))?;
    Ok(verdict)
}

/// A batch: a `merge` that holds the slot proves up to 3 queued merges with
/// its own PR, in one proof, and squashes each in queue order, as HARNESS.md's
/// merge sequence says. Whether a PR's level may join is for `accepts::joins`
/// to say. This takes only `merge`s, at most 3, and never one at a head where
/// a batch split.
mod batch {
    use super::{
        Early, SLOT_WAIT, Status, again, changed_during_proof, commit_record, costs,
        drop_earlier_record, fetch_main, green, head, post_gate, post_green, push, rebase, refuse,
        release, report_slot, resolve, score, squash, tell_supervisor, wanted_layer, write_score,
    };
    use crate::accepts::{self, Decision, Mode, Proof, Scoring, decide, prove};
    use crate::forge::{Gh, PullRequest};
    use crate::lock::{self, Hold, Waiter};
    use crate::{Problem, Verdict, base, bench, ledger};
    use std::fs;
    use std::path::{Path, PathBuf};

    /// How many queued merges a batch takes, so that it holds 4 PRs at most.
    pub const JOINING: usize = 3;
    /// Where a split notes the head of each PR it gave back, by PR, among the
    /// locks that every worktree shares.
    const SPLIT: &str = "merge-split";

    /// The `merge` in the slot, whose PR leads a batch. Its PR is rebased onto
    /// `main` at the head of `tree`.
    pub struct Leader<'a> {
        pub root: &'a Path,
        pub tree: &'a Path,
        pub gh: &'a Gh,
        pub status: &'a Status,
        pub slot: &'a Hold,
        /// The `main` that its PR was rebased onto.
        pub main: &'a str,
        /// The head that its PR shows on GitHub, which nothing has replaced.
        pub head: &'a str,
        pub scoring: &'a Scoring<'a>,
        /// The merges that may join it, in place of those that wait for the
        /// slot.
        pub queued: Option<&'a [Waiter]>,
    }

    /// A queued merge's PR, on its level of the batch.
    struct Joined {
        number: u64,
        issue: u64,
        thread: Option<String>,
        pr: PullRequest,
        actions: Vec<String>,
        /// The head that it showed on GitHub as it joined, which the batch's
        /// push leases.
        head: String,
        /// Its branch, rebased onto the level below it.
        gated: String,
    }

    impl Leader<'_> {
        /// Proves the leader's PR with each queued merge that joins it, in one
        /// proof, and merges each. `None` when the leader proves its PR alone,
        /// because it can't lead, no merge joined, or the batch split, and the
        /// tree's head is its PR's level again.
        pub fn run(&self) -> Result<Option<Verdict>, Problem> {
            let number = self.scoring.number;
            if split_at(self.root, number, self.head) {
                eprintln!("merge: PR {number} is proven alone, because a batch split at its head");
                return Ok(None);
            }
            let waiting;
            let queued = match self.queued {
                Some(queued) => queued,
                None => {
                    waiting = lock::waiters(self.root)?;
                    &waiting
                }
            };
            let merges: Vec<&Waiter> = queued
                .iter()
                .filter(|waiter| waiter.command == Mode::Merge.command())
                .take(JOINING)
                .collect();
            if merges.is_empty() {
                return Ok(None);
            }
            let alone = std::slice::from_ref(self.scoring);
            if accepts::joins(self.tree, alone)?.is_some() {
                return Ok(None);
            }
            let joined = self.gather(&merges)?;
            if joined.is_empty() {
                return Ok(None);
            }
            let levels: Vec<&Joined> = joined.iter().collect();
            let stack = self.stack(&levels);
            // The layer's check is one of the proof's, on the top.
            if wanted_layer(self.tree, self.slot)?.is_some() {
                let why =
                    "the compositor's layer needs a new build, which a PR's own run publishes";
                return self.split(&joined, None, why);
            }
            let shown = Shown::new(self.gh, number, &joined);
            self.status.proving("lint");
            let starting = |check: &str| self.status.proving(check);
            // An error can come of another PR's level too, so it splits the
            // batch as a failure does, and the leader's PR alone meets it again
            // if it is its own.
            let proofs = match prove(self.tree, &stack, &starting, &tell_supervisor) {
                Ok(Ok(proofs)) => proofs,
                Ok(Err(failed)) => {
                    let why = format!("its proof failed: {}", failed.join(", "));
                    return self.split(&joined, Some(shown), &why);
                }
                Err(Problem(error)) => {
                    let why = format!("its proof stopped: {error}");
                    return self.split(&joined, Some(shown), &why);
                }
            };
            if let Some(proof) = proofs.iter().find(|proof| !proof.accepted.is_empty()) {
                let why = format!(
                    "merging PR {} accepts what only the owner can",
                    proof.record.pr
                );
                return self.split(&joined, Some(shown), &why);
            }
            self.status.proven();
            self.merge(&stack, &joined, proofs, shown)
        }

        /// Those of `merges`, the first queued merges in queue order, that
        /// join the leader's PR, each rebased onto the level below it. Each
        /// one that doesn't join says why, and the tree's head is the top of
        /// those that do.
        fn gather(&self, merges: &[&Waiter]) -> Result<Vec<Joined>, Problem> {
            let leader = self.scoring.number;
            let mut joined: Vec<Joined> = Vec::new();
            for waiter in merges {
                let below = joined
                    .last()
                    .map_or(self.scoring.gated, |one| one.gated.as_str())
                    .to_string();
                match self.admit(&joined, &below, waiter) {
                    Ok(one) => joined.push(one),
                    Err(why) => {
                        reset(self.tree, &below)?;
                        let number = waiter.pr;
                        eprintln!(
                            "merge: PR {number} doesn't join PR {leader}'s batch, because {why}"
                        );
                    }
                }
            }
            Ok(joined)
        }

        /// The queued merge of `waiter`, rebased onto `below`, if it joins
        /// the PRs before it. The leader decides on it as its own run would,
        /// with its thread, and says why it doesn't join. Nothing about it
        /// stops the leader's merge.
        fn admit(&self, joined: &[Joined], below: &str, waiter: &Waiter) -> Result<Joined, String> {
            let number = waiter.pr;
            let leader = self.scoring.number;
            if number == leader || joined.iter().any(|one| one.number == number) {
                return Err("it is in the batch already".to_string());
            }
            let problem = |Problem(why)| why;
            let thread = waiter.thread.clone();
            let decided = decide(self.gh, number, Mode::Merge, thread.as_deref());
            let (pr, issue, actions) = match decided.map_err(problem)? {
                Decision::Ready { pr, issue, actions } => (pr, issue, actions),
                Decision::Refused(why) => return Err(why),
                Decision::Merged => return Err("it is merged already".to_string()),
            };
            // Into refs of this run's own, as before the slot, so that the
            // remote-tracking branch is its own run's to move.
            let fetched = Early::fetch(self.root, number, &pr.head_ref).map_err(problem)?;
            let shown = fetched
                .map(|fetched| fetched.branch.clone())
                .ok_or_else(|| "its branch can't be fetched".to_string())?;
            if split_at(self.root, number, &shown) {
                return Err("a batch split at its head".to_string());
            }
            let tree = self.tree;
            reset(tree, &shown).map_err(problem)?;
            drop_earlier_record(tree, issue).map_err(problem)?;
            if !rebase(tree, below).map_err(problem)? {
                return Err("it doesn't rebase onto the level below it".to_string());
            }
            let one = Joined {
                number,
                issue,
                thread,
                pr,
                actions,
                head: shown,
                gated: head(tree).map_err(problem)?,
            };
            let refused = {
                let mut levels: Vec<&Joined> = joined.iter().collect();
                levels.push(&one);
                accepts::joins(tree, &self.stack(&levels)).map_err(problem)?
            };
            match refused {
                Some(why) => Err(why),
                None => Ok(one),
            }
        }

        /// The leader's PR, and then `joined`, each on its level.
        fn stack<'s>(&'s self, joined: &[&'s Joined]) -> Vec<Scoring<'s>> {
            let mut stack = vec![Scoring { ..*self.scoring }];
            stack.extend(joined.iter().map(|one| Scoring {
                number: one.number,
                issue: one.issue,
                mode: Mode::Merge,
                thread: one.thread.as_deref(),
                pr: &one.pr,
                actions: &one.actions,
                gated: &one.gated,
                kept: None,
                slot: Some(self.slot),
            }));
            stack
        }

        /// Notes each other PR's head as proven alone, gives back what it
        /// showed, and puts the tree at the leader's level, which is proven
        /// next, with the whole timeout, as each proof gets it.
        fn split(
            &self,
            joined: &[Joined],
            shown: Option<Shown>,
            why: &str,
        ) -> Result<Option<Verdict>, Problem> {
            let leader = self.scoring.number;
            eprintln!(
                "merge: PR {leader}'s batch splits, because {why}, so each of its PRs is proven alone"
            );
            for one in joined {
                note_split(self.root, one.number, &one.head);
            }
            drop(shown);
            reset(self.tree, self.scoring.gated)?;
            report_slot()?;
            Ok(None)
        }

        /// Merges each PR of the proven batch in turn, in queue order. The
        /// leader's PR fails as it would alone. When another PR can't merge,
        /// the batch stops before it, and its own run proves it again.
        fn merge(
            &self,
            stack: &[Scoring],
            joined: &[Joined],
            proofs: Vec<Proof>,
            mut shown: Shown,
        ) -> Result<Option<Verdict>, Problem> {
            let leader = self.scoring.number;
            let (seconds, downloads) = costs(Mode::Merge.command(), self.status);
            let batch = ledger::Batch {
                top: stack.last().expect("a batch has a PR").gated.to_string(),
                prs: stack.iter().map(|level| level.number as usize).collect(),
            };
            let mut below = self.main.to_string();
            let mut records = Vec::new();
            for (at, proof) in proofs.into_iter().enumerate() {
                let Proof { mut record, .. } = proof;
                record.seconds = Some(seconds.clone());
                record.downloads = Some(downloads.clone());
                let number = stack[at].number;
                let step = Step {
                    at,
                    stack,
                    joined,
                    below: &below,
                    records: &records,
                    batch: &batch,
                };
                let why = match self.merge_one(step, record, &mut shown) {
                    Ok(Ok(_)) if at + 1 == stack.len() => break,
                    Ok(Ok(recorded)) => {
                        records.push(ledger::path(stack[at].issue as usize));
                        match self.squashed(&below, &recorded) {
                            Ok(Ok(main)) => {
                                below = main;
                                continue;
                            }
                            Ok(Err(why)) | Err(Problem(why)) => {
                                eprintln!(
                                    "merge: PR {leader}'s batch stops after PR {number}, because {why}"
                                );
                                break;
                            }
                        }
                    }
                    Ok(Err(why)) => why,
                    Err(problem) if at == 0 => return Err(problem),
                    Err(Problem(why)) => why,
                };
                if at == 0 {
                    self.status.failed(&why);
                    return refuse(&why).map(Some);
                }
                eprintln!("merge: PR {leader}'s batch stops before PR {number}, because {why}");
                break;
            }
            Ok(Some(Verdict::Pass))
        }

        /// Merges one PR of the proven batch: rebases its level onto the
        /// squash before it, commits its record, pushes it, writes its score,
        /// posts its green, and squashes it. Gives its head with the record,
        /// or says why it can't merge: it changed during the proof, or its
        /// level doesn't rebase onto that squash with nothing more than the
        /// records before it.
        fn merge_one(
            &self,
            step: Step,
            mut record: ledger::Record,
            shown: &mut Shown,
        ) -> Result<Result<String, String>, Problem> {
            let Step {
                at,
                stack,
                joined,
                below,
                records,
                batch,
            } = step;
            let scoring = &stack[at];
            if let Some(why) = again(|| changed_during_proof(self.gh, self.root, scoring, below))? {
                return Ok(Err(why));
            }
            // Its place among the others, unless it is the leader's PR, which
            // is first. The PR below it is then at `joiner` in `stack`.
            let joiner = at.checked_sub(1);
            let rebased = match joiner {
                None => {
                    reset(self.tree, scoring.gated)?;
                    scoring.gated.to_string()
                }
                Some(joiner) => {
                    let level = (stack[joiner].gated, scoring.gated);
                    match onto(self.tree, below, level, records)? {
                        Ok(rebased) => rebased,
                        Err(why) => return Ok(Err(why)),
                    }
                }
            };
            record.rebased(&rebased, below, batch.clone());
            let score = score(self.tree, below, &record)?;
            let recorded = commit_record(self.tree, &rebased, &record)?;
            let lease = joiner.map_or(self.head, |joiner| joined[joiner].head.as_str());
            push(self.tree, &scoring.pr.head_ref, lease)?;
            match joiner {
                None => self.status.on(&recorded),
                Some(joiner) => shown.moved(joiner, &recorded),
            }
            if at + 1 == stack.len() {
                // A squash takes this tree, and a bench whose base it is
                // takes the `ap`.
                bench::keep_candidate(self.tree, &batch.top, self.main, &recorded);
            }
            // The score comes first, as it does alone.
            if let Some(why) = write_score(self.gh, scoring.number, &scoring.pr.body, &score)? {
                return Ok(Err(why));
            }
            let said = green(&record);
            match joiner {
                None => self.status.passed(&said)?,
                Some(_) => {
                    post_green(self.gh, &recorded, &said)?;
                    // The next merge's `handoff` counts from its verdict.
                    self.status.decided();
                }
            }
            let number = scoring.number;
            squash(self.gh, Mode::Merge.command(), number, &recorded, self.slot)?;
            if let Some(joiner) = joiner {
                shown.merged(joiner);
            }
            merged(self.root, number);
            println!("merge: PR {number} merged at {recorded}");
            release(self.gh, Mode::Merge.command(), number, scoring.issue);
            Ok(Ok(recorded))
        }

        /// The squash that merged `recorded` onto `below`, which the next PR
        /// is rebased onto. Says why not, if `main` is anything else.
        fn squashed(&self, below: &str, recorded: &str) -> Result<Result<String, String>, Problem> {
            let main = fetch_main(self.root)?;
            let parent = resolve(self.root, &format!("{main}~1"))?;
            let tree_of = |commit: &str| bench::tree_of(self.root, commit);
            if parent != below || tree_of(&main)? != tree_of(recorded)? {
                return Ok(Err(format!(
                    "`main` is {main}, which isn't the squash of {recorded} onto {below}"
                )));
            }
            Ok(Ok(main))
        }
    }

    /// Where `merge_one` is: the PR at `at` of `stack`, whose others are
    /// `joined`, onto `below`, the squash before it or `main`, above the
    /// `records` of the PRs before it.
    #[derive(Clone, Copy)]
    struct Step<'s> {
        at: usize,
        stack: &'s [Scoring<'s>],
        joined: &'s [Joined],
        below: &'s str,
        records: &'s [String],
        batch: &'s ledger::Batch,
    }

    /// Rebases a PR's level, `(under, level)`, from the level below it onto
    /// `squash`, the squash that merged the PR below it. Gives the new head,
    /// or says why it can't: the rebase fails, or the new tree differs from
    /// the level by more than `records`, those of the PRs before it.
    fn onto(
        tree: &Path,
        squash: &str,
        (under, level): (&str, &str),
        records: &[String],
    ) -> Result<Result<String, String>, Problem> {
        reset(tree, level)?;
        let rebased = base::git(tree, &["rebase", "-q", "--onto", squash, under])?;
        if !rebased.status.success() {
            reset(tree, level)?;
            return Ok(Err(
                "it doesn't rebase onto the squash before it".to_string()
            ));
        }
        let rebased = head(tree)?;
        let listing = base::git_text(tree, &["diff", "--name-only", level, &rebased])?;
        let mut changed: Vec<&str> = listing.lines().collect();
        let mut expected: Vec<&str> = records.iter().map(String::as_str).collect();
        changed.sort_unstable();
        expected.sort_unstable();
        if changed != expected {
            return Ok(Err(format!(
                "rebased onto the squash before it, it differs from its level by more than the records before it: {}",
                changed.join(", ")
            )));
        }
        Ok(Ok(rebased))
    }

    /// Puts the tree at `commit`, and drops a rebase that stopped there.
    fn reset(tree: &Path, commit: &str) -> Result<(), Problem> {
        // It fails when no rebase stopped, which is no matter.
        let _ = base::git(tree, &["rebase", "--abort"]);
        base::git_text(tree, &["reset", "-q", "--hard", commit])?;
        Ok(())
    }

    /// The head that each other PR of a batch shows on GitHub while the batch
    /// proves it. Each gets `Waiting: the merge slot` back, unless the batch
    /// merged it, however the batch ends.
    struct Shown<'g> {
        gh: &'g Gh,
        heads: Vec<Option<String>>,
    }

    impl<'g> Shown<'g> {
        /// Posts on each that the leader's batch proves it.
        fn new(gh: &'g Gh, leader: u64, joined: &[Joined]) -> Shown<'g> {
            let said = format!("Proving: in PR {leader}'s batch");
            for one in joined {
                post_gate(gh, &one.head, "pending", &said);
            }
            let heads = joined.iter().map(|one| Some(one.head.clone())).collect();
            Shown { gh, heads }
        }

        /// The PR at `at` among the others shows `head` from now on.
        fn moved(&mut self, at: usize, head: &str) {
            self.heads[at] = Some(head.to_string());
        }

        /// The PR at `at` among the others merged.
        fn merged(&mut self, at: usize) {
            self.heads[at] = None;
        }
    }

    impl Drop for Shown<'_> {
        fn drop(&mut self) {
            for head in self.heads.iter().flatten() {
                post_gate(self.gh, head, "pending", SLOT_WAIT);
            }
        }
    }

    /// The note of the head at which a batch split PR `number`.
    fn noted(root: &Path, number: u64) -> Result<PathBuf, Problem> {
        Ok(lock::directory(root)?.join(SPLIT).join(number.to_string()))
    }

    /// Notes that a batch split at `head`, the head of PR `number`, so that the
    /// PR isn't batched again at that head. A note that can't be written costs
    /// at most another split.
    fn note_split(root: &Path, number: u64, head: &str) {
        let written = noted(root, number).and_then(|file| {
            let couldnt =
                |e: std::io::Error| Problem(format!("couldn't write {}: {e}", file.display()));
            if let Some(directory) = file.parent() {
                fs::create_dir_all(directory).map_err(couldnt)?;
            }
            fs::write(&file, head).map_err(couldnt)
        });
        if let Err(Problem(message)) = written {
            eprintln!("merge: PR {number} can join a batch at its head again, because {message}");
        }
    }

    /// Whether a batch split PR `number` at `head`.
    fn split_at(root: &Path, number: u64, head: &str) -> bool {
        let note = noted(root, number)
            .ok()
            .and_then(|file| fs::read_to_string(file).ok());
        note.is_some_and(|note| note == head)
    }

    /// Forgets the split of PR `number`, which has merged.
    pub fn merged(root: &Path, number: u64) {
        if let Ok(file) = noted(root, number) {
            let _ = fs::remove_file(file);
        }
    }
}

/// The compositor's OS layer, which `guest/os/pin.toml` pins. A merge whose
/// rebased tree pins a layer that doesn't hold the compositor it builds
/// publishes the layer again, as HARNESS.md's merge sequence says.
mod layer {
    use crate::forge::Gh;
    use crate::json::{self, Json};
    use crate::{Problem, base, gate, workspace};
    use std::fs;
    use std::io::{self, Write};
    use std::path::Path;
    use std::process::Stdio;
    use std::thread;
    use std::time::Duration;

    /// The file that pins the OS layers.
    pub const PIN: &str = "guest/os/pin.toml";
    /// The headers of the compositor's tables in it, which are next to each
    /// other: the layer for an x86_64 guest, and the one for an arm64 guest, if
    /// it pins that.
    const TABLES: [&str; 2] = ["[compositor]", "[compositor_arm64]"];
    /// The check that the pinned layer holds the compositor built here, as its
    /// package, its test program, and its name. The gate runs it first, by the
    /// same names, and the tests of `gate.rs` check that the tree has it.
    const CHECK: [&str; 3] = [
        "erofs",
        "round_trip",
        "the_pinned_compositor_layer_holds_the_compositor_built_here",
    ];
    /// How long a merge waits between two looks at the layer's build.
    const LOOK_AGAIN: Duration = Duration::from_secs(15);
    /// The scripts that build the OS layers, which the repository that
    /// publishes them holds in `os/`.
    const SCRIPTS: &str = "guest/os";
    /// Where a merge clones the repository that publishes the layer, in its tree.
    const CLONE: &str = "target/xtask-guest";

    /// What comes before the compositor's tables in a pin, the tables, and what
    /// comes after them. They run from the first one's header to the next
    /// table that isn't the compositor's.
    fn split(text: &str) -> Option<(&str, &str, &str)> {
        let ours = |at: usize| {
            let header = text[at..].lines().next();
            TABLES.iter().any(|table| header == Some(table))
        };
        let start = headers(text).find(|&at| ours(at))?;
        let end = headers(text)
            .find(|&at| at > start && !ours(at))
            .unwrap_or(text.len());
        Some((&text[..start], &text[start..end], &text[end..]))
    }

    /// Where each table of a pin starts, at its header.
    fn headers(text: &str) -> impl Iterator<Item = usize> {
        let after = text.match_indices('\n').map(|(at, _)| at + 1);
        std::iter::once(0)
            .chain(after)
            .filter(|&at| text[at..].starts_with('['))
    }

    /// Each of `tables`, which start with a header.
    fn each(tables: &str) -> Vec<&str> {
        let starts: Vec<usize> = headers(tables).collect();
        let ends = starts.iter().skip(1).copied().chain([tables.len()]);
        (starts.iter().zip(ends))
            .map(|(&start, end)| &tables[start..end])
            .collect()
    }

    /// The pin that merging `theirs` into `ours`, from `base`, gives when they
    /// differ outside the compositor's tables on one side at most. It has the
    /// tables of `ours`, and after them any that only `theirs` adds. A table
    /// that `theirs` removes is for a person to merge.
    fn with_our_tables(base: &str, ours: &str, theirs: &str) -> Option<String> {
        let [base, ours, theirs] = [base, ours, theirs].map(split);
        let [
            (before, based, after),
            (ours_before, tables, ours_after),
            (their_before, theirs, their_after),
        ] = [base?, ours?, theirs?];
        let (before, after) = if (their_before, their_after) == (before, after) {
            (ours_before, ours_after)
        } else if (ours_before, ours_after) == (before, after) {
            (their_before, their_after)
        } else {
            return None;
        };
        let has = |tables: &str, table: &str| {
            (each(tables).iter()).any(|held| held.lines().next() == table.lines().next())
        };
        if each(based).iter().any(|table| !has(theirs, table)) {
            return None;
        }
        let mut tables = tables.to_string();
        for table in each(theirs) {
            if !has(based, table) && !has(&tables, table) {
                if !tables.ends_with("\n\n") {
                    tables.push('\n');
                }
                tables += table;
            }
        }
        Some(format!("{before}{tables}{after}"))
    }

    /// Resolves a rebase that stopped on a conflict when nothing but the
    /// compositor's tables in the pin conflicts. It takes the tables that the
    /// rebase builds on, which are `main`'s, with any that only the commit it
    /// replays adds, and stages the pin. Says whether it did.
    pub fn take_mains_tables(tree: &Path) -> Result<bool, Problem> {
        let unmerged = base::git_text(tree, &["diff", "--name-only", "--diff-filter=U"])?;
        if unmerged.trim() != PIN {
            return Ok(false);
        }
        // In a rebase, the side it builds on is ours, and the commit it replays
        // is theirs.
        let stage = |number: u8| -> Result<Option<String>, Problem> {
            let output = base::git(tree, &["show", &format!(":{number}:{PIN}")])?;
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            Ok(output.status.success().then_some(text))
        };
        let (Some(base), Some(ours), Some(theirs)) = (stage(1)?, stage(2)?, stage(3)?) else {
            return Ok(false);
        };
        let Some(merged) = with_our_tables(&base, &ours, &theirs) else {
            return Ok(false);
        };
        fs::write(tree.join(PIN), merged)
            .map_err(|e| Problem(format!("couldn't write {PIN}: {e}")))?;
        base::git_text(tree, &["add", "--", PIN])?;
        Ok(true)
    }

    /// Whether the tree pins a compositor's layer with what it is built from,
    /// which the check of the pin compares.
    pub fn pinned(tree: &Path) -> bool {
        let text = fs::read_to_string(tree.join(PIN)).unwrap_or_default();
        split(&text).is_some_and(|(_, tables, _)| value(tables, "sources").is_some())
    }

    /// The `sources` that the check of the compositor's pin asks for, when the
    /// pinned layer doesn't hold the compositor that `tree` builds. The check
    /// runs as the gate runs it, so the gate needn't build it again.
    pub fn wanted_sources(tree: &Path) -> Result<Option<String>, Problem> {
        let [package, program, test] = CHECK;
        let args = ["test", "--package", package, "--locked", "--test", program];
        let output = gate::cargo(tree, &args)?
            .args(["--", "--exact", test])
            .stderr(Stdio::inherit())
            .output()
            .map_err(workspace::no_cargo)?;
        if output.status.success() {
            return Ok(None);
        }
        let _ = io::stderr().write_all(&output.stdout);
        Ok(sources_in(&String::from_utf8_lossy(&output.stdout)))
    }

    /// The `sources` that a failed check names, as `sources = "<digest>"`.
    fn sources_in(said: &str) -> Option<String> {
        let (_, rest) = said.split_once("sources = \"")?;
        let (sources, _) = rest.split_once('"')?;
        let digest = !sources.is_empty() && sources.bytes().all(|byte| byte.is_ascii_hexdigit());
        digest.then(|| sources.to_string())
    }

    /// The value of `key` in a table, as `key = "value"`.
    fn value<'a>(table: &'a str, key: &str) -> Option<&'a str> {
        table.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix(" = \"")?;
            value.strip_suffix('"')
        })
    }

    /// The table with each of `values` in place of what it held.
    fn with_values(table: &str, values: &[(&str, &str)]) -> String {
        let line = |line: &str| {
            let held = |key: &str| value(line, key).is_some();
            match values.iter().find(|(key, _)| held(key)) {
                Some((key, value)) => {
                    let end = if line.ends_with('\n') { "\n" } else { "" };
                    format!("{key} = \"{value}\"{end}")
                }
                None => line.to_string(),
            }
        };
        table.split_inclusive('\n').map(line).collect()
    }

    /// A release that a table of the pin names, by its URL.
    struct Release<'a> {
        /// The repository that holds it, as `<owner>/<name>`.
        repository: String,
        /// Its tag, without the version at the end.
        prefix: &'a str,
        version: &'a str,
        file: &'a str,
    }

    impl<'a> Release<'a> {
        /// The one that `table` names, as
        /// `https://github.com/<owner>/<name>/releases/download/<tag>/<file>`.
        fn of(table: &'a str) -> Option<Self> {
            let version = value(table, "version")?;
            let path = value(table, "url")?.strip_prefix("https://github.com/")?;
            let parts: Vec<&str> = path.split('/').collect();
            let [owner, name, "releases", "download", tag, file] = parts[..] else {
                return None;
            };
            Some(Release {
                repository: format!("{owner}/{name}"),
                prefix: tag.strip_suffix(version)?,
                version,
                file,
            })
        }
    }

    /// Publishes the compositor's layer from `commit`, which GitHub has, for
    /// each architecture that the tree pins it for, in the repository whose
    /// releases the pin names. Pins them in the tree at one version, with
    /// `sources`, in a commit of its own.
    pub fn publish(gh: &Gh, tree: &Path, commit: &str, sources: &str) -> Result<(), Problem> {
        let path = tree.join(PIN);
        let text =
            fs::read_to_string(&path).map_err(|e| Problem(format!("couldn't read {PIN}: {e}")))?;
        let unpinned = || Problem(format!("{PIN} pins no compositor's layer from a release"));
        let (before, tables, after) = split(&text).ok_or_else(unpinned)?;
        let tables = each(tables);
        let releases: Option<Vec<Release>> = tables.iter().map(|t| Release::of(t)).collect();
        let releases = releases.ok_or_else(unpinned)?;
        let version = build(tree, &releases, commit)?;
        let mut pinned = String::new();
        for (table, release) in tables.iter().zip(&releases) {
            let Release {
                repository,
                prefix,
                file,
                ..
            } = release;
            let tag = format!("{prefix}{version}");
            let sha256 = built(gh, repository, &tag, file)?;
            let url = format!("https://github.com/{repository}/releases/download/{tag}/{file}");
            pinned += &with_values(
                table,
                &[
                    ("version", &version),
                    ("url", &url),
                    ("sha256", &sha256),
                    ("sources", sources),
                ],
            );
        }
        fs::write(&path, format!("{before}{pinned}{after}"))
            .map_err(|e| Problem(format!("couldn't write {PIN}: {e}")))?;
        base::git_text(tree, &["add", "--", PIN])?;
        let message = format!("Pin the compositor's layer built from {}", &commit[..7]);
        base::git_text(tree, &["commit", "-q", "-m", &message])?;
        Ok(())
    }

    /// Has the repository of `releases`, which is the same for each, build each
    /// one's layer from `commit`, which `tree` holds, and gives their version.
    /// On its `main`, `os/source.txt` names the commit, next to the tree's
    /// scripts, and a tag for each release, which starts its build, marks
    /// that. The version ends in a number after its last `.`: the
    /// one after the newest of any of them, or the newest that an earlier merge
    /// pushed for all of them before it stopped.
    fn build(tree: &Path, releases: &[Release], commit: &str) -> Result<String, Problem> {
        let Release {
            repository,
            version,
            ..
        } = &releases[0];
        let remote = &format!("https://github.com/{repository}.git");
        let (stem, _) = version
            .rsplit_once('.')
            .ok_or_else(|| Problem(format!("the version {version} ends in no number")))?;
        let clone = tree.join(CLONE);
        if clone.exists() {
            fs::remove_dir_all(&clone)
                .map_err(|e| Problem(format!("couldn't remove {}: {e}", clone.display())))?;
        }
        let path = clone.display().to_string();
        base::git_text(tree, &["clone", "-q", "--depth", "1", remote, &path])?;
        let source = clone.join("os/source.txt");
        let read = fs::read_to_string(&source)
            .map_err(|e| Problem(format!("couldn't read os/source.txt in {remote}: {e}")))?;
        if !read.lines().any(|line| line.starts_with("commit = ")) {
            return Err(Problem(format!(
                "os/source.txt in {remote} names no commit to build from"
            )));
        }
        let named = format!("commit = {commit}");
        let line = |line: &str| match line.strip_prefix("commit = ") {
            Some(_) => format!("{named}\n"),
            None => format!("{line}\n"),
        };
        let written: String = read.lines().map(line).collect();
        fs::write(&source, written)
            .map_err(|e| Problem(format!("couldn't write os/source.txt: {e}")))?;
        copy_scripts(&tree.join(SCRIPTS), &clone.join("os"))
            .map_err(|e| Problem(format!("couldn't copy the scripts in {SCRIPTS}: {e}")))?;
        base::git_text(&clone, &["add", "--", "os"])?;
        if !base::git_text(&clone, &["status", "--porcelain"])?.is_empty() {
            let message = format!(
                "Build the compositor's OS layer from Agent+ at {}",
                &commit[..7]
            );
            base::git_text(&clone, &["commit", "-q", "-m", &message])?;
        }
        let head = base::git_text(&clone, &["rev-parse", "HEAD"])?;
        let head = head.trim();
        let listed = base::git_text(&clone, &["ls-remote", "--tags", "--refs", "origin"])?;
        // Each release's tags, by number, and whether each marks the head.
        let tags: Vec<(u64, &str, bool)> = listed
            .lines()
            .filter_map(|line| line.split_once("\trefs/tags/"))
            .flat_map(|(marked, name)| {
                releases.iter().filter_map(move |release| {
                    let version = name.strip_prefix(release.prefix)?;
                    let number = version.strip_prefix(stem)?.strip_prefix('.')?;
                    Some((number.parse().ok()?, release.prefix, marked == head))
                })
            })
            .collect();
        let numbers = || tags.iter().map(|(number, _, _)| *number);
        // Of the versions with every tag at the head, the newest started the
        // newest builds.
        let started = |number: &u64| {
            (releases.iter()).all(|release| tags.contains(&(*number, release.prefix, true)))
        };
        if let Some(number) = numbers().filter(started).max() {
            let _ = fs::remove_dir_all(&clone);
            return Ok(format!("{stem}.{number}"));
        }
        let version = format!("{stem}.{}", numbers().max().unwrap_or(0) + 1);
        let mut pushed: Vec<String> = ["push", "-q", "--atomic", "origin", "HEAD:refs/heads/main"]
            .map(String::from)
            .into();
        for release in releases {
            let tag = format!("{}{version}", release.prefix);
            base::git_text(&clone, &["tag", "--no-sign", &tag])?;
            pushed.push(format!("refs/tags/{tag}"));
        }
        let pushed: Vec<&str> = pushed.iter().map(String::as_str).collect();
        base::git_text(&clone, &pushed)?;
        let _ = fs::remove_dir_all(&clone);
        Ok(version)
    }

    /// Copies each script in `from` to `to`, with its mode.
    fn copy_scripts(from: &Path, to: &Path) -> io::Result<()> {
        for entry in fs::read_dir(from)? {
            let path = entry?.path();
            if path.extension().is_some_and(|extension| extension == "sh")
                && let Some(name) = path.file_name()
            {
                fs::copy(&path, to.join(name))?;
            }
        }
        Ok(())
    }

    /// The SHA-256 of `file` in the release that `tag` starts in `repository`,
    /// once its build has passed. A look that GitHub fails is tried again, and
    /// the merge's timeout ends a build that takes too long.
    fn built(gh: &Gh, repository: &str, tag: &str, file: &str) -> Result<String, Problem> {
        let read = |args: &str| {
            let text = gh.api(&[args])?;
            json::parse(&text).map_err(|e| Problem(format!("couldn't read `gh api {args}`: {e}")))
        };
        let runs = format!("repos/{repository}/actions/runs?branch={tag}&event=push");
        loop {
            let listed = read(&runs).unwrap_or_else(|Problem(message)| {
                eprintln!("merge: {message}");
                Json::Null
            });
            let run =
                (listed.get("workflow_runs").and_then(Json::as_arr)).and_then(<[Json]>::first);
            let field = |name: &str| run.and_then(|run| run.get(name)).and_then(Json::as_str);
            if field("status") == Some("completed") {
                if field("conclusion") != Some("success") {
                    return Err(Problem(format!(
                        "the build of the compositor's layer {tag} failed. Rerun it, and run this command again: {}",
                        field("html_url").unwrap_or(&runs)
                    )));
                }
                break;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "nothing tells when GitHub's build of the layer ends, so the merge looks again"
            )]
            thread::sleep(LOOK_AGAIN);
        }
        let release = read(&format!("repos/{repository}/releases/tags/{tag}"))?;
        let assets = release.get("assets").and_then(Json::as_arr).unwrap_or(&[]);
        let named = |asset: &&Json| asset.get("name").and_then(Json::as_str) == Some(file);
        let digest = assets
            .iter()
            .find(named)
            .and_then(|asset| asset.get("digest"));
        let digest = digest
            .and_then(Json::as_str)
            .and_then(|d| d.strip_prefix("sha256:"));
        digest.map(str::to_string).ok_or_else(|| {
            Problem(format!(
                "the release {tag} in {repository} has no {file} with a SHA-256"
            ))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const PIN_TEXT: &str = "version = \"1\"\n\n[desktop]\nversion = \"2\"\n\n[compositor]\nversion = \"13-ap.3\"\n# a comment\nsources = \"aa\"\n\n[later]\nversion = \"4\"\n";
        const ARM64: &str = "[compositor_arm64]\nversion = \"13-ap.3\"\nsources = \"aa\"\n\n";

        /// `PIN_TEXT` with the arm64 layer's table too.
        fn both() -> String {
            PIN_TEXT.replace("[later]", &format!("{ARM64}[later]"))
        }

        #[test]
        fn the_compositors_tables_run_from_the_first_ones_header_to_the_next_table() {
            let (before, table, after) = split(PIN_TEXT).unwrap();
            assert_eq!(before, "version = \"1\"\n\n[desktop]\nversion = \"2\"\n\n");
            assert_eq!(
                table,
                "[compositor]\nversion = \"13-ap.3\"\n# a comment\nsources = \"aa\"\n\n"
            );
            assert_eq!(after, "[later]\nversion = \"4\"\n");
            assert_eq!(
                split("[compositor]\nversion = \"1\"\n").unwrap().1,
                "[compositor]\nversion = \"1\"\n"
            );
            assert_eq!(split("[desktop]\nversion = \"1\"\n"), None);

            let pin = both();
            let (again, tables, rest) = split(&pin).unwrap();
            assert_eq!((again, rest), (before, after));
            assert_eq!(each(tables), [table, ARM64]);
        }

        #[test]
        fn a_conflict_only_in_the_compositors_tables_takes_ours() {
            let ours = PIN_TEXT.replace("13-ap.3", "13-ap.5");
            let theirs = PIN_TEXT.replace("13-ap.3", "13-ap.4");
            assert_eq!(
                with_our_tables(PIN_TEXT, &ours, &theirs),
                Some(ours.clone())
            );
            let (both_ours, both_theirs) = (
                both().replace("13-ap.3", "13-ap.5"),
                both().replace("13-ap.3", "13-ap.4"),
            );
            assert_eq!(
                with_our_tables(&both(), &both_ours, &both_theirs),
                Some(both_ours.clone())
            );
            // The table that only one side adds stays.
            let added = PIN_TEXT
                .replace("13-ap.3", "13-ap.5")
                .replace("[later]", &format!("{ARM64}[later]"));
            assert_eq!(with_our_tables(PIN_TEXT, &ours, &both()), Some(added));
            // So it does at the end of a pin, a blank line below the others.
            let ends = |pin: &str| pin.split_once("\n[later]").unwrap().0.to_string();
            let added = format!("{}\n{}", ends(&ours), ARM64.trim_end());
            let theirs_at_end = ends(&both());
            assert_eq!(
                with_our_tables(&ends(PIN_TEXT), &ends(&ours), &theirs_at_end),
                Some(format!("{added}\n"))
            );
            // One that a side removes doesn't come back.
            assert_eq!(with_our_tables(&both(), &both_ours, PIN_TEXT), None);
            // A change outside the table on one side stays.
            let theirs = theirs.replace("version = \"2\"", "version = \"3\"");
            let merged = PIN_TEXT
                .replace("13-ap.3", "13-ap.5")
                .replace("version = \"2\"", "version = \"3\"");
            assert_eq!(with_our_tables(PIN_TEXT, &ours, &theirs), Some(merged));
            // Changes outside it on both sides are for a person to merge.
            let ours = ours.replace("version = \"4\"", "version = \"5\"");
            assert_eq!(with_our_tables(PIN_TEXT, &ours, &theirs), None);
        }

        #[test]
        fn the_sources_come_from_what_the_check_says() {
            let said = "---- the_pinned stdout ----\nthread panicked at x.rs:1:5:\nthe compositor differs. Pin it in guest/os/pin.toml, with `sources = \"0a9f\"`\n";
            assert_eq!(sources_in(said).as_deref(), Some("0a9f"));
            assert_eq!(sources_in("the compositor's pin has a sources"), None);
            assert_eq!(sources_in("sources = \"\""), None);
            assert_eq!(sources_in("sources = \"not hex\""), None);
        }

        /// The check says what `sources_in` reads, so the merge can pin it.
        #[test]
        fn the_check_of_the_pin_names_the_sources_it_wants() {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
            let [package, program, test] = CHECK;
            let path = root.join(format!("crates/{package}/tests/{program}.rs"));
            let text = fs::read_to_string(&path).unwrap();
            let named = format!("fn {test}()");
            let (_, check) = text.split_once(&named).expect("the check is there");
            let check = check.split("\nfn ").next().unwrap();
            assert!(
                check.contains(r#"`sources = \"{here}\"`"#),
                "{}",
                path.display()
            );
        }

        #[test]
        fn a_new_pin_keeps_what_it_doesnt_replace() {
            let table =
                "[compositor]\nversion = \"1\"\n# about it\nversions = \"x\"\nsources = \"aa\"";
            let values = [("version", "2"), ("sources", "bb")];
            assert_eq!(
                with_values(table, &values),
                "[compositor]\nversion = \"2\"\n# about it\nversions = \"x\"\nsources = \"bb\""
            );
            assert_eq!(value(table, "sources"), Some("aa"));
            assert_eq!(value(table, "url"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Clock, Early, GOING, LOCK_WAITS, SLOT, TIMEOUT_SECONDS, TREE_PATH, TimeoutEvent, WAITING,
        fetch, fetch_main, keep_target, left_after, long, run_timeout, spent_on, with_score,
    };
    use crate::base::{MAIN, git_text};
    use crate::lock::Wait;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[test]
    fn the_score_replaces_its_section_up_to_a_line_that_a_program_reads() {
        for (body, scored) in [
            (
                "## Change\nC.\n\n## Score\nold\nmore\n\nHill: none, x.\nafter\n\n## Decisions\nD.\n",
                "## Change\nC.\n\n## Score\nS\n\nHill: none, x.\nafter\n\n## Decisions\nD.\n",
            ),
            (
                "## Score\nHill: none, x.\n",
                "## Score\nS\n\nHill: none, x.\n",
            ),
            (
                "## Score\n\nold\nBudget reason: x.\nOwner action: #1\n",
                "## Score\nS\n\nBudget reason: x.\nOwner action: #1\n",
            ),
            ("## Score\nold\nFixes: #7.\n", "## Score\nS\n\nFixes: #7.\n"),
            (
                "## Score\nold\nCloses https://github.com/o/r/issues/7\n",
                "## Score\nS\n\nCloses https://github.com/o/r/issues/7\n",
            ),
            (
                "## Score\nold, which also (fixes o/r#12)\n",
                "## Score\nS\n\nold, which also (fixes o/r#12)\n",
            ),
            ("## Score\nold\n<details>\n", "## Score\nS\n\n<details>\n"),
            (
                "## Score\nold\n### Old\nFixes the hang.\n#12 is old.\n## Review\n",
                "## Score\nS\n\n## Review\n",
            ),
            ("P.\n\n## Score\nold\n\n", "P.\n\n## Score\nS\n"),
        ] {
            assert_eq!(with_score(body, "S"), scored, "{body:?}");
            assert_eq!(with_score(scored, "S"), scored, "{scored:?}");
        }
    }

    #[test]
    fn a_body_without_a_score_gets_one_after_its_change_or_at_its_end() {
        for (body, scored) in [
            (
                "## Change\r\nC.\r\n\r\n## Decisions\r\nD.\r\n",
                "## Change\r\nC.\r\n\r\n## Score\nS\n\n## Decisions\r\nD.\r\n",
            ),
            (
                "## Change\nC.\nCloses #7.\n",
                "## Change\nC.\n\n## Score\nS\n\nCloses #7.\n",
            ),
            (
                "## Change\nFixes the hang.\n### Why\n#1990 shows it.\n# Decisions\n",
                "## Change\nFixes the hang.\n### Why\n#1990 shows it.\n\n## Score\nS\n\n# Decisions\n",
            ),
            ("## Change\nC.", "## Change\nC.\n\n## Score\nS\n"),
            ("Closes #7.", "Closes #7.\n\n## Score\nS\n"),
            ("", "## Score\nS\n"),
        ] {
            assert_eq!(with_score(body, "S"), scored, "{body:?}");
            assert_eq!(with_score(scored, "S"), scored, "{scored:?}");
        }
    }

    #[test]
    fn a_fenced_line_neither_ends_a_section_nor_starts_one() {
        for (body, scored) in [
            (
                "## Change\nRun:\n\n```sh\n# build\nap build\n```\n\n## Decisions\nD.\n",
                "## Change\nRun:\n\n```sh\n# build\nap build\n```\n\n## Score\nS\n\n## Decisions\nD.\n",
            ),
            (
                "## Change\nC.\n\n<details>\n\n```\n## Score\nold\n```\n\n</details>\n",
                "## Change\nC.\n\n## Score\nS\n\n<details>\n\n```\n## Score\nold\n```\n\n</details>\n",
            ),
            (
                "## Score\nold\n~~~\nHill: none, x.\n~~~\n\nCloses #7.\n",
                "## Score\nS\n\nCloses #7.\n",
            ),
            // Nothing closes the last fence in these, so its lines count.
            (
                "## Change\n```\n# build\n```\n\n## Decisions\n```\nD.\n",
                "## Change\n```\n# build\n```\n\n## Score\nS\n\n## Decisions\n```\nD.\n",
            ),
            (
                "## Change\n```\nC.\n\n## Score\nold\n\n## Decisions\nD.\n",
                "## Change\n```\nC.\n\n## Score\nS\n\n## Decisions\nD.\n",
            ),
            (
                "## Change\n```ap``` runs.\nCloses #7.\n",
                "## Change\n```ap``` runs.\n\n## Score\nS\n\nCloses #7.\n",
            ),
        ] {
            assert_eq!(with_score(body, "S"), scored, "{body:?}");
            assert_eq!(with_score(scored, "S"), scored, "{scored:?}");
        }
    }

    #[test]
    fn the_clock_lists_each_wait_then_each_phase_in_the_order_it_began() {
        let mut clock = Clock::default();
        for (name, seconds) in [
            ("tests", 3.0),
            ("place", 1.0),
            ("lint", 2.0),
            ("tests", 4.0),
        ] {
            clock.add(name, seconds);
        }
        assert_eq!(
            clock.spent,
            [
                ("slot", 0.0),
                ("place", 1.0),
                ("activity_lock", 0.0),
                ("tests", 7.0),
                ("lint", 2.0),
            ]
        );
        clock.switch(Some("journey"));
        clock.switch(None);
        assert_eq!(clock.spent.last().map(|(name, _)| *name), Some("journey"));
    }

    #[test]
    fn the_clock_tracks_lock_waits_and_resumes_the_active_phase() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut clock = Clock::new(&LOCK_WAITS);
        assert_eq!(clock.seconds_at("place", start), 0.0);
        assert_eq!(clock.seconds_at("activity_lock", start), 0.0);

        clock.on_wait_at(Some(Wait::Target), ms(125));
        clock.on_wait_at(Some(Wait::Place), ms(250));
        clock.on_wait_at(None, ms(500));
        clock.on_wait_at(Some(Wait::Activity), ms(625));
        assert_eq!(clock.seconds_at("place", ms(875)), 0.375);
        assert_eq!(clock.seconds_at("activity_lock", ms(875)), 0.25);
        clock.on_wait_at(None, ms(1000));
        assert_eq!(clock.seconds_at("place", ms(1125)), 0.375);
        assert_eq!(clock.seconds_at("activity_lock", ms(1125)), 0.375);

        clock.phase_at(Some("journey"), ms(1125));
        clock.on_wait_at(Some(Wait::Activity), ms(1375));
        clock.on_wait_at(None, ms(1875));
        clock.phase_at(None, ms(2000));
        assert_eq!(
            clock.finish(),
            vec![
                ("place".to_string(), 0.375),
                ("activity_lock".to_string(), 0.875),
                ("journey".to_string(), 0.375),
            ]
        );
    }

    #[test]
    fn the_xtask_of_main_counts_every_wait_of_the_merge_that_ran_it() {
        let mut merge = Clock::default();
        merge.add("slot", 12.5);
        merge.add("activity_lock", 90.0);
        merge.add("lint", 1.0);
        let waited = merge.waited();
        assert_eq!(waited, "slot=12.5 place=0 activity_lock=90");
        let mut main = Clock::default();
        main.add("place", 1.0);
        main.add_waited(&waited);
        main.add_waited("lint=5 slot=x");
        assert_eq!(
            main.spent,
            [("slot", 12.5), ("place", 1.0), ("activity_lock", 90.0)]
        );
    }

    #[test]
    fn each_wait_and_phase_that_a_status_says_has_a_key() {
        for (said, key) in [
            ("the merge slot", "slot"),
            ("a place", "place"),
            ("the activity lock", "activity_lock"),
            ("its own xtask", "own_xtask"),
            ("t2", "t2"),
        ] {
            assert_eq!(spent_on(said), Some(key));
        }
        assert_eq!(spent_on("anything else"), None);
    }

    #[test]
    fn harness_md_gives_the_merge_timeout() {
        let root = crate::workspace::root().unwrap();
        let text = fs::read_to_string(root.join("HARNESS.md")).unwrap();
        let row = format!("| Merge timeout | {} minutes |", TIMEOUT_SECONDS / 60);
        assert!(text.lines().any(|line| line == row), "no row `{row}`");
    }

    #[test]
    fn a_wait_costs_none_of_the_timeout_and_only_the_slot_starts_it_again() {
        let seconds = Duration::from_secs;
        let whole = seconds(60);
        // The proof ran for 20 seconds, and then its bench waits.
        assert_eq!(
            left_after(SLOT, WAITING, whole, seconds(20), whole),
            seconds(40)
        );
        // However long it waits, it goes on with what was left.
        assert_eq!(
            left_after(WAITING, GOING, seconds(40), seconds(3600), whole),
            seconds(40)
        );
        // What the bench then runs counts, and can use up the rest.
        assert_eq!(
            left_after(GOING, WAITING, seconds(40), seconds(15), whole),
            seconds(25)
        );
        assert_eq!(
            left_after(GOING, WAITING, seconds(40), seconds(50), whole),
            seconds(0)
        );
        // A place, or the slot once more, starts the whole timeout again.
        assert_eq!(
            left_after(WAITING, SLOT, seconds(40), seconds(5), whole),
            whole
        );
        assert_eq!(
            left_after(GOING, SLOT, seconds(40), seconds(5), whole),
            whole
        );
    }

    #[test]
    fn clock_timeout_counts_only_non_waiting_ticks_and_resets_on_slot() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tx, rx) = std::sync::mpsc::channel();
        let timed_out = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&timed_out);
        let handle = std::thread::spawn(move || {
            run_timeout(rx, 60, true, || flag.store(true, Ordering::SeqCst));
        });
        let tick = |seconds| {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            tx.send(TimeoutEvent::Tick(seconds, reply_tx)).unwrap();
            reply_rx.recv().unwrap()
        };

        // Ticks before any report don't count.
        assert_eq!(tick(100), "0 60\n");
        tx.send(TimeoutEvent::Report(SLOT)).unwrap();
        assert_eq!(tick(20), "s 40\n");
        tx.send(TimeoutEvent::Report(WAITING)).unwrap();
        assert_eq!(tick(3600), "w 40\n");
        tx.send(TimeoutEvent::Report(GOING)).unwrap();
        assert_eq!(tick(15), "g 25\n");
        tx.send(TimeoutEvent::Report(SLOT)).unwrap();
        assert_eq!(tick(0), "s 60\n");
        assert!(!timed_out.load(Ordering::SeqCst));

        // Reaching zero while working triggers the timeout.
        assert_eq!(tick(60), "t 0\n");
        handle.join().unwrap();
        assert!(timed_out.load(Ordering::SeqCst));

        // Closing the test clock stops a waiting merge too.
        let (tx, rx) = std::sync::mpsc::channel();
        let closed_out = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed_out);
        let handle = std::thread::spawn(move || {
            run_timeout(rx, 60, true, || flag.store(true, Ordering::SeqCst));
        });
        tx.send(TimeoutEvent::Report(WAITING)).unwrap();
        tx.send(TimeoutEvent::ClockClosed).unwrap();
        handle.join().unwrap();
        assert!(closed_out.load(Ordering::SeqCst));
    }

    /// Two new repositories in `directory`: a remote, and one to fetch into.
    fn remote_and_root(directory: &Path) -> (PathBuf, PathBuf) {
        let _ = fs::remove_dir_all(directory);
        let made = (directory.join("remote"), directory.join("root"));
        for repository in [&made.0, &made.1] {
            fs::create_dir_all(repository).unwrap();
            git(repository, &["init", "-q"]);
        }
        made
    }

    fn git(at: &Path, args: &[&str]) -> String {
        git_text(at, args).unwrap().trim().to_string()
    }

    /// Makes an empty commit in `remote`, and moves `branches` to it.
    fn commit(remote: &Path, branches: &[&str], parent: &[&str]) -> String {
        let tree = git(remote, &["write-tree"]);
        let names = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let commit = ["commit-tree", "-m", "a commit", &tree];
        let made = git(remote, &[&names, &commit[..], parent].concat());
        for branch in branches {
            git(
                remote,
                &["update-ref", &format!("refs/heads/{branch}"), &made],
            );
        }
        made
    }

    /// The remote runs its hook to make the pack that it sends. By then the
    /// fetch has read where `main` was, and hasn't moved it yet. So the hook
    /// is another worktree's fetch, which read the remote before `newest` was
    /// there.
    #[test]
    fn a_fetch_goes_on_when_another_one_moves_main_meanwhile() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/unit/fetch");
        let fetch_both = |root: &Path| fetch(root, "branch").map(|fetched| fetched.main);
        for fetched in [fetch_main, fetch_both] {
            let (remote, root) = remote_and_root(&directory);
            let commit = |parent: &[&str]| commit(&remote, &["main", "branch"], parent);
            let first = commit(&[]);
            let second = commit(&["-p", &first]);
            git(&root, &["config", "core.logAllRefUpdates", "true"]);
            git(&root, &["fetch", "-q", "../remote", "main"]);
            git(&root, &["update-ref", MAIN, &first]);
            let newest = commit(&["-p", &second]);
            let hook = format!(
                "git --git-dir='{}/.git' update-ref {MAIN} {second} &&",
                root.display()
            );
            let served = format!("git -c uploadpack.packObjectsHook=\"{hook}\" upload-pack");
            git(&root, &["remote", "add", "origin", "../remote"]);
            git(&root, &["config", "remote.origin.uploadpack", &served]);

            assert_eq!(fetched(&root).unwrap(), newest);
            let moves = git(&root, &["reflog", "--format=%H", MAIN]);
            assert_eq!(moves, [newest, second, first].join("\n"));
        }
    }

    /// `git remote add` configures the default `remote.origin.fetch`.
    #[test]
    fn the_fetch_before_the_slot_moves_only_refs_of_its_own() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/unit/early-fetch");
        let (remote, root) = remote_and_root(&directory);
        let first = commit(&remote, &["main", "branch"], &[]);
        git(&root, &["remote", "add", "origin", "../remote"]);
        git(&root, &["fetch", "-q", "origin"]);
        let shared = || git(&root, &["for-each-ref", "refs/remotes"]);
        let before = shared();
        let main = commit(&remote, &["main"], &["-p", &first]);
        let branch = commit(&remote, &["branch"], &["-p", &main]);

        let early = Early::fetch(&root, 7, "branch").unwrap().unwrap();
        assert_eq!(shared(), before);
        let named = early
            .refs
            .each_ref()
            .map(|name| git(&root, &["rev-parse", name]));
        assert_eq!(named, [main, branch]);
    }

    #[test]
    fn a_tree_path_is_padded_to_its_length() {
        let path = long(Path::new("/tmp"), "xtask-merge-0123456789abcdef-9");
        assert_eq!(path.as_os_str().len(), TREE_PATH);
        assert!(path.starts_with("/tmp"));
        let deep = format!("/{}", "d".repeat(200));
        let path = long(Path::new(&deep), "xtask-merge-0123456789abcdef-9");
        assert_eq!(
            path,
            Path::new(&deep).join("xtask-merge-0123456789abcdef-9")
        );
    }

    /// A target directory with what a proof leaves in it: Cargo's build
    /// directories, and what checks and tests write.
    fn proof_target(name: &str) -> (PathBuf, PathBuf) {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/unit/kept-target")
            .join(name);
        let _ = fs::remove_dir_all(&directory);
        let target = directory.join("target");
        for (path, content) in [
            ("debug/.cargo-lock", ""),
            ("debug/build/dep/0a/out/libdep.rlib", "built"),
            ("aarch64-apple-darwin/debug/.cargo-lock", ""),
            ("t1-guest/x86_64-unknown-linux-musl/debug/.cargo-lock", ""),
            ("bench/candidate/ap", "a candidate"),
            ("bench/base/0b/target/release/.cargo-lock", ""),
            ("xtask-own/result", "pass lint"),
            ("tmp/scratch", "a test's"),
            (".rustc_info.json", "{}"),
        ] {
            let path = target.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        (target, directory.join("kept"))
    }

    fn entries(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_tree_keeps_only_what_cargo_builds_in() {
        let (target, kept) = proof_target("only-cargo");
        keep_target(&target, &kept, u64::MAX);
        assert!(!target.exists());
        assert_eq!(
            entries(&kept),
            ["aarch64-apple-darwin", "debug", "t1-guest"]
        );
        let built = kept.join("debug/build/dep/0a/out/libdep.rlib");
        assert_eq!(fs::read_to_string(built).unwrap(), "built");
    }

    #[test]
    fn a_tree_keeps_no_target_over_the_bound() {
        let (target, kept) = proof_target("over");
        // What is left once the rest is removed: the five bytes of the rlib.
        keep_target(&target, &kept, 4);
        assert!(!kept.exists());
        let (target, kept) = proof_target("at");
        keep_target(&target, &kept, 5);
        assert!(kept.join("debug/.cargo-lock").is_file());
    }

    #[test]
    fn a_tree_leaves_the_target_that_another_tree_kept() {
        let (target, kept) = proof_target("taken");
        fs::create_dir_all(kept.join("debug")).unwrap();
        fs::write(kept.join("debug/.cargo-lock"), "").unwrap();
        keep_target(&target, &kept, u64::MAX);
        assert_eq!(entries(&kept), ["debug"]);
        assert!(!kept.join("debug/build").exists());
        assert!(target.join("debug/build").exists());
    }

    /// A copy stays while a process runs it, and goes once none does.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_kept_xtask_stays_while_it_runs() {
        use super::Checks;
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let directory = std::env::temp_dir().join(format!("xtask-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        let checks = Checks::at(directory.clone());
        let keep = |main: &str| checks.keep(Path::new("/bin/sh"), main).unwrap();
        let idle = keep("idle");
        // The merge in the slot runs this one next.
        let next = keep("next");
        // No program runs while a process holds it open for writing, and a
        // child that another test forks while this process writes a copy
        // holds it until its own exec. So `cp` writes the copy that runs,
        // and once `cp` ends, nothing holds it.
        let running = checks.bin.join("running");
        let copied = Command::new("cp").arg("/bin/sh").arg(&running).status();
        assert!(copied.unwrap().success(), "cp copies the shell");
        let mut child = Command::new(&running)
            .args(["-c", "echo; read line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // A spawn returns once the child lets go of this process's memory,
        // which is before its exec puts the copy in its place. The child
        // says it runs only once it does.
        let mut said = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut said)
            .unwrap();
        assert_eq!(said, "\n", "the child runs the copy");
        checks.sweep("next");
        drop(child.stdin.take());
        child.wait().unwrap();

        assert!(running.is_file());
        assert!(!idle.exists());
        assert!(next.is_file());
        fs::remove_dir_all(&directory).unwrap();
    }
}
