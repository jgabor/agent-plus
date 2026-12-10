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
use crate::gate::{self, Failed, Merging, Tested};
use crate::json::{self, Json};
use crate::ledger::{self, Record, Scores};
use crate::lock::Hold;
use crate::merge::{GOING, SLOT, WAITING};
use crate::score::{self, Score};
use crate::testrun::Results;
use crate::toml::{self, Table};
use crate::{Problem, Verdict, base, bench, journey, lock, waits, work};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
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
    if let Some((kind, line)) = to11y_leak(&pr.body) {
        return refused(format!(
            "the body of PR {number} appears to leak {kind} on line {line}, which `harness/tasks/worker.md` forbids. Remove any usage figure, plan name, or reset time from the PR body, and run again"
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

/// Proves a stack of PRs, each rebased onto the one before it, and the first
/// onto `main`, with the top, the last, at the tree's HEAD. The gate, the
/// journey, and any bench run once, on the top, in the top's place, saying
/// which they are on. Then each PR is judged against the level below it, as
/// one PR is judged against `main`, so that each count that moves is pinned on
/// the PR that moved it, and each PR gets its own record and its own list of
/// what merging it accepts. A merge proves a stack of one. If any check
/// failed, the merge must stop, and the reasons have been printed. `telling`
/// hears what the supervisor does: when the wait for a place and a shared hold
/// of the activity lock starts and ends, and when the bench's wait to hold the
/// lock alone does.
pub fn prove(
    tree: &Path,
    stack: &[Scoring],
    starting: &dyn Fn(&str),
    telling: &dyn Fn(u8) -> Result<(), Problem>,
) -> Result<Result<Vec<Proof>, Failed>, Problem> {
    let stack = Stack::read(tree, stack)?;
    let top = stack.top();
    let prepare = top.mode != Mode::Merge;
    let mut failed = Failed::new();
    for level in &stack.levels {
        stack.introduce(level);
        let Scoring {
            number,
            pr,
            mode,
            gated,
            ..
        } = *level.scoring;
        let below = &level.below;
        let early = fails_early(tree, below, gated, &level.waiting, number, &pr.body, mode)?;
        failed.extend(early.into_iter().flatten());
    }
    if !failed.is_empty() {
        return Ok(Err(failed));
    }
    telling(WAITING)?;
    let place = lock::place(tree, top.slot)?;
    let mut hold = place.share()?;
    telling(SLOT)?;
    let merging = Merging {
        starting,
        untested: stack.untested(),
    };
    let (mut failed, tested) = gate::check(tree, &mut hold, Some(&merging))?;
    let Some(tested) = tested else {
        gate::conclude(&failed);
        return Ok(Err(failed));
    };
    let judged = stack.judge_spec(tree, tested, prepare)?;
    failed.extend(judged.iter().flat_map(|(_, own)| own));
    gate::conclude(&failed);
    if !failed.is_empty() {
        return Ok(Err(failed));
    }
    // The base of a revert may be what doesn't build, and a revert puts back a
    // tree that was already measured.
    let revert = prepare && base::is_exact_revert(tree, &stack.main)?;
    let benched = !revert && top.kept.is_none() && stack.bencher.is_some();
    // A bench asks for the activity lock as the journey starts, so that most
    // of its wait for other runs is over by the time its builds are done.
    let bench = if benched {
        let mut bench = lock::bench(tree)?;
        bench.ask()?;
        Some(bench)
    } else {
        None
    };
    let walked = if stack.walker.is_some() {
        starting("journey");
        Some(journey::count(tree)?)
    } else {
        eprintln!(
            "journey: nothing it reads changed since the base's record, so no step ran, and the record keeps that record's counts. HARNESS.md says what it reads"
        );
        None
    };
    let mut place = Some(hold.keep_place());
    if let (Some(bench), Some(bencher)) = (bench, stack.bencher) {
        // The bench holds the lock alone, and other runs can use the place
        // until then.
        place = None;
        starting("bench");
        // Having the lock started the timeout again, for this proof. The
        // bench's wait only stops it, so that the proof gets it once.
        let waiting = |waiting| telling(if waiting { WAITING } else { GOING });
        let body = &stack.levels[bencher].scoring.pr.body;
        if bench::compare_with(tree, Some(body), bench, &waiting)? == Verdict::Fail {
            return Ok(Err(vec!["bench"]));
        }
    }
    let scores: Vec<Score> = judged.into_iter().map(|(score, _)| score).collect();
    let mut proofs = stack.judge_counts(tree, &scores, walked, benched, revert)?;
    if let Ok(Some(top)) = proofs.as_mut().map(|proofs| proofs.last_mut()) {
        top.place = place;
    }
    Ok(proofs)
}

/// A PR on its level of a stack.
struct Level<'s, 'a> {
    scoring: &'s Scoring<'a>,
    /// The level below it: `main` under the first PR, and the PR before it
    /// under each other.
    below: String,
    /// Each reason that it waits for the owner, from its own diff and body.
    waiting: Vec<String>,
}

/// PRs stacked to be proven together, and what each one's own diff changed.
struct Stack<'s, 'a> {
    levels: Vec<Level<'s, 'a>>,
    /// The commit under the first PR.
    main: String,
    /// The base's record, which the first PR is judged against.
    base: Option<Record>,
    /// Whether no level changed what a test reads since the base's record.
    untested: bool,
    /// The place in the stack of the one PR that changed what the journey
    /// reads, if one did. The journey's count on the top is its count, and
    /// that of each PR above it.
    walker: Option<usize>,
    /// The place of the one PR whose diff can change a budget, if one can,
    /// whose budgets the bench measures on the top, as the walker's journey.
    bencher: Option<usize>,
}

impl<'s, 'a> Stack<'s, 'a> {
    /// Reads what each PR's own diff changes, and refuses a stack that can't
    /// be proven together, as `sorted` says.
    fn read(tree: &Path, stack: &'s [Scoring<'a>]) -> Result<Stack<'s, 'a>, Problem> {
        Stack::sorted(tree, stack)?.map_err(Problem)
    }

    /// Reads what each PR's own diff changes. Only `merge` proves more than one
    /// PR at once, and a stack where two PRs change what the journey reads, or
    /// two can change a budget, can't be proven together, because what the
    /// top measures can't be pinned on either. Says why, if it can't.
    fn sorted(
        tree: &Path,
        stack: &'s [Scoring<'a>],
    ) -> Result<Result<Stack<'s, 'a>, String>, Problem> {
        if stack.is_empty() {
            return Err(Problem("there is no PR to prove".to_string()));
        }
        if stack.len() > 1 && stack.iter().any(|scoring| scoring.mode != Mode::Merge) {
            return Ok(Err(
                "only `merge` proves more than one PR at once".to_string()
            ));
        }
        let main = base::find(tree)?
            .ok_or_else(|| Problem("there is no origin/main after the fetch".to_string()))?;
        let held = ledger::newest_held(tree, &main)?;
        // The first PR's change, as the journey and the tests see it, runs
        // from the commit that holds the base's record, so a change that
        // merged after that record, with no record of its own, is in it. With
        // no such record, anything may have changed.
        let mut since = held.as_ref().map(|(_, written)| written.clone());
        let mut below = main.clone();
        let mut levels = Vec::new();
        let mut untested = true;
        let (mut walkers, mut benchers) = (Vec::new(), Vec::new());
        for (at, scoring) in stack.iter().enumerate() {
            let waiting = waits::reasons(tree, &below, scoring.gated, scoring.actions)?;
            let read = match &since {
                Some(from) => Some(changed(tree, from, scoring.gated)?),
                None => None,
            };
            let reads = |what: &dyn Fn(&str) -> bool| {
                read.as_ref()
                    .is_none_or(|paths| paths.iter().any(|path| what(path)))
            };
            untested &= !reads(&|path| !covers(&UNTESTED, path));
            if reads(&journey::reads) {
                walkers.push(at);
            }
            let own = changed(tree, &below, scoring.gated)?;
            if own.iter().any(|path| affects_a_budget(path)) {
                benchers.push(at);
            }
            levels.push(Level {
                scoring,
                below,
                waiting,
            });
            below = scoring.gated.to_string();
            since = Some(below.clone());
        }
        let place = |places: &[usize], what: &str| match places {
            [] => Ok(None),
            [one] => Ok(Some(*one)),
            [first, second, ..] => Err(format!(
                "PRs {} and {} each {what}, so what the top of their stack measures can't be pinned on either. Prove them apart",
                stack[*first].number, stack[*second].number
            )),
        };
        let places = place(&walkers, "change what the journey reads")
            .and_then(|walker| Ok((walker, place(&benchers, "can change a budget")?)));
        Ok(places.map(|(walker, bencher)| Stack {
            levels,
            main,
            base: held.map(|(record, _)| record),
            untested,
            walker,
            bencher,
        }))
    }

    fn top(&self) -> &'s Scoring<'a> {
        self.levels.last().expect("a stack has a PR").scoring
    }

    /// The base's record, when no test needs to run, so that its spec counts
    /// stand.
    fn untested(&self) -> Option<&Record> {
        self.base.as_ref().filter(|_| self.untested)
    }

    /// Names the PR whose judgment follows, in a stack of more than one.
    fn introduce(&self, level: &Level) {
        if self.levels.len() > 1 {
            eprintln!(
                "stack: PR {}, against the level below it",
                level.scoring.number
            );
        }
    }

    /// Scores each level, and judges it against the level below it: no check
    /// that the level below has may go, and the spec count may not fall. The
    /// top's score is the gate's. Each other level's is its own tree's, scored
    /// with the top's test results, and its spec findings are judged too.
    /// Returns each level's score, and the checks it failed, in order.
    fn judge_spec(
        &self,
        tree: &Path,
        tested: Tested,
        prepare: bool,
    ) -> Result<Vec<(Score, Failed)>, Problem> {
        let Tested {
            score: top,
            results,
        } = tested;
        let mut floor = self.base.as_ref().map_or(0, |base| base.proven);
        let (last, lower) = self.levels.split_last().expect("a stack has a PR");
        let mut judged = Vec::new();
        for level in lower {
            self.introduce(level);
            let mut failed = Failed::new();
            let score = score_at(tree, level.scoring.gated, results.as_ref(), top.proven)?;
            score::report_findings(&score);
            gate::record("spec", score.findings.is_empty(), &mut failed);
            gate::compare_with(tree, &score, &level.below, floor, prepare, &mut failed)?;
            floor = score.proven;
            judged.push((score, failed));
        }
        self.introduce(last);
        let mut failed = Failed::new();
        gate::compare_with(tree, &top, &last.below, floor, prepare, &mut failed)?;
        judged.push((top, failed));
        Ok(judged)
    }

    /// The record of the PR at `at`, with its own level's counts and the
    /// base's budgets, and the pinned sizes of its own tree if `pinned`.
    fn compose(
        &self,
        tree: &Path,
        at: usize,
        score: &Score,
        walked: Option<(usize, usize)>,
        pinned: bool,
    ) -> Result<Record, Problem> {
        let level = &self.levels[at];
        let (passing, steps, walked) = self.journey_of(at, walked);
        let scores = Scores {
            proven: score.proven,
            promises: score.promises.len(),
            tested: pinned,
            passing,
            steps,
            walked,
        };
        let scoring = level.scoring;
        let (issue, number) = (scoring.issue as usize, scoring.number as usize);
        ledger::compose(
            tree,
            issue,
            number,
            scoring.gated,
            Some(&level.below),
            scores,
        )
    }

    /// A PR's journey count, and whether a step ran for it. The PR that
    /// changed what the journey reads, and each PR above it, get the top's,
    /// which `walked` holds when the journey ran. The rest keep the base's.
    fn journey_of(&self, at: usize, walked: Option<(usize, usize)>) -> (usize, usize, bool) {
        match (self.walker, walked) {
            (Some(walker), Some((passing, steps))) if at >= walker => (passing, steps, true),
            _ => self
                .base
                .as_ref()
                .map_or((0, 0, false), |base| (base.passing, base.steps, false)),
        }
    }

    /// Gives each PR its record, with its own level's spec score, and judges
    /// its counts against the level below it. The PR that can change a
    /// budget, and each PR above it, get the top's budgets, with what the
    /// bench measured there, and the rest keep the base's. Each gets the top's
    /// pinned sizes, because the top's tests fetched the pinned files, and a
    /// level below may pin files that the tree doesn't hold.
    fn judge_counts(
        &self,
        tree: &Path,
        scores: &[Score],
        walked: Option<(usize, usize)>,
        benched: bool,
        revert: bool,
    ) -> Result<Result<Vec<Proof>, Failed>, Problem> {
        let budgets = bench::read_budgets(tree)?;
        let bencher = self.bencher.filter(|_| benched);
        let measured_base = if benched {
            ledger::measured_base(tree, self.top().gated, &self.main)?
        } else {
            None
        };
        let (top_score, lower) = scores.split_last().expect("a stack has a PR");
        let mut top = self.compose(tree, lower.len(), top_score, walked, !self.untested)?;
        if let Some(kept) = self.top().kept {
            // A pinned size is the same on every machine, so the rebased
            // tree's stands, and the bench's results are kept.
            let measured = kept
                .budgets
                .iter()
                .filter(|(key, _)| !bench::is_pinned(key));
            top.budgets
                .extend(measured.map(|(key, value)| (key.clone(), *value)));
            top.reason = kept.reason.clone();
        }
        let mut records = Vec::new();
        for (at, score) in lower.iter().enumerate() {
            let mut record = self.compose(tree, at, score, walked, false)?;
            record.tested = !self.untested;
            let measured = bencher.is_some_and(|bencher| at >= bencher);
            let taken = (top.budgets.iter()).filter(|(key, _)| measured || bench::is_pinned(key));
            record
                .budgets
                .extend(taken.map(|(key, value)| (key.clone(), *value)));
            if measured {
                record.reason = top.reason.clone();
            }
            records.push(record);
        }
        records.push(top);
        let mut lists = Vec::new();
        let mut failed = Failed::new();
        for (at, (level, record)) in self.levels.iter().zip(&records).enumerate() {
            self.introduce(level);
            let below = match at.checked_sub(1) {
                Some(under) => records.get(under),
                None => self.base.as_ref(),
            };
            let measured = measured_base.as_ref().filter(|_| bencher == Some(at));
            match compare_counts(&budgets, below, measured, record, level.scoring) {
                Ok(fell) => {
                    let mut accepted = level.waiting.clone();
                    accepted.extend(fell);
                    if revert {
                        accepted.push(
                            "an exact revert, so it can remove checks, and the bench didn't run"
                                .to_string(),
                        );
                    }
                    lists.push(accepted);
                }
                Err(own) => failed.extend(own),
            }
        }
        if !failed.is_empty() {
            return Ok(Err(failed));
        }
        let proofs = records.into_iter().zip(lists);
        Ok(Ok(proofs
            .map(|(record, accepted)| Proof {
                record,
                accepted,
                place: None,
            })
            .collect()))
    }
}

/// Where a level below the top of a stack is checked out, to be scored.
const LEVEL: &str = "target/xtask-level";

/// The spec score of `commit`'s own tree, with the test results of the top of
/// its stack. With no results, because no test ran, it keeps `proven`, the
/// top's count, which is the base's.
fn score_at(
    tree: &Path,
    commit: &str,
    results: Option<&Results>,
    proven: usize,
) -> Result<Score, Problem> {
    let level = tree.join(LEVEL);
    bench::export(tree, commit, &level)?;
    let score = match results {
        Some(results) => score::compute(&level, results),
        None => score::before_tests(&level).map(|early| Score { proven, ..early }),
    };
    // The next export removes what this leaves.
    let _ = fs::remove_dir_all(&level);
    score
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
    let early = before_the_gate(root, commit, head, waiting, number, body, mode)?;
    let Some((check, said)) = early else {
        return Ok(None);
    };
    for line in said {
        eprintln!("{line}");
    }
    let mut failed = Failed::new();
    gate::record(check, false, &mut failed);
    Ok(Some(failed))
}

/// The check that `fails_early` fails, if one, and what it says on stderr.
fn before_the_gate(
    root: &Path,
    commit: &str,
    head: &str,
    waiting: &[String],
    number: u64,
    body: &str,
    mode: Mode,
) -> Result<Option<(&'static str, Vec<String>)>, Problem> {
    if mode == Mode::Merge && !waiting.is_empty() {
        let mut said: Vec<String> = waiting
            .iter()
            .map(|reason| format!("owner: {reason}"))
            .collect();
        said.push(format!(
            "owner: so the owner merges PR {number}. Run `cargo xtask prepare {number}` instead"
        ));
        return Ok(Some(("owner", said)));
    }
    if declares_no_hill(body) {
        return Ok(None);
    }
    let said = if has_hill_line(body) {
        format!(
            "hills: the `Hill:` line of PR {number} gives no reason, so its body needs a `Hill: none, <reason>` line"
        )
    } else if !can_raise_a_count(root, commit, head)? {
        format!(
            "hills: PR {number} changes only paths that no count comes from, so its body needs a `Hill: none, <reason>` line"
        )
    } else {
        return Ok(None);
    };
    Ok(Some(("hill-line", vec![said])))
}

/// Whether the PR at the top of `stack`, stacked as `prove` takes it, may be
/// proven with the PRs below it in one proof, as HARNESS.md's merge sequence
/// says. Says why not, if it may not. On the level below it, it may not wait
/// for the owner, its `Hill:` line must pass, and it may not change `xtask/`
/// outside `xtask/tests/`, because such a PR is proven twice. It may not
/// close an issue that a PR below it closes, because a record is named by its
/// issue, and it may not be the second PR of the stack that changes what the
/// journey reads, or the second that can change a budget. A stack of one says
/// whether its PR may lead a batch.
pub fn joins(tree: &Path, stack: &[Scoring]) -> Result<Option<String>, Problem> {
    let Some((top, lower)) = stack.split_last() else {
        return Err(Problem("there is no PR to prove".to_string()));
    };
    if lower.iter().any(|scoring| scoring.issue == top.issue) {
        return Ok(Some(format!(
            "it closes issue {}, as a PR before it does",
            top.issue
        )));
    }
    let stack = match Stack::sorted(tree, stack)? {
        Ok(stack) => stack,
        Err(why) => return Ok(Some(why)),
    };
    let level = stack.levels.last().expect("a stack has a PR");
    if changes_xtask(tree, &level.below, top.gated)? {
        return Ok(Some(
            "it changes `xtask/` outside `xtask/tests/`, so it is proven twice".to_string(),
        ));
    }
    let Scoring {
        number, pr, mode, ..
    } = *top;
    let early = before_the_gate(
        tree,
        &level.below,
        top.gated,
        &level.waiting,
        number,
        &pr.body,
        mode,
    )?;
    Ok(early.map(|(check, _)| format!("on the level below it, it fails `{check}`")))
}

/// The spec count is compared by the gate. This compares the two that need the
/// journey and the bench with those of the record `below`, the level below the
/// PR, and then asks whether anything rose. Returns the counts that fell and
/// are allowed to, or the checks that the PR fails here.
///
/// When the bench measured the PR, `measured` holds what it measured for the
/// base, which the budgets below come from, so a loaded machine slows both
/// builds alike. Otherwise they come from the record below, as the
/// candidate's come from its record.
fn compare_counts(
    budgets: &[Budget],
    below: Option<&Record>,
    measured: Option<&BTreeMap<String, f64>>,
    record: &Record,
    scoring: &Scoring,
) -> Result<Vec<String>, Failed> {
    let (proven, passing) = below.map_or((0, 0), |below| (below.proven, below.passing));
    let budgets_met = base_values(measured, below).map_or(0, |values| met(budgets, values).0);
    let met_now = met(budgets, &record.budgets).0;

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
    if failed.is_empty() {
        Ok(accepted)
    } else {
        Err(failed)
    }
}

/// The budget values below: what this run's bench measured for the base, or
/// else the record below. A budget the bench couldn't measure for the base has
/// no value, so it isn't met, whatever the record says.
fn base_values<'a>(
    measured: Option<&'a BTreeMap<String, f64>>,
    below: Option<&'a Record>,
) -> Option<&'a BTreeMap<String, f64>> {
    measured.or(below.map(|below| &below.budgets))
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

/// Whether `head` changes a path that a count can come from.
fn can_raise_a_count(root: &Path, commit: &str, head: &str) -> Result<bool, Problem> {
    Ok(changed(root, commit, head)?
        .iter()
        .any(|path| !covers(&UNTESTED, path) && !covers(&NO_COUNT, path)))
}

/// The packages under `crates/` that `ap` and `fake-harness` are built from,
/// which the bench builds. A test fails while a package is on neither list,
/// or while this one isn't what they are built from.
#[cfg(test)]
const BENCHED: [&str; 15] = [
    "acp",
    "agentfile",
    "ap",
    "control",
    "erofs",
    "extensions",
    "fake-harness",
    "git",
    "guest",
    "lint",
    "net",
    "netstack",
    "share",
    "store",
    "vmm",
];
/// The packages under `crates/` that neither is built from.
const NOT_BENCHED: [&str; 8] = [
    "compositor",
    "counting-alloc",
    "fake-client",
    "fake-upstream",
    "fake-vm",
    "fuzz",
    "t1",
    "t2",
];

/// Whether a change to `path` can move a budget: the product's code, what it
/// is built from, how it is built, what it boots, how a budget is measured,
/// or how what was measured is judged. A path under `crates/` affects a budget
/// unless it is in a package's `tests/`, or in a package that `NOT_BENCHED`
/// names. A package on neither list does, until a test puts it on one.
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

/// Whether the change from `from` to `to` changes the xtask that proves it.
/// Its tests aren't part of it, and the gate runs them either way.
fn changes_xtask(tree: &Path, from: &str, to: &str) -> Result<bool, Problem> {
    let args = [
        "diff",
        "--name-only",
        from,
        to,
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
    Ok(changes_xtask(tree, main, "HEAD")?
        && !(mode != Mode::Merge && base::is_exact_revert(tree, main)?))
}

/// What a PR body may not leak from `to11y` or a harness's quota error, as
/// `harness/tasks/worker.md` states: the kind of leak and its 1-based line.
fn to11y_leak(body: &str) -> Option<(&'static str, usize)> {
    let tokens = tokenize(body);
    let mut start = 0;
    while start < tokens.len() {
        let sentence = tokens[start].sentence;
        let mut end = start + 1;
        while end < tokens.len() && tokens[end].sentence == sentence {
            end += 1;
        }
        if let Some(leak) = leak_in_sentence(&tokens[start..end]) {
            return Some(leak);
        }
        start = end;
    }
    None
}

struct Token {
    text: String,
    line: usize,
    sentence: usize,
    /// Breaks on punctuation delimiters `( ) [ ] { } , ; : |` so prose pairs
    /// like `Claude (max 3 rounds)` don't look adjacent.
    clause: usize,
    /// Followed on the same line (ignoring quotes, backticks, `*`, and spaces)
    /// by `:` (not `::`) or `=` (not `==`).
    key_like: bool,
}

fn tokenize(body: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut sentence = 0usize;
    let mut clause = 0usize;
    for (index, raw_line) in body.lines().enumerate() {
        let line = index + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            sentence += 1;
            clause += 1;
            continue;
        }
        let own_block =
            trimmed.starts_with('#') || trimmed.starts_with("```") || trimmed.starts_with('|');
        if own_block || starts_block(trimmed) {
            sentence += 1;
            clause += 1;
        }
        let chars: Vec<char> = raw_line.chars().collect();
        let mut i = 0;
        let mut only_space_after_token = false;
        while i < chars.len() {
            let c = chars[i];
            if c == '%'
                && only_space_after_token
                && tokens
                    .last()
                    .is_some_and(|t| t.line == line && is_number(&t.text))
            {
                tokens.last_mut().unwrap().text.push('%');
                only_space_after_token = false;
                i += 1;
                continue;
            }
            if starts_token(&chars, i) {
                let start = i;
                i += 1;
                while i < chars.len() && continues_token(&chars, i) {
                    i += 1;
                }
                let text: String = chars[start..i]
                    .iter()
                    .map(char::to_ascii_lowercase)
                    .collect();
                let key_like = followed_by_key_sep(&chars, i);
                tokens.push(Token {
                    text,
                    line,
                    sentence,
                    clause,
                    key_like,
                });
                only_space_after_token = true;
                continue;
            }
            if !c.is_whitespace() {
                only_space_after_token = false;
            }
            if c == '|' || (matches!(c, '.' | '!' | '?') && ends_sentence(&chars, i)) {
                sentence += 1;
                clause += 1;
            } else if matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':') {
                clause += 1;
            }
            i += 1;
        }
        if own_block {
            sentence += 1;
            clause += 1;
        }
    }
    tokens
}

fn starts_block(trimmed: &str) -> bool {
    let rest = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
    let numbered = rest.len() < trimmed.len() && (rest.starts_with(". ") || rest.starts_with(") "));
    trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || trimmed.starts_with('>')
        || numbered
}

fn starts_token(chars: &[char], i: usize) -> bool {
    let c = chars[i];
    c.is_ascii_alphanumeric()
        || c == '_'
        || (c == '$' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
}

fn continues_token(chars: &[char], i: usize) -> bool {
    let c = chars[i];
    if c.is_ascii_alphanumeric() || c == '_' {
        return true;
    }
    let prev = chars[i - 1];
    let next = chars.get(i + 1).copied();
    match c {
        '-' => prev.is_ascii_alphanumeric() && next.is_some_and(|n| n.is_ascii_alphanumeric()),
        '+' | '.' | ':' | '/' => prev.is_ascii_digit() && next.is_some_and(|n| n.is_ascii_digit()),
        ',' => {
            prev.is_ascii_digit()
                && chars
                    .get(i + 1..i + 4)
                    .is_some_and(|s| s.iter().all(char::is_ascii_digit))
                && !chars.get(i + 4).is_some_and(char::is_ascii_digit)
        }
        '%' => prev.is_ascii_digit(),
        _ => false,
    }
}

fn followed_by_key_sep(chars: &[char], mut i: usize) -> bool {
    while let Some(&c) = chars.get(i) {
        if c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '*') {
            i += 1;
        } else {
            return (c == '=' && chars.get(i + 1) != Some(&'='))
                || (c == ':' && chars.get(i + 1) != Some(&':'));
        }
    }
    false
}

fn ends_sentence(chars: &[char], i: usize) -> bool {
    let mut j = i + 1;
    while let Some(&c) = chars.get(j) {
        if matches!(c, '"' | '\'' | ')' | ']' | '`' | '*') {
            j += 1;
        } else {
            return c.is_whitespace();
        }
    }
    true
}

const LEAK_USAGE: &str = "a usage figure";
const LEAK_PLAN: &str = "a subscription plan name";
const LEAK_RESET: &str = "a quota reset time or duration";

/// Canonical forms (with `_` and `-` removed) so snake_case, camelCase, and
/// kebab-case fields all match.
const RESET_KEYS: &[&str] = &[
    "resetsat",
    "resetat",
    "resetsin",
    "resetin",
    "resetsinseconds",
    "resetinseconds",
    "resetsinsecs",
    "resetinsecs",
    "resettime",
    "blockeduntil",
    "quotaresetdelay",
    "quotaresettimestamp",
    "nextresetat",
    "nextresetin",
];

const USAGE_KEYS: &[&str] = &[
    "usedpct",
    "usedpercent",
    "percentused",
    "remainingpct",
    "remainingpercent",
    "percentremaining",
    "remainingfraction",
    "utilizationpct",
    "usagepct",
    "usagepercent",
    "elapsedpct",
    "remainingquota",
    "quotaremaining",
    "safehourlyrate",
    "extracredits",
    "creditbalance",
    "overagebalance",
    "tokensused",
];

const PLAN_KEYS: &[&str] = &[
    "subscriptionplan",
    "subscriptiontier",
    "ratelimittier",
    "plantier",
    "planname",
    "plantype",
    "billingtier",
    "accountplan",
    "accounttier",
];

const PLAN_WORDS: &[&str] = &[
    "pro",
    "max",
    "ultra",
    "plus",
    "team",
    "enterprise",
    "free",
    "go",
    "hobby",
    "starter",
    "business",
    "paid",
    "5x",
    "20x",
];

/// Canonical forms (with `_` and `-` removed) of single-token plan slugs.
const SINGLE_PLAN_TOKENS: &[&str] = &[
    "max5x",
    "max20x",
    "claudemax",
    "claudepro",
    "claudemax5x",
    "claudemax20x",
    "claudecodemax",
    "claudecodepro",
    "defaultclaudemax",
    "defaultclaudemax5x",
    "defaultclaudemax20x",
    "defaultclaudepro",
    "chatgptplus",
    "chatgptpro",
    "googleaipro",
    "googleaiultra",
    "factorypro",
    "factorymax",
    "droidpro",
    "droidmax",
];

fn stripped_key(s: &str) -> String {
    s.chars().filter(|&c| c != '_' && c != '-').collect()
}

fn is_single_plan_token(s: &str) -> bool {
    SINGLE_PLAN_TOKENS.contains(&stripped_key(s).as_str())
}

fn same_clause(tokens: &[Token], a: usize, b: usize) -> Option<&str> {
    tokens
        .get(b)
        .filter(|tok| tok.clause == tokens[a].clause)
        .map(|tok| tok.text.as_str())
}

fn leak_in_sentence(tokens: &[Token]) -> Option<(&'static str, usize)> {
    let quota_ctx = has_quota_context(tokens);
    for (i, tok) in tokens.iter().enumerate() {
        let text = tok.text.as_str();
        let next = tokens.get(i + 1);
        if tok.key_like
            && let Some(val) = next
        {
            let key = stripped_key(text);
            if RESET_KEYS.contains(&key.as_str()) {
                return Some((LEAK_RESET, tok.line));
            }
            if USAGE_KEYS.contains(&key.as_str()) {
                return Some((LEAK_USAGE, tok.line));
            }
            if text == "utilization"
                && !preceded_by_system_metric(tokens, i)
                && (is_number(&val.text) || val.text.strip_suffix('%').is_some_and(is_number))
            {
                return Some((LEAK_USAGE, tok.line));
            }
            if PLAN_KEYS.contains(&key.as_str()) {
                return Some((LEAK_PLAN, tok.line));
            }
            if text == "plan" {
                let solo = tokens
                    .get(i + 2)
                    .is_none_or(|after| after.clause != val.clause || after.line != val.line);
                if is_single_plan_token(&val.text)
                    || (PLAN_WORDS.contains(&val.text.as_str())
                        && (solo || (quota_ctx && val.text != "go")))
                {
                    return Some((LEAK_PLAN, tok.line));
                }
            }
        }
        if is_plan_name(tokens, i) {
            return Some((LEAK_PLAN, tok.line));
        }
        if is_reset_leak(tokens, i, quota_ctx) {
            return Some((LEAK_RESET, tok.line));
        }
        if is_usage_leak(tokens, i, quota_ctx) {
            return Some((LEAK_USAGE, tok.line));
        }
    }
    None
}

fn is_plan_name(tokens: &[Token], i: usize) -> bool {
    let t0 = tokens[i].text.as_str();
    if is_single_plan_token(t0) {
        return true;
    }
    let Some(t1) = same_clause(tokens, i, i + 1) else {
        return false;
    };
    let t2 = same_clause(tokens, i, i + 2);
    matches!(
        (t0, t1),
        (
            "claude" | "anthropic" | "factory" | "droid",
            "pro" | "max" | "team" | "enterprise"
        ) | (
            "chatgpt",
            "plus" | "pro" | "team" | "enterprise" | "go" | "free"
        ) | ("codex" | "openai", "plus" | "pro" | "team" | "enterprise")
            | ("gemini", "advanced")
            | ("ai", "pro" | "ultra")
            | ("max", "5x" | "20x")
    ) || (matches!(t1, "plan" | "subscription" | "tier") && PLAN_WORDS.contains(&t0) && t0 != "go")
        || matches!(
            (t0, t1, t2),
            ("google", "one", Some("ai"))
                | (
                    "claude",
                    "code",
                    Some("pro" | "max" | "team" | "enterprise")
                )
        )
}

fn has_quota_context(tokens: &[Token]) -> bool {
    let (mut has_harness, mut has_reviewer_harness, mut has_state, mut has_review_state) =
        (false, false, false, false);
    for (i, tok) in tokens.iter().enumerate() {
        let t = tok.text.as_str();
        let next = word(tokens, i + 1);
        if matches!(
            t,
            "to11y" | "quota" | "rate-limit" | "rate-limited" | "overage"
        ) || matches!(
            (t, next),
            ("rate", Some("limit" | "limits" | "limited"))
                | ("usage", Some("limit" | "limits" | "window" | "quota"))
                | (
                    "weekly" | "5-hour" | "5h" | "7-day" | "7d" | "monthly",
                    Some("window" | "limit" | "quota")
                )
                | ("extra", Some("credits" | "usage"))
                | ("credit", Some("balance"))
                | ("standard" | "gemini", Some("scope"))
        ) {
            return true;
        }
        has_harness |= matches!(t, "droid" | "antigravity" | "claude" | "codex");
        has_reviewer_harness |= matches!(t, "droid" | "antigravity");
        has_state |= matches!(
            t,
            "blocked" | "exhausted" | "capacity" | "throttled" | "unavailable"
        );
        has_review_state |= matches!(t, "skipped" | "scope");
    }
    (has_harness && has_state) || (has_reviewer_harness && has_review_state)
}

fn word(tokens: &[Token], at: usize) -> Option<&str> {
    tokens.get(at).map(|t| t.text.as_str())
}

fn is_qualifier(w: &str) -> bool {
    matches!(
        w,
        "about" | "around" | "approximately" | "roughly" | "over" | "under" | "nearly"
    )
}

fn skip_qualifiers(tokens: &[Token], mut i: usize) -> usize {
    while let Some(w) = word(tokens, i) {
        if is_qualifier(w) {
            i += 1;
        } else if matches!(w, "less" | "more") && word(tokens, i + 1) == Some("than") {
            i += 2;
        } else {
            break;
        }
    }
    i
}

fn is_reset_leak(tokens: &[Token], i: usize, quota_ctx: bool) -> bool {
    let t = tokens[i].text.as_str();
    if matches!(
        t,
        "reset" | "resets" | "resetting" | "refreshes" | "renews" | "replenishes"
    ) {
        let mut j = i + 1;
        let mut clause = tokens[i].clause;
        let mut allow_sep = tokens[i].key_like;
        if same_clause(tokens, i, j).is_some_and(|w| matches!(w, "time" | "window")) {
            allow_sep = tokens[j].key_like;
            j += 1;
        }
        if allow_sep && tokens.get(j).is_some_and(|tok| tok.clause != clause) {
            clause = tokens[j].clause;
        }
        while tokens.get(j).is_some_and(|tok| {
            tok.clause == clause && matches!(tok.text.as_str(), "is" | "was" | "will" | "be")
        }) {
            j += 1;
        }
        let prep = tokens
            .get(j)
            .filter(|tok| tok.clause == clause)
            .map(|tok| tok.text.as_str());
        if matches!(prep, Some("in" | "after" | "at" | "on" | "until" | "by")) {
            let prep_sep = tokens[j].key_like;
            j += 1;
            if prep_sep && tokens.get(j).is_some_and(|tok| tok.clause != clause) {
                clause = tokens[j].clause;
            }
            if prep == Some("in")
                && tokens
                    .get(j)
                    .is_some_and(|tok| tok.clause == clause && tok.text == "the")
                && tokens
                    .get(j + 1)
                    .is_some_and(|tok| tok.clause == clause && tok.text == "next")
            {
                j += 2;
            }
        }
        let k = skip_qualifiers(tokens, j);
        if tokens.get(k).is_some_and(|tok| tok.clause == clause) && is_time_expr(tokens, k) {
            return true;
        }
    }
    if let Some(mut j) = duration_end(tokens, i) {
        if let Some(after) = duration_end(tokens, j) {
            j = after;
        }
        if matches!(word(tokens, j), Some("left" | "remaining")) {
            j += 1;
        }
        if matches!(word(tokens, j), Some("until" | "to" | "before")) {
            j += 1;
            while matches!(
                word(tokens, j),
                Some("the" | "next" | "quota" | "limit" | "window" | "usage")
            ) {
                j += 1;
            }
            if matches!(word(tokens, j), Some("reset" | "resets")) {
                return true;
            }
        }
    }
    let state_end = match (t, word(tokens, i + 1)) {
        ("rate-limited" | "throttled" | "exhausted", _) => Some(i + 1),
        ("rate", Some("limited")) => Some(i + 2),
        ("blocked" | "unavailable" | "capped" | "limited", _) if quota_ctx => Some(i + 1),
        _ => None,
    };
    if let Some(j) = state_end
        && matches!(word(tokens, j), Some("until" | "for"))
        && is_time_expr(tokens, skip_qualifiers(tokens, j + 1))
    {
        return true;
    }
    if t == "cooldown" {
        let j = i + 1 + usize::from(matches!(word(tokens, i + 1), Some("of" | "is" | "for")));
        if is_time_expr(tokens, skip_qualifiers(tokens, j)) {
            return true;
        }
    }
    if matches!(t, "try" | "available")
        && word(tokens, i + 1) == Some("again")
        && matches!(
            word(tokens, i + 2),
            Some("in" | "after" | "at" | "on" | "until")
        )
        && is_time_expr(tokens, skip_qualifiers(tokens, i + 3))
    {
        return true;
    }
    quota_ctx
        && (duration_segments(t).is_some_and(|n| n >= 2)
            || is_iso_timestamp(t)
            || (t == "until" && is_time_expr(tokens, skip_qualifiers(tokens, i + 1)))
            || (t == "retry"
                && matches!(word(tokens, i + 1), Some("in" | "after" | "at"))
                && is_time_expr(tokens, skip_qualifiers(tokens, i + 2))))
}

fn is_system_metric(w: &str) -> bool {
    matches!(
        w,
        "memory" | "cpu" | "disk" | "ram" | "heap" | "rss" | "pss" | "swap" | "cache" | "band"
    )
}

fn preceded_by_system_metric(tokens: &[Token], pos: usize) -> bool {
    pos > 0
        && tokens[pos - 1].clause == tokens[pos].clause
        && is_system_metric(&tokens[pos - 1].text)
}

fn is_usage_leak(tokens: &[Token], i: usize, quota_ctx: bool) -> bool {
    let t = tokens[i].text.as_str();
    if t.strip_suffix('%').is_some_and(is_number) {
        let next = word(tokens, i + 1);
        if matches!(
            next,
            Some(
                "less"
                    | "more"
                    | "fewer"
                    | "faster"
                    | "slower"
                    | "smaller"
                    | "larger"
                    | "higher"
                    | "lower"
                    | "better"
                    | "worse"
            )
        ) {
            return false;
        }
        let mut back_usage = false;
        for (pos, tok) in tokens[..i].iter().enumerate().rev() {
            let prev = tok.text.as_str();
            let metric_prefix = preceded_by_system_metric(tokens, pos);
            match prev {
                "quota" | "allowance" | "weekly" | "5-hour" | "5h" | "7-day" | "7d" => {
                    back_usage = true;
                    break;
                }
                "used" | "remaining" if tok.key_like => {
                    back_usage = true;
                    break;
                }
                "usage" | "utilization" | "capacity" | "consumed" => {
                    if metric_prefix {
                        return false;
                    }
                    back_usage = true;
                    break;
                }
                w if is_qualifier(w)
                    || matches!(
                        w,
                        "is" | "was" | "at" | "of" | "reached" | "hit" | "window" | "limit"
                    ) => {}
                _ => break,
            }
        }
        if back_usage
            || quota_ctx
            || matches!(
                next,
                Some(
                    "used"
                        | "remaining"
                        | "left"
                        | "consumed"
                        | "spent"
                        | "exhausted"
                        | "quota"
                        | "allowance"
                )
            )
        {
            return true;
        }
        if next == Some("of")
            && tokens
                .get(i + 2..(i + 6).min(tokens.len()))
                .is_some_and(|slice| {
                    slice.iter().any(|tok| {
                        matches!(
                            tok.text.as_str(),
                            "quota"
                                | "window"
                                | "weekly"
                                | "daily"
                                | "monthly"
                                | "5-hour"
                                | "5h"
                                | "7-day"
                                | "7d"
                                | "allowance"
                        )
                    })
                })
        {
            return true;
        }
    }
    if is_suffixed_number(t)
        && matches!(
            word(tokens, i + 1),
            Some("tokens" | "credits" | "requests" | "messages" | "prompts")
        )
        && matches!(
            word(tokens, i + 2),
            Some("used" | "remaining" | "left" | "consumed" | "spent")
        )
    {
        return true;
    }
    if matches!(t, "credit" | "credits" | "tokens" | "requests")
        && matches!(
            word(tokens, i + 1),
            Some("used" | "remaining" | "left" | "balance")
        )
        && word(tokens, i + 2).is_some_and(|v| is_suffixed_number(v) || is_dollar_amount(v))
    {
        return true;
    }
    if is_dollar_amount(t) {
        let near_money = tokens
            .get(i.saturating_sub(2)..(i + 3).min(tokens.len()))
            .is_some_and(|slice| {
                slice.iter().any(|tok| {
                    matches!(
                        tok.text.as_str(),
                        "credit"
                            | "credits"
                            | "overage"
                            | "balance"
                            | "spent"
                            | "remaining"
                            | "left"
                            | "extra"
                    )
                })
            });
        let sentence_money = quota_ctx
            || tokens.iter().any(|tok| {
                matches!(
                    tok.text.as_str(),
                    "credit" | "credits" | "overage" | "balance" | "spent" | "spend"
                )
            });
        if near_money || (t.contains('.') && sentence_money) {
            return true;
        }
    }
    false
}

fn is_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    let (mut saw_digit, mut saw_dot) = (false, false);
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'0'..=b'9' => saw_digit = true,
            b'.' if !saw_dot && i > 0 && i + 1 < bytes.len() => saw_dot = true,
            b',' if i > 0 && i + 1 < bytes.len() => {}
            _ => return false,
        }
    }
    saw_digit
}

fn is_suffixed_number(s: &str) -> bool {
    is_number(s)
        || s.strip_suffix(['k', 'm', 'b']).is_some_and(is_number)
        || s.split_once('/')
            .is_some_and(|(a, b)| is_number(a) && is_number(b))
}

fn is_dollar_amount(s: &str) -> bool {
    s.strip_prefix('$').is_some_and(is_number)
}

fn unit_rank(unit: &str) -> Option<u8> {
    match unit {
        "w" | "wk" | "wks" | "week" | "weeks" => Some(5),
        "d" | "day" | "days" => Some(4),
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(2),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1),
        _ => None,
    }
}

/// Parses one or more glued `<number><unit>` segments with strictly descending
/// time units (e.g. `45m` -> 1, `12h34m56s` -> 3). Rejects `ms`.
fn duration_segments(s: &str) -> Option<usize> {
    let (mut rest, mut count, mut last_rank) = (s, 0usize, u8::MAX);
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        if num_end == 0 || !is_number(&rest[..num_end]) {
            return None;
        }
        let after = &rest[num_end..];
        let unit_end = after
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(after.len());
        let rank = unit_rank(&after[..unit_end])?;
        if rank >= last_rank {
            return None;
        }
        last_rank = rank;
        count += 1;
        rest = &after[unit_end..];
    }
    (count > 0).then_some(count)
}

/// Index past a duration expression starting at `at`, if one starts there.
fn duration_end(tokens: &[Token], at: usize) -> Option<usize> {
    let t0 = word(tokens, at)?;
    if duration_segments(t0).is_some() {
        return Some(at + 1);
    }
    (is_number(t0)
        && same_clause(tokens, at, at + 1)
            .and_then(unit_rank)
            .is_some())
    .then_some(at + 2)
}

fn is_clock_time(s: &str) -> bool {
    if let Some(hour) = s.strip_suffix("am").or_else(|| s.strip_suffix("pm"))
        && !hour.contains(':')
    {
        return hour.parse::<u8>().is_ok_and(|h| (1..=12).contains(&h));
    }
    let body = s
        .strip_suffix("am")
        .or_else(|| s.strip_suffix("pm"))
        .or_else(|| s.strip_suffix('z'))
        .unwrap_or(s);
    let mut parts = body.split(':');
    let (Some(h), Some(m)) = (parts.next(), parts.next()) else {
        return false;
    };
    let s_part = parts.next();
    parts.next().is_none()
        && (1..=2).contains(&h.len())
        && h.parse::<u8>().is_ok_and(|v| v <= 23)
        && m.len() == 2
        && m.parse::<u8>().is_ok_and(|v| v <= 59)
        && s_part.is_none_or(|sec| sec.len() == 2 && sec.parse::<u8>().is_ok_and(|v| v <= 59))
}

fn is_iso_date_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10
        && matches!(b[4], b'-' | b'/')
        && b[7] == b[4]
        && b[0] == b'2'
        && b[1] == b'0'
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && s[5..7].parse::<u8>().is_ok_and(|m| (1..=12).contains(&m))
        && s[8..10].parse::<u8>().is_ok_and(|d| (1..=31).contains(&d))
}

fn is_iso_timestamp(s: &str) -> bool {
    is_iso_date_prefix(s)
        && s.len() >= 16
        && s.as_bytes()[10] == b't'
        && s.as_bytes()[13] == b':'
        && s[11..13].parse::<u8>().is_ok_and(|h| h <= 23)
        && s[14..16].parse::<u8>().is_ok_and(|m| m <= 59)
}

fn is_weekday_or_relative_day(s: &str) -> bool {
    matches!(
        s,
        "monday"
            | "mon"
            | "tuesday"
            | "tue"
            | "tues"
            | "wednesday"
            | "wed"
            | "thursday"
            | "thu"
            | "thurs"
            | "friday"
            | "fri"
            | "saturday"
            | "sat"
            | "sunday"
            | "sun"
            | "tomorrow"
            | "tonight"
            | "today"
            | "noon"
            | "midnight"
    )
}

fn is_month(s: &str) -> bool {
    matches!(
        s,
        "jan"
            | "january"
            | "feb"
            | "february"
            | "mar"
            | "march"
            | "apr"
            | "april"
            | "may"
            | "jun"
            | "june"
            | "jul"
            | "july"
            | "aug"
            | "august"
            | "sep"
            | "sept"
            | "september"
            | "oct"
            | "october"
            | "nov"
            | "november"
            | "dec"
            | "december"
    )
}

fn is_day_of_month(s: &str) -> bool {
    let digits = s
        .strip_suffix("st")
        .or_else(|| s.strip_suffix("nd"))
        .or_else(|| s.strip_suffix("rd"))
        .or_else(|| s.strip_suffix("th"))
        .unwrap_or(s);
    (1..=2).contains(&digits.len()) && digits.parse::<u8>().is_ok_and(|d| (1..=31).contains(&d))
}

fn is_time_expr(tokens: &[Token], at: usize) -> bool {
    let Some(s0) = word(tokens, at) else {
        return false;
    };
    if duration_end(tokens, at).is_some()
        || is_clock_time(s0)
        || (s0.len() == 10 && is_iso_date_prefix(s0))
        || is_iso_timestamp(s0)
        || is_weekday_or_relative_day(s0)
    {
        return true;
    }
    let Some(s1) = same_clause(tokens, at, at + 1) else {
        return false;
    };
    ((s1 == "am" || s1 == "pm") && s0.parse::<u8>().is_ok_and(|h| (1..=12).contains(&h)))
        || (is_month(s0) && is_day_of_month(s1))
        || (is_day_of_month(s0) && is_month(s1))
}

#[cfg(test)]
mod tests {
    use super::{
        BENCHED, Band, LEAK_PLAN, LEAK_RESET, LEAK_USAGE, Listed, Mode, NOT_BENCHED, Posted,
        Scoring, Stack, UNTESTED, acceptance, acceptances, affects_a_budget, approved, covers,
        joins, over_band, prove, to11y_leak, unapproved,
    };
    use crate::Problem;
    use crate::forge::PullRequest;
    use crate::gate::{Failed, Tested};
    use crate::testrun::Results;
    use crate::{score, workspace};
    use std::fs;
    use std::path::{Component, Path, PathBuf};
    use std::process::Command;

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

    /// The file of the one check in each stack's workspace.
    const CHECK: &str = "crates/demo/tests/spec.rs";
    const CHECKED: &str = "// spec(A): One.\n#[test]\nfn one() {}\n";

    /// `origin/main` of each stack: a check of the first of two sentences, and
    /// the base's record, which counts it proven, and 3 of 4 journey steps
    /// passing.
    const MAIN: [(&str, &str); 6] = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"3\"\n",
        ),
        (".gitignore", "/target\n"),
        ("SPEC.md", "# A\n\nOne. Two.\n"),
        (
            "crates/demo/Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        ),
        (CHECK, CHECKED),
        (
            "harness/ledger/3.toml",
            "issue = 3\npr = 2\ncommit = \"c\"\ndate = \"2026-01-01\"\nhost = \"h\"\nspec = { proven = 1, promises = 2 }\njourney = { passing = 3, steps = 4 }\nreason = \"\"\n\n[budgets]\n",
        ),
    ];

    /// A repository in `target/unit/<name>`, with `MAIN` at `origin/main`,
    /// and a PR on it for each of `levels`, the files that it writes, each on
    /// the one before it. HEAD is the top. Gives the tree, and each PR's
    /// commit, from the first.
    fn stack_of(name: &str, levels: &[&[(&str, &str)]]) -> (PathBuf, Vec<String>) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/unit")
            .join(name);
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let commit = |files: &[(&str, &str)]| {
            for (path, content) in files {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", "a level"]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q"]);
        let main = commit(&MAIN);
        git(&["update-ref", "refs/remotes/origin/main", &main]);
        let gated = levels.iter().map(|files| commit(files)).collect();
        (root, gated)
    }

    fn pull_request() -> PullRequest {
        PullRequest {
            state: "OPEN".to_string(),
            from_fork: false,
            head_ref: "branch".to_string(),
            base_ref: "main".to_string(),
            body: String::new(),
            closing_issues: Vec::new(),
            changes_requested: false,
        }
    }

    /// A PR to merge at each of `gated`, numbered from 11.
    fn merging<'a>(pr: &'a PullRequest, gated: &'a [String]) -> Vec<Scoring<'a>> {
        (11..)
            .zip(gated)
            .map(|(number, gated)| Scoring {
                number,
                issue: number + 10,
                mode: Mode::Merge,
                thread: None,
                pr,
                actions: &[],
                gated,
                kept: None,
                slot: None,
            })
            .collect()
    }

    /// The first PR's check stops passing, and the top's passes again. Judged
    /// against `main`, the top's count is level, so only a judgment against
    /// the level below finds the first PR's fall.
    #[test]
    fn a_lower_pr_whose_own_spec_count_falls_is_the_one_judged_to_lower_it() {
        let renamed = CHECKED.replace("fn one", "fn uno");
        let levels: [&[(&str, &str)]; 2] = [&[(CHECK, &renamed)], &[(CHECK, CHECKED)]];
        let (tree, gated) = stack_of("stack-spec", &levels);
        let pr = pull_request();
        let merging = merging(&pr, &gated);
        let stack = Stack::read(&tree, &merging).unwrap();
        let results = Results::of_passing(&[("demo", "one")]);
        let score = score::compute(&tree, &results).unwrap();
        let tested = Tested {
            score,
            results: Some(results),
        };
        let judged = stack.judge_spec(&tree, tested, false).unwrap();
        let proven: Vec<usize> = judged.iter().map(|(score, _)| score.proven).collect();
        assert_eq!(proven, [0, 1]);
        let failed: Vec<&Failed> = judged.iter().map(|(_, failed)| failed).collect();
        assert_eq!(failed, [&vec!["hills"], &Vec::new()]);
    }

    /// The top's diff from `main` holds the first PR's change too.
    #[test]
    fn a_lower_pr_whose_diff_waits_for_the_owner_is_the_one_that_waits() {
        let levels: [&[(&str, &str)]; 2] = [
            &[(".github/workflows/x.yml", "on: push\n")],
            &[("docs.txt", "docs\n")],
        ];
        let (tree, gated) = stack_of("stack-waits", &levels);
        let pr = pull_request();
        let merging = merging(&pr, &gated);
        let stack = Stack::read(&tree, &merging).unwrap();
        assert_eq!(
            stack.levels[0].waiting,
            ["it changes `.github/workflows/x.yml`"]
        );
        assert!(stack.levels[1].waiting.is_empty());
    }

    #[test]
    fn the_journey_count_of_the_top_is_pinned_on_the_pr_that_changed_what_it_reads() {
        let levels: [&[(&str, &str)]; 2] = [
            &[("docs.txt", "docs\n")],
            &[("harness/journey/notes.txt", "notes\n")],
        ];
        let (tree, gated) = stack_of("stack-journey", &levels);
        let pr = pull_request();
        let merging = merging(&pr, &gated);
        let stack = Stack::read(&tree, &merging).unwrap();
        assert_eq!(stack.walker, Some(1));
        let walked = Some((5, 6));
        assert_eq!(stack.journey_of(0, walked), (3, 4, false));
        assert_eq!(stack.journey_of(1, walked), (5, 6, true));
    }

    /// Why `prove` refused the stack of `levels` before the gate. Telling the
    /// supervisor that the proof waits for its place is the first thing that
    /// the gate's part of a proof does.
    fn refused(name: &str, levels: &[&[(&str, &str)]]) -> String {
        let (tree, gated) = stack_of(name, levels);
        let pr = pull_request();
        let merging = merging(&pr, &gated);
        let telling = |_| -> Result<(), Problem> { Err(Problem("the gate started".to_string())) };
        let Err(Problem(refused)) = prove(&tree, &merging, &|_| {}, &telling) else {
            panic!("the stack was proven");
        };
        refused
    }

    #[test]
    fn a_stack_where_both_prs_change_what_the_journey_reads_is_refused_before_the_gate() {
        let levels: [&[(&str, &str)]; 2] = [
            &[("harness/journey/a.txt", "a\n")],
            &[("harness/journey/b.txt", "b\n")],
        ];
        assert_eq!(
            refused("stack-two-walkers", &levels),
            "PRs 11 and 12 each change what the journey reads, so what the top of their stack measures can't be pinned on either. Prove them apart"
        );
    }

    /// The journey reads neither package.
    #[test]
    fn a_stack_where_both_prs_can_change_a_budget_is_refused_before_the_gate() {
        let levels: [&[(&str, &str)]; 2] = [
            &[("crates/demo/src/lib.rs", "\n")],
            &[("crates/other/src/lib.rs", "\n")],
        ];
        assert_eq!(
            refused("stack-two-benchers", &levels),
            "PRs 11 and 12 each can change a budget, so what the top of their stack measures can't be pinned on either. Prove them apart"
        );
    }

    /// Each PR's body, which declares that it raises no count.
    const NO_HILL: &str = "Hill: none, a test";
    const DOCS: &[(&str, &str)] = &[("docs.txt", "docs\n")];

    /// Why the top of the stack of `levels`, each PR of which has `body`,
    /// doesn't join the PRs below it, if it doesn't.
    fn joining(name: &str, levels: &[&[(&str, &str)]], body: &str) -> Option<String> {
        let (tree, gated) = stack_of(name, levels);
        let pr = PullRequest {
            body: body.to_string(),
            ..pull_request()
        };
        joins(&tree, &merging(&pr, &gated)).unwrap()
    }

    /// On the level below it, a PR joins only if its own run would prove it
    /// there: it doesn't wait for the owner, and its `Hill:` line passes. And
    /// it doesn't change the xtask that proves it, which its own run proves
    /// twice. A PR alone that does can't lead a batch.
    #[test]
    fn a_pr_joins_a_batch_only_where_its_own_run_would_prove_it() {
        let notes: &[(&str, &str)] = &[("notes.txt", "notes\n")];
        assert_eq!(joining("joins", &[DOCS, notes], NO_HILL), None);
        let workflow: &[(&str, &str)] = &[(".github/workflows/x.yml", "on: push\n")];
        assert_eq!(
            joining("joins-owner", &[DOCS, workflow], NO_HILL).as_deref(),
            Some("on the level below it, it fails `owner`")
        );
        let tests: &[(&str, &str)] = &[("xtask/tests/x.rs", "\n")];
        assert_eq!(joining("joins-tests", &[DOCS, tests], NO_HILL), None);
        assert_eq!(
            joining("joins-hill", &[DOCS, tests], "").as_deref(),
            Some("on the level below it, it fails `hill-line`")
        );
        let xtask: &[(&str, &str)] = &[("xtask/src/x.rs", "\n")];
        let twice = "it changes `xtask/` outside `xtask/tests/`, so it is proven twice";
        assert_eq!(
            joining("joins-xtask", &[DOCS, xtask], NO_HILL).as_deref(),
            Some(twice)
        );
        assert_eq!(
            joining("joins-alone", &[xtask], NO_HILL).as_deref(),
            Some(twice)
        );
    }

    /// The two would write one record, which is named by its issue.
    #[test]
    fn a_pr_that_closes_the_issue_of_a_pr_below_it_doesnt_join() {
        let notes: &[(&str, &str)] = &[("notes.txt", "notes\n")];
        let (tree, gated) = stack_of("joins-issue", &[DOCS, notes]);
        let pr = PullRequest {
            body: NO_HILL.to_string(),
            ..pull_request()
        };
        let mut stack = merging(&pr, &gated);
        stack[1].issue = stack[0].issue;
        assert_eq!(
            joins(&tree, &stack).unwrap().as_deref(),
            Some("it closes issue 21, as a PR before it does")
        );
    }

    #[test]
    fn to11y_leak_catches_usage_figures_plans_and_reset_times() {
        let leaked = [
            // Usage figures
            ("Droid was skipped (97% used).", LEAK_USAGE, 1),
            ("Droid was skipped (97%).", LEAK_USAGE, 1),
            ("Droid's standard scope is at 98%.", LEAK_USAGE, 1),
            ("Usage is at 85.5%.", LEAK_USAGE, 1),
            ("0% remaining on the weekly window.", LEAK_USAGE, 1),
            ("97% of the weekly window is consumed.", LEAK_USAGE, 1),
            ("5-hour window: 80%", LEAK_USAGE, 1),
            ("Droid was skipped (to11y showed 100%).", LEAK_USAGE, 1),
            ("{\"used_pct\": 97}", LEAK_USAGE, 1),
            ("{\"usedPct\": 97}", LEAK_USAGE, 1),
            ("{\"utilization\": 85.0}", LEAK_USAGE, 1),
            ("utilization: 85%", LEAK_USAGE, 1),
            ("{\"remainingFraction\": 0.0}", LEAK_USAGE, 1),
            ("450k tokens used in this window.", LEAK_USAGE, 1),
            ("Credit balance: $5.00.", LEAK_USAGE, 1),
            // Plan names
            ("Account is on Claude Max.", LEAK_PLAN, 1),
            ("Reviewed on Claude Code Max.", LEAK_PLAN, 1),
            ("Using claude-pro for reviews.", LEAK_PLAN, 1),
            ("Reviewed on Max 20x.", LEAK_PLAN, 1),
            ("Using the Pro plan.", LEAK_PLAN, 1),
            ("Switched to Google AI Ultra.", LEAK_PLAN, 1),
            ("ChatGPT Plus hit its limit.", LEAK_PLAN, 1),
            ("{\"subscription_plan\": \"max_20x\"}", LEAK_PLAN, 1),
            ("{\"subscriptionPlan\": \"pro\"}", LEAK_PLAN, 1),
            ("{\"plan_type\": \"plus\"}", LEAK_PLAN, 1),
            ("{\"subscription_tier\": \"pro\"}", LEAK_PLAN, 1),
            ("{\"plan\": \"pro\"}", LEAK_PLAN, 1),
            ("Claude\nMax", LEAK_PLAN, 1),
            // Reset times and durations
            (
                "Antigravity failed: Your quota will reset after 12h34m56s.",
                LEAK_RESET,
                1,
            ),
            ("Your quota will reset\nafter 4h20m.", LEAK_RESET, 1),
            ("Resets in 4h 20m.", LEAK_RESET, 1),
            ("Resets in 2 hours.", LEAK_RESET, 1),
            ("Resets at 14:00 UTC.", LEAK_RESET, 1),
            ("Resets at 2026-12-12T14:00:00Z.", LEAK_RESET, 1),
            ("Resets on Monday.", LEAK_RESET, 1),
            ("Resets on Dec 15.", LEAK_RESET, 1),
            ("Resets tomorrow.", LEAK_RESET, 1),
            ("Reset time: 3pm.", LEAK_RESET, 1),
            ("Resets: 14:00.", LEAK_RESET, 1),
            ("Resets in: 45m.", LEAK_RESET, 1),
            ("Resets at: 14:00.", LEAK_RESET, 1),
            ("{\"reset_time\": \"14:00\"}", LEAK_RESET, 1),
            ("45m left until reset.", LEAK_RESET, 1),
            ("2 hours until quota reset.", LEAK_RESET, 1),
            ("45m until next reset.", LEAK_RESET, 1),
            ("Droid is blocked until Monday 12:10.", LEAK_RESET, 1),
            ("Antigravity unavailable until 14:00.", LEAK_RESET, 1),
            ("Rate-limited for 3 hours.", LEAK_RESET, 1),
            ("Try again in 2 hours.", LEAK_RESET, 1),
            ("Quota exhausted; retry after 45m.", LEAK_RESET, 1),
            ("{\"resets_at\": \"2026-12-12T14:00:00Z\"}", LEAK_RESET, 1),
            ("{\"resetsAt\": \"2026-12-12T14:00:00Z\"}", LEAK_RESET, 1),
            (
                "{\"blockedUntil\": \"2026-12-12T14:00:00Z\"}",
                LEAK_RESET,
                1,
            ),
            ("quotaResetDelay: \"15h32m10s\"", LEAK_RESET, 1),
            ("Line 1\nLine 2\nResets in 30m.\n", LEAK_RESET, 3),
        ];
        for (body, kind, line) in leaked {
            assert_eq!(to11y_leak(body), Some((kind, line)), "{body:?}");
        }
    }

    #[test]
    fn to11y_leak_allows_normal_review_notes_and_pr_prose() {
        let allowed = [
            "Droid was skipped as blocked.",
            "Droid was skipped, because `to11y` showed its standard scope blocked.",
            "Antigravity's reading was stale, so it was asked, and the call failed because its quota was reached.",
            "Antigravity failed with \"Individual quota reached. Please upgrade your subscription to increase your limits.\"",
            "Droid and Antigravity were out of quota, so Claude Code (`claude-opus-5-5`, effort high) reviewed.",
            "Refuse PR bodies that leak `to11y` usage figures, subscription plan names, or quota reset times.",
            "Keep the band at 10% or 5 ms, and ensure a stuck request is reset at the guest's next exit.",
            "Fix `ap reset` and Claude Code's plan mode on the desktop tier.",
            "`boot::tests::a_computer_use_request_that_never_finishes_arriving_is_reset_at_the_limit`",
            "The new parser used 10% less memory and took 100ms.",
            "Step marked `spend` runs `sh \"$(dirname \"$0\")/step.sh\"`.",
            "ACP sends `\"plan\": []` when there is no plan.",
            "Lease until: 2026-11-09T14:00Z.",
            "XWayland's keymap compiler blocked for good; retry after 2 seconds.",
            "Dispatch retries after the reset.",
            "Gemini 2.5 Pro is a model name, not a subscription plan.",
            "The command timed out after 3m0s.",
            "It ended `gate: fail` after 16m31s.",
            "## Quota handling\nKeep the band at 10% or 5 ms.",
            "## Claude\nMax retries is 3.",
            "| Claude | max 3 rounds |",
            "| Memory | 10% |\n| Quota test | pass |",
            "Reviewed by Claude (max 3 rounds).",
            "Claude: max 3 rounds.",
            "Plan: go with option A.",
            "Plan: free the lock before returning.",
            "Plan: max 4 PRs per batch.",
            "The reader blocked for 5 seconds before timing out.",
            "The server was unavailable for 30s.",
            "Memory usage is at 5%.",
            "CPU utilization is 40%.",
            "CPU utilization: 40%.",
            "Memory utilization: unchanged.",
            "The old code used 5% as the band.",
            "Stays within 10% of the memory limit.",
            "Check `used_pct == 0` in the guard.",
            "Compute `(100) % 2` in the test.",
            "Before the fix, `crates/t2/tests/codex.rs` failed in 1m15s.",
            "Before the fix, `t2::claude::probe` failed (took 2m05s).",
            "Codex probe failed on 50% of runs before the fix.",
            "Claude T2 test failed; memory usage is at 5%.",
            "Quota test: CPU utilization is 40%.",
            "Run `ap reset` (5s timeout).",
            "After `ap reset`, 2 seconds later the guest exits.",
            "The connection reset; 5 seconds later it reconnected.",
        ];
        for body in allowed {
            assert_eq!(to11y_leak(body), None, "{body:?}");
        }
    }
}
