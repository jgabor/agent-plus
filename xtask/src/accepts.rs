//! What a merge accepts: whether a PR may merge, which checks its proof runs,
//! each budget's target and band, what the budgets count is and whether the
//! bench passes, which counts fell, and what the owner's approval covers, in a
//! merge and in a refresh, with what of GitHub they are read from: the fields,
//! every page of a PR's comments, the owner's login, and the reviews.
//! `merge.rs` runs the sequence around it: the timeout, the slot, the trees,
//! and the statuses. `bench.rs` measures the budgets, `refresh.rs` runs the
//! refresh, and `forge.rs` runs `gh`. A change to this file waits for the
//! owner, as `waits.rs` says.

use crate::bench::Row;
use crate::forge::{self, Forge, Gh, OpenPr, PullRequest};
use crate::gate::{self, Failed, Merging};
use crate::json::{self, Json};
use crate::ledger::{self, Record, Scores};
use crate::lock::Hold;
use crate::merge::{GOING, SLOT, WAITING};
use crate::toml::{self, Table};
use crate::{Problem, Verdict, base, bench, journey, lock, waits, work};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

const AUTO_MERGE: &str = "auto:merge";

pub enum Decision {
    Merged,
    Refused(String),
    Ready {
        pr: PullRequest,
        issue: u64,
        /// The owner actions that the PR's body names, each as a reason that
        /// it waits for the owner.
        actions: Vec<String>,
    },
}

/// Whether this PR may merge, from what GitHub says now. It writes nothing.
/// `merge` and `prepare` refuse a thread that doesn't hold the PR's issue.
pub fn decide(gh: &Gh, number: u64, mode: Mode, thread: Option<&str>) -> Result<Decision, Problem> {
    let prepare = mode != Mode::Merge;
    let pr = gh.pull_request(number)?;
    match pr.state.as_str() {
        "MERGED" => return Ok(Decision::Merged),
        "OPEN" => {}
        other => {
            return Err(Problem(format!(
                "PR {number} is {other}, so there is nothing to merge"
            )));
        }
    }
    let refused = |why: String| Ok(Decision::Refused(why));
    if pr.from_fork {
        return refused(format!(
            "PR {number} comes from a fork, and its branch isn't one this merge can rebase and push"
        ));
    }
    if pr.base_ref != "main" {
        return refused(format!(
            "PR {number} targets `{}`, and only `main` is merged here",
            pr.base_ref
        ));
    }
    let [issue] = pr.closing_issues[..] else {
        return refused(format!(
            "the body of PR {number} needs one `Closes #<issue>` line, because the ledger records one issue per merge"
        ));
    };
    if pr.changes_requested {
        return refused(format!(
            "a review of PR {number} requested changes. Address it, or dismiss it on GitHub"
        ));
    }
    if mode != Mode::Land
        && let Some(why) = work::refusal(
            &gh.issue(issue)?,
            &gh.owner()?,
            work::now_seconds()?,
            thread,
        )
    {
        return refused(why);
    }
    if !prepare && !gh.issue(issue)?.labels.iter().any(|l| l == AUTO_MERGE) {
        return refused(format!(
            "issue {issue} has no `{AUTO_MERGE}` label, so the owner merges PR {number}. Run `cargo xtask prepare {number}` instead"
        ));
    }
    let actions = match waits::owner_actions(number, &pr.body, || gh.open_issues())? {
        Ok(actions) => actions,
        Err(why) => return refused(why),
    };
    Ok(Decision::Ready { pr, issue, actions })
}

/// Whether a reviewer's latest decision on a PR, from its `reviews`, is a
/// change request. GitHub's own summary of this is empty on a repository with
/// no required reviews. A comment decides nothing, so it leaves an earlier
/// request standing.
pub fn has_standing_request(pr: &Json) -> Option<bool> {
    let mut latest = HashMap::new();
    for review in pr.get("reviews")?.as_arr()? {
        // A deleted account has no author.
        let author = review
            .get("author")
            .and_then(|author| author.get("login"))
            .and_then(Json::as_str)
            .unwrap_or_default();
        let state = review.get("state")?.as_str()?;
        if state != "COMMENTED" && state != "PENDING" {
            latest.insert(author, state);
        }
    }
    Some(latest.values().any(|state| *state == "CHANGES_REQUESTED"))
}

/// Whose rules the sequence follows, and how far it goes.
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    /// An agent's rules, through the squash.
    Merge,
    /// The owner's rules, up to the squash.
    Prepare,
    /// The owner's rules, through the squash.
    Land,
}

impl Mode {
    pub fn command(self) -> &'static str {
        match self {
            Mode::Merge => "merge",
            Mode::Prepare => "prepare",
            Mode::Land => "land",
        }
    }
}

/// How the comment that lists what merging accepts begins.
const ACCEPTS: &str = "Merging this PR at `";
/// What marks a reason that only `main`'s xtask accepted.
const BY_MAINS: &str = "by `main`'s xtask, ";

pub fn acceptance(head: &str, accepted: &[String]) -> String {
    let lines: Vec<String> = accepted.iter().map(|item| format!("- {item}")).collect();
    format!("{ACCEPTS}{head}` accepts:\n\n{}\n", lines.join("\n"))
}

/// A list that `acceptance` wrote.
#[derive(Debug, PartialEq)]
pub struct Listed {
    /// When GitHub took the comment, in seconds.
    pub posted: i64,
    /// When the comment last changed, in seconds.
    pub edited: i64,
    pub head: String,
    pub reasons: Vec<String>,
}

/// A comment that begins as `acceptance` does.
struct Posted {
    /// Empty for a deleted account.
    author: String,
    /// When GitHub took it, in seconds.
    posted: i64,
    /// When it last changed, in seconds, which is `posted` if it never did.
    edited: i64,
    body: String,
}

/// Each list on PR `number` that `acceptance` wrote, oldest first.
pub fn posted_lists(gh: &Gh, number: u64) -> Result<Vec<Listed>, Problem> {
    let filter = format!(
        ".[] | select(.body | startswith({})) | [.user.login // \"\", .created_at, .updated_at, .body] | @json",
        json::quoted(ACCEPTS)
    );
    let read = |line: &str| {
        let value = json::parse(line).ok()?;
        let [author, posted, edited, body] = value.as_arr()? else {
            return None;
        };
        Some(Posted {
            author: author.as_str()?.to_string(),
            posted: work::seconds(posted.as_str()?)?,
            edited: work::seconds(edited.as_str()?)?,
            body: body.as_str()?.to_string(),
        })
    };
    let comments = comments_through(gh, number, &filter)?
        .lines()
        .map(|line| read(line).ok_or_else(|| forge::unexpected("gh api comments")))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(acceptances(&comments, &gh.owner()?))
}

/// What the `jq` filter `filter` prints of every comment on an issue or a PR,
/// oldest first. GitHub gives 30 comments a page. Reading the first page alone
/// leaves out the newest list, and a refresh would then squash what that list
/// accepts without the owner's approval.
pub fn comments_through(gh: &Gh, number: u64, filter: &str) -> Result<String, Problem> {
    let path = format!("{}/{number}/comments", forge::ISSUES);
    gh.api(&[&path, "--paginate", "--jq", filter])
}

/// Each list that `acceptance` wrote, oldest first, from the comments that
/// `owner` posted. `prepare` posts as the owner, and a list that someone else
/// posted is one the owner could read but never approved.
fn acceptances(comments: &[Posted], owner: &str) -> Vec<Listed> {
    let mut listed = Vec::new();
    for comment in comments.iter().filter(|comment| comment.author == owner) {
        listed.extend(
            lists(&comment.body)
                .into_iter()
                .map(|(head, reasons)| Listed {
                    posted: comment.posted,
                    edited: comment.edited,
                    head,
                    reasons,
                }),
        );
    }
    listed
}

/// The fields of the repository that `read_owner` reads.
pub const OWNER_FIELDS: &str = "owner";

/// The login of the repository's owner, from its `OWNER_FIELDS`. Only the
/// lists that this account posted count as approved, and only its status
/// comments hold an issue.
pub fn read_owner(value: &Json) -> Option<String> {
    Some(value.get("owner")?.get("login")?.as_str()?.to_string())
}

fn lists(body: &str) -> Vec<(String, Vec<String>)> {
    let mut lists: Vec<(String, Vec<String>)> = Vec::new();
    let mut open = false;
    for line in body.lines() {
        let head = line
            .strip_prefix(ACCEPTS)
            .and_then(|rest| rest.strip_suffix("` accepts:"));
        if let Some(head) = head {
            lists.push((head.to_string(), Vec::new()));
            open = true;
            continue;
        }
        let Some((_, reasons)) = lists.last_mut().filter(|_| open) else {
            continue;
        };
        match line.strip_prefix("- ") {
            Some(reason) => reasons.push(reason.to_string()),
            // The blank line under the heading.
            None if line.is_empty() && reasons.is_empty() => {}
            None => open = false,
        }
    }
    lists
}

/// What `accepted` has that the `approved` list doesn't cover, or all of it
/// when nothing was approved. A count that fell is covered by an approval of
/// a fall at least as big, measured on any `main`. Which xtask found a reason
/// doesn't matter.
pub fn unapproved(approved: Option<&[String]>, accepted: &[String]) -> Vec<String> {
    let approved = approved.unwrap_or_default();
    accepted
        .iter()
        .filter(|reason| {
            !approved.iter().any(|given| {
                plain(given) == plain(reason)
                    || matches!((fall(given), fall(reason)),
                        (Some((name, allowed)), Some((named, fell))) if name == named && fell <= allowed)
            })
        })
        .cloned()
        .collect()
}

fn plain(reason: &str) -> &str {
    reason.strip_prefix(BY_MAINS).unwrap_or(reason)
}

/// The count and how far it fell, from a reason that `compare_counts` wrote.
fn fall(reason: &str) -> Option<(&str, u64)> {
    let (name, counts) = plain(reason).split_once(" fell from ")?;
    let (from, to) = counts.split_once(" to ")?;
    let (from, to): (u64, u64) = (from.parse().ok()?, to.parse().ok()?);
    Some((name, from.checked_sub(to)?))
}

/// What the owner approved by arming auto-merge at `armed`, in seconds: the
/// reasons of the newest list posted before then, since that is the one they
/// could read. `None` when no list came before it, or when that list changed
/// after it, since what it said then is gone.
fn approved(lists: &[Listed], armed: i64) -> Option<&[String]> {
    let newest = lists.iter().rfind(|list| list.posted < armed)?;
    (newest.edited < armed).then_some(&newest.reasons[..])
}

/// What the proof of `head` accepted that arming the PR at `armed` didn't
/// approve. A proof that accepted nothing left no list for its head.
pub fn newly_accepted(lists: &[Listed], head: &str, armed: i64) -> Vec<String> {
    match lists.last() {
        Some(list) if list.head == head => unapproved(approved(lists, armed), &list.reasons),
        _ => Vec::new(),
    }
}

/// GitHub merges an armed PR once it is green, so a proof that accepts more
/// than the owner approved turns auto-merge off before its green, and arming
/// it again approves the new comment.
pub fn hold_back(gh: &Gh, number: u64, command: &str, accepted: &[String]) -> Result<(), Problem> {
    // Read after the comment, so that an approval given just after it stands.
    let Some(armed) = gh.armed(number)?.auto_merge else {
        return Ok(());
    };
    let lists = posted_lists(gh, number)?;
    let new = unapproved(approved(&lists, armed), accepted);
    if new.is_empty() {
        return Ok(());
    }
    gh.disable_auto_merge(number)?;
    println!(
        "{command}: PR {number}'s auto-merge is off, because what the owner approved doesn't cover what merging it now accepts:"
    );
    for item in &new {
        println!("- {item}");
    }
    Ok(())
}

/// What a PR that a worker hands to the owner says until they arm it.
const UNPROVEN: &str = "This PR isn't proven yet. Arming its auto-merge approves this list, and the refresh then proves the PR on the newest `main`. If the proof finds more that merging accepts, such as a count that fell, it lists that here, and turns auto-merge off.";

/// Whether `prepare`, run with the `thread` that holds the issue, leaves PR
/// `number` unproven, because it waits for the owner for the reasons in
/// `waiting`. A green would be gone by the time the owner arms the PR,
/// because `main` moves, so the refresh proves it then, once. A tip that is a
/// record, as `recorded` says, was proven, and may be green, so a shorter list
/// would leave that green for the owner to arm, and only a proof may list what
/// merging it accepts. It lists `waiting` at `head`, unless the newest list
/// says that already. A PR that the owner armed before that list, as one the
/// refresh handed back, has its auto-merge turned off if the list says more
/// than they approved, so that arming it again approves the list.
pub fn leaves_unproven(
    gh: &Gh,
    number: u64,
    thread: Option<&str>,
    head: &str,
    waiting: &[String],
    recorded: bool,
) -> Result<bool, Problem> {
    if thread.is_none() || waiting.is_empty() || recorded {
        return Ok(false);
    }
    let said = posted_lists(gh, number)?
        .last()
        .is_some_and(|list| list.head == head && list.reasons == waiting);
    if !said {
        gh.comment_on_pr(
            number,
            &format!("{}\n{UNPROVEN}\n", acceptance(head, waiting)),
        )?;
    }
    hold_back(gh, number, "prepare", waiting)?;
    println!("prepare: PR {number} waits for the owner, because merging it accepts:");
    for reason in waiting {
        println!("- {reason}");
    }
    println!(
        "prepare: PR {number} isn't proven yet. The refresh proves it once the owner arms its auto-merge"
    );
    Ok(true)
}

/// Why the owner's approval, given by arming the PR at `armed`, doesn't cover
/// what a refresh's proof of `head` accepted, if it doesn't. A head that the
/// refresh found green, and so didn't prove, had its comment when the owner
/// armed it, because a proof that found something new turned auto-merge off.
pub fn proof_unapproved(
    gh: &Gh,
    number: u64,
    head: &str,
    proved: bool,
    armed: i64,
) -> Result<Option<String>, Problem> {
    if !proved {
        return Ok(None);
    }
    let lists = posted_lists(gh, number)?;
    let new = newly_accepted(&lists, head, armed);
    Ok((!new.is_empty()).then(|| {
        format!(
            "its proof accepts what the owner didn't approve: {}. Arming its auto-merge again approves it",
            new.join("; ")
        )
    }))
}

/// Why the owner's approval no longer stands for squashing `pr` at `head`,
/// which a refresh proved, if it doesn't. `now` is what GitHub says of the PR.
pub fn approval_lapsed(
    gh: &Gh,
    pr: &OpenPr,
    head: &str,
    now: &Armed,
) -> Result<Option<String>, Problem> {
    if let Err(why) = approval(now) {
        return Ok(Some(why));
    }
    if now.head != head {
        return Ok(Some(format!("its head moved from {head} to {}", now.head)));
    }
    let read = gh.pull_request(pr.number)?;
    // A green from an earlier proof can predate the review.
    if read.changes_requested {
        return Ok(Some("a review of it requested changes".to_string()));
    }
    // The label goes from the issues the refresh listed, and they are the
    // ones to close.
    if read.closing_issues != pr.closing_issues {
        return Ok(Some("the issue it closes changed".to_string()));
    }
    Ok(None)
}

/// What a merge by `refresh` checks just before the squash.
pub struct Armed {
    pub state: String,
    pub head: String,
    /// When auto-merge was armed, in seconds, if it is.
    pub auto_merge: Option<i64>,
}

/// The fields of a PR that `read_armed` reads.
pub const ARMED_FIELDS: &str = "state,headRefOid,autoMergeRequest";

/// What GitHub says of a PR's auto-merge, from its `ARMED_FIELDS`.
pub fn read_armed(value: &Json) -> Option<Armed> {
    Some(Armed {
        state: value.get("state")?.as_str()?.to_string(),
        head: value.get("headRefOid")?.as_str()?.to_string(),
        auto_merge: match value.get("autoMergeRequest")? {
            Json::Null => None,
            request => Some(work::seconds(request.get("enabledAt")?.as_str()?)?),
        },
    })
}

/// When the owner armed the PR, in seconds, by what GitHub says of it `now`,
/// or why their approval no longer stands for it.
pub fn approval(now: &Armed) -> Result<i64, String> {
    if now.state != "OPEN" {
        return Err(format!("it is {}", now.state));
    }
    now.auto_merge
        .ok_or_else(|| "its auto-merge was turned off".to_string())
}

pub struct Budget {
    pub key: String,
    pub name: String,
    pub target: Option<f64>,
    pub band: Option<Band>,
}

#[derive(Clone, Copy)]
pub struct Band {
    pub pct: f64,
    pub abs: f64,
}

impl Band {
    /// How far a value may rise past `base`: the larger of the band's
    /// percentage of the base and its absolute amount.
    pub fn allowance(self, base: f64) -> f64 {
        self.abs.max(base * self.pct / 100.0)
    }
}

const BUDGET_FIELDS: &[&str] = &["key", "name", "target", "band_pct", "band_abs"];

/// The budgets in `text`, the budget file, in its order. Which keys `bench.rs`
/// can measure is for it to say.
pub fn budgets_in(text: &str) -> Result<Vec<Budget>, String> {
    let mut seen = HashSet::new();
    let mut budgets = Vec::new();
    for table in toml::array_of_tables(text, "budget")? {
        let budget = read_budget(&table)?;
        if !seen.insert(budget.key.clone()) {
            return Err(format!("`{}` appears twice", budget.key));
        }
        budgets.push(budget);
    }
    Ok(budgets)
}

/// A budget with no band can't fail, so a field that is read as missing does
/// what removing it does.
fn read_budget(table: &Table) -> Result<Budget, String> {
    if let Some((field, _)) = table.entries().find(|(k, _)| !BUDGET_FIELDS.contains(k)) {
        return Err(format!("a budget has an unknown field `{field}`"));
    }
    let key = table.str("key").ok_or("a budget has no `key`")?;
    let name = table
        .str("name")
        .ok_or_else(|| format!("`{key}` has no `name`"))?;
    let pct = budget_number(table, "band_pct", key)?;
    let abs = budget_number(table, "band_abs", key)?;
    Ok(Budget {
        key: key.to_string(),
        name: name.to_string(),
        target: budget_number(table, "target", key)?,
        band: (pct.is_some() || abs.is_some()).then(|| Band {
            pct: pct.unwrap_or(0.0),
            abs: abs.unwrap_or(0.0),
        }),
    })
}

fn budget_number(table: &Table, field: &str, key: &str) -> Result<Option<f64>, String> {
    let Some(value) = table.get(field) else {
        return Ok(None);
    };
    let value = value
        .number()
        .ok_or_else(|| format!("`{field}` of `{key}` isn't a number"))?;
    if value < 0.0 {
        return Err(format!("`{field}` of `{key}` is negative"));
    }
    Ok(Some(value))
}

/// How many budgets with a target meet it, and how many have one. A budget
/// with no value yet isn't met.
pub fn met(budgets: &[Budget], values: &BTreeMap<String, f64>) -> (usize, usize) {
    let targets = budgets.iter().filter(|b| b.target.is_some()).count();
    (targets - missed(budgets, values).len(), targets)
}

/// A budget with a target that isn't met.
pub struct Missed<'a> {
    pub key: &'a str,
    pub name: &'a str,
    pub target: f64,
    pub value: Option<f64>,
}

/// The budgets that miss their targets, in the order of the budget file.
pub fn missed<'a>(budgets: &'a [Budget], values: &BTreeMap<String, f64>) -> Vec<Missed<'a>> {
    budgets
        .iter()
        .filter_map(|budget| {
            let target = budget.target?;
            let value = values.get(&budget.key).copied();
            (!value.is_some_and(|value| value < target)).then_some(Missed {
                key: &budget.key,
                name: &budget.name,
                target,
                value,
            })
        })
        .collect()
}

/// What the bench says of a budget it measured.
#[derive(Clone, Copy, PartialEq)]
pub enum Standing {
    /// The budget has no band, so nothing fails it.
    Recorded,
    Pass,
    /// Over its band, with a `Budget reason:` that says why it is worth it.
    Over,
    Fail,
}

impl Standing {
    pub fn word(self) -> &'static str {
        match self {
            Standing::Recorded => "recorded",
            Standing::Pass => "pass",
            Standing::Over => "over",
            Standing::Fail => "fail",
        }
    }
}

/// What the bench's measurements earn.
pub struct Judged {
    /// One for each row, in order.
    pub standings: Vec<Standing>,
    /// The `Budget reason:` that was read, because a value was over its band.
    pub reason: Option<String>,
    pub verdict: Verdict,
}

/// Whether the bench passes, from what it measured. A value over its band
/// fails it, unless the PR's body has a `Budget reason:` line. A merge passes
/// the body it read. Otherwise the body comes from this branch's open PR, and
/// it is read only when a value is over.
pub fn judge(root: &Path, pr_body: Option<&str>, rows: &[Row]) -> Result<Judged, Problem> {
    let over: Vec<bool> = rows
        .iter()
        .map(|row| {
            row.budget
                .band
                .zip(row.base)
                .is_some_and(|(band, base)| over_band(base, row.candidate, band))
        })
        .collect();
    let reason = match (over.contains(&true), pr_body) {
        (false, _) => None,
        (true, Some(body)) => base::reason_in(body),
        (true, None) => base::budget_reason(root)?,
    };
    let standings: Vec<Standing> = rows
        .iter()
        .zip(over)
        .map(
            |(row, over)| match (row.budget.band.is_some(), over, &reason) {
                (false, _, _) => Standing::Recorded,
                (true, false, _) => Standing::Pass,
                (true, true, Some(_)) => Standing::Over,
                (true, true, None) => Standing::Fail,
            },
        )
        .collect();
    let verdict = if standings.contains(&Standing::Fail) {
        Verdict::Fail
    } else {
        Verdict::Pass
    };
    Ok(Judged {
        standings,
        reason,
        verdict,
    })
}

/// Whether the candidate is worse than the base by more than the band allows.
fn over_band(base: f64, candidate: f64, band: Band) -> bool {
    candidate - base > band.allowance(base)
}

pub struct Scoring<'a> {
    pub number: u64,
    pub issue: u64,
    pub mode: Mode,
    pub thread: Option<&'a str>,
    pub pr: &'a PullRequest,
    /// What `Decision::Ready` says of the PR's owner actions.
    pub actions: &'a [String],
    pub gated: &'a str,
    /// The record whose budgets stand in for a bench.
    pub kept: Option<&'a Record>,
    /// The merge slot, when this process holds it, so that the proof's place
    /// comes ahead of every run that waits for one.
    pub slot: Option<&'a Hold>,
}

/// What the proof earned, and what merging it accepts.
pub struct Proof {
    pub record: Record,
    pub accepted: Vec<String>,
    /// The place the proof ran in, which a proof of the PR's own xtask keeps,
    /// unless a bench gave it up.
    pub place: Option<Hold>,
}

/// Runs the gate, the journey, and any bench on the rebased head, saying which
/// it is on, and returns the record they earn. If any check failed, the merge
/// must stop, and the reasons have been printed. `telling` hears what the
/// supervisor does: when the wait for a place and a shared hold of the
/// activity lock starts and ends, and when the bench's wait to hold the lock
/// alone does.
pub fn prove(
    tree: &Path,
    scoring: &Scoring,
    starting: &dyn Fn(&str),
    telling: &dyn Fn(u8) -> Result<(), Problem>,
) -> Result<Result<Proof, Failed>, Problem> {
    let Scoring {
        number, mode, pr, ..
    } = *scoring;
    let prepare = mode != Mode::Merge;
    let commit = base::find(tree)?
        .ok_or_else(|| Problem("there is no origin/main after the fetch".to_string()))?;
    let waiting = waits::reasons(tree, &commit, "HEAD", scoring.actions)?;
    if let Some(failed) = fails_early(tree, &commit, "HEAD", &waiting, number, &pr.body, mode)? {
        return Ok(Err(failed));
    }
    telling(WAITING)?;
    let place = lock::place(tree, scoring.slot)?;
    let mut hold = place.share()?;
    telling(SLOT)?;
    // What differs since the base's record decides what this proof can keep
    // of it, in place of running what earned it.
    let since = since_record(tree, &commit)?;
    let untested = since
        .as_ref()
        .filter(|(_, changed)| changed.iter().all(|path| covers(&UNTESTED, path)))
        .map(|(record, _)| record);
    let merging = Merging {
        prepare,
        starting,
        untested,
    };
    let score = match gate::check(tree, &mut hold, Some(&merging))? {
        (failed, Some(score)) if failed.is_empty() => score,
        (failed, _) => return Ok(Err(failed)),
    };
    // The base of a revert may be what doesn't build, and a revert puts back a
    // tree that was already measured.
    let revert = prepare && base::is_exact_revert(tree, &commit)?;
    let benched = !revert && scoring.kept.is_none() && budget_can_change(tree, &commit)?;
    // A bench asks for the activity lock as the journey starts, so that most
    // of its wait for other runs is over by the time its builds are done.
    let bench = if benched {
        let mut bench = lock::bench(tree)?;
        bench.ask()?;
        Some(bench)
    } else {
        None
    };
    let unwalked = since
        .as_ref()
        .filter(|(_, changed)| !changed.iter().any(|path| journey::reads(path)))
        .map(|(record, _)| record);
    let (passing, steps, walked) = match unwalked {
        Some(base) => {
            eprintln!(
                "journey: nothing it reads changed since the base's record, so no step ran, and the record keeps that record's counts. HARNESS.md says what it reads"
            );
            (base.passing, base.steps, false)
        }
        None => {
            starting("journey");
            let (passing, steps) = journey::count(tree)?;
            (passing, steps, true)
        }
    };
    let mut place = Some(hold.keep_place());
    if let Some(bench) = bench {
        // The bench holds the lock alone, and other runs can use the place
        // until then.
        place = None;
        starting("bench");
        // Having the lock started the timeout again, for this proof. The
        // bench's wait only stops it, so that the proof gets it once.
        let waiting = |waiting| telling(if waiting { WAITING } else { GOING });
        if bench::compare_with(tree, Some(&pr.body), bench, &waiting)? == Verdict::Fail {
            return Ok(Err(vec!["bench"]));
        }
    }
    let scores = Scores {
        proven: score.proven,
        promises: score.promises.len(),
        tested: untested.is_none(),
        passing,
        steps,
        walked,
    };
    let mut record = ledger::compose(
        tree,
        scoring.issue as usize,
        scoring.number as usize,
        scoring.gated,
        Some(&commit),
        scores,
    )?;
    if let Some(kept) = scoring.kept {
        // A pinned size is the same on every machine, so the rebased tree's
        // stands, and the bench's results are kept.
        let measured = kept
            .budgets
            .iter()
            .filter(|(key, _)| !bench::is_pinned(key));
        record
            .budgets
            .extend(measured.map(|(key, value)| (key.clone(), *value)));
        record.reason = kept.reason.clone();
    }
    let mut accepted = waiting;
    match compare_counts(tree, &commit, &record, scoring, benched)? {
        Ok(fell) => accepted.extend(fell),
        Err(failed) => return Ok(Err(failed)),
    }
    if revert {
        accepted
            .push("an exact revert, so it can remove checks, and the bench didn't run".to_string());
    }
    Ok(Ok(Proof {
        record,
        accepted,
        place,
    }))
}

/// What fails a proof before its gate runs, comparing `head` with `commit`:
/// under `merge`, a PR that waits for the owner for the reasons in `waiting`,
/// and a body without the `Hill: none, <reason>` line that the PR needs
/// whatever the proof finds. It says why on stderr.
pub fn fails_early(
    root: &Path,
    commit: &str,
    head: &str,
    waiting: &[String],
    number: u64,
    body: &str,
    mode: Mode,
) -> Result<Option<Failed>, Problem> {
    let mut failed = Failed::new();
    if mode == Mode::Merge && !waiting.is_empty() {
        for reason in waiting {
            eprintln!("owner: {reason}");
        }
        eprintln!(
            "owner: so the owner merges PR {number}. Run `cargo xtask prepare {number}` instead"
        );
        gate::record("owner", false, &mut failed);
        return Ok(Some(failed));
    }
    if declares_no_hill(body) {
        return Ok(None);
    }
    if has_hill_line(body) {
        eprintln!(
            "hills: the `Hill:` line of PR {number} gives no reason, so its body needs a `Hill: none, <reason>` line"
        );
    } else if !can_raise_a_count(root, commit, head)? {
        eprintln!(
            "hills: PR {number} changes only paths that no count comes from, so its body needs a `Hill: none, <reason>` line"
        );
    } else {
        return Ok(None);
    }
    gate::record("hill-line", false, &mut failed);
    Ok(Some(failed))
}

/// The spec count is compared by the gate. This compares the two that need the
/// journey and the bench, and then asks whether anything rose. Returns the
/// counts that fell and are allowed to, or the checks that the PR fails here.
///
/// When the bench ran, the base's budgets come from what it measured for the
/// base, so a loaded machine slows both builds alike. Otherwise they come from
/// the base's ledger record, as the candidate's do.
fn compare_counts(
    tree: &Path,
    commit: &str,
    record: &Record,
    scoring: &Scoring,
    benched: bool,
) -> Result<Result<Vec<String>, Failed>, Problem> {
    let budgets = bench::read_budgets(tree)?;
    let before = ledger::newest(tree, commit)?;
    let (proven, passing) = before
        .as_ref()
        .map_or((0, 0), |base| (base.proven, base.passing));
    let measured = if benched {
        ledger::measured_base(tree, scoring.gated, commit)?
    } else {
        None
    };
    let budgets_met =
        base_values(measured.as_ref(), before.as_ref()).map_or(0, |values| met(&budgets, values).0);
    let met_now = met(&budgets, &record.budgets).0;

    let mut failed = Failed::new();
    let mut accepted = Vec::new();
    if record.proven < proven {
        accepted.push(format!("spec fell from {proven} to {}", record.proven));
    }
    for (name, before, after) in [
        ("journey", passing, record.passing),
        ("budgets", budgets_met, met_now),
    ] {
        if after < before {
            eprintln!(
                "{name}: the count fell from {before} to {after}. Restore it, or hand the PR to the owner"
            );
            accepted.push(format!("{name} fell from {before} to {after}"));
        }
        gate::record(
            name,
            after >= before || scoring.mode != Mode::Merge,
            &mut failed,
        );
    }
    let rose = record.proven > proven || record.passing > passing || met_now > budgets_met;
    if !rose && !declares_no_hill(&scoring.pr.body) {
        eprintln!(
            "hills: no count rose, so the PR body needs a `Hill: none, <reason>` line, or a change that raises one"
        );
        gate::record("hill-line", false, &mut failed);
    }
    Ok(if failed.is_empty() {
        Ok(accepted)
    } else {
        Err(failed)
    })
}

/// The base's budget values: what this run's bench measured for it, or else
/// its ledger record. A budget the bench couldn't measure for the base has no
/// value, so it isn't met, whatever the record says.
fn base_values<'a>(
    measured: Option<&'a BTreeMap<String, f64>>,
    before: Option<&'a Record>,
) -> Option<&'a BTreeMap<String, f64>> {
    measured.or(before.map(|base| &base.budgets))
}

fn declares_no_hill(body: &str) -> bool {
    body.lines()
        .filter_map(|line| line.trim().strip_prefix("Hill: none,"))
        .any(|reason| !reason.trim().is_empty())
}

/// Whether the body has a `Hill:` line, which `declares_no_hill` may not take.
fn has_hill_line(body: &str) -> bool {
    body.lines().any(|line| line.trim().starts_with("Hill:"))
}

/// What no test reads: a path, or a directory that ends in `/`. A proof of a
/// change to nothing else runs no test. A test fails while a test names one of
/// them where it reads the tree. `HARNESS.md` isn't one, because a test of
/// `waits.rs` reads it.
const UNTESTED: [&str; 3] = [".github/", "AGENTS.md", "harness/tasks/"];

/// What no count is read from, besides what no test reads.
const NO_COUNT: [&str; 2] = ["HARNESS.md", "xtask/tests/"];

/// Whether one of `entries`, each a path or a directory that ends in `/`, is
/// `path` or holds it.
pub fn covers(entries: &[&str], path: &str) -> bool {
    entries
        .iter()
        .any(|entry| path == *entry || (entry.ends_with('/') && path.starts_with(entry)))
}

/// The paths that differ between two commits.
fn changed(root: &Path, from: &str, to: &str) -> Result<Vec<String>, Problem> {
    let listing = base::git_text(
        root,
        &["diff", "--name-only", "--no-renames", "-z", from, to],
    )?;
    Ok(listing
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// The base's record, and what differs between the commit that wrote it and
/// the rebased head. The newest record that can be a floor is the one read, and
/// anything that merged after it without one is in the difference.
fn since_record(tree: &Path, commit: &str) -> Result<Option<(Record, Vec<String>)>, Problem> {
    let Some((record, written)) = ledger::newest_held(tree, commit)? else {
        return Ok(None);
    };
    let changed = changed(tree, &written, "HEAD")?;
    Ok(Some((record, changed)))
}

/// Whether `head` changes a path that a count can come from.
fn can_raise_a_count(root: &Path, commit: &str, head: &str) -> Result<bool, Problem> {
    Ok(changed(root, commit, head)?
        .iter()
        .any(|path| !covers(&UNTESTED, path) && !covers(&NO_COUNT, path)))
}

/// Whether the change can move a budget: the product's code, what it is built
/// from, how it is built, what it boots, how a budget is measured, or how
/// what was measured is judged.
fn budget_can_change(tree: &Path, commit: &str) -> Result<bool, Problem> {
    Ok(changed(tree, commit, "HEAD")?
        .iter()
        .any(|path| affects_a_budget(path)))
}

/// The packages under `crates/` that `ap` and `fake-harness` are built from,
/// which the bench builds. A test fails while a package is on neither list,
/// or while this one isn't what they are built from.
#[cfg(test)]
const BENCHED: [&str; 13] = [
    "acp",
    "agentfile",
    "ap",
    "erofs",
    "extensions",
    "fake-harness",
    "git",
    "guest",
    "net",
    "netstack",
    "share",
    "store",
    "vmm",
];
/// The packages under `crates/` that neither is built from.
const NOT_BENCHED: [&str; 8] = [
    "compositor",
    "control",
    "counting-alloc",
    "fake-upstream",
    "fake-vm",
    "fuzz",
    "t1",
    "t2",
];

/// A path under `crates/` affects a budget unless it is in a package's
/// `tests/`, or in a package that `NOT_BENCHED` names. A package on neither
/// list does, until a test puts it on one.
fn affects_a_budget(path: &str) -> bool {
    if let Some(inside) = path.strip_prefix("crates/") {
        let (package, rest) = inside.split_once('/').unwrap_or((inside, ""));
        return !NOT_BENCHED.contains(&package) && !rest.starts_with("tests/");
    }
    covers(
        &[
            ".cargo/",
            "guest/kernel/",
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            "harness/budgets.toml",
            "xtask/src/accepts.rs",
            "xtask/src/bench.rs",
        ],
        path,
    )
}

/// Whether the PR changes the xtask that proves it. Its tests aren't part of
/// it, and the gate runs them either way.
fn changes_xtask(tree: &Path, main: &str) -> Result<bool, Problem> {
    let args = [
        "diff",
        "--name-only",
        main,
        "HEAD",
        "--",
        "xtask/",
        ":(exclude)xtask/tests/",
    ];
    Ok(!base::git_text(tree, &args)?.trim().is_empty())
}

impl Proof {
    /// This proof, by the PR's own xtask, after `main`'s. Its record is the
    /// one kept, and it names what `main`'s xtask accepted that it didn't.
    pub fn after(mut self, mains: Proof) -> Proof {
        for item in mains.accepted {
            if !self.accepted.contains(&item) {
                self.accepted.push(format!("{BY_MAINS}{item}"));
            }
        }
        self
    }
}

/// Whether the PR's own xtask proves it too, after `main`'s. The xtask of the
/// rebased tree is what measures `main` after the merge. An exact revert puts
/// back an xtask that was already measured, and that may not know how to
/// `prove`.
pub fn proves_with_its_own(tree: &Path, main: &str, mode: Mode) -> Result<bool, Problem> {
    Ok(changes_xtask(tree, main)? && !(mode != Mode::Merge && base::is_exact_revert(tree, main)?))
}

#[cfg(test)]
mod tests {
    use super::{
        BENCHED, Band, Listed, NOT_BENCHED, Posted, UNTESTED, acceptance, acceptances,
        affects_a_budget, approved, covers, over_band, unapproved,
    };
    use crate::{score, workspace};
    use std::fs;
    use std::path::{Component, Path, PathBuf};

    const OWNER: &str = "o";

    #[test]
    fn the_band_is_whichever_is_larger() {
        let band = Band {
            pct: 20.0,
            abs: 2.0,
        };
        assert!(!over_band(100.0, 120.0, band));
        assert!(over_band(100.0, 120.5, band));
        assert!(!over_band(1.0, 3.0, band));
        assert!(over_band(1.0, 3.5, band));
    }

    #[test]
    fn getting_faster_is_never_over() {
        let band = Band { pct: 0.0, abs: 0.0 };
        assert!(!over_band(10.0, 1.0, band));
        assert!(!over_band(10.0, 10.0, band));
        assert!(over_band(10.0, 10.5, band));
    }

    #[test]
    fn only_what_ap_and_the_fake_harness_are_built_from_can_change_a_budget() {
        for path in [
            "crates/ap/src/main.rs",
            "crates/ap/Cargo.toml",
            "crates/ap/build.rs",
            "crates/fake-harness/src/main.rs",
            "crates/git/src/lib.rs",
            "crates/vmm/src/tests.rs",
            "crates/new/src/lib.rs",
            "Cargo.lock",
            "xtask/src/accepts.rs",
            "xtask/src/bench.rs",
        ] {
            assert!(affects_a_budget(path), "{path}");
        }
        for path in [
            "crates/ap/tests/run.rs",
            "crates/git/tests/data/pack",
            "crates/t1/src/lib.rs",
            "crates/t2/tests/claude.rs",
            "crates/fuzz/src/lib.rs",
            "crates/fake-upstream/src/main.rs",
            "crates/fake-vm/Cargo.toml",
            "xtask/src/merge.rs",
            "docs.txt",
        ] {
            assert!(!affects_a_budget(path), "{path}");
        }
    }

    /// A new package has to be put on one side of the rule.
    #[test]
    fn every_package_under_crates_is_benched_or_not() {
        let root = crate::workspace::root().unwrap();
        let crates = root.join("crates");
        let mut named = 0;
        for package in crate::workspace::packages(&root).unwrap() {
            let Ok(directory) = package.directory.strip_prefix(&crates) else {
                continue;
            };
            let directory = directory.to_string_lossy();
            let sides = [
                BENCHED.contains(&&*directory),
                NOT_BENCHED.contains(&&*directory),
            ];
            assert_eq!(
                sides.iter().filter(|side| **side).count(),
                1,
                "`crates/{directory}` must be in exactly one of `BENCHED` and `NOT_BENCHED`"
            );
            named += 1;
        }
        assert_eq!(named, BENCHED.len() + NOT_BENCHED.len());
    }

    /// A new dependency of either moves a package onto the benched side.
    #[test]
    fn the_benched_packages_are_what_ap_and_the_fake_harness_are_built_from() {
        assert_eq!(
            crate::journey::tests::built_from(&["ap", "fake-harness"]),
            BENCHED,
            "`BENCHED` must be what `ap` and `fake-harness` are built from"
        );
    }

    #[test]
    fn a_path_on_the_untested_list_is_one_of_them_or_under_one() {
        for path in [
            ".github/workflows/x.yml",
            "AGENTS.md",
            "harness/tasks/worker.md",
        ] {
            assert!(covers(&UNTESTED, path), "{path}");
        }
        for path in [
            "HARNESS.md",
            "AGENTS.md.orig",
            "crates/ap/AGENTS.md",
            "harness/tasks.md",
            "harness/journey.toml",
            "SPEC.md",
        ] {
            assert!(!covers(&UNTESTED, path), "{path}");
        }
    }

    /// The scan finds that a test of `waits.rs` reads `HARNESS.md`.
    #[test]
    fn no_test_reads_a_path_on_the_untested_list() {
        let read = read_by_tests();
        assert!(
            read.contains(&("xtask/src/waits.rs".to_string(), "HARNESS.md".to_string())),
            "{read:?}"
        );
        for (file, path) in read {
            // A directory that holds one is read when it is walked, but the
            // root is where every test starts.
            let holds = |entry: &&str| !path.is_empty() && entry.starts_with(&format!("{path}/"));
            assert!(
                !covers(&UNTESTED, &path) && !UNTESTED.iter().any(holds),
                "`{file}` reads `{path}`, so `UNTESTED` mustn't name it"
            );
        }
    }

    /// Each file in the workspace, and each path in the tree that it can read
    /// in a test. A test reads the tree from a path that `workspace::root()`,
    /// `CARGO_MANIFEST_DIR`, `include_str!`, or `include_bytes!` starts, or
    /// from its package's directory, where it runs, with `..`. So each string
    /// in a function whose code names one of them is taken as a path from the
    /// root, from its package, and from its file's directory, and so is a
    /// string that starts with `..` anywhere. A function that reads through a
    /// helper or a constant that another function or the module holds isn't
    /// seen, because many tests name these paths in the trees they make.
    fn read_by_tests() -> Vec<(String, String)> {
        let root = workspace::root().unwrap().canonicalize().unwrap();
        let mut read = Vec::new();
        for package in workspace::packages(&root).unwrap() {
            for file in score::rust_files(&package.directory).unwrap() {
                let text = fs::read_to_string(&file).unwrap();
                let shown = file.strip_prefix(&root).unwrap().display().to_string();
                for (code, strings) in functions(&text) {
                    let reaches = code.contains("workspace::root(")
                        || code.contains("include_str!(")
                        || code.contains("include_bytes!(")
                        || strings.contains(&"CARGO_MANIFEST_DIR");
                    let directories = [&root, &package.directory, file.parent().unwrap()];
                    for string in strings.iter().filter(|s| !s.contains(char::is_whitespace)) {
                        // `concat!` puts a string that starts with `/` after a
                        // directory.
                        let string = string.trim_start_matches('/');
                        if !reaches && !string.starts_with("..") {
                            continue;
                        }
                        read.extend(
                            directories
                                .iter()
                                .filter_map(|directory| inside(&root, &directory.join(string)))
                                .map(|path| (shown.clone(), path)),
                        );
                    }
                }
            }
        }
        read
    }

    #[test]
    fn the_scanner_reads_strings_raw_strings_and_code_apart() {
        let text = concat!(
            "const A: &str = r##\"\nfn not_one() {}\n\"# \"##;\n",
            "fn a() {\n",
            "    // \"not\" a string\n",
            "    /* nor \" this */\n",
            "    let c = ['\"', '\\\"'];\n",
            "    f(\"x\\\"y\", r#\"z\"w\"#);\n",
            "}\n",
            "pub(crate) fn b() {}\n",
        );
        let functions = functions(text);
        assert_eq!(functions.len(), 3, "{functions:?}");
        assert_eq!(functions[0].1, ["\nfn not_one() {}\n\"# "]);
        let (code, strings) = &functions[1];
        assert_eq!(strings, &["x\\\"y", "z\"w"]);
        assert!(code.contains("f(, );"), "{code}");
        assert!(!code.contains("nor"), "{code}");
        assert_eq!(functions[2].0, "pub(crate) fn b() {}\n");
        let root = Path::new("/r");
        assert_eq!(
            inside(root, Path::new("/r/xtask/../AGENTS.md")).unwrap(),
            "AGENTS.md"
        );
        assert_eq!(inside(root, Path::new("/r/..")), None);
    }

    /// Each function in `text`, from the line that starts it to the next, and
    /// what comes before the first: its code with its strings and comments
    /// left out, and its strings as they are written, escapes and all. A line
    /// inside a string or a comment starts no function.
    fn functions(text: &str) -> Vec<(String, Vec<&str>)> {
        let starts = |line: &str| {
            line.split_whitespace()
                .find(|word| {
                    !word.starts_with("pub") && !["async", "const", "unsafe"].contains(word)
                })
                .is_some_and(|word| word == "fn")
        };
        let mut functions = vec![(String::new(), Vec::new())];
        let mut rest = text;
        let mut line_start = true;
        while let Some(c) = rest.chars().next() {
            if line_start && starts(rest.split('\n').next().unwrap_or("")) {
                functions.push((String::new(), Vec::new()));
            }
            let (code, strings) = functions.last_mut().unwrap();
            line_start = false;
            let hashes = rest
                .strip_prefix('r')
                .map(|raw| raw.len() - raw.trim_start_matches('#').len());
            if rest.starts_with("//") {
                rest = rest.find('\n').map_or("", |end| &rest[end..]);
            } else if let Some(comment) = rest.strip_prefix("/*") {
                rest = comment.find("*/").map_or("", |end| &comment[end + 2..]);
            } else if rest.starts_with("'\"'") {
                rest = &rest[3..];
            } else if rest.starts_with("'\\\"'") {
                rest = &rest[4..];
            } else if let Some(hashes) = hashes.filter(|n| rest[1 + n..].starts_with('"')) {
                let raw = &rest[2 + hashes..];
                let end = format!("\"{}", "#".repeat(hashes));
                let close = raw.find(&end).unwrap_or(raw.len());
                strings.push(&raw[..close]);
                rest = raw.get(close + end.len()..).unwrap_or("");
            } else if let Some(plain) = rest.strip_prefix('"') {
                let mut close = plain.len();
                let mut escaped = false;
                for (at, c) in plain.char_indices() {
                    match c {
                        '\\' if !escaped => escaped = true,
                        '"' if !escaped => {
                            close = at;
                            break;
                        }
                        _ => escaped = false,
                    }
                }
                strings.push(&plain[..close]);
                rest = plain.get(close + 1..).unwrap_or("");
            } else {
                code.push(c);
                line_start = c == '\n';
                rest = &rest[c.len_utf8()..];
            }
        }
        functions
    }

    /// `path` from `root`, with each `..` taken, when it is inside.
    fn inside(root: &Path, path: &Path) -> Option<String> {
        let mut resolved = PathBuf::new();
        for component in path.components() {
            match component {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::CurDir => {}
                other => resolved.push(other),
            }
        }
        Some(resolved.strip_prefix(root).ok()?.to_str()?.to_string())
    }

    fn reasons(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    /// A comment that the owner posted at `posted`, and never edited.
    fn posted((posted, body): (i64, String)) -> Posted {
        Posted {
            author: OWNER.to_string(),
            posted,
            edited: posted,
            body,
        }
    }

    #[test]
    fn each_acceptance_comment_is_read_with_its_head_and_reasons() {
        let first = acceptance(
            "aaa",
            &reasons(&["it changes `x`", "journey fell from 2 to 1"]),
        );
        let second = acceptance("bbb", &reasons(&["spec fell from 3 to 2"]));
        let other = "The refresh couldn't prove this PR: Failed: lint\n\n- a list\n";
        let quoted = "> Merging this PR at `ccc` accepts:\n";
        let someone_elses = acceptance("ddd", &reasons(&["it changes `y`"]));
        let comments = [
            first,
            other.to_string(),
            second,
            quoted.to_string(),
            someone_elses,
        ];
        let mut comments: Vec<Posted> = (1..).zip(comments).map(posted).collect();
        comments[4].author = "mallory".to_string();
        let listed = |posted, head: &str, items: &[&str]| Listed {
            posted,
            edited: posted,
            head: head.to_string(),
            reasons: reasons(items),
        };
        assert_eq!(
            acceptances(&comments, OWNER),
            [
                listed(1, "aaa", &["it changes `x`", "journey fell from 2 to 1"]),
                listed(3, "bbb", &["spec fell from 3 to 2"]),
            ]
        );
        assert!(acceptances(&[], OWNER).is_empty());
    }

    /// The owner could read only a list posted before they armed the PR.
    #[test]
    fn arming_approves_the_newest_list_posted_before_it() {
        let lists = acceptances(
            &[
                posted((10, acceptance("aaa", &reasons(&["it changes `x`"])))),
                posted((20, acceptance("bbb", &reasons(&["it changes `y`"])))),
            ],
            OWNER,
        );
        assert_eq!(approved(&lists, 10), None);
        assert_eq!(
            approved(&lists, 11),
            Some(&reasons(&["it changes `x`"])[..])
        );
        assert_eq!(
            approved(&lists, 20),
            Some(&reasons(&["it changes `x`"])[..])
        );
        assert_eq!(
            approved(&lists, 21),
            Some(&reasons(&["it changes `y`"])[..])
        );
    }

    /// What a list said when the owner armed the PR is gone once it changes.
    #[test]
    fn a_list_edited_after_arming_approves_nothing() {
        let mut edited = posted((20, acceptance("bbb", &reasons(&["it changes `y`"]))));
        edited.edited = 25;
        let lists = acceptances(
            &[
                posted((10, acceptance("aaa", &reasons(&["it changes `x`"])))),
                edited,
            ],
            OWNER,
        );
        assert_eq!(approved(&lists, 21), None);
        assert_eq!(approved(&lists, 25), None);
        assert_eq!(
            approved(&lists, 26),
            Some(&reasons(&["it changes `y`"])[..])
        );
    }

    #[test]
    fn only_what_the_approval_did_not_cover_is_new() {
        let accepted = reasons(&["it changes `x`", "journey fell from 9 to 8"]);
        assert_eq!(unapproved(None, &accepted), accepted);
        assert!(unapproved(Some(&accepted), &accepted).is_empty());
        let fewer = reasons(&["journey fell from 9 to 8"]);
        let more = reasons(&[
            "journey fell from 9 to 8",
            "it changes `y`",
            "it changes `x`",
        ]);
        assert!(unapproved(Some(&more), &fewer).is_empty());
        assert_eq!(
            unapproved(Some(&fewer), &accepted),
            reasons(&["it changes `x`"])
        );
        // A fall as big on a newer `main` is the same fall, and a bigger one
        // isn't.
        let approved = reasons(&["journey fell from 9 to 8"]);
        assert!(unapproved(Some(&approved), &reasons(&["journey fell from 10 to 9"])).is_empty());
        let further = reasons(&["journey fell from 9 to 7"]);
        assert_eq!(unapproved(Some(&approved), &further), further);
        let other = reasons(&["spec fell from 9 to 8"]);
        assert_eq!(unapproved(Some(&approved), &other), other);
        // Which xtask found it doesn't matter.
        let mains = reasons(&["by `main`'s xtask, journey fell from 9 to 8"]);
        assert!(unapproved(Some(&approved), &mains).is_empty());
        assert!(unapproved(Some(&mains), &approved).is_empty());
    }
}
