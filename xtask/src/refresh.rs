//! `cargo xtask refresh`: proves on the newest `main`, and merges, each
//! `land-needed` PR that the owner approved by arming auto-merge, and each PR
//! that its worker handed over, in the order they were handed over. What the
//! owner's approval covers is for `accepts.rs` to say. A handed-over PR merges
//! as `merge` merges it, and only then.

use crate::forge::{Forge, Gh, OpenIssue, OpenPr};
use crate::lock::Hold;
use crate::merge::Checked;
use crate::work::{self, HandOver, IN_PROGRESS, LAND_NEEDED, PARKED};
use crate::{Problem, Verdict, accepts, base, group, limit, lock, merge, workspace};
use std::collections::{BTreeMap, BTreeSet};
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
    let Some(running) = lock::refresh_slot(&root)? else {
        println!("refresh: another refresh runs, so this one proves nothing");
        return Ok(Verdict::Pass);
    };
    let gh = Gh::new(&root);
    let mut waiting = list(&gh)?;
    let mut refresh = Refresh {
        root: &root,
        running: &running,
        gh: &gh,
        verdict: Verdict::Pass,
        rows: Vec::new(),
        seen: BTreeSet::new(),
        queued: BTreeMap::new(),
        done: BTreeSet::new(),
        proofs: 0,
        count: 0,
        kept: false,
        main_proof: None,
    };
    let mut handed_first = false;
    loop {
        waiting.retain(|one| refresh.takes(one));
        let mut order = in_turns(waiting, handed_first);
        refresh.announce(&mut order);
        if order.is_empty() {
            break;
        }
        let first = order.remove(0);
        handed_first = matches!(first, Waiting::Armed(_));
        refresh.take(&first)?;
        // Read again, so that a PR which comes during the run waits only for
        // those ahead of it.
        waiting = match list(&gh) {
            Ok(waiting) => {
                refresh.forget(&waiting);
                refresh.keep(&waiting);
                waiting
            }
            Err(Problem(message)) => {
                eprintln!("refresh: the run goes on with the PRs it listed before: {message}");
                order
            }
        };
    }
    // A timer starts a run every few minutes, and most find no PR.
    if !refresh.rows.is_empty() {
        print!("{}", summary(&refresh.rows));
    }
    Ok(refresh.verdict)
}

/// A PR that waits for the refresh.
enum Waiting {
    /// The owner armed its auto-merge.
    Armed(OpenPr),
    /// Its worker handed it over. It has no `OpenPr` once it isn't open.
    HandedOver(HandOver, Option<OpenPr>),
}

impl Waiting {
    fn number(&self) -> u64 {
        match self {
            Waiting::Armed(pr) => pr.number,
            Waiting::HandedOver(handed, _) => handed.pr,
        }
    }
}

/// The PRs that wait: those that the owner armed, by number, and then those
/// that workers handed over, in that order.
fn list(gh: &Gh) -> Result<Vec<Waiting>, Problem> {
    let issues = gh.open_issues()?;
    let mut handed = Vec::new();
    let mut held = issues
        .iter()
        .filter(|issue| has(issue, IN_PROGRESS) && !PARKED.iter().any(|label| has(issue, label)))
        .peekable();
    if held.peek().is_some() {
        let (owner, now) = (gh.owner()?, work::now_seconds()?);
        for issue in held {
            handed.extend(work::hand_over_of(&gh.issue(issue.number)?, &owner, now));
        }
    }
    handed.sort();
    let mut prs = gh.open_prs()?;
    let handed: Vec<Waiting> = handed
        .into_iter()
        .map(|handed| {
            let at = prs.iter().position(|pr| pr.number == handed.pr);
            let pr = at.map(|at| prs.remove(at));
            Waiting::HandedOver(handed, pr)
        })
        .collect();
    let parked = land_needed(&issues);
    prs.retain(|pr| pr.auto_merge && closes_one(pr, &parked));
    // GitHub numbers PRs in the order they were opened.
    prs.sort_by_key(|pr| pr.number);
    Ok(prs.into_iter().map(Waiting::Armed).chain(handed).collect())
}

/// The order in which a run takes these PRs: the two kinds take turns, each in
/// its own order.
fn in_turns(waiting: Vec<Waiting>, handed_first: bool) -> Vec<Waiting> {
    let (armed, handed): (Vec<_>, Vec<_>) = waiting
        .into_iter()
        .partition(|one| matches!(one, Waiting::Armed(_)));
    let (first, second) = if handed_first {
        (handed, armed)
    } else {
        (armed, handed)
    };
    let (mut first, mut second) = (first.into_iter(), second.into_iter());
    let mut order = Vec::new();
    loop {
        let two = [first.next(), second.next()];
        if two.iter().all(Option::is_none) {
            return order;
        }
        order.extend(two.into_iter().flatten());
    }
}

/// One run of the refresh.
struct Refresh<'a> {
    root: &'a Path,
    /// Held for the whole run.
    running: &'a Hold,
    gh: &'a Gh,
    verdict: Verdict,
    rows: Vec<Row>,
    /// Each PR that the run has listed, for as long as it stays listed.
    seen: BTreeSet<u64>,
    /// The head of each PR that waits for a proof, which shows its place.
    queued: BTreeMap<u64, String>,
    /// Each PR that has had its turn, for as long as it stays listed.
    done: BTreeSet<u64>,
    proofs: usize,
    count: usize,
    /// Whether a PR keeps its place for the next run. This run then takes no
    /// PR that is handed over later, so that it ends, and no such PR goes
    /// first. It still takes an armed one that comes later.
    kept: bool,
    /// The `main` that this run proved last, and whether it passed. Only a PR
    /// that fails needs it, and it says nothing about a newer `main`.
    main_proof: Option<(String, bool)>,
}

/// How a proof left a PR.
struct Ended {
    /// The PR's head before the proof, and after it.
    seen: String,
    head: String,
    /// The `xtask/gate` of that head, and what it says.
    result: Result<Option<(String, String)>, Problem>,
    /// Whether GitHub failed to say where the proof left the PR.
    unread: bool,
    /// How often a memory ceiling had been reached before the proof.
    ceilings: u64,
}

impl Ended {
    /// Whether the proof was stopped before it said what it found. An error
    /// in a batch's proof splits the batch, so it isn't one of these.
    fn stopped(&self) -> bool {
        match &self.result {
            Ok(Some((state, said))) if state == "failure" => said == merge::STOPPED_AT_THE_TIMEOUT,
            Ok(Some((state, _))) => state != "success",
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

impl Refresh<'_> {
    /// Forgets each PR that isn't in a new list. One that comes back, as when
    /// a worker fixed it and handed it over again, then gets a turn again.
    fn forget(&mut self, waiting: &[Waiting]) {
        let listed: BTreeSet<u64> = waiting.iter().map(Waiting::number).collect();
        self.seen.retain(|number| listed.contains(number));
        self.done.retain(|number| listed.contains(number));
        self.queued.retain(|number, _| listed.contains(number));
    }

    /// A PR that had its turn, and still waits in a new list, keeps its place
    /// for the next run.
    fn keep(&mut self, waiting: &[Waiting]) {
        self.kept |= waiting.iter().any(|one| {
            let number = one.number();
            let row = self.rows.iter().rfind(|row| row.number == number);
            // GitHub can still list a PR that merged. One that is handed over
            // and isn't open waits for the end of its hand-over.
            self.done.contains(&number)
                && row.is_some_and(|row| {
                    row.verdict != MERGED || matches!(one, Waiting::HandedOver(_, None))
                })
        });
    }

    fn takes(&self, one: &Waiting) -> bool {
        let number = one.number();
        let comes_late = self.kept && !self.seen.contains(&number);
        !self.done.contains(&number) && (!comes_late || matches!(one, Waiting::Armed(_)))
    }

    /// Shows its place on each PR that the run lists for the first time, if it
    /// needs a proof, because the proofs run one at a time. Drops a PR that
    /// can't be read.
    fn announce(&mut self, order: &mut Vec<Waiting>) {
        let mut ahead = 0;
        order.retain(|one| {
            let number = one.number();
            if !self.seen.insert(number) {
                ahead += usize::from(self.queued.contains_key(&number));
                return true;
            }
            let head = match one {
                Waiting::Armed(pr) => match needs_proof(self.root, self.gh, pr) {
                    Ok((head, true)) => head,
                    Ok((_, false)) => return true,
                    Err(Problem(message)) => {
                        let mut row = Row::new(number);
                        self.stopped(&mut row, message);
                        self.rows.push(row);
                        self.done.insert(number);
                        return false;
                    }
                },
                Waiting::HandedOver(_, Some(pr)) => pr.head.clone(),
                Waiting::HandedOver(_, None) => return true,
            };
            merge::post_gate(self.gh, &head, "pending", &queued(ahead));
            ahead += 1;
            self.count += 1;
            self.queued.insert(number, head);
            true
        });
    }

    /// Gives a PR its turn.
    fn take(&mut self, one: &Waiting) -> Result<(), Problem> {
        let number = one.number();
        self.done.insert(number);
        let mut row = Row::new(number);
        // The rows of those that merge with it come after its own.
        let at = self.rows.len();
        let taken = match one {
            Waiting::Armed(pr) => self.take_armed(pr, &mut row),
            Waiting::HandedOver(handed, Some(_)) => self.take_handed_over(handed, &mut row),
            Waiting::HandedOver(handed, None) => self.take_closed(handed, &mut row),
        };
        self.rows.insert(at, row);
        taken
    }

    /// The merge slot, and the turn that keeps a PR's place while its proof
    /// takes that slot. One lock orders the PR's proof and squash with every
    /// other merge. A batch passes over the ticket.
    fn turn(&self, number: u64) -> Result<(Hold, Hold), Problem> {
        let waiter = lock::Waiter {
            command: "refresh".to_string(),
            pr: number,
            thread: None,
        };
        let slot = lock::merge_slot(self.root, Some(&waiter), || {
            if let Some(head) = self.queued.get(&number) {
                merge::post_gate(self.gh, head, "pending", merge::SLOT_WAIT);
            }
            eprintln!("refresh: PR {number} waits for the merge slot, which another run holds");
        })?;
        Ok((slot, lock::merge_turn(self.root)?))
    }

    /// Proves the PR, unless it is green on the newest `main`, and merges it if
    /// the owner's approval stands.
    fn take_armed(&mut self, pr: &OpenPr, row: &mut Row) -> Result<(), Problem> {
        let number = pr.number;
        let (mut slot, turn) = self.turn(number)?;
        // Another run can merge the PR while this one waits for the slot, and
        // the owner can take the approval or the issue back.
        let armed = match changed(self.gh, pr) {
            Ok(Ok(armed)) => armed,
            Ok(Err(why)) => {
                println!("refresh: PR {number} is left as it is, because {why}");
                return Ok(());
            }
            Err(Problem(message)) => {
                self.stopped(row, message);
                return Ok(());
            }
        };
        // A merge earlier in this run can leave this PR behind.
        let (seen, stale) = match needs_proof(self.root, self.gh, pr) {
            Ok(seen) => seen,
            Err(Problem(message)) => {
                self.stopped(row, message);
                return Ok(());
            }
        };
        let mut proven = true;
        let ceilings = limit::ceilings_reached();
        let ended = if stale {
            // It takes the slot ahead, in this turn. It has no thread, so it
            // proves a PR that waits for the owner. It keeps the budgets that a
            // record at the tip of the branch measured. A PR that waits has no
            // record, because the worker's `prepare` didn't prove it, so its
            // bench runs, if it can change a budget.
            drop(slot);
            let args = ["prepare", &number.to_string(), "--keep-budgets"];
            let prepared = self.prove(&args, number, &turn, row);
            slot = lock::merge_slot(self.root, None, || {})?;
            proven = prepared?;
            self.ended(pr, seen, ceilings)
        } else {
            let result = self.gh.described_status(&seen, merge::GATE);
            Ended {
                head: seen.clone(),
                seen,
                unread: result.is_err(),
                result,
                ceilings,
            }
        };
        let head = &ended.head;
        if let Ok(Some((state, said))) = &ended.result {
            row.said.clone_from(said);
            if state == "success" {
                row.verdict = PROVEN;
                if !proven {
                    self.verdict = Verdict::Fail;
                }
                let merged = match accepts::proof_unapproved(self.gh, number, head, stale, armed) {
                    Ok(None) => merge_if_armed(self.gh, pr, head, &slot),
                    Ok(Some(why)) => Ok(Landed::Open(why)),
                    Err(problem) => Err(problem),
                };
                match merged {
                    Ok(Landed::Merged(left)) => {
                        row.verdict = MERGED;
                        // The next run lists only open PRs, so it can't retry.
                        for undone in left {
                            eprintln!("refresh: PR {number} merged, but {undone}");
                            self.verdict = Verdict::Fail;
                        }
                    }
                    Ok(Landed::Open(why)) => {
                        println!("refresh: PR {number} stays open, because {why}");
                    }
                    Err(Problem(message)) => {
                        eprintln!("refresh: PR {number} wasn't merged: {message}");
                        self.verdict = Verdict::Fail;
                    }
                }
                return Ok(());
            }
        }
        // Nothing after this merges, and the proof of `main` can take long.
        drop((slot, turn));
        if proven {
            // Someone pushed after the proof, so its green is on an older head.
            row.verdict = PROVEN;
            return Ok(());
        }
        let place = format!("`{LAND_NEEDED}`");
        if let Some(why) = self.fault(&ended, number, &place, row)
            && let Err(Problem(message)) = hand_back(self.gh, pr, head, &why)
        {
            eprintln!("refresh: PR {number}: {message}");
        }
        Ok(())
    }

    /// Merges the PR with `merge`, which may prove the next handed-over PRs
    /// with it. A PR that came to wait for the owner is parked, and one that
    /// fails goes back to a worker.
    fn take_handed_over(&mut self, handed: &HandOver, row: &mut Row) -> Result<(), Problem> {
        let number = handed.pr;
        let (slot, turn) = self.turn(number)?;
        // The wait for the slot can be long. Since then, the owner can have
        // taken a PR back, and more can have been handed over.
        let waiting = match list(self.gh) {
            Ok(waiting) => waiting,
            Err(Problem(message)) => {
                self.stopped(row, message);
                return Ok(());
            }
        };
        if !waiting
            .iter()
            .any(|one| matches!(one, Waiting::HandedOver(now, _) if now == handed))
        {
            // If it was handed over again, it has another place.
            self.done.remove(&number);
            println!(
                "refresh: PR {number} is left as it is, because this hand-over of it was taken back"
            );
            return Ok(());
        }
        self.forget(&waiting);
        let mut pr = None;
        let mut batch = Vec::new();
        for one in &waiting {
            match one {
                Waiting::HandedOver(now, open) if now == handed => pr = Some(open.as_ref()),
                Waiting::HandedOver(now, Some(open))
                    if self.takes(one) && open.closing_issues.contains(&now.issue) =>
                {
                    batch.push(now.pr);
                }
                _ => {}
            }
        }
        batch.truncate(merge::JOINING);
        let Some(pr) = pr.flatten() else {
            drop((slot, turn));
            return self.take_closed(handed, row);
        };
        let checked = if pr.closing_issues.contains(&handed.issue) {
            merge::check(self.root, self.gh, number, None)
        } else {
            let why = format!("PR {number} doesn't close #{} any more", handed.issue);
            Ok(Checked::Fails(why))
        };
        let seen = match checked {
            // `merge` rebases it, which can drop what `main` has already.
            Ok(Checked::Goes(head) | Checked::Conflicts(head)) => head,
            Ok(Checked::Owner(why)) => {
                drop(slot);
                return self.park(handed, pr, &why, &turn, row);
            }
            Ok(Checked::Fails(why)) => {
                drop((slot, turn));
                eprintln!("refresh: PR {number} can't merge: {why}");
                self.verdict = Verdict::Fail;
                row.said.clone_from(&why);
                let head = current_head(self.root, self.gh, pr).unwrap_or(pr.head.clone());
                merge::post_gate(self.gh, &head, "failure", &why);
                self.give_back(handed, &head, &why);
                return Ok(());
            }
            Ok(Checked::Merged) => {
                row.verdict = MERGED;
                merge::release(self.gh, "refresh", number, handed.issue);
                return Ok(());
            }
            Err(Problem(message)) => {
                self.stopped(row, message);
                return Ok(());
            }
        };
        let ceilings = limit::ceilings_reached();
        drop(slot);
        let mut args = vec!["merge".to_string(), number.to_string()];
        if !batch.is_empty() {
            let batch: Vec<String> = batch.iter().map(u64::to_string).collect();
            args.extend(["--batch".to_string(), batch.join(",")]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut passed = self.prove(&args, number, &turn, row)?;
        let mut ended = self.ended(pr, seen, ceilings);
        if !passed && !batch.is_empty() && ended.stopped() {
            // It can have been the batch's proof, which says nothing about
            // which PR stopped it.
            println!("refresh: the batch of PR {number} was stopped, so the PR is proven alone");
            let (alone, ceilings) = (number.to_string(), limit::ceilings_reached());
            passed = self.prove(&["merge", &alone, "--batch", &alone], number, &turn, row)?;
            ended = self.ended(pr, ended.head, ceilings);
        }
        // Nothing after this merges.
        drop(turn);
        let merged = passed || self.gh.armed(number).is_ok_and(|now| now.state == "MERGED");
        if let Ok(Some((_, said))) = &ended.result {
            row.said.clone_from(said);
        }
        if merged {
            row.verdict = MERGED;
            for number in batch {
                let state = self.gh.armed(number).map(|now| now.state);
                if state.is_ok_and(|state| state == "MERGED") {
                    self.done.insert(number);
                    let mut row = Row::new(number);
                    row.verdict = MERGED;
                    self.rows.push(row);
                }
            }
            return Ok(());
        }
        if matches!(&ended.result, Ok(Some((state, _))) if state == "success") {
            row.verdict = PROVEN;
            self.keeps(
                number,
                PLACE,
                "its proof passed, and GitHub didn't merge it",
            );
            return Ok(());
        }
        if let Some(why) = self.fault(&ended, number, PLACE, row) {
            self.give_back(handed, &ended.head, &why);
        }
        Ok(())
    }

    /// Ends the hand-over of a PR that isn't open. A refresh that stopped just
    /// after a squash leaves such a one.
    fn take_closed(&mut self, handed: &HandOver, row: &mut Row) -> Result<(), Problem> {
        let number = handed.pr;
        match self.gh.armed(number) {
            Ok(now) if now.state == "MERGED" => match self.gh.pull_request(number) {
                Ok(pr) if pr.closing_issues.contains(&handed.issue) => {
                    row.verdict = MERGED;
                    merge::release(self.gh, "refresh", number, handed.issue);
                }
                Ok(_) => {
                    row.verdict = MERGED;
                    self.verdict = Verdict::Fail;
                    let why = format!("it merged, but it doesn't close #{}", handed.issue);
                    eprintln!("refresh: PR {number}: {why}");
                    self.end(handed, None, &why);
                }
                Err(Problem(message)) => self.stopped(row, message),
            },
            Ok(now) if now.state == "CLOSED" => {
                row.said = "Closed".to_string();
                self.give_back(handed, &now.head, "it was closed");
            }
            Ok(_) => {}
            Err(Problem(message)) => self.stopped(row, message),
        }
        Ok(())
    }

    /// Hands a PR that only the owner can merge to them, as its worker would:
    /// `prepare` lists what merging it accepts, or proves it, and its issue
    /// gets `land-needed`.
    fn park(
        &mut self,
        handed: &HandOver,
        pr: &OpenPr,
        why: &str,
        turn: &Hold,
        row: &mut Row,
    ) -> Result<(), Problem> {
        let number = pr.number;
        println!("refresh: PR {number} waits for the owner now: {why}");
        let seen = current_head(self.root, self.gh, pr).unwrap_or(pr.head.clone());
        let ceilings = limit::ceilings_reached();
        let args = ["prepare", &number.to_string(), "--thread", &handed.thread];
        let started = Instant::now();
        let prepared = in_turn(self.root, &args, turn)?;
        let took = Some(started.elapsed());
        if !prepared {
            row.took = took;
            let ended = self.ended(pr, seen, ceilings);
            if let Some(why) = self.fault(&ended, number, PLACE, row) {
                self.give_back(handed, &ended.head, &why);
            }
            return Ok(());
        }
        row.verdict = "waits for the owner";
        let head = current_head(self.root, self.gh, pr).unwrap_or(seen);
        // One that it didn't prove still shows its place in the queue.
        match self.gh.status_passed(&head, merge::GATE) {
            Ok(true) => row.took = took,
            Ok(false) => merge::post_gate(self.gh, &head, "pending", OWNER_WAIT),
            Err(_) => {}
        }
        let why = format!("it waits for the owner: {why}");
        self.end(handed, Some(LAND_NEEDED), &why);
        Ok(())
    }

    /// Makes the issue available again, and says why on it and on the PR. The
    /// next claim replaces the status comment, and the PR's comment stays.
    fn give_back(&mut self, handed: &HandOver, head: &str, why: &str) {
        self.verdict = Verdict::Fail;
        let mut text = format!("The refresh couldn't merge this PR: {why}");
        if self.end(handed, None, why) {
            text.push_str(
                "\n\nIts issue isn't handed over any more, so a worker takes it up again on this branch.",
            );
        }
        if let Err(Problem(message)) = say_once(self.gh, handed.pr, head, &text) {
            eprintln!("refresh: PR {}: {message}", handed.pr);
        }
    }

    /// Ends a hand-over, under the lock that claims take. Whether it did.
    fn end(&mut self, handed: &HandOver, label: Option<&str>, why: &str) -> bool {
        let ended = lock::claim_slot(self.root)
            .and_then(|_slot| work::hand_back(self.gh, handed, label, why, work::now_seconds()?));
        if let Err(Problem(message)) = ended {
            eprintln!("refresh: PR {}: {message}", handed.pr);
            self.verdict = Verdict::Fail;
            return false;
        }
        true
    }

    /// Runs the proof of a PR in its turn, and says which one it is.
    fn prove(
        &mut self,
        args: &[&str],
        number: u64,
        turn: &Hold,
        row: &mut Row,
    ) -> Result<bool, Problem> {
        self.proofs += 1;
        self.count = self.count.max(self.proofs);
        println!(
            "refresh: proving PR {number} ({} of {})",
            self.proofs, self.count
        );
        let started = Instant::now();
        let passed = in_turn(self.root, args, turn);
        row.took = Some(row.took.unwrap_or_default() + started.elapsed());
        passed
    }

    /// What GitHub says of a PR after its proof.
    fn ended(&self, pr: &OpenPr, seen: String, ceilings: u64) -> Ended {
        let now = current_head(self.root, self.gh, pr);
        let head = now.clone().unwrap_or_else(|| seen.clone());
        let result = read_result(self.gh, &head);
        Ended {
            unread: now.is_none() || result.is_err(),
            seen,
            head,
            result,
            ceilings,
        }
    }

    /// Why a PR wasn't proven, when that is the change's fault. Otherwise the
    /// PR keeps its `place`, and the next run proves it again.
    fn fault(&mut self, ended: &Ended, number: u64, place: &str, row: &mut Row) -> Option<String> {
        eprintln!("refresh: PR {number} wasn't proven");
        self.verdict = Verdict::Fail;
        // A proof that fails a PR says why on its head. One that was stopped
        // early, or that refused the PR before the fetch, left no result.
        let why = match &ended.result {
            Ok(Some((state, said))) if state == "failure" => said.clone(),
            _ => {
                match &ended.result {
                    // What the proof left may be there, so nothing goes over it.
                    Err(Problem(message)) => eprintln!("refresh: PR {number}: {message}"),
                    Ok(_) => merge::post_gate(self.gh, &ended.head, "failure", NOT_PROVEN),
                }
                NOT_PROVEN.to_string()
            }
        };
        row.said.clone_from(&why);
        if why == merge::MAIN_MOVED {
            println!(
                "refresh: `main` moved during the proof of PR {number}, so the next run proves it again"
            );
            return None;
        }
        // What stops a proof after it passed isn't taken as the change's. It
        // pushes only then, or before the proof when it publishes the
        // compositor's layer, so a head that moved says so even when GitHub
        // took no status. A head that someone else pushed during the proof
        // moved too, and nothing proved it. A read that failed may have hidden
        // either.
        if why == merge::PROVEN_THEN_STOPPED || ended.head != ended.seen || ended.unread {
            let because = "its proof passed, its head moved, or GitHub didn't say";
            return self.keeps(number, place, because);
        }
        // `main` came to say so after this run started, and the next run,
        // which starts from it, parks the PR.
        if why == merge::WAITS_FOR_THE_OWNER {
            return self.keeps(number, place, "it came to wait for the owner");
        }
        if machine_could_cause(&why) {
            // The kernel picks what to kill from everything under the ceiling,
            // and `main` can pass once the rest of it has ended.
            if limit::ceilings_reached() > ended.ceilings {
                let because = "a memory ceiling was reached during its proof";
                return self.keeps(number, place, because);
            }
            // A machine that can't prove `main` says nothing about the PR.
            if !self.main_passes() {
                println!(
                    "refresh: PR {number} keeps {place}, because `main` can't be proven on this machine either"
                );
                return None;
            }
        }
        Some(why)
    }

    /// Whether the newest `main` passes on this machine. It is proven once,
    /// however many PRs fail before it moves.
    fn main_passes(&mut self) -> bool {
        let unproven = |why| eprintln!("refresh: `main` can't be proven on this machine: {why}");
        let main = match merge::fetch_main(self.root) {
            Ok(main) => main,
            Err(Problem(why)) => {
                unproven(why);
                return false;
            }
        };
        if let Some((proven, passed)) = &self.main_proof
            && *proven == main
        {
            return *passed;
        }
        let failed =
            prove_main(self.root, &main, self.running).unwrap_or_else(|Problem(why)| Some(why));
        let passed = failed.is_none();
        failed.into_iter().for_each(unproven);
        self.main_proof = Some((main, passed));
        passed
    }

    fn keeps(&mut self, number: u64, place: &str, because: &str) -> Option<String> {
        self.verdict = Verdict::Fail;
        println!(
            "refresh: PR {number} keeps {place}, because {because}, so the next run proves it again"
        );
        None
    }

    /// An error ended a PR's turn before its proof, so the PR keeps its place.
    fn stopped(&mut self, row: &mut Row, message: String) {
        eprintln!("refresh: PR {}: {message}", row.number);
        row.said = message;
        self.verdict = Verdict::Fail;
    }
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

fn has(issue: &OpenIssue, label: &str) -> bool {
    issue.labels.iter().any(|have| have == label)
}

/// Those of the open `issues` that have `land-needed`.
fn land_needed(issues: &[OpenIssue]) -> BTreeSet<u64> {
    issues
        .iter()
        .filter(|issue| has(issue, LAND_NEEDED))
        .map(|issue| issue.number)
        .collect()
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
    if armed.is_ok() && !closes_one(pr, &land_needed(&gh.open_issues()?)) {
        return Ok(Err(format!("its issue no longer has `{LAND_NEEDED}`")));
    }
    Ok(armed)
}

/// Lets the dispatcher restart the PR's issue, and tells the PR why, once for
/// each head. The comment comes last, so it says only what was done. Its
/// auto-merge stays armed, so the owner's approval stands for the fix.
fn hand_back(gh: &Gh, pr: &OpenPr, head: &str, why: &str) -> Result<(), Problem> {
    let mut failed = Vec::new();
    let mut unlabel = |number: u64| match gh.remove_label(number, LAND_NEEDED) {
        Ok(()) => true,
        Err(Problem(message)) => {
            failed.push(message);
            false
        }
    };
    unlabel(pr.number);
    // Every issue gets a try, so this doesn't stop at the first failure.
    let unlabeled = pr
        .closing_issues
        .iter()
        .map(|n| unlabel(*n))
        .filter(|done| !done)
        .count()
        == 0;
    let issue = if unlabeled {
        format!("Its issue no longer has `{LAND_NEEDED}`, so a worker takes it up again. ")
    } else {
        String::new()
    };
    let text = format!(
        "The refresh couldn't prove this PR: {why}\n\n{issue}Auto-merge stays armed, and the refresh merges the PR once its fix is proven."
    );
    if let Err(Problem(message)) = say_once(gh, pr.number, head, &text) {
        failed.push(message);
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Problem(failed.join("\n")))
    }
}

/// Comments on a PR, once for each head.
fn say_once(gh: &Gh, number: u64, head: &str, text: &str) -> Result<(), Problem> {
    let mark = format!("<!-- refresh {head} -->");
    if gh.comment_bodies(number)?.contains(&mark) {
        return Ok(());
    }
    gh.comment_on_pr(number, &format!("{text}\n\n{mark}\n"))
}

const NOT_PROVEN: &str = "Not proven";
/// What a PR that a refresh parked for the owner shows until it is proven.
const OWNER_WAIT: &str = "Waiting: the owner";
/// What a handed-over PR keeps when the next run proves it again.
const PLACE: &str = "its place";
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

/// The verdict of a PR that merged, and of one that only its proof passed.
const MERGED: &str = "merged";
const PROVEN: &str = "proven";

/// What happened to one PR, as a row of the run's summary.
struct Row {
    number: u64,
    verdict: &'static str,
    /// The PR's `xtask/gate` description.
    said: String,
    /// How long its proof took, if it ran one.
    took: Option<Duration>,
}

impl Row {
    fn new(number: u64) -> Row {
        Row {
            number,
            verdict: "not proven",
            said: String::new(),
            took: None,
        }
    }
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

/// What failed in the gate of this commit of `main`, if anything did, in a tree
/// of its own. The gate gets the merge timeout, as a PR's proof does, because
/// one that hangs would otherwise hold the refresh, and every refresh after it,
/// for good. The timeout starts once the gate has its place and the activity
/// lock, because other work holds them.
fn prove_main(root: &Path, main: &str, running: &Hold) -> Result<Option<String>, Problem> {
    println!("refresh: proving `main`, to tell a fault of this machine from the PR's");
    let tree = merge::Tree::of_main(root, main)?;
    let hold = lock::place(&tree.path, Some(running))?.share()?;
    let _giving_way = hold.give_way()?;
    let seconds = merge::timeout_seconds();
    Ok(match gate_within(&tree.path, seconds, Some(&hold))? {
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

/// Runs the gate of `tree`, for at most `seconds`, in the place that `hold`
/// has. Without one, the gate takes a place itself, and `seconds` count its
/// wait.
pub fn gate_within(tree: &Path, seconds: u64, hold: Option<&Hold>) -> Result<Gated, Problem> {
    let mut command = Command::new(this_program()?);
    command
        .arg("gate")
        .current_dir(tree)
        // Rustup sets this for its children, and it would outrank the
        // toolchain file of `tree`.
        .env_remove("RUSTUP_TOOLCHAIN")
        .stdout(Stdio::piped());
    if let Some(hold) = hold {
        hold.pass_to(&mut command);
    }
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

/// Runs a proof in the refresh's `turn`, as `prepare` or `merge` with `args`.
/// It is a process of its own, so that one PR's timeout or crash ends only
/// that PR.
fn in_turn(root: &Path, args: &[&str], turn: &Hold) -> Result<bool, Problem> {
    let mut command = Command::new(this_program()?);
    turn.pass_turn_to(&mut command);
    let status = command
        .args(args)
        .current_dir(root)
        .status()
        .map_err(|e| Problem(format!("couldn't start `{}`: {e}", args.join(" "))))?;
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
