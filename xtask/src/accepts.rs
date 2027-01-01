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
use crate::score::{self, Count, Score};
use crate::testrun::Results;
use crate::toml::{self, Table};
use crate::{Problem, Verdict, base, bench, journey, lock, waits, work};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

const AUTO_MERGE: &str = "auto:merge";
const AUTO_PR: &str = "auto:pr";

pub enum Decision {
    Merged,
    Refused(String),
    Ready {
        pr: PullRequest,
        issue: u64,
        /// The owner actions that the PR's body names and that aren't done,
        /// each as a reason that it waits for the owner.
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
    if mode != Mode::Land {
        let state = gh.issue(issue)?;
        if let Some(why) = work::refusal(&state, &gh.owner()?, work::now_seconds()?, thread) {
            return refused(why);
        }
        if !prepare {
            let has = |label: &str| state.labels.iter().any(|l| l == label);
            if has(AUTO_PR) {
                return refused(format!(
                    "issue {issue} has `{AUTO_PR}`, so the owner merges PR {number}. Run `cargo xtask prepare {number}` instead"
                ));
            }
            if !has(AUTO_MERGE) {
                return refused(format!(
                    "issue {issue} has no `{AUTO_MERGE}` label, so the owner merges PR {number}. Run `cargo xtask prepare {number}` instead"
                ));
            }
        }
    }
    let actions = match waits::owner_actions(gh, number, &pr.body)? {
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

/// Why SPEC.md has no room for a change that takes its general promises from
/// `before` to `after`, if it has none. The change adds some, and leaves them
/// at the target that `budgets` gives them, or past it.
pub fn out_of_room(budgets: &[Budget], before: usize, after: usize) -> Option<String> {
    let budget = (budgets.iter())
        .find(|budget| matches!(score::count_of(&budget.key), Some(Count::General)))?;
    let target = budget.target?;
    (after > before && after as f64 >= target).then(|| {
        format!(
            "spec-room: the promises in SPEC.md outside `Harnesses` rise from {before} to {after}, and `{}` has to stay under its target of {target}. Remove, merge, or move other promises first",
            budget.key
        )
    })
}

/// What the bench says of a budget it measured, or a merge of a budget that
/// a record reads from its spec score.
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

/// What the rows earn.
pub struct Judged {
    /// One for each row, in order.
    pub standings: Vec<Standing>,
    /// The `Budget reason:` that was read, because a value was over its band.
    pub reason: Option<String>,
    pub verdict: Verdict,
}

/// Whether the rows pass, as the bench's measurements or as the spec counts of
/// two records. A value over its band fails them, unless the PR's body has a
/// `Budget reason:` line. A merge passes the body it read. Otherwise the body
/// comes from this branch's open PR, and it is read only when a value is over.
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
    /// The record at the tip of the PR's branch, whose budgets stand in for a
    /// bench while they are still those of `main` plus the PR.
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
    let mut stack = Stack::read(tree, stack)?;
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
        since: stack.since.as_deref(),
    };
    let (mut failed, tested) = gate::check(tree, &mut hold, Some(&merging))?;
    let Some(tested) = tested else {
        gate::conclude(&failed);
        return Ok(Err(failed));
    };
    stack.ran = tested.ran.clone();
    stack.binaries = tested.binaries.clone();
    let judged = stack.judge_spec(tree, tested, prepare)?;
    failed.extend(judged.iter().flat_map(|(_, own)| own));
    gate::conclude(&failed);
    if !failed.is_empty() {
        return Ok(Err(failed));
    }
    // The base of a revert may be what doesn't build, and a revert puts back a
    // tree that was already measured.
    let revert = prepare && base::is_exact_revert(tree, &stack.main)?;
    let benched = !revert && stack.kept.is_none() && stack.bencher.is_some();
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
    /// The commit that holds the base's record.
    since: Option<String>,
    /// The packages whose tests ran, when some didn't.
    ran: Option<Vec<String>>,
    /// Each test program that passed on the top, or kept its result from the
    /// base's proof, with its digests. Only the top's record has them, because
    /// they are the digests of its tree.
    binaries: Vec<ledger::Binary>,
    /// Whether no level changed what a test reads since the base's record.
    untested: bool,
    /// The place in the stack of the one PR that changed what the journey
    /// reads, if one did. The journey's count on the top is its count, and
    /// that of each PR above it.
    walker: Option<usize>,
    /// The place of the one PR whose diff can change a budget, if one can,
    /// whose budgets the bench measures on the top, as the walker's journey.
    bencher: Option<usize>,
    /// The record whose budgets stand in for that bench, if one does.
    kept: Option<&'a Record>,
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
        let held_at = held.as_ref().map(|(_, written)| written.clone());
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
        let kept = match stack.last().and_then(|top| top.kept) {
            Some(kept) if still_measures(tree, kept, &main)? => Some(kept),
            _ => None,
        };
        let places = place(&walkers, "change what the journey reads")
            .and_then(|walker| Ok((walker, place(&benchers, "can change a budget")?)));
        Ok(places.map(|(walker, bencher)| Stack {
            levels,
            main,
            base: held.map(|(record, _)| record),
            since: held_at,
            ran: None,
            binaries: Vec::new(),
            untested,
            walker,
            bencher,
            kept,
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
            ..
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
    /// base's budgets. When the tests ran, it reads the budgets that count its
    /// own level's spec score, and the pinned sizes of the tree if `pinned`.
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
            general: score.general,
            unproven: score.unproven.len(),
            general_unproven: score.general_unproven,
            tested: !self.untested,
            ran: self.ran.clone(),
            passing,
            steps,
            walked,
            binaries: if at + 1 == self.levels.len() {
                self.binaries.clone()
            } else {
                Vec::new()
            },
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
            pinned,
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

    /// Gives each PR its record, with its own level's spec score and the
    /// budgets that count it, and judges its counts against the level below
    /// it. The PR that can change a budget, and each PR above it, get what the
    /// bench measured on the top, and the rest keep the base's. Each gets the
    /// top's pinned sizes, because the top's tests fetched the pinned files,
    /// and a level below may pin files that the tree doesn't hold.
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
        let mut top = self.compose(tree, lower.len(), top_score, walked, true)?;
        // A PR that can't change a budget, or an exact revert, has no bench to
        // stand in for: the kept record only holds what an older `main` had.
        if let Some(kept) = self.bencher.filter(|_| !revert).and(self.kept) {
            // A pinned size is the same on every machine, and the spec score
            // is the rebased tree's, so those of the rebased tree stand, and
            // the bench's results are kept.
            let measured = (kept.budgets.iter())
                .filter(|(key, _)| !bench::is_pinned(key) && score::count_of(key).is_none());
            top.budgets
                .extend(measured.map(|(key, value)| (key.clone(), *value)));
            top.reason = kept.reason.clone();
        }
        let mut records = Vec::new();
        for (at, score) in lower.iter().enumerate() {
            let mut record = self.compose(tree, at, score, walked, false)?;
            let measured = bencher.is_some_and(|bencher| at >= bencher);
            let taken = (top.budgets.iter()).filter(|(key, _)| {
                bench::is_pinned(key) || (measured && score::count_of(key).is_none())
            });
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
        let mut reasons = Vec::new();
        let mut failed = Failed::new();
        for (at, (level, record)) in self.levels.iter().zip(&records).enumerate() {
            self.introduce(level);
            let below = match at.checked_sub(1) {
                Some(under) => records.get(under),
                None => self.base.as_ref(),
            };
            let measured = measured_base.as_ref().filter(|_| bencher == Some(at));
            match compare_counts(tree, &budgets, below, measured, record, level.scoring)? {
                Ok((fell, reason)) => {
                    reasons.push(reason);
                    let mut accepted = level.waiting.clone();
                    accepted.extend(fell);
                    if revert {
                        accepted.push(
                            "an exact revert, so it can remove checks, and the bench didn't run"
                                .to_string(),
                        );
                        if changes_xtask(tree, &level.below, level.scoring.gated)? {
                            accepted.push(
                                "its own xtask didn't prove it, only `main`'s, because an exact revert can put back an xtask with no `prove` command"
                                    .to_string(),
                            );
                        }
                    }
                    lists.push(accepted);
                }
                Err(own) => failed.extend(own),
            }
        }
        if !failed.is_empty() {
            return Ok(Err(failed));
        }
        for (record, reason) in records.iter_mut().zip(reasons) {
            if let Some(reason) = reason {
                record.reason = reason;
            }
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
/// a promise that SPEC.md has no room for, and a body without the `Hill: none,
/// <reason>` line that the PR needs whatever the proof finds. It says why on
/// stderr.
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
    let budgets = waits::budgets_at(root, head, "head")?;
    let (before, after) = (
        score::general_at(root, commit)?,
        score::general_at(root, head)?,
    );
    if let Some(said) = out_of_room(&budgets, before, after) {
        return Ok(Some(("spec-room", vec![said])));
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
/// for the owner, SPEC.md must have room for its promises, its `Hill:` line
/// must pass, and it may not change `xtask/` outside `xtask/tests/`, because
/// such a PR is proven twice. It may not close an issue that a PR below it
/// closes, because a record is named by its issue, and it may not be the second
/// PR of the stack that changes what the journey reads, or the second that can
/// change a budget. A stack of one says whether its PR may lead a batch.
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

/// The counts that fell and are allowed to, and the `Budget reason:` that a
/// value over its band needs.
type Counted = (Vec<String>, Option<String>);

/// The spec count is compared by the gate. This compares the two that need the
/// journey and the bench with those of the record `below`, the level below the
/// PR, judges the budgets that count the spec score against their bands, and
/// then asks whether anything rose. Returns the counts that fell and are
/// allowed to, with the `Budget reason:` that a value over its band needs, or
/// the checks that the PR fails here.
///
/// When the bench measured the PR, `measured` holds what it measured for the
/// base, which the budgets it measures below come from, so a loaded machine
/// slows both builds alike. Otherwise they come from the record below, as the
/// candidate's come from its record.
fn compare_counts(
    tree: &Path,
    budgets: &[Budget],
    below: Option<&Record>,
    measured: Option<&BTreeMap<String, f64>>,
    record: &Record,
    scoring: &Scoring,
) -> Result<Result<Counted, Failed>, Problem> {
    let (proven, passing) = below.map_or((0, 0), |below| (below.proven, below.passing));
    let budgets_met = base_values(measured, below).map_or(0, |values| met(budgets, &values).0);
    let met_now = met(budgets, &record.budgets).0;

    let mut failed = Failed::new();
    let rows = score_rows(budgets, below.map(|below| &below.budgets), &record.budgets);
    let judged = judge(tree, Some(&scoring.pr.body), &rows)?;
    for (row, standing) in rows.iter().zip(&judged.standings) {
        if *standing == Standing::Fail {
            let base = row.base.expect("a row over its band has a base");
            let band = row.budget.band.expect("a row over its band has one");
            eprintln!(
                "budgets: `{}` rose from {base} to {}, more than its band of {} allows. Lower it, or add a `Budget reason: <text>` line to the PR body",
                row.budget.key,
                row.candidate,
                band.allowance(base)
            );
        }
    }
    if !rows.is_empty() {
        gate::record("band", judged.verdict == Verdict::Pass, &mut failed);
    }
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
        Ok((accepted, judged.reason))
    } else {
        Err(failed)
    })
}

/// The budget values below. Those that count the spec score are the record
/// below's. The rest are what this run's bench measured for the base, if it
/// ran, or else the record below's. A budget the bench couldn't measure for
/// the base has no value, so it isn't met, whatever the record says.
fn base_values(
    measured: Option<&BTreeMap<String, f64>>,
    below: Option<&Record>,
) -> Option<BTreeMap<String, f64>> {
    let below = below.map(|below| &below.budgets);
    let Some(measured) = measured else {
        return below.cloned();
    };
    let read = (below.into_iter().flatten()).filter(|(key, _)| score::count_of(key).is_some());
    // The record's spec counts come last, so they win over any value the
    // bench gave the same key.
    Some(
        measured
            .iter()
            .chain(read)
            .map(|(key, value)| (key.clone(), *value))
            .collect(),
    )
}

/// A row for each budget with a band whose value a record reads from its
/// spec score, as the bench makes one for each budget it measures, so that
/// `judge` judges both alike. The base is the value below, and a budget with
/// no value in `values` has no row.
fn score_rows<'b>(
    budgets: &'b [Budget],
    below: Option<&BTreeMap<String, f64>>,
    values: &BTreeMap<String, f64>,
) -> Vec<Row<'b>> {
    let scored = (budgets.iter())
        .filter(|budget| budget.band.is_some() && score::count_of(&budget.key).is_some());
    scored
        .filter_map(|budget| {
            Some(Row {
                budget,
                base: below.and_then(|below| below.get(&budget.key).copied()),
                candidate: *values.get(&budget.key)?,
            })
        })
        .collect()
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
const BENCHED: [&str; 20] = [
    "acp",
    "agentfile",
    "ap",
    "av1",
    "control",
    "desktop",
    "erofs",
    "extensions",
    "fake-harness",
    "git",
    "guest",
    "landlock",
    "lint",
    "mcp",
    "net",
    "netstack",
    "seal",
    "share",
    "store",
    "vmm",
];
/// The packages under `crates/` that neither is built from.
const NOT_BENCHED: [&str; 9] = [
    "compositor",
    "counting-alloc",
    "fake-client",
    "fake-upstream",
    "fake-vm",
    "fuzz",
    "t1",
    "t2",
    "window",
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
            "guest/os/",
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

/// Whether what the bench measured for `kept` still holds on `main`: no commit
/// that `main` has gained since the one it measured can change a budget. With
/// no such commit here, nothing says what `main` has gained.
fn still_measures(tree: &Path, kept: &Record, main: &str) -> Result<bool, Problem> {
    if !base::commit_exists(tree, &kept.commit)? {
        return Ok(false);
    }
    let since = format!("{}..{main}", kept.commit);
    let args = [
        "log",
        "--name-only",
        "--no-renames",
        "--format=",
        "-z",
        &since,
    ];
    let listing = base::git_text(tree, &args)?;
    Ok(!listing
        .split('\0')
        .any(|path| affects_a_budget(path.trim())))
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

#[cfg(test)]
mod tests {
    use super::{
        BENCHED, Band, Listed, Mode, NOT_BENCHED, Posted, Scoring, Stack, Standing, UNTESTED,
        acceptance, acceptances, affects_a_budget, approved, budgets_in, covers, joins, judge,
        over_band, prove, proves_with_its_own, score_rows, unapproved,
    };
    use crate::Problem;
    use crate::forge::PullRequest;
    use crate::gate::{Failed, Tested};
    use crate::testrun::{self, Declared, Results};
    use crate::{base, score, workspace};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Component, Path, PathBuf};
    use std::process::Command;
    use std::slice;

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

    /// A budget that counts the spec score is judged against the value below
    /// it, as the bench judges what it measures. One with no band, or with no
    /// value below, compares nothing.
    #[test]
    fn a_spec_count_over_its_band_needs_a_reason() {
        let text = "[[budget]]\nkey = \"spec_unproven\"\nname = \"u\"\nband_abs = 20.0\n\n[[budget]]\nkey = \"spec_promises\"\nname = \"p\"\n\n[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_abs = 1.0\n";
        let budgets = budgets_in(text).unwrap();
        let values = |unproven: f64| {
            let all = [("spec_unproven", unproven), ("spec_promises", 0.0)];
            let all = all.into_iter().chain([("version_ms", 0.0)]);
            all.map(|(key, value)| (key.to_string(), value))
                .collect::<BTreeMap<_, _>>()
        };
        let below = values(416.0);
        let standing = |unproven: f64, body: &str| {
            let now = values(unproven);
            let rows = score_rows(&budgets, Some(&below), &now);
            assert_eq!(rows.len(), 1);
            let judged = judge(Path::new("/nonexistent"), Some(body), &rows).unwrap();
            (judged.standings[0].word(), judged.reason)
        };
        assert_eq!(standing(436.0, ""), ("pass", None));
        assert_eq!(standing(437.0, ""), ("fail", None));
        let reason = Some("worth it".to_string());
        assert_eq!(
            standing(437.0, "Budget reason: worth it\n"),
            ("over", reason)
        );
        let rows = score_rows(&budgets, Some(&BTreeMap::new()), &values(1000.0));
        let judged = judge(Path::new("/nonexistent"), Some(""), &rows).unwrap();
        assert!(judged.standings == [Standing::Pass]);
        assert!(score_rows(&budgets, None, &BTreeMap::new()).is_empty());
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

    /// `ap` carries the pins of what it boots, so a new pin can move a budget
    /// with no change under `crates/`.
    #[test]
    fn a_file_that_a_benched_package_includes_can_change_a_budget() {
        let root = crate::workspace::root().unwrap();
        let included = crate::journey::tests::included_by(&root, affects_a_budget);
        assert!(
            included.contains(&"guest/os/pin.toml".to_string()),
            "{included:?}"
        );
        for path in included {
            assert!(affects_a_budget(&path), "{path}");
        }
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

    /// The scan finds that a test of `waits.rs` reads `HARNESS.md`, and that
    /// `tokens.rs` declares `README.md` and `docs/`, which a helper in it
    /// reads.
    #[test]
    fn no_test_reads_a_path_on_the_untested_list() {
        let read = read_by_tests();
        for (file, path) in [
            ("xtask/src/waits.rs", "HARNESS.md"),
            ("crates/lint/tests/tokens.rs", "README.md"),
            ("crates/lint/tests/tokens.rs", "docs"),
        ] {
            let found = (file.to_string(), path.to_string());
            assert!(read.contains(&found), "{found:?} isn't in {read:?}");
        }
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
    /// in a test. A test program that runs under `confine` reads only what its
    /// root file declares, and what every test reads. For any other, such as
    /// one that declares the whole tree, only its strings say what it reads.
    ///
    /// A test reads the tree from a path that `workspace::root()`,
    /// `CARGO_MANIFEST_DIR`, `include_str!`, or `include_bytes!` starts, or
    /// from its package's directory, where it runs, with `..`. So each string
    /// in a function whose code names one of them is taken as a path from the
    /// root, from its package, and from its file's directory, and so is a
    /// string that starts with `..` anywhere. A function that reads through a
    /// helper or a constant that another function or the module holds isn't
    /// seen in a program that doesn't run under `confine`, because many of
    /// those name these paths in the trees they make.
    fn read_by_tests() -> Vec<(String, String)> {
        let root = workspace::root().unwrap().canonicalize().unwrap();
        let mut read = Vec::new();
        let shown = |file: &Path| file.strip_prefix(&root).unwrap().display().to_string();
        for package in workspace::packages(&root).unwrap() {
            for source in package
                .programs
                .iter()
                .filter_map(|part| part.source.as_ref())
            {
                if let Declared::Paths(paths) = testrun::declared(source).unwrap() {
                    read.extend(
                        (paths.iter())
                            .filter_map(|path| inside(&root, &root.join(path)))
                            .map(|path| (shown(source), path)),
                    );
                }
            }
            for file in score::rust_files(&package.directory).unwrap() {
                let text = fs::read_to_string(&file).unwrap();
                let shown = shown(&file);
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

    /// Runs git in `root` with no config of the machine's, and gives what it
    /// prints.
    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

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
        let git = |args: &[&str]| git(&root, args);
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
            ran: None,
            binaries: Vec::new(),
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

    /// What merging a PR accepts when it is an exact revert, under `prepare`,
    /// of a commit that changed `path`.
    fn accepted_by_reverting(name: &str, path: &str) -> Vec<String> {
        let levels: [&[(&str, &str)]; 2] = [&[("harness/budgets.toml", "")], &[(path, "// bad\n")]];
        let (tree, commits) = stack_of(name, &levels);
        let main = &commits[1];
        git(&tree, &["update-ref", "refs/remotes/origin/main", main]);
        git(&tree, &["revert", "--no-edit", main]);
        let gated = [git(&tree, &["rev-parse", "HEAD"])];
        let revert = base::is_exact_revert(&tree, main).unwrap();
        assert!(revert);
        assert!(!proves_with_its_own(&tree, main, Mode::Prepare).unwrap());
        let pr = PullRequest {
            body: NO_HILL.to_string(),
            ..pull_request()
        };
        let scoring = Scoring {
            mode: Mode::Prepare,
            ..merging(&pr, &gated).remove(0)
        };
        let stack = Stack::read(&tree, slice::from_ref(&scoring)).unwrap();
        let score = score::compute(&tree, &Results::of_passing(&[("demo", "one")])).unwrap();
        let proofs = stack.judge_counts(&tree, &[score], None, false, revert);
        let Ok(Ok(mut proofs)) = proofs else {
            panic!("the revert failed its proof");
        };
        proofs.remove(0).accepted
    }

    /// `main`'s xtask is the only one that proves such a revert, so the owner
    /// reads that before they merge it.
    #[test]
    fn a_revert_of_xtask_says_that_its_own_xtask_didnt_prove_it() {
        let bench = "an exact revert, so it can remove checks, and the bench didn't run";
        let own = "its own xtask didn't prove it, only `main`'s, because an exact revert can put back an xtask with no `prove` command";
        let reverted = accepted_by_reverting("revert-xtask", "xtask/src/new.rs");
        assert_eq!(reverted, [bench, own]);
        for path in ["xtask/tests/new.rs", "docs.txt"] {
            assert_eq!(accepted_by_reverting("revert-other", path), [bench]);
        }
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

    /// The first PR takes the last room under the target.
    #[test]
    fn a_pr_that_has_no_room_on_the_pr_below_it_doesnt_join() {
        let budgets = "[[budget]]\nkey = \"spec_general\"\nname = \"g\"\ntarget = 4.0\n";
        let levels: [&[(&str, &str)]; 2] = [
            &[
                ("harness/budgets.toml", budgets),
                ("SPEC.md", "# A\n\nOne. Two. Three.\n"),
            ],
            &[("SPEC.md", "# A\n\nOne. Two. Three. Four.\n")],
        ];
        assert_eq!(joining("joins-first", &levels[..1], NO_HILL), None);
        assert_eq!(
            joining("joins-room", &levels, NO_HILL).as_deref(),
            Some("on the level below it, it fails `spec-room`")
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
}
