//! Which issues can be taken, and taking one. HARNESS.md defines the states.

use crate::forge::{Comment, Forge, Gh, Issue, LISTED_COMMENTS};
use crate::json::{self, Json, quoted};
use crate::merge::changing_worktrees;
use crate::{Problem, Verdict, base, lock, remove, workspace};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const LEASE_SECONDS: i64 = 12 * 3600;
/// What marks an issue that an agent holds.
pub const IN_PROGRESS: &str = "in-progress";
/// What parks an issue: a PR ready to merge, or a question waiting for an answer.
pub const LAND_NEEDED: &str = "land-needed";
pub const ANSWER_NEEDED: &str = "answer-needed";
pub const PARKED: [&str; 2] = [LAND_NEEDED, ANSWER_NEEDED];
/// An issue for something that only the owner can do.
pub const ACTION_NEEDED: &str = "action-needed";
/// What marks an issue that has to start on a Mac.
const HOST_MACOS: &str = "host:macos";
const STATUS_MARK: &str = "<!-- status -->";
/// The `State` of an issue whose worker handed its PR over, and stopped.
const HANDED_OVER: &str = "handed over";
/// How many handed-over PRs may wait before `next` names no issue.
const HANDED_OVER_LIMIT: usize = 20;
const DEFAULT_BRANCH: &str = "main";

/// Seconds since 1970, from `2026-11-09T14:00Z`, with or without seconds.
pub fn seconds(stamp: &str) -> Option<i64> {
    let (date, time) = stamp.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let mut time = time.split(':').map(str::parse::<i64>);
    let (hour, minute) = (time.next()?.ok()?, time.next()?.ok()?);
    let second = time.next().unwrap_or(Ok(0)).ok()?;
    if !(0..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
        || date.next().is_some()
        || time.next().is_some()
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86400 + hour * 3600 + minute * 60 + second)
}

/// The format a lease is written in, which stops at the minute.
pub fn stamp(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86400));
    let rest = seconds.rem_euclid(86400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}Z",
        rest / 3600,
        rest / 60 % 60
    )
}

/// The format a hand-over is written in, which orders the PRs that were handed
/// over in one minute.
fn stamp_with_seconds(seconds: i64) -> String {
    stamp(seconds).replace('Z', &format!(":{:02}Z", seconds.rem_euclid(60)))
}

/// Howard Hinnant's algorithm for the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719468;
    let era = days.div_euclid(146097);
    let day_of_era = days.rem_euclid(146097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[derive(Clone, Debug, PartialEq)]
enum Lease {
    Until(i64),
    Unreadable,
}

#[derive(Clone, Debug)]
struct Status {
    id: u64,
    parked: bool,
    /// When its PR was handed over, and the PR, while it waits for its merge.
    handed_over: Option<(i64, u64)>,
    thread: Option<String>,
    branch: Option<String>,
    lease: Lease,
}

impl Status {
    fn parse(comment: &Comment) -> Option<Status> {
        let mut lines = comment.body.lines().map(str::trim);
        if lines.find(|line| !line.is_empty())? != STATUS_MARK {
            return None;
        }
        let mut status = Status {
            id: comment.id,
            parked: false,
            handed_over: None,
            thread: None,
            branch: None,
            lease: Lease::Unreadable,
        };
        let mut state = "";
        for line in lines {
            let Some((name, value)) = line
                .strip_prefix("**")
                .and_then(|rest| rest.split_once(":**"))
            else {
                continue;
            };
            let value = value.trim();
            match name {
                "State" => state = value,
                "Handed over" => status.handed_over = read_hand_over(value),
                "Thread" => status.thread = (!value.is_empty()).then(|| value.to_string()),
                "Branch" => {
                    let branch = value.trim_matches('`');
                    status.branch = (!branch.is_empty()).then(|| branch.to_string());
                }
                "Lease until" => {
                    status.lease = seconds(value).map_or(Lease::Unreadable, Lease::Until);
                }
                _ => {}
            }
        }
        // A worker may say why after the word, as in `parked, until #34 closes`.
        status.parked = state
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("parked"));
        if !state.eq_ignore_ascii_case(HANDED_OVER) {
            status.handed_over = None;
        }
        Some(status)
    }

    fn is_live(&self, now: i64) -> bool {
        !self.parked && self.handed_over.is_none() && self.lease.is_after(now)
    }
}

/// When a PR was handed over, and the PR, from `#12 at 2026-11-09T14:00:30Z`.
fn read_hand_over(value: &str) -> Option<(i64, u64)> {
    let (pr, at) = value.strip_prefix('#')?.split_once(" at ")?;
    Some((seconds(at)?, pr.parse().ok()?))
}

impl Lease {
    fn is_after(&self, now: i64) -> bool {
        matches!(self, Lease::Until(until) if *until > now)
    }

    fn order(&self) -> i64 {
        match self {
            Lease::Until(until) => *until,
            Lease::Unreadable => i64::MIN,
        }
    }
}

/// The status comment of the last claim: the one with the latest lease,
/// because every edit renews it. A lease stops at the minute, so a tie goes to
/// the lower id, which is the one that won a race.
fn latest(statuses: &[Status]) -> Option<&Status> {
    statuses
        .iter()
        .max_by_key(|s| (s.lease.order(), std::cmp::Reverse(s.id)))
}

fn is_in_progress(issue: &Issue) -> bool {
    issue.open && !is_parked(issue) && has(issue, IN_PROGRESS)
}

/// The status comment of the live claim on an issue, if it has one: the
/// lowest live one, on an open, unparked, `in-progress` issue.
fn live_claim<'a>(issue: &Issue, statuses: &'a [Status], now: i64) -> Option<&'a Status> {
    if !is_in_progress(issue) {
        return None;
    }
    statuses.iter().find(|status| status.is_live(now))
}

fn thread_of(status: &Status) -> &str {
    status.thread.as_deref().unwrap_or("unknown")
}

/// The status comment that hands an issue's PR over, if it waits for its
/// merge: the last claim's, on an open, unparked, `in-progress` issue with no
/// live claim. The lease doesn't matter, because no worker holds the issue.
fn handed_over<'a>(issue: &Issue, statuses: &'a [Status], now: i64) -> Option<&'a Status> {
    if !is_in_progress(issue) || live_claim(issue, statuses, now).is_some() {
        return None;
    }
    latest(statuses).filter(|status| status.handed_over.is_some())
}

/// A PR that its worker handed over, which waits for the refresh to merge it.
/// They are merged in this order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HandOver {
    /// When it was handed over, in seconds.
    pub at: i64,
    pub pr: u64,
    pub issue: u64,
    /// The thread that handed it over.
    pub thread: String,
}

/// The hand-over of an issue's PR, if it waits for its merge.
pub fn hand_over_of(issue: &Issue, owner: &str, now: i64) -> Option<HandOver> {
    let statuses = statuses_by(issue, owner);
    let status = handed_over(issue, &statuses, now)?;
    let (at, pr) = status.handed_over?;
    Some(HandOver {
        at,
        pr,
        issue: issue.number,
        thread: thread_of(status).to_string(),
    })
}

/// Why this thread may not prepare or merge the issue's PR, if it may not. An
/// issue with a live claim is the holder's alone. With none, anyone may.
pub fn refusal(issue: &Issue, owner: &str, now: i64, thread: Option<&str>) -> Option<String> {
    let statuses = statuses_by(issue, owner);
    let holder = thread_of(live_claim(issue, &statuses, now)?);
    if thread == Some(holder) {
        return None;
    }
    let number = issue.number;
    Some(match thread {
        Some(thread) => format!(
            "#{number} is held by thread `{holder}`, not `{thread}`, so only that thread can prepare or merge its PR"
        ),
        None => format!(
            "#{number} is held by thread `{holder}`, so only that thread can prepare or merge its PR, with `--thread`"
        ),
    })
}

pub(crate) fn touches(body: &str) -> Vec<String> {
    let mut lines = body.lines().map(str::trim);
    if !lines.any(|line| line == "## Touches") {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for line in lines.take_while(|line| !line.starts_with("## ")) {
        paths.extend(
            line.split('`')
                .skip(1)
                .step_by(2)
                .filter(|path| !path.is_empty())
                .map(str::to_string),
        );
    }
    paths
}

/// Whether a line starts with `Milestone:`, which makes the issue a parent
/// even before GitHub lists a sub-issue under it.
fn names_a_milestone(body: &str) -> bool {
    body.lines()
        .any(|line| line.trim().starts_with("Milestone:"))
}

/// The issue numbers on lines that start with this phrase.
fn references(body: &str, phrase: &str) -> Vec<u64> {
    body.lines()
        .filter_map(|line| line.trim().strip_prefix(phrase))
        .flat_map(|rest| rest.split('#').skip(1))
        .filter_map(|after| {
            let end = after
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(after.len());
            after[..end].parse().ok()
        })
        .collect()
}

/// Whether two `Touches` entries overlap: one path is a prefix of the other,
/// in whole parts, and they don't name two different sections of a file. A
/// section follows the path after `#`, as the heading's link anchor.
pub(crate) fn overlap(first: &str, second: &str) -> bool {
    let split = |entry: &'_ str| -> (Vec<String>, String) {
        let (path, section) = entry
            .split_once('#')
            .filter(|(path, _)| !path.is_empty())
            .unwrap_or((entry, ""));
        let parts = path
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();
        (parts, section.to_string())
    };
    let ((first, first_section), (second, second_section)) = (split(first), split(second));
    first.iter().zip(&second).all(|(a, b)| a == b)
        && (first != second
            || first_section.is_empty()
            || second_section.is_empty()
            || first_section.eq_ignore_ascii_case(&second_section))
}

fn any_overlap(first: &[String], second: &[String]) -> bool {
    first.iter().any(|a| second.iter().any(|b| overlap(a, b)))
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Closed,
    Parked,
    Claimed,
    HandedOver,
    Unavailable,
    Blocked,
    Abandoned {
        branch: Option<String>,
    },
    /// `branch` is where an issue that comes back from parking continues.
    Available {
        branch: Option<String>,
    },
}

impl State {
    fn word(&self) -> &'static str {
        match self {
            State::Closed => "closed",
            State::Parked => "parked",
            State::Claimed => "claimed",
            State::HandedOver => HANDED_OVER,
            State::Unavailable => "unavailable",
            State::Blocked => "blocked",
            State::Abandoned { .. } => "abandoned",
            State::Available { .. } => "available",
        }
    }

    fn claimable(&self) -> bool {
        matches!(self, State::Abandoned { .. } | State::Available { .. })
    }

    /// The branch a claim must continue on.
    fn branch(&self) -> Option<&String> {
        match self {
            State::Abandoned { branch } | State::Available { branch } => branch.as_ref(),
            _ => None,
        }
    }
}

/// The machine `xtask` runs on. Each has its own worker slots, and takes only
/// the issues that start on it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Host {
    Linux,
    Macos,
}

impl Host {
    /// From `uname -s`, so that a test can pose as a Mac.
    fn here() -> Result<Host, Problem> {
        let output = std::process::Command::new("uname")
            .arg("-s")
            .output()
            .map_err(|e| Problem(format!("couldn't run `uname -s`: {e}")))?;
        if !output.status.success() {
            return Err(Problem(format!("`uname -s` failed: {}", output.status)));
        }
        let name = String::from_utf8_lossy(&output.stdout);
        Ok(if name.trim() == "Darwin" {
            Host::Macos
        } else {
            Host::Linux
        })
    }

    /// How many workers run here when no setting is in force.
    fn worker_slots(self) -> usize {
        match self {
            Host::Linux => 10,
            Host::Macos => 2,
        }
    }

    fn starts(self, issue: &Issue) -> bool {
        has(issue, HOST_MACOS) == (self == Host::Macos)
    }

    /// Why this host can't take the issue, if it can't.
    fn refusal(self, issue: &Issue) -> Option<String> {
        let number = issue.number;
        match (self.starts(issue), self) {
            (true, _) => None,
            (false, Host::Linux) => Some(format!(
                "#{number} has `{HOST_MACOS}`, so it starts on a Mac"
            )),
            (false, Host::Macos) => Some(format!(
                "#{number} has no `{HOST_MACOS}`, so it starts on Linux"
            )),
        }
    }
}

/// The file in the shared `xtask` directory that holds the number of workers
/// that `workers` set last, as `workers` prints it.
const WORKERS: &str = "workers";

/// How many workers run on this machine, and until when, if someone set it.
struct Workers {
    count: usize,
    until: Option<i64>,
}

impl Workers {
    /// The number in force. A setting whose time is over counts as none, and
    /// so does one that can't be read, which this says on stderr.
    fn here(root: &Path, host: Host, now: i64) -> Result<Workers, Problem> {
        let usual = Workers {
            count: host.worker_slots(),
            until: None,
        };
        let path = lock::directory_path(root)?.join(WORKERS);
        let read = match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(usual),
            Err(e) => Err(e.to_string()),
            Ok(text) => Workers::parse(&text).ok_or(format!("it holds `{}`", text.trim())),
        };
        Ok(match read {
            Ok(set) if set.until > Some(now) => set,
            Ok(_) => usual,
            Err(why) => {
                eprintln!(
                    "note: the number of workers set in {} can't be read, so it is {}: {why}",
                    path.display(),
                    usual.count
                );
                usual
            }
        })
    }

    fn parse(text: &str) -> Option<Workers> {
        let set = json::parse(text).ok()?;
        Some(Workers {
            count: usize::try_from(set.get("workers")?.as_u64()?).ok()?,
            until: Some(set.get("until").and_then(Json::as_str).and_then(seconds)?),
        })
    }

    fn render(&self) -> String {
        let until = self.until.map_or("null".to_string(), |u| quoted(&stamp(u)));
        format!("{{\"workers\":{},\"until\":{until}}}\n", self.count)
    }
}

/// Prints the number of workers in force on this machine, after setting it to
/// a count until a time, if given both.
pub fn run_workers(set: Option<(&str, &str)>) -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let now = now_seconds()?;
    if let Some((count, until)) = set {
        let count = count.parse().map_err(|_| {
            Problem(format!(
                "`workers` takes a number of workers, but got `{count}`"
            ))
        })?;
        // A stamp stops at the minute.
        let until = seconds(until)
            .map(|until| until - until.rem_euclid(60))
            .filter(|until| *until > now)
            .ok_or_else(|| {
                Problem(format!(
                    "`workers --until` takes a time to come, such as `{}`, but got `{until}`",
                    stamp(now + 86400)
                ))
            })?;
        let set = Workers {
            count,
            until: Some(until),
        };
        let directory = lock::directory(&root)?;
        let new = directory.join(format!("{WORKERS}.{}", std::process::id()));
        fs::write(&new, set.render())
            .and_then(|()| fs::rename(&new, directory.join(WORKERS)))
            .map_err(|e| Problem(format!("couldn't set the number of workers: {e}")))?;
    }
    print!("{}", Workers::here(&root, Host::here()?, now)?.render());
    Ok(Verdict::Pass)
}

/// Everything the states are worked out from.
struct View<'a> {
    forge: &'a dyn Forge,
    owner: String,
    now: i64,
    host: Host,
    issues: Vec<Issue>,
    open: HashSet<u64>,
}

fn has(issue: &Issue, label: &str) -> bool {
    issue.labels.iter().any(|have| have == label)
}

fn is_parked(issue: &Issue) -> bool {
    PARKED.iter().any(|label| has(issue, label))
}

fn autonomy(issue: &Issue) -> Option<&'static str> {
    if has(issue, "auto:pr") {
        Some("auto:pr")
    } else if has(issue, "auto:merge") {
        Some("auto:merge")
    } else {
        None
    }
}

/// Whether `View::classify` may read status comments from this open issue.
/// Used by the REST fallback for `next` so parked, unlabeled non-`in-progress`,
/// and non-`in-progress` parent issues don't need per-issue comment fetches.
pub(crate) fn needs_comments(issue: &Issue) -> bool {
    if is_parked(issue) {
        return false;
    }
    has(issue, IN_PROGRESS) || (!issue.is_parent && autonomy(issue).is_some())
}

impl<'a> View<'a> {
    fn read(forge: &'a dyn Forge, now: i64, host: Host) -> Result<View<'a>, Problem> {
        let owner = forge.owner()?;
        let issues = forge.issues()?;
        Self::from_parts(forge, owner, issues, false, now, host)
    }

    fn read_for_next(forge: &'a dyn Forge, now: i64, host: Host) -> Result<View<'a>, Problem> {
        let (owner, issues, full_comments) = forge.next_snapshot()?;
        Self::from_parts(forge, owner, issues, full_comments, now, host)
    }

    fn from_parts(
        forge: &'a dyn Forge,
        owner: String,
        mut issues: Vec<Issue>,
        full_comments: bool,
        now: i64,
        host: Host,
    ) -> Result<View<'a>, Problem> {
        if !full_comments {
            for issue in &mut issues {
                if issue.comments.len() >= LISTED_COMMENTS {
                    *issue = forge.issue(issue.number)?;
                }
            }
        }
        // An issue can close between the list and its full read.
        let open = issues
            .iter()
            .filter(|issue| issue.open)
            .map(|issue| issue.number)
            .collect();
        Ok(View {
            forge,
            owner,
            now,
            host,
            issues,
            open,
        })
    }

    fn statuses(&self, issue: &Issue) -> Vec<Status> {
        statuses_by(issue, &self.owner)
    }

    fn classify(&self, issue: &Issue) -> Result<State, Problem> {
        if !issue.open {
            return Ok(State::Closed);
        }
        if is_parked(issue) {
            return Ok(State::Parked);
        }
        if handed_over(issue, &self.statuses(issue), self.now).is_some() {
            return Ok(State::HandedOver);
        }
        let mut expired = None;
        if has(issue, IN_PROGRESS) {
            match self.holder(issue)? {
                Some(branch) => expired = Some(branch),
                None => return Ok(State::Claimed),
            }
        }
        if autonomy(issue).is_none()
            || touches(&issue.body).is_empty()
            || issue.is_parent
            || names_a_milestone(&issue.body)
        {
            return Ok(State::Unavailable);
        }
        if references(&issue.body, "Blocked by")
            .iter()
            .any(|number| self.open.contains(number))
        {
            return Ok(State::Blocked);
        }
        Ok(match expired {
            Some(branch) => State::Abandoned { branch },
            None => State::Available {
                branch: self.returning(issue)?,
            },
        })
    }

    /// The branch of the last claim, if GitHub still has it, so that an issue
    /// back from parking continues where its PR is.
    fn returning(&self, issue: &Issue) -> Result<Option<String>, Problem> {
        let statuses = self.statuses(issue);
        let Some(branch) = latest(&statuses).and_then(|s| s.branch.clone()) else {
            return Ok(None);
        };
        Ok(self.forge.branch_date(&branch)?.map(|_| branch))
    }

    /// For an `in-progress` issue: `None` if it's held, or `Some` with the
    /// branch that's still there if its lease expired and nothing was
    /// committed since. An issue with no lease that can be read stays held,
    /// because taking it could take someone's work.
    fn holder(&self, issue: &Issue) -> Result<Option<Option<String>>, Problem> {
        let mut statuses = self.statuses(issue);
        statuses.retain(|status| !status.parked);
        if statuses.is_empty() {
            eprintln!(
                "next: #{} is `{IN_PROGRESS}` with no status comment in use from the owner",
                issue.number
            );
            return Ok(None);
        }
        if statuses.iter().any(|s| s.lease == Lease::Unreadable) {
            eprintln!("next: #{} has a lease that can't be read", issue.number);
            return Ok(None);
        }
        if statuses.iter().any(|s| s.lease.is_after(self.now)) {
            return Ok(None);
        }
        let newest = latest(&statuses).expect("statuses isn't empty");
        let Some(branch) = &newest.branch else {
            return Ok(Some(None));
        };
        let Some(date) = self.forge.branch_date(branch)? else {
            return Ok(Some(None));
        };
        let date = seconds(&date)
            .ok_or_else(|| Problem(format!("couldn't read the date of `{branch}`: {date}")))?;
        if newest.lease.is_after(date) || newest.lease == Lease::Until(date) {
            Ok(Some(Some(branch.clone())))
        } else {
            Ok(None)
        }
    }

    /// The paths of every live claim and handed-over PR, and how many live
    /// claims are on this host. A claim on another host still holds its paths,
    /// because both push to one `main`. So does a handed-over PR, but it takes
    /// no worker.
    fn held(&self, states: &[(&Issue, State)]) -> (Vec<String>, usize) {
        let paths = states
            .iter()
            .filter(|(_, state)| matches!(state, State::Claimed | State::HandedOver))
            .flat_map(|(issue, _)| touches(&issue.body))
            .collect();
        let here = states
            .iter()
            .filter(|(issue, state)| *state == State::Claimed && self.host.starts(issue))
            .count();
        (paths, here)
    }

    fn states(&self) -> Result<Vec<(&Issue, State)>, Problem> {
        let mut states = self
            .issues
            .iter()
            .filter(|issue| issue.open)
            .map(|issue| Ok((issue, self.classify(issue)?)))
            .collect::<Result<Vec<_>, Problem>>()?;
        states.sort_by_key(|(issue, _)| issue.number);
        Ok(states)
    }
}

fn statuses_by(issue: &Issue, owner: &str) -> Vec<Status> {
    let mut statuses: Vec<Status> = issue
        .comments
        .iter()
        .filter(|comment| comment.author == owner)
        .filter_map(Status::parse)
        .collect();
    statuses.sort_by_key(|status| status.id);
    statuses
}

#[derive(Debug, PartialEq)]
struct Entry {
    issue: u64,
    touches: Vec<String>,
    autonomy: &'static str,
    branch: Option<String>,
    worktree: Option<String>,
}

fn next(
    forge: &dyn Forge,
    now: i64,
    host: Host,
    slots: usize,
    branches: &[LocalBranch],
    excluded: &HashSet<u64>,
) -> Result<Vec<Entry>, Problem> {
    let view = View::read_for_next(forge, now, host)?;
    let states = view.states()?;
    let waiting = states
        .iter()
        .filter(|(_, state)| *state == State::HandedOver)
        .count();
    if waiting >= HANDED_OVER_LIMIT {
        eprintln!(
            "next: {waiting} handed-over PRs wait for their merge, so it names no issue until fewer than {HANDED_OVER_LIMIT} do"
        );
        return Ok(Vec::new());
    }
    let (mut taken, held) = view.held(&states);
    let free = slots.saturating_sub(held);
    let mut entries = Vec::new();
    for (issue, state) in &states {
        if entries.len() == free {
            break;
        }
        if !state.claimable() || !host.starts(issue) {
            continue;
        }
        let paths = touches(&issue.body);
        if excluded.contains(&issue.number) {
            taken.extend(paths);
            continue;
        }
        if any_overlap(&paths, &taken) {
            continue;
        }
        taken.extend(paths.iter().cloned());
        let local = match state.branch() {
            Some(kept) => branches.iter().find(|local| local.name == *kept),
            None => relaunched(issue.number, branches),
        };
        entries.push(Entry {
            issue: issue.number,
            touches: paths,
            autonomy: autonomy(issue).expect("a claimable issue has an autonomy label"),
            branch: state.branch().or(local.map(|local| &local.name)).cloned(),
            worktree: local.and_then(|local| local.worktree.clone()),
        });
    }
    Ok(entries)
}

fn render_next(entries: &[Entry]) -> String {
    let optional = |value: &Option<String>| value.as_deref().map_or("null".to_string(), quoted);
    let items: Vec<String> = entries
        .iter()
        .map(|entry| {
            let touches: Vec<String> = entry.touches.iter().map(|p| quoted(p)).collect();
            format!(
                "{{\"issue\":{},\"touches\":[{}],\"autonomy\":{},\"branch\":{},\"worktree\":{}}}",
                entry.issue,
                touches.join(","),
                quoted(entry.autonomy),
                optional(&entry.branch),
                optional(&entry.worktree),
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

/// A branch of this repository, and the worktree that a worker can start in
/// because it holds the branch.
struct LocalBranch {
    name: String,
    worktree: Option<String>,
}

/// The branch that an earlier launch of `issue` made, when no status comment
/// names one. One in a worktree comes first, because a worker may be about to
/// claim the issue there.
fn relaunched(issue: u64, branches: &[LocalBranch]) -> Option<&LocalBranch> {
    let prefix = format!("{issue}-");
    branches
        .iter()
        .filter(|local| local.name.starts_with(&prefix))
        .min_by_key(|local| local.worktree.is_none())
}

/// Every local branch, with the newest commit first. It leaves out the main
/// checkout, which no worker may start in and git lists first, and a worktree
/// whose directory is gone.
fn local_branches(root: &Path) -> Result<Vec<LocalBranch>, Problem> {
    let worktrees = remove::list(root)?;
    let listing = base::git_text(
        root,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=2)",
            "refs/heads",
        ],
    )?;
    Ok(listing
        .lines()
        .map(|name| LocalBranch {
            name: name.to_string(),
            worktree: worktrees
                .iter()
                .skip(1)
                .find(|worktree| worktree.branch.as_deref() == Some(name) && worktree.path.is_dir())
                .map(|worktree| worktree.path.display().to_string()),
        })
        .collect())
}

pub fn now_seconds() -> Result<i64, Problem> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Problem(format!("the clock is before 1970: {e}")))?;
    Ok(elapsed.as_secs() as i64)
}

pub fn run_next(excluded: &[&str]) -> Result<Verdict, Problem> {
    let mut skip = HashSet::with_capacity(excluded.len());
    for number in excluded {
        let parsed: u64 = number.parse().map_err(|_| {
            Problem(format!(
                "`next --exclude` takes an issue number, but got `{number}`"
            ))
        })?;
        skip.insert(parsed);
    }
    let root = workspace::root()?;
    // Git refuses to check out a branch again while a worktree holds it, even
    // one whose directory was deleted.
    let changing = changing_worktrees(&root)?;
    base::git_text(&root, &["worktree", "prune"])?;
    drop(changing);
    let now = now_seconds()?;
    let host = Host::here()?;
    let entries = next(
        &Gh::new(&root),
        now,
        host,
        Workers::here(&root, host, now)?.count,
        &local_branches(&root)?,
        &skip,
    )?;
    println!("{}", render_next(&entries));
    Ok(Verdict::Pass)
}

#[derive(Debug, PartialEq)]
enum Claim {
    /// `replaced` is the thread that held the issue last, if it isn't this one.
    Won {
        comment: u64,
        replaced: Option<String>,
    },
    Lost(String),
}

fn render_status(thread: &str, branch: &str, lease: i64, nonce: &str) -> String {
    format!(
        "{STATUS_MARK}\n**State:** working\n**Thread:** {thread}\n**Branch:** `{branch}`\n**Lease until:** {}\n**Done:** nothing yet\n**Next:** read the issue\n**Decisions:** none yet\n<!-- claim {nonce} -->\n",
        stamp(lease)
    )
}

/// Claims an issue as AGENTS.md describes: write a status comment, read it
/// and the overlapping issues again, and label it only if it won. The comment
/// comes first so that a claim that dies here still has a lease that runs
/// out. A loser adds no label, because `in-progress` with no live status
/// keeps an issue claimed. The nonce tells this claim from another one that
/// edited the same comment.
fn claim(
    forge: &dyn Forge,
    number: u64,
    branch: &str,
    thread: &str,
    now: i64,
    host: Host,
    nonce: &str,
) -> Result<Claim, Problem> {
    let view = View::read(forge, now, host)?;
    let states = view.states()?;
    let Some((issue, state)) = states.iter().find(|(issue, _)| issue.number == number) else {
        return Ok(Claim::Lost(format!("#{number} isn't an open issue")));
    };
    if !state.claimable() {
        return Ok(Claim::Lost(format!("#{number} is {}", state.word())));
    }
    if let Some(reason) = host.refusal(issue) {
        return Ok(Claim::Lost(reason));
    }
    if let Some(kept) = state.branch()
        && kept != branch
    {
        return Ok(Claim::Lost(format!(
            "#{number} continues on `{kept}`, but this is `{branch}`"
        )));
    }
    let was_abandoned = matches!(state, State::Abandoned { .. });
    let (held, _) = view.held(&states);
    let paths = touches(&issue.body);
    if any_overlap(&paths, &held) {
        return Ok(Claim::Lost(format!(
            "#{number} overlaps an issue that is in progress"
        )));
    }
    // A claim on this host waits for the claim slot, so only a claim on the
    // other host can race this one on an overlapping issue.
    let rivals: Vec<u64> = states
        .iter()
        .filter(|(other, _)| !host.starts(other) && any_overlap(&touches(&other.body), &paths))
        .map(|(other, _)| other.number)
        .collect();

    let body = render_status(thread, branch, now + LEASE_SECONDS, nonce);
    let statuses = view.statuses(issue);
    let replaced = latest(&statuses)
        .and_then(|status| status.thread.clone())
        .filter(|last| last != thread);
    let earlier = statuses
        .into_iter()
        .find(|status| !status.is_live(now) && status.lease != Lease::Unreadable)
        .map(|status| {
            issue
                .comments
                .iter()
                .find(|comment| comment.id == status.id)
                .expect("status came from the issue's comments")
        });
    let fresh = earlier.is_none();
    let mine = match earlier {
        Some(comment) => {
            forge.edit_comment(comment.id, &body)?;
            comment.id
        }
        None => forge.post_comment(number, &body)?,
    };
    let intact_in = |after: &Issue| {
        after
            .comments
            .iter()
            .any(|comment| comment.id == mine && comment.body == body)
    };
    let read_again = || -> Result<(bool, Option<String>), Problem> {
        let after = forge.issue(number)?;
        let intact = intact_in(&after);
        let winner = statuses_by(&after, &view.owner)
            .into_iter()
            .find(|status| status.is_live(now));
        let eligible = after.open && !is_parked(&after);
        if !intact || !eligible || winner.is_none_or(|status| status.id != mine) {
            return Ok((intact, Some(format!("another claim on #{number} won"))));
        }
        for rival in &rivals {
            if !comes_first(forge.issue(*rival)?, &view.owner, now, fresh, mine) {
                let reason = format!("a live claim on #{rival} overlaps #{number}");
                return Ok((intact, Some(reason)));
            }
        }
        Ok((intact, None))
    };
    let retired = body.replace("**State:** working", "**State:** parked");
    let undo = earlier.map_or(retired.as_str(), |comment| comment.body.as_str());
    let undo_write = || {
        if let Err(failed) = forge.edit_comment(mine, undo) {
            let action = if fresh { "park" } else { "restore" };
            eprintln!("claim: couldn't {action} comment {mine}: {}", failed.0);
        }
    };
    let (intact, lost) = match read_again() {
        Ok(found) => found,
        Err(problem) => {
            // A live comment beats every later claim until its lease runs out,
            // and parking a reused comment would leave an abandoned issue
            // claimed for good, so undo our write if GitHub lets us.
            undo_write();
            return Err(problem);
        }
    };
    let Some(reason) = lost else {
        if let Err(problem) = forge.add_label(number, IN_PROGRESS) {
            if was_abandoned {
                // Restoring the earlier body keeps an abandoned issue
                // abandoned, whether or not the label write landed.
                undo_write();
            } else {
                // Only undo when GitHub confirms `in-progress` didn't land: a
                // parked comment beside `in-progress` leaves the issue claimed
                // for good.
                match forge.issue(number) {
                    Ok(after) if !has(&after, IN_PROGRESS) => {
                        if intact_in(&after) {
                            undo_write();
                        }
                    }
                    Ok(_) => {}
                    Err(check) => {
                        eprintln!(
                            "claim: couldn't check `{IN_PROGRESS}` on #{number}: {}",
                            check.0
                        );
                    }
                }
            }
            return Err(problem);
        }
        return Ok(Claim::Won {
            comment: mine,
            replaced,
        });
    };
    if intact {
        forge.edit_comment(mine, undo)?;
    }
    Ok(Claim::Lost(reason))
}

/// Whether this claim comes before every live claim on `rival`, an issue that
/// overlaps it. Each claim writes its comment before it reads the other, so
/// of two claims at least one reads the other, and a posted comment's id says
/// which was written first. An edited comment keeps its old id, which says
/// nothing, so that claim backs out from any live claim it reads, and a
/// posted one loses to its lower id. Then both can back out, and the next
/// dispatch tries again.
fn comes_first(rival: Issue, owner: &str, now: i64, fresh: bool, mine: u64) -> bool {
    if !rival.open || is_parked(&rival) {
        return true;
    }
    statuses_by(&rival, owner)
        .iter()
        .filter(|status| status.is_live(now))
        .all(|status| fresh && status.id > mine)
}

/// Runs `scripts/setup-worktree.sh`, because a worktree that
/// `t3_thread_launch` or `git worktree add` makes skips `t3.json`.
fn set_up(worktree: &Path) -> Result<(), Problem> {
    let couldnt = |why: &str| Problem(format!("couldn't set up {}: {why}", worktree.display()));
    let output = Command::new("sh")
        .arg(worktree.join("scripts/setup-worktree.sh"))
        .output()
        .map_err(|e| couldnt(&e.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(couldnt(String::from_utf8_lossy(&output.stderr).trim()))
    }
}

pub fn run_claim(number: &str, thread: Option<&str>) -> Result<Verdict, Problem> {
    let parsed: u64 = number
        .parse()
        .map_err(|_| Problem(format!("`claim` takes an issue number, but got `{number}`")))?;
    let root = workspace::root()?;
    let branch = base::git_text(&root, &["branch", "--show-current"])?;
    let branch = branch.trim();
    if branch.is_empty() || branch == DEFAULT_BRANCH {
        return Err(Problem(format!(
            "`claim` records the current branch, but this is `{branch}`. Check out the issue's branch"
        )));
    }
    let _slot = lock::claim_slot(&root)?;
    let now = now_seconds()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let nonce = format!("{}-{nanos}", std::process::id());
    let thread = thread.unwrap_or("unknown");
    let host = Host::here()?;
    match claim(&Gh::new(&root), parsed, branch, thread, now, host, &nonce)? {
        Claim::Won { comment, replaced } => {
            // Only now, because a claim that loses may be in the worktree of
            // the worker that won.
            set_up(&root)?;
            println!(
                "{{\"issue\":{parsed},\"comment\":{comment},\"branch\":{},\"replaced\":{}}}",
                quoted(branch),
                replaced.as_deref().map_or("null".to_string(), quoted)
            );
            Ok(Verdict::Pass)
        }
        Claim::Lost(reason) => {
            eprintln!("claim: {reason}");
            Ok(Verdict::Fail)
        }
    }
}

/// Replaces the status comment with `body`, for the thread that holds the
/// issue: the live claim's thread, or with none, the last claim's. It sets the
/// `Thread` and `Lease until` lines, so every update renews the lease. Gives
/// the comment's id, or why this thread may not.
fn update_status(
    forge: &dyn Forge,
    number: u64,
    thread: &str,
    body: &str,
    now: i64,
) -> Result<Result<u64, String>, Problem> {
    let shape = || {
        Problem(format!(
            "a status update is a status comment: `{STATUS_MARK}`, then a `**Thread:**` and a `**Lease until:**` line"
        ))
    };
    if Status::parse(&Comment {
        id: 0,
        author: String::new(),
        body: body.to_string(),
    })
    .is_none()
    {
        return Err(shape());
    }
    let mut thread_line = false;
    let mut lease_line = false;
    let lease = stamp(now + LEASE_SECONDS);
    let mut written: String = body
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("**Thread:**") {
                thread_line = true;
                format!("**Thread:** {thread}")
            } else if line.trim_start().starts_with("**Lease until:**") {
                lease_line = true;
                format!("**Lease until:** {lease}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    written.push('\n');
    if !thread_line || !lease_line {
        return Err(shape());
    }

    let issue = forge.issue(number)?;
    let statuses = statuses_by(&issue, &forge.owner()?);
    let Some(current) = live_claim(&issue, &statuses, now).or_else(|| latest(&statuses)) else {
        return Ok(Err(format!(
            "#{number} has no status comment. Claim it first"
        )));
    };
    let holder = thread_of(current);
    if holder != thread {
        return Ok(Err(format!(
            "#{number} is held by thread `{holder}`, not `{thread}`, so only that thread can update its status"
        )));
    }
    if handed_over(&issue, &statuses, now).is_some() {
        return Ok(Err(format!(
            "#{number} is {HANDED_OVER}, so the refresh writes its status"
        )));
    }
    forge.edit_comment(current.id, &written)?;
    Ok(Ok(current.id))
}

pub fn run_status(number: &str, thread: &str) -> Result<Verdict, Problem> {
    let parsed: u64 = number.parse().map_err(|_| {
        Problem(format!(
            "`status` takes an issue number, but got `{number}`"
        ))
    })?;
    let mut body = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut body)
        .map_err(|e| Problem(format!("couldn't read the status from stdin: {e}")))?;
    let root = workspace::root()?;
    // So that a claim can't take the issue between the check and the write.
    let _slot = lock::claim_slot(&root)?;
    match update_status(&Gh::new(&root), parsed, thread, &body, now_seconds()?)? {
        Ok(comment) => {
            println!("{{\"issue\":{parsed},\"comment\":{comment}}}");
            Ok(Verdict::Pass)
        }
        Err(reason) => {
            eprintln!("status: {reason}");
            Ok(Verdict::Fail)
        }
    }
}

/// Hands `pr` over for the thread that holds the issue, in one edit of its
/// status comment. A PR that this thread has handed over already keeps its
/// place. Says why not, if this thread may not.
pub fn hand_over(
    forge: &dyn Forge,
    number: u64,
    pr: u64,
    thread: &str,
    now: i64,
) -> Result<Result<(), String>, Problem> {
    let issue = forge.issue(number)?;
    let owner = forge.owner()?;
    if let Some(earlier) = hand_over_of(&issue, &owner, now)
        && (earlier.pr, earlier.thread.as_str()) == (pr, thread)
    {
        return Ok(Ok(()));
    }
    if !is_in_progress(&issue) {
        return Ok(Err(format!(
            "#{number} isn't in progress, so no worker can hand its PR over"
        )));
    }
    let statuses = statuses_by(&issue, &owner);
    let Some(current) = live_claim(&issue, &statuses, now).or_else(|| latest(&statuses)) else {
        return Ok(Err(format!(
            "#{number} has no status comment. Claim it first"
        )));
    };
    let holder = thread_of(current);
    if holder != thread {
        return Ok(Err(format!(
            "#{number} is held by thread `{holder}`, not `{thread}`, so only that thread can hand its PR over"
        )));
    }
    let note = format!("**Handed over:** #{pr} at {}", stamp_with_seconds(now));
    let body = restated(&issue, current, HANDED_OVER, &note, now);
    forge.edit_comment(current.id, &body)?;
    Ok(Ok(()))
}

/// Ends a hand-over whose PR didn't merge: gives the issue `label`, if one,
/// takes `in-progress` away, and parks its status comment, which then says
/// `why`. The labels go first, so that a refresh killed in between leaves an
/// issue that can be claimed, or that waits for the owner. It does nothing if
/// the issue isn't handed over any more.
pub fn hand_back(
    gh: &Gh,
    handed: &HandOver,
    label: Option<&str>,
    why: &str,
    now: i64,
) -> Result<(), Problem> {
    let number = handed.issue;
    let issue = gh.issue(number)?;
    let owner = gh.owner()?;
    if hand_over_of(&issue, &owner, now).as_ref() != Some(handed) {
        return Ok(());
    }
    if let Some(label) = label {
        gh.apply_label(number, label)?;
    }
    gh.remove_label(number, IN_PROGRESS)?;
    let statuses = statuses_by(&issue, &owner);
    let current = latest(&statuses).expect("a handed-over issue has a status comment");
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let note = format!("**Handed back:** #{}: {why}", handed.pr);
    let body = restated(&issue, current, "parked", &note, now);
    gh.edit_comment(current.id, &body)
}

/// The body of the issue's comment `status` with this `State`, then the line
/// `note` in place of what an earlier hand-over said, and a new lease.
fn restated(issue: &Issue, status: &Status, state: &str, note: &str, now: i64) -> String {
    let comment = issue
        .comments
        .iter()
        .find(|comment| comment.id == status.id)
        .expect("status came from the issue's comments");
    let mut body = format!("{STATUS_MARK}\n**State:** {state}\n{note}\n");
    let mut lines = comment.body.lines();
    lines.find(|line| line.trim() == STATUS_MARK);
    for line in lines {
        let is = |name: &str| line.trim_start().starts_with(&format!("**{name}:**"));
        if ["State", "Handed over", "Handed back"].into_iter().any(is) {
            continue;
        }
        if is("Lease until") {
            let lease = stamp(now + LEASE_SECONDS);
            body.push_str(&format!("**Lease until:** {lease}\n"));
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    body
}

#[cfg(test)]
mod tests {
    use super::{
        ANSWER_NEEDED, Claim, HandOver, Host, IN_PROGRESS, LocalBranch, claim, hand_over,
        hand_over_of, local_branches, next, overlap, refusal, seconds, set_up, stamp,
        update_status,
    };
    use crate::Problem;
    use crate::forge::{Comment, Forge, Issue, LISTED_COMMENTS};
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    const OWNER: &str = "owner";
    const NOW: i64 = 60_000_000;
    const SLOTS: usize = 10;
    const TOUCHES: &str = "## Touches\n`crates/a`\n";

    type Interference = Box<dyn Fn(&mut Vec<Issue>)>;

    /// How `Fake::add_label` fails, when a test faults it.
    #[derive(Clone, Copy)]
    enum LabelFault {
        /// `gh issue edit` fails without applying the label.
        Unapplied,
        /// `gh issue edit` applies the label, then fails.
        Applied,
        /// `gh issue edit` fails and leaves the issue unreadable.
        Unreadable,
    }

    /// An in-memory forge. `interfere` runs once, just before the claim reads
    /// the issue again, as another worker's writes would land.
    struct Fake {
        issues: RefCell<Vec<Issue>>,
        next_id: Cell<u64>,
        writes: RefCell<Vec<String>>,
        interfere: RefCell<Option<Interference>>,
        branch_date: Option<String>,
        /// The issue whose read fails, as `gh` out of quota does.
        unreadable: Cell<Option<u64>>,
        label_fault: Cell<Option<LabelFault>>,
    }

    impl Fake {
        fn new(issues: Vec<Issue>) -> Fake {
            Fake {
                issues: RefCell::new(issues),
                next_id: Cell::new(100),
                writes: RefCell::new(Vec::new()),
                interfere: RefCell::new(None),
                branch_date: None,
                unreadable: Cell::new(None),
                label_fault: Cell::new(None),
            }
        }

        fn writes(&self) -> Vec<String> {
            self.writes.borrow().clone()
        }

        fn body_of(&self, id: u64) -> String {
            self.issues.borrow()[0]
                .comments
                .iter()
                .find(|comment| comment.id == id)
                .unwrap()
                .body
                .clone()
        }
    }

    impl Forge for Fake {
        fn owner(&self) -> Result<String, Problem> {
            Ok(OWNER.to_string())
        }

        /// As `gh issue list`, which gives only the first comments.
        fn issues(&self) -> Result<Vec<Issue>, Problem> {
            let mut issues = self.issues.borrow().clone();
            issues.retain(|issue| issue.open);
            for issue in &mut issues {
                issue.comments.truncate(LISTED_COMMENTS);
            }
            Ok(issues)
        }

        fn issue(&self, number: u64) -> Result<Issue, Problem> {
            if self.unreadable.get() == Some(number) {
                return Err(Problem("gh: API rate limit exceeded".to_string()));
            }
            if let Some(interfere) = self.interfere.borrow_mut().take() {
                interfere(&mut self.issues.borrow_mut());
            }
            Ok(self
                .issues
                .borrow()
                .iter()
                .find(|issue| issue.number == number)
                .unwrap()
                .clone())
        }

        fn branch_date(&self, _branch: &str) -> Result<Option<String>, Problem> {
            Ok(self.branch_date.clone())
        }

        fn add_label(&self, number: u64, label: &str) -> Result<(), Problem> {
            self.writes
                .borrow_mut()
                .push(format!("label {number} {label}"));
            let apply = || {
                if let Some(issue) = self
                    .issues
                    .borrow_mut()
                    .iter_mut()
                    .find(|issue| issue.number == number)
                    && !super::has(issue, label)
                {
                    issue.labels.push(label.to_string());
                }
            };
            match self.label_fault.get() {
                None => {
                    apply();
                    Ok(())
                }
                Some(LabelFault::Unapplied) => {
                    Err(Problem("gh: API rate limit exceeded".to_string()))
                }
                Some(LabelFault::Applied) => {
                    apply();
                    Err(Problem("gh: HTTP 502".to_string()))
                }
                Some(LabelFault::Unreadable) => {
                    self.unreadable.set(Some(number));
                    Err(Problem("gh: API rate limit exceeded".to_string()))
                }
            }
        }

        fn post_comment(&self, number: u64, body: &str) -> Result<u64, Problem> {
            let id = self.next_id.get();
            self.next_id.set(id + 1);
            self.writes.borrow_mut().push(format!("post {number}"));
            self.issues
                .borrow_mut()
                .iter_mut()
                .find(|issue| issue.number == number)
                .unwrap()
                .comments
                .push(comment(id, OWNER, body));
            Ok(id)
        }

        fn edit_comment(&self, id: u64, body: &str) -> Result<(), Problem> {
            self.writes.borrow_mut().push(format!("edit {id}"));
            for issue in self.issues.borrow_mut().iter_mut() {
                for comment in &mut issue.comments {
                    if comment.id == id {
                        comment.body = body.to_string();
                    }
                }
            }
            Ok(())
        }
    }

    fn comment(id: u64, author: &str, body: &str) -> Comment {
        Comment {
            id,
            author: author.to_string(),
            body: body.to_string(),
        }
    }

    fn status(state: &str, lease: i64) -> String {
        format!(
            "<!-- status -->\n**State:** {state}\n**Branch:** `b`\n**Lease until:** {}\n",
            stamp(lease)
        )
    }

    fn issue(comments: Vec<Comment>) -> Issue {
        Issue {
            number: 7,
            open: true,
            body: TOUCHES.to_string(),
            labels: vec!["auto:merge".to_string()],
            comments,
            is_parent: false,
        }
    }

    fn try_claim(forge: &Fake) -> Claim {
        try_claim_on(forge, "7-x")
    }

    fn try_claim_on(forge: &Fake, branch: &str) -> Claim {
        claim(forge, 7, branch, "thread", NOW, Host::Linux, "n")
            .map_err(|e| e.0)
            .unwrap()
    }

    #[test]
    fn a_stamp_reads_back_as_the_same_minute() {
        for text in [
            "1970-01-01T00:00Z",
            "2024-02-29T23:59Z",
            "2026-11-09T14:00Z",
            "2100-03-01T00:01Z",
        ] {
            assert_eq!(stamp(seconds(text).unwrap()), text);
        }
        assert_eq!(seconds("1970-01-01T01:00Z"), Some(3600));
        assert_eq!(seconds("1970-01-02T00:00:59Z"), Some(86459));
    }

    #[test]
    fn a_bad_stamp_has_no_seconds() {
        for text in [
            "",
            "tomorrow",
            "2026-11-09",
            "2026-13-09T14:00Z",
            "2026-11-09T25:00Z",
            "2026-11-09T14:00",
            "2026-11-09-01T14:00Z",
            "2026-11-09T14:00:60Z",
            "2026-11-09T14:00:00:00Z",
            "999999999999999-01-01T00:00Z",
        ] {
            assert_eq!(seconds(text), None, "{text}");
        }
    }

    #[test]
    fn overlap_compares_whole_path_parts() {
        assert!(overlap("a/b", "a/b/c"));
        assert!(overlap("a/", "a"));
        assert!(!overlap("a/bc", "a/b"));
    }

    #[test]
    fn a_section_overlaps_its_file_but_no_other_section() {
        assert!(overlap("SPEC.md", "SPEC.md#network"));
        assert!(overlap("SPEC.md#share", "SPEC.md"));
        assert!(overlap("SPEC.md#network", "SPEC.md#network"));
        assert!(overlap("SPEC.md#network", "SPEC.md#NETWORK"));
        assert!(overlap("harness/", "harness/tasks/planner.md#steps"));
        assert!(!overlap("SPEC.md#network", "SPEC.md#share"));
        assert!(!overlap("SPEC.md#network", "HARNESS.md#network"));
        assert!(!overlap("#901", "crates/a"));
    }

    #[test]
    fn a_held_section_blocks_only_its_file_and_itself() {
        for (mine_touches, held, claimable) in [
            ("SPEC.md#share", "SPEC.md#network", true),
            ("SPEC.md#share", "SPEC.md", false),
            ("SPEC.md#share", "SPEC.md#share", false),
            ("SPEC.md", "SPEC.md#network", false),
        ] {
            let mut mine = issue(vec![]);
            mine.body = format!("## Touches\n`{mine_touches}`\n");
            let mut other = held_by("other");
            other.number = 2;
            other.body = format!("## Touches\n`{held}`\n");
            let forge = Fake::new(vec![mine, other]);
            let entries = next(&forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap();
            assert_eq!(
                entries.iter().any(|e| e.issue == 7),
                claimable,
                "{mine_touches} {held}"
            );
            assert_eq!(
                matches!(try_claim(&forge), Claim::Won { .. }),
                claimable,
                "{mine_touches} {held}"
            );
        }
    }

    #[test]
    fn a_first_claim_labels_and_posts_a_full_status() {
        let forge = Fake::new(vec![issue(vec![])]);
        assert_eq!(
            try_claim(&forge),
            Claim::Won {
                comment: 100,
                replaced: None
            }
        );
        assert_eq!(forge.writes(), ["post 7", "label 7 in-progress"]);
        let body = forge.body_of(100);
        for line in [
            "<!-- status -->\n",
            "**State:** working\n",
            "**Thread:** thread\n",
            "**Branch:** `7-x`\n",
            "**Done:** ",
            "**Next:** ",
            "**Decisions:** ",
        ] {
            assert!(body.contains(line), "{line}: {body}");
        }
        let lease = format!("**Lease until:** {}\n", stamp(NOW + 12 * 3600));
        assert!(body.contains(&lease), "{body}");
    }

    #[test]
    fn an_earlier_parked_or_expired_comment_is_edited() {
        for (state, lease) in [("parked", NOW + 3600), ("working", NOW - 60)] {
            let earlier = comment(40, OWNER, &status(state, lease));
            let forge = Fake::new(vec![issue(vec![earlier])]);
            assert_eq!(
                try_claim(&forge),
                Claim::Won {
                    comment: 40,
                    replaced: None
                }
            );
            assert_eq!(forge.writes(), ["edit 40", "label 7 in-progress"]);
        }
    }

    /// #3988 on 2026-12-30: its worker parked it with the reason after the
    /// state, and each later claim lost to that comment until its lease ended.
    #[test]
    fn an_issue_parked_with_a_reason_can_be_claimed() {
        for state in ["parked, until #4016 closes", "Parked until #4016 closes"] {
            let forge = Fake::new(vec![held_by("old")]);
            let body = status_of(state, NOW, "old");
            assert_eq!(update_status(&forge, 7, "old", &body, NOW).unwrap(), Ok(40));
            assert!(forge.body_of(40).contains(state));
            forge.issues.borrow_mut()[0]
                .labels
                .retain(|label| label != IN_PROGRESS);
            assert_eq!(
                try_claim(&forge),
                Claim::Won {
                    comment: 40,
                    replaced: Some("old".to_string())
                },
                "{state}"
            );
        }
    }

    #[test]
    fn a_working_or_waiting_comment_holds_its_issue_until_its_lease_ends() {
        for state in ["working", "waiting", "waiting, for the parked #4016"] {
            let held = |lease| {
                let comment = comment(40, OWNER, &status(state, lease));
                Fake::new(vec![issue(vec![comment])])
            };
            let lost = Claim::Lost("another claim on #7 won".to_string());
            assert_eq!(try_claim(&held(NOW + 60)), lost, "{state}");
            let won = try_claim(&held(NOW));
            assert!(matches!(won, Claim::Won { comment: 40, .. }), "{state}");
        }
    }

    fn rival(id: u64, author: &'static str) -> Interference {
        rival_at(0, id, author)
    }

    /// An issue for a Mac that overlaps #7.
    fn overlapping() -> Issue {
        let mut issue = issue(vec![]);
        issue.number = 8;
        issue.labels.push("host:macos".to_string());
        issue
    }

    /// A live status comment on the issue at `index` in the forge.
    fn rival_at(index: usize, id: u64, author: &'static str) -> Interference {
        Box::new(move |issues| {
            issues[index]
                .comments
                .push(comment(id, author, &status("working", NOW + 3600)));
        })
    }

    #[test]
    fn claim_race_table() {
        struct Case {
            name: &'static str,
            interfere: Option<Interference>,
            reuses: bool,
            won: bool,
            retired: bool,
        }
        for case in [
            Case {
                name: "alone",
                interfere: None,
                reuses: false,
                won: true,
                retired: false,
            },
            Case {
                name: "a lower live comment wins",
                interfere: Some(rival(50, OWNER)),
                reuses: false,
                won: false,
                retired: true,
            },
            Case {
                name: "a higher live comment loses",
                interfere: Some(rival(900, OWNER)),
                reuses: false,
                won: true,
                retired: false,
            },
            Case {
                name: "a stranger can't win",
                interfere: Some(rival(50, "stranger")),
                reuses: false,
                won: true,
                retired: false,
            },
            Case {
                name: "overwritten by another claim",
                interfere: Some(Box::new(|issues| {
                    issues[0].comments[0].body = status("working", NOW + 7200);
                })),
                reuses: false,
                won: false,
                retired: false,
            },
            Case {
                name: "parked to land while claiming",
                interfere: Some(Box::new(|issues| {
                    issues[0].labels.push("land-needed".to_string());
                })),
                reuses: false,
                won: false,
                retired: true,
            },
            Case {
                name: "parked on a question while claiming",
                interfere: Some(Box::new(|issues| {
                    issues[0].labels.push("answer-needed".to_string());
                })),
                reuses: false,
                won: false,
                retired: true,
            },
            Case {
                name: "closed while claiming",
                interfere: Some(Box::new(|issues| issues[0].open = false)),
                reuses: false,
                won: false,
                retired: true,
            },
            Case {
                name: "deleted by someone",
                interfere: Some(Box::new(|issues| issues[0].comments.clear())),
                reuses: false,
                won: false,
                retired: false,
            },
            Case {
                name: "a lower live claim on an overlapping issue wins",
                interfere: Some(rival_at(1, 50, OWNER)),
                reuses: false,
                won: false,
                retired: true,
            },
            Case {
                name: "a higher live claim on an overlapping issue loses",
                interfere: Some(rival_at(1, 900, OWNER)),
                reuses: false,
                won: true,
                retired: false,
            },
            Case {
                name: "a reused comment loses to any claim on an overlapping issue",
                interfere: Some(rival_at(1, 900, OWNER)),
                reuses: true,
                won: false,
                retired: true,
            },
            Case {
                name: "a reused comment wins with no claim on an overlapping issue",
                interfere: None,
                reuses: true,
                won: true,
                retired: false,
            },
            Case {
                name: "a claim on an issue that doesn't overlap doesn't count",
                interfere: Some(rival_at(2, 50, OWNER)),
                reuses: true,
                won: true,
                retired: false,
            },
            Case {
                name: "a claim on this host waits for the claim slot instead",
                interfere: Some(rival_at(3, 50, OWNER)),
                reuses: false,
                won: true,
                retired: false,
            },
            Case {
                name: "a stranger on an overlapping issue can't win",
                interfere: Some(rival_at(1, 50, "stranger")),
                reuses: false,
                won: true,
                retired: false,
            },
            Case {
                name: "a claim on an overlapping issue that is parked doesn't count",
                interfere: Some(Box::new(|issues| {
                    rival_at(1, 50, OWNER)(issues);
                    issues[1].labels.push("answer-needed".to_string());
                })),
                reuses: false,
                won: true,
                retired: false,
            },
        ] {
            let earlier_body = status("parked", NOW + 3600);
            let earlier = comment(40, OWNER, &earlier_body);
            let (comments, mine) = if case.reuses {
                (vec![earlier], 40)
            } else {
                (vec![], 100)
            };
            let mut apart = overlapping();
            apart.number = 9;
            apart.body = "## Touches\n`crates/b`\n".to_string();
            let mut here = issue(vec![]);
            here.number = 10;
            let forge = Fake::new(vec![issue(comments), overlapping(), apart, here]);
            *forge.interfere.borrow_mut() = case.interfere;
            let result = try_claim(&forge);
            assert_eq!(
                matches!(result, Claim::Won { .. }),
                case.won,
                "{}",
                case.name
            );
            // A loser leaves no `in-progress`, which would keep its issue
            // claimed with no live status.
            let labeled = forge.writes().contains(&"label 7 in-progress".to_string());
            assert_eq!(labeled, case.won, "{}", case.name);
            let edits = forge
                .writes()
                .iter()
                .filter(|write| **write == format!("edit {mine}"))
                .count();
            assert_eq!(
                edits > usize::from(case.reuses),
                case.retired,
                "{}",
                case.name
            );
            if case.retired {
                if case.reuses {
                    assert_eq!(forge.body_of(mine), earlier_body, "{}", case.name);
                } else {
                    assert!(
                        forge.body_of(mine).contains("**State:** parked"),
                        "{}",
                        case.name
                    );
                }
            }
        }
    }

    /// A comment left live with no label would make every dispatch start a
    /// worker that loses to it, until its lease runs out. The read that fails
    /// is the overlapping issue's, after the claim leads on its own.
    #[test]
    fn a_claim_that_can_not_read_again_retires_its_comment() {
        let forge = Fake::new(vec![issue(vec![]), overlapping()]);
        forge.unreadable.set(Some(8));
        let result = claim(&forge, 7, "7-x", "thread", NOW, Host::Linux, "n");
        assert!(result.is_err());
        assert!(forge.body_of(100).contains("**State:** parked"));
        assert_eq!(forge.writes(), ["post 7", "edit 100"]);
    }

    #[test]
    fn a_claim_whose_label_does_not_land_retires_its_comment() {
        let forge = Fake::new(vec![issue(vec![])]);
        forge.label_fault.set(Some(LabelFault::Unapplied));
        let result = claim(&forge, 7, "7-x", "thread", NOW, Host::Linux, "n");
        assert!(result.is_err());
        assert!(forge.body_of(100).contains("**State:** parked"));
        assert_eq!(
            forge.writes(),
            ["post 7", "label 7 in-progress", "edit 100"]
        );

        forge.label_fault.set(None);
        assert_eq!(
            try_claim(&forge),
            Claim::Won {
                comment: 100,
                replaced: None,
            }
        );

        let overlap = Fake::new(vec![issue(vec![]), overlapping()]);
        overlap.label_fault.set(Some(LabelFault::Unapplied));
        assert!(claim(&overlap, 7, "7-x", "thread", NOW, Host::Linux, "n").is_err());
        overlap.label_fault.set(None);
        assert!(matches!(
            claim(&overlap, 8, "8-x", "mac", NOW, Host::Macos, "m").unwrap(),
            Claim::Won { .. }
        ));
    }

    #[test]
    fn a_claim_whose_label_does_not_land_restores_a_reused_comment() {
        let earlier = status_of("parked", NOW - 3600, "old");
        let mut forge = Fake::new(vec![issue(vec![comment(40, OWNER, &earlier)])]);
        forge.branch_date = Some(stamp(NOW - 7200));
        forge.label_fault.set(Some(LabelFault::Unapplied));
        assert!(claim(&forge, 7, "b", "thread", NOW, Host::Linux, "n").is_err());
        assert_eq!(forge.body_of(40), earlier);
        assert_eq!(
            forge.writes(),
            ["edit 40", "label 7 in-progress", "edit 40"]
        );

        forge.label_fault.set(None);
        assert_eq!(
            try_claim_on(&forge, "b"),
            Claim::Won {
                comment: 40,
                replaced: Some("old".to_string()),
            }
        );
    }

    #[test]
    fn a_claim_keeps_its_comment_live_when_the_label_landed_or_can_not_be_checked() {
        let fresh = Fake::new(vec![issue(vec![])]);
        fresh.label_fault.set(Some(LabelFault::Applied));
        assert!(claim(&fresh, 7, "7-x", "thread", NOW, Host::Linux, "n").is_err());
        assert!(fresh.body_of(100).contains("**State:** working"));
        assert_eq!(fresh.writes(), ["post 7", "label 7 in-progress"]);
        assert_eq!(
            next(&fresh, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap(),
            []
        );
        // Not parked beside `in-progress`, so it becomes abandoned once the lease expires.
        let expired = next(
            &fresh,
            NOW + 12 * 3600 + 60,
            Host::Linux,
            SLOTS,
            &[],
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].issue, 7);

        let earlier = status_of("parked", NOW - 3600, "old");
        let mut returning = Fake::new(vec![issue(vec![comment(40, OWNER, &earlier)])]);
        returning.branch_date = Some(stamp(NOW - 7200));
        returning.label_fault.set(Some(LabelFault::Applied));
        assert!(claim(&returning, 7, "b", "thread", NOW, Host::Linux, "n").is_err());
        assert!(returning.body_of(40).contains("**State:** working"));
        assert_eq!(returning.writes(), ["edit 40", "label 7 in-progress"]);

        let unreadable = Fake::new(vec![issue(vec![])]);
        unreadable.label_fault.set(Some(LabelFault::Unreadable));
        assert!(claim(&unreadable, 7, "7-x", "thread", NOW, Host::Linux, "n").is_err());
        assert!(unreadable.body_of(100).contains("**State:** working"));
        assert_eq!(unreadable.writes(), ["post 7", "label 7 in-progress"]);
    }

    /// The owner answers the other host's issue, and its claim lands, between
    /// this claim's two reads.
    #[test]
    fn an_overlapping_issue_parked_at_the_first_read_still_counts() {
        let mut parked = overlapping();
        parked.labels.push("answer-needed".to_string());
        let forge = Fake::new(vec![issue(vec![]), parked]);
        *forge.interfere.borrow_mut() = Some(Box::new(|issues| {
            issues[1].labels.retain(|label| label != "answer-needed");
            rival_at(1, 50, OWNER)(issues);
        }));
        assert!(matches!(try_claim(&forge), Claim::Lost(_)));
    }

    #[test]
    fn a_takeover_must_be_on_the_abandoned_branch() {
        let taken = || {
            let mut held = issue(vec![comment(40, OWNER, &status("working", NOW - 600))]);
            held.labels.push("in-progress".to_string());
            let mut forge = Fake::new(vec![held]);
            forge.branch_date = Some(stamp(NOW - 1200));
            forge
        };
        let wrong = taken();
        assert!(matches!(try_claim_on(&wrong, "7-x"), Claim::Lost(_)));
        assert_eq!(wrong.writes(), Vec::<String>::new());
        let right = taken();
        assert_eq!(
            try_claim_on(&right, "b"),
            Claim::Won {
                comment: 40,
                replaced: None
            }
        );
    }

    #[test]
    fn a_failed_or_lost_takeover_leaves_the_issue_abandoned() {
        let earlier = status_of("working", NOW - 600, "old");
        let abandoned = || {
            let mut held = issue(vec![comment(40, OWNER, &earlier)]);
            held.labels.push("in-progress".to_string());
            let mut forge = Fake::new(vec![held, overlapping()]);
            forge.branch_date = Some(stamp(NOW - 1200));
            forge
        };
        let stays_abandoned = |forge: &Fake| {
            assert_eq!(forge.body_of(40), earlier);
            let entries = next(forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].issue, 7);
            assert_eq!(entries[0].branch.as_deref(), Some("b"));
            assert_eq!(
                try_claim_on(forge, "b"),
                Claim::Won {
                    comment: 40,
                    replaced: Some("old".to_string()),
                }
            );
        };

        let forge = abandoned();
        forge.unreadable.set(Some(8));
        assert!(claim(&forge, 7, "b", "thread", NOW, Host::Linux, "n").is_err());
        forge.unreadable.set(None);
        stays_abandoned(&forge);

        let forge = abandoned();
        *forge.interfere.borrow_mut() = Some(rival_at(1, 900, OWNER));
        assert!(matches!(try_claim_on(&forge, "b"), Claim::Lost(_)));
        forge.issues.borrow_mut()[1].comments.clear();
        stays_abandoned(&forge);

        let forge = abandoned();
        forge.label_fault.set(Some(LabelFault::Unapplied));
        assert!(claim(&forge, 7, "b", "thread", NOW, Host::Linux, "n").is_err());
        forge.label_fault.set(None);
        stays_abandoned(&forge);
    }

    #[test]
    fn a_retired_comment_is_no_longer_live() {
        let forge = Fake::new(vec![issue(vec![])]);
        *forge.interfere.borrow_mut() = Some(rival(50, OWNER));
        try_claim(&forge);
        let retired = forge.body_of(100);
        let parsed = super::Status::parse(&comment(100, OWNER, &retired)).unwrap();
        assert!(!parsed.is_live(NOW));
    }

    #[test]
    fn an_issue_that_can_not_be_claimed_gets_no_writes() {
        let mut parked = issue(vec![]);
        parked.labels.push("land-needed".to_string());
        let mut live = issue(vec![comment(40, OWNER, &status("working", NOW + 3600))]);
        live.labels.push("in-progress".to_string());
        let mut blocked = issue(vec![]);
        blocked.body.push_str("\nBlocked by #8.\n");
        let blocker = Issue {
            number: 8,
            body: String::new(),
            labels: vec![],
            ..issue(vec![])
        };
        let mut other = issue(vec![comment(40, OWNER, &status("working", NOW + 3600))]);
        other.number = 2;
        other.labels.push("in-progress".to_string());
        for issues in [
            vec![parked],
            vec![live],
            vec![blocked, blocker],
            vec![issue(vec![]), other],
            vec![],
        ] {
            let forge = Fake::new(issues);
            assert!(matches!(try_claim(&forge), Claim::Lost(_)));
            assert_eq!(forge.writes(), Vec::<String>::new());
        }
    }

    fn status_of(state: &str, lease: i64, thread: &str) -> String {
        format!(
            "<!-- status -->\n**State:** {state}\n**Thread:** {thread}\n**Branch:** `b`\n**Lease until:** {}\n**Done:** x\n",
            stamp(lease)
        )
    }

    fn held_by(thread: &str) -> Issue {
        let mut held = issue(vec![comment(
            40,
            OWNER,
            &status_of("working", NOW + 3600, thread),
        )]);
        held.labels.push("in-progress".to_string());
        held
    }

    /// #121 on 2026-11-11: parked on a question, answered, and dispatched
    /// again, which must continue on the branch its PR is on.
    #[test]
    fn a_returning_issue_continues_on_its_branch() {
        let mut parked = issue(vec![comment(
            40,
            OWNER,
            &status_of("parked", NOW - 3600, "old"),
        )]);
        parked.labels.push("answer-needed".to_string());
        let mut forge = Fake::new(vec![parked]);
        forge.branch_date = Some(stamp(NOW - 7200));
        assert_eq!(
            next(&forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap(),
            []
        );

        forge.issues.borrow_mut()[0]
            .labels
            .retain(|l| l != "answer-needed");
        let branches = ["7-x", "b"].map(|name| LocalBranch {
            name: name.to_string(),
            worktree: Some(format!("/w/{name}")),
        });
        let entries = next(&forge, NOW, Host::Linux, SLOTS, &branches, &HashSet::new()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].branch.as_deref(), Some("b"));
        assert_eq!(entries[0].worktree.as_deref(), Some("/w/b"));

        assert!(matches!(try_claim_on(&forge, "7-x"), Claim::Lost(_)));
        assert_eq!(forge.writes(), Vec::<String>::new());
        assert_eq!(
            try_claim_on(&forge, "b"),
            Claim::Won {
                comment: 40,
                replaced: Some("old".to_string())
            }
        );
    }

    #[test]
    fn a_returning_issue_finds_its_status_past_the_listed_comments() {
        let mut comments: Vec<Comment> = (0..LISTED_COMMENTS as u64)
            .map(|id| comment(id + 1, "stranger", "hello"))
            .collect();
        comments.push(comment(500, OWNER, &status_of("parked", NOW - 60, "old")));
        let mut forge = Fake::new(vec![issue(comments)]);
        forge.branch_date = Some(stamp(NOW - 7200));
        let entries = next(&forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap();
        assert_eq!(entries[0].branch.as_deref(), Some("b"));
    }

    /// A claim that lost a race retires its comment with a lease in the same
    /// minute as the winner's, and a higher id.
    /// A blocker at the comment limit is read again, and may have closed since.
    #[test]
    fn a_blocker_that_closes_before_its_full_read_blocks_nothing() {
        let mut blocker = issue(vec![comment(1, "someone", "x"); LISTED_COMMENTS]);
        blocker.number = 3;
        blocker.labels.clear();
        let mut blocked = issue(vec![]);
        blocked.body.push_str("\nBlocked by #3.\n");
        let forge = Fake::new(vec![blocker, blocked]);
        let listed = || {
            next(&forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new())
                .unwrap()
                .len()
        };
        assert_eq!(listed(), 0);
        *forge.interfere.borrow_mut() = Some(Box::new(|issues| issues[0].open = false));
        assert_eq!(listed(), 1);
    }

    #[test]
    fn a_retired_loser_is_not_the_last_claim() {
        let winner = status_of("parked", NOW + 3600, "won");
        let loser = status_of("parked", NOW + 3600, "lost").replace("`b`", "`gone`");
        let mut forge = Fake::new(vec![issue(vec![
            comment(40, OWNER, &winner),
            comment(41, OWNER, &loser),
        ])]);
        forge.branch_date = Some(stamp(NOW - 7200));
        let entries = next(&forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap();
        assert_eq!(entries[0].branch.as_deref(), Some("b"));
        assert_eq!(update(&forge, "won", &winner), Ok(40));
    }

    #[test]
    fn a_returning_issue_whose_branch_is_gone_starts_fresh() {
        let forge = Fake::new(vec![issue(vec![comment(
            40,
            OWNER,
            &status_of("parked", NOW - 3600, "old"),
        )])]);
        let entries = next(&forge, NOW, Host::Linux, SLOTS, &[], &HashSet::new()).unwrap();
        assert_eq!(entries[0].branch, None);
        assert!(matches!(try_claim_on(&forge, "7-x"), Claim::Won { .. }));
    }

    #[test]
    fn a_claim_replaces_no_thread_when_it_is_the_first_or_the_same() {
        let forge = Fake::new(vec![issue(vec![])]);
        assert_eq!(
            try_claim(&forge),
            Claim::Won {
                comment: 100,
                replaced: None
            }
        );
        let forge = Fake::new(vec![issue(vec![comment(
            40,
            OWNER,
            &status_of("parked", NOW - 3600, "thread"),
        )])]);
        assert_eq!(
            try_claim(&forge),
            Claim::Won {
                comment: 40,
                replaced: None
            }
        );
    }

    #[test]
    fn only_the_holder_passes_a_live_claim() {
        let held = held_by("t");
        assert_eq!(refusal(&held, OWNER, NOW, Some("t")), None);
        for thread in [Some("u"), None] {
            let why = refusal(&held, OWNER, NOW, thread).unwrap();
            assert!(why.contains("`t`"), "{why}");
        }
    }

    #[test]
    fn with_no_live_claim_anyone_passes() {
        let mut parked = held_by("t");
        parked.labels.push("land-needed".to_string());
        let mut unlabeled = held_by("t");
        unlabeled.labels.clear();
        let mut closed = held_by("t");
        closed.open = false;
        let mut expired = held_by("t");
        expired.comments[0].body = status_of("working", NOW - 60, "t");
        let mut retired = held_by("t");
        retired.comments[0].body = status_of("parked", NOW + 3600, "t");
        let stranger = {
            let mut held = held_by("t");
            held.comments[0].author = "stranger".to_string();
            held
        };
        for issue in [parked, unlabeled, closed, expired, retired, stranger] {
            for thread in [Some("t"), Some("u"), None] {
                assert_eq!(refusal(&issue, OWNER, NOW, thread), None);
            }
        }
    }

    #[test]
    fn the_lowest_live_status_holds_the_claim() {
        let mut held = held_by("t");
        held.comments.push(comment(
            30,
            OWNER,
            &status_of("working", NOW + 3600, "first"),
        ));
        assert_eq!(refusal(&held, OWNER, NOW, Some("first")), None);
        assert!(refusal(&held, OWNER, NOW, Some("t")).is_some());
    }

    fn update(forge: &Fake, thread: &str, body: &str) -> Result<u64, String> {
        update_status(forge, 7, thread, body, NOW).unwrap()
    }

    #[test]
    fn the_holder_updates_its_status_and_renews_the_lease() {
        let forge = Fake::new(vec![held_by("t")]);
        let body = status_of("working", NOW - 99_999, "t").replace("x\n", "tests pass\n");
        assert_eq!(update(&forge, "t", &body), Ok(40));
        assert_eq!(forge.writes(), ["edit 40"]);
        let written = forge.body_of(40);
        assert!(written.contains("**Done:** tests pass\n"), "{written}");
        let lease = format!("**Lease until:** {}\n", stamp(NOW + 12 * 3600));
        assert!(written.contains(&lease), "{written}");
    }

    #[test]
    fn another_thread_can_not_update_the_status() {
        let forge = Fake::new(vec![held_by("t")]);
        let why = update(&forge, "u", &status_of("working", NOW, "u")).unwrap_err();
        assert!(why.contains("`t`"), "{why}");
        assert_eq!(forge.writes(), Vec::<String>::new());
    }

    #[test]
    fn the_last_holder_updates_a_parked_or_closed_issue() {
        let mut closed = held_by("t");
        closed.open = false;
        closed.comments[0].body = status_of("parked", NOW - 60, "t");
        let forge = Fake::new(vec![closed]);
        let body = status_of("parked", NOW, "t");
        assert!(update(&forge, "u", &body).is_err());
        assert_eq!(update(&forge, "t", &body), Ok(40));
    }

    fn hand_over_at(forge: &Fake, thread: &str, now: i64) -> Result<HandOver, String> {
        hand_over(forge, 7, 90, thread, now).unwrap()?;
        Ok(hand_over_of(&forge.issue(7).unwrap(), OWNER, now).unwrap())
    }

    #[test]
    fn a_hand_over_edits_the_status_and_keeps_its_place() {
        let forge = Fake::new(vec![held_by("t")]);
        let first = hand_over_at(&forge, "t", NOW + 61).unwrap();
        assert_eq!((first.at, first.pr, first.issue), (NOW + 61, 90, 7));
        assert_eq!(forge.writes(), ["edit 40"]);
        let written = forge.body_of(40);
        assert!(written.contains("**State:** handed over\n"), "{written}");
        assert!(written.contains("**Done:** x\n"), "{written}");
        let lease = format!("**Lease until:** {}\n", stamp(NOW + 61 + 12 * 3600));
        assert!(written.contains(&lease), "{written}");

        // Handed over again, as by a worker that was stopped, it stays first.
        assert_eq!(hand_over_at(&forge, "t", NOW + 900), Ok(first));
        assert_eq!(forge.writes(), ["edit 40"]);
        // And the worker's next status can't take it back.
        let body = status_of("working", NOW, "t");
        let why = update(&forge, "t", &body).unwrap_err();
        assert!(why.contains("handed over"), "{why}");
    }

    #[test]
    fn only_the_thread_that_holds_an_issue_in_progress_hands_it_over() {
        let forge = Fake::new(vec![held_by("t")]);
        let why = hand_over_at(&forge, "u", NOW).unwrap_err();
        assert!(why.contains("`t`"), "{why}");
        let with = |labels: &[&str]| {
            let mut issue = held_by("t");
            issue.labels = labels.iter().map(|label| label.to_string()).collect();
            Fake::new(vec![issue])
        };
        for labels in [
            &["auto:merge"][..],
            &["auto:merge", IN_PROGRESS, ANSWER_NEEDED],
        ] {
            let forge = with(labels);
            assert!(hand_over_at(&forge, "t", NOW).is_err(), "{labels:?}");
            assert_eq!(forge.writes(), Vec::<String>::new());
        }
        assert_eq!(forge.writes(), Vec::<String>::new());
    }

    #[test]
    fn hand_overs_are_ordered_by_time_and_then_by_pr() {
        let at = |at, pr| HandOver {
            at,
            pr,
            issue: 100 - pr,
            thread: String::new(),
        };
        let mut waiting = [at(2, 4), at(1, 9), at(1, 8)];
        waiting.sort();
        assert_eq!(waiting, [at(1, 8), at(1, 9), at(2, 4)]);
    }

    #[test]
    fn a_status_update_must_be_a_status_comment() {
        let forge = Fake::new(vec![held_by("t")]);
        for body in ["just words\n", "<!-- status -->\n**State:** working\n"] {
            assert!(update_status(&forge, 7, "t", body, NOW).is_err(), "{body}");
        }
        let empty = Fake::new(vec![issue(vec![])]);
        assert!(update(&empty, "t", &status_of("working", NOW, "t")).is_err());
        assert_eq!(forge.writes(), Vec::<String>::new());
    }

    fn git(dir: &Path, args: &[&str]) {
        git_at(dir, NOW, args);
    }

    /// Runs `git` with `time` as the date of any commit it makes.
    fn git_at(dir: &Path, time: i64, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=x", "-c", "user.email=x@x"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_COMMITTER_DATE", format!("@{time} +0000"))
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    const SETUP: &str = include_str!("../../scripts/setup-worktree.sh");

    /// A main checkout with one commit, and a new worktree of it.
    fn checkout(name: &str) -> (PathBuf, PathBuf) {
        let top = std::env::temp_dir().join(format!("xtask-work-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let main = top.join("main");
        fs::create_dir_all(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        for (directory, name, text) in [
            ("scripts", "setup-worktree.sh", SETUP),
            (".cargo", "config.toml", ""),
        ] {
            fs::create_dir(main.join(directory)).unwrap();
            fs::write(main.join(directory).join(name), text).unwrap();
        }
        git(&main, &["add", "--all"]);
        git(&main, &["commit", "-q", "-m", "x"]);
        git(&main, &["worktree", "add", "-q", "-b", "7-x", "../7-x"]);
        (main, top.join("7-x"))
    }

    /// #2492: its first worker stopped before it claimed the issue, so no
    /// status comment named the branch, and the next launch made another one.
    #[test]
    fn a_relaunched_issue_keeps_the_branch_its_first_launch_made() {
        let (main, worktree) = checkout("relaunched");
        let held = fs::canonicalize(&worktree).unwrap();
        let forge = Fake::new(vec![issue(vec![])]);
        let listed = || {
            let branches = local_branches(&main).unwrap();
            let entry = next(&forge, NOW, Host::Linux, SLOTS, &branches, &HashSet::new())
                .unwrap()
                .remove(0);
            (entry.branch, entry.worktree)
        };
        let commit = |branch: &str, time: i64| {
            git(&main, &["checkout", "-q", "-b", branch]);
            git_at(&main, time, &["commit", "-q", "--allow-empty", "-m", "x"]);
            git(&main, &["checkout", "-q", "main"]);
        };
        commit("70-other", NOW + 60);
        commit("7-first", NOW + 20);
        commit("7-second", NOW + 40);

        let held = held.to_str().unwrap().to_string();
        assert_eq!(listed(), (Some("7-x".to_string()), Some(held)));

        git(&main, &["worktree", "remove", "../7-x"]);
        assert_eq!(listed(), (Some("7-second".to_string()), None));

        git(&main, &["branch", "-q", "-D", "7-x", "7-first", "7-second"]);
        assert_eq!(listed(), (None, None));
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    #[test]
    fn claim_links_notes_from_the_main_checkout_when_it_has_them() {
        let (main, worktree) = checkout("notes");
        fs::create_dir(main.join("notes")).unwrap();
        set_up(&worktree).unwrap();
        let link = worktree.join("notes");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            main.canonicalize().unwrap().join("notes")
        );
        set_up(&worktree).unwrap();
        assert_eq!(
            fs::read_link(&link).unwrap(),
            main.canonicalize().unwrap().join("notes")
        );
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    /// On macOS there are no places to wait for, so Cargo stays as it is.
    #[test]
    fn claim_has_cargo_refuse_a_plain_build_in_a_worktree_on_linux() {
        let (main, worktree) = checkout("settings");
        set_up(&main).unwrap();
        set_up(&worktree).unwrap();
        set_up(&worktree).unwrap();
        let settings = fs::read_to_string(worktree.join(".cargo/worktree.toml"));
        assert_eq!(
            settings.is_ok_and(|text| text.contains("scripts/worktree-cargo.sh")),
            cfg!(target_os = "linux")
        );
        assert!(!main.join(".cargo/worktree.toml").exists());
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    #[test]
    fn claim_links_no_notes_when_the_main_checkout_has_none() {
        let (main, worktree) = checkout("none");
        set_up(&worktree).unwrap();
        set_up(&worktree).unwrap();
        assert!(fs::symlink_metadata(worktree.join("notes")).is_err());
        assert!(fs::symlink_metadata(main.join("notes")).is_err());
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    #[test]
    fn claim_keeps_notes_that_are_already_there() {
        let (main, worktree) = checkout("kept");
        fs::create_dir(main.join("notes")).unwrap();
        fs::create_dir(worktree.join("notes")).unwrap();
        set_up(&worktree).unwrap();
        assert!(
            fs::symlink_metadata(worktree.join("notes"))
                .unwrap()
                .is_dir()
        );
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }

    #[test]
    fn claim_links_no_notes_in_the_main_checkout_itself() {
        let (main, _) = checkout("itself");
        fs::create_dir(main.join("notes")).unwrap();
        set_up(&main).unwrap();
        assert!(fs::symlink_metadata(main.join("notes")).unwrap().is_dir());
        fs::remove_dir_all(main.parent().unwrap()).unwrap();
    }
}
