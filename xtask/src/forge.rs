//! What the harness reads from GitHub and writes to it.

use crate::Problem;
use crate::accepts::{self, Armed};
use crate::json::{self, Json};
use crate::lock::Hold;
use crate::waits::{self, Action};
use crate::work;
use std::io::{ErrorKind, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

const FIELDS: &str = "number,state,body,labels,comments,subIssuesSummary";
const ISSUE_LIMIT: usize = 2000;
/// `gh issue list` gives at most this many comments per issue.
pub const LISTED_COMMENTS: usize = 100;
const PR_LIMIT: usize = 1000;
/// GitHub gives at most this many items in one GraphQL page.
const LINKED_LIMIT: usize = 100;
pub const ISSUES: &str = "repos/{owner}/{repo}/issues";
/// How much of a status's description GitHub takes, in characters.
const DESCRIPTION_LIMIT: usize = 140;

#[derive(Clone, Debug)]
pub struct Comment {
    pub id: u64,
    pub author: String,
    pub body: String,
}

#[derive(Clone, Debug)]
pub struct Issue {
    pub number: u64,
    pub open: bool,
    pub body: String,
    pub labels: Vec<String>,
    pub comments: Vec<Comment>,
    /// Whether GitHub lists a sub-issue under this one, open or closed.
    pub is_parent: bool,
}

/// An open issue, as far as the nightly report needs one.
pub struct OpenIssue {
    pub number: u64,
    pub title: String,
    pub labels: Vec<String>,
    pub pinned: bool,
}

/// A PR, as far as the merge sequence needs one.
pub struct PullRequest {
    pub state: String,
    /// A branch in another repository, whose name means nothing in this one.
    pub from_fork: bool,
    pub head_ref: String,
    pub base_ref: String,
    pub body: String,
    /// The issues in this repository that GitHub will close when this merges,
    /// from any closing word.
    pub closing_issues: Vec<u64>,
    pub changes_requested: bool,
}

/// An open issue, as far as the roadmap needs one.
pub struct RoadmapIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    /// The issue that GitHub lists this one under, as a sub-issue.
    pub parent: Option<u64>,
    /// When the issue was opened, in seconds since 1970.
    pub created: i64,
    pub sub_issues: SubIssues,
}

/// A closed issue that a search found, as far as the roadmap needs one.
pub struct ClosedIssue {
    pub number: u64,
    pub body: String,
    pub sub_issues: SubIssues,
}

/// A status on a commit, and the page it leads to.
pub struct LinkedStatus {
    pub commit: String,
    /// Who set it, or nothing when GitHub names nobody.
    pub author: String,
    pub link: String,
}

/// What GitHub counts under an issue, so that nothing has to list them.
pub struct SubIssues {
    pub closed: u64,
    pub total: u64,
}

/// An open PR, as far as `refresh` and the roadmap need one.
pub struct OpenPr {
    pub number: u64,
    pub title: String,
    pub labels: Vec<String>,
    pub from_fork: bool,
    pub head_ref: String,
    pub head: String,
    pub closing_issues: Vec<u64>,
    /// Whether the owner armed auto-merge, which approves a waiting PR.
    pub auto_merge: bool,
}

pub trait Forge {
    /// The login of the repository's owner.
    fn owner(&self) -> Result<String, Problem>;
    /// The open issues. Reading the closed ones too takes longer with each
    /// issue that closes.
    fn issues(&self) -> Result<Vec<Issue>, Problem>;
    /// The owner login and open issues for `cargo xtask next`, which may fall
    /// back to REST when GraphQL quota is exhausted. The boolean says whether
    /// each issue already holds all of its comments.
    fn next_snapshot(&self) -> Result<(String, Vec<Issue>, bool), Problem> {
        Ok((self.owner()?, self.issues()?, false))
    }
    fn issue(&self, number: u64) -> Result<Issue, Problem>;
    /// The date of the branch's newest commit, or `None` if there's no branch.
    fn branch_date(&self, branch: &str) -> Result<Option<String>, Problem>;
    fn add_label(&self, number: u64, label: &str) -> Result<(), Problem>;
    /// Returns the new comment's id.
    fn post_comment(&self, number: u64, body: &str) -> Result<u64, Problem>;
    fn edit_comment(&self, id: u64, body: &str) -> Result<(), Problem>;
}

/// The real forge, through the `gh` command.
pub struct Gh {
    root: PathBuf,
}

impl Gh {
    pub fn new(root: &Path) -> Gh {
        Gh {
            root: root.to_path_buf(),
        }
    }

    fn output(&self, args: &[&str], input: Option<&str>) -> Result<Output, Problem> {
        let stdin = if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        self.spawned(args, stdin, input)
    }

    fn spawned(&self, args: &[&str], stdin: Stdio, input: Option<&str>) -> Result<Output, Problem> {
        let couldnt = |e: std::io::Error| Problem(format!("couldn't run `gh`: {e}"));
        let mut child = Command::new("gh")
            .args(args)
            .current_dir(&self.root)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(couldnt)?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take().expect("stdin is piped");
            // `gh` can exit before reading its input. Its exit status and its
            // error message say what happened.
            match stdin.write_all(input.as_bytes()) {
                Err(e) if e.kind() != ErrorKind::BrokenPipe => return Err(couldnt(e)),
                _ => {}
            }
        }
        child.wait_with_output().map_err(couldnt)
    }

    fn text(&self, args: &[&str], input: Option<&str>) -> Result<String, Problem> {
        self.checked(args, self.output(args, input)?)
    }

    fn checked(&self, args: &[&str], output: Output) -> Result<String, Problem> {
        if !output.status.success() {
            return Err(Problem(format!(
                "`gh {}` failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn json(&self, args: &[&str]) -> Result<Json, Problem> {
        json::parse(&self.text(args, None)?)
            .map_err(|e| Problem(format!("couldn't read `gh {}` output: {e}", args.join(" "))))
    }

    pub fn pull_request(&self, number: u64) -> Result<PullRequest, Problem> {
        let value = self.json(&[
            "pr",
            "view",
            &number.to_string(),
            "--json",
            "url,isCrossRepository,state,headRefName,baseRefName,body,closingIssuesReferences,reviews",
        ])?;
        read_pull_request(&value).ok_or_else(|| unexpected("gh pr view"))
    }

    /// What GitHub's API says at `path`, or `None` if nothing is there.
    fn found(&self, path: &str) -> Result<Option<Json>, Problem> {
        let args = ["api", path];
        let output = self.output(&args, None)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() && stderr.contains("HTTP 404") {
            return Ok(None);
        }
        let text = self.checked(&args, output)?;
        json::parse(&text)
            .map(Some)
            .map_err(|e| Problem(format!("couldn't read `gh api {path}` output: {e}")))
    }

    /// The issue that an `Owner action:` line names, if it may name it.
    pub fn action(&self, number: u64) -> Result<Option<Action>, Problem> {
        let Some(value) = self.found(&format!("{ISSUES}/{number}"))? else {
            return Ok(None);
        };
        waits::read_action(&value).ok_or_else(|| unexpected("gh api issues"))
    }

    /// Issues and PRs share one sequence of numbers.
    pub fn is_pr(&self, number: u64) -> Result<bool, Problem> {
        let value = self.json(&["api", &format!("{ISSUES}/{number}")])?;
        Ok(value.get("pull_request").is_some())
    }

    /// The changes people made to `label` on an issue or PR, as event ids and
    /// whether each one added it. Event ids grow over time across the whole
    /// repository. Bots' events, such as `mirror`'s own writes, are left out.
    pub fn label_changes(&self, number: u64, label: &str) -> Result<Vec<(u64, bool)>, Problem> {
        let path = format!("{ISSUES}/{number}/events");
        let filter = format!(
            r#".[] | select(.event == "labeled" or .event == "unlabeled") | select(.label.name == "{label}" and .actor.type != "Bot") | "\(.id) \(.event)""#
        );
        let text = self.text(&["api", &path, "--paginate", "--jq", &filter], None)?;
        text.lines()
            .map(|line| {
                match line.split_once(' ') {
                    Some((id, "labeled")) => id.parse().ok().map(|id| (id, true)),
                    Some((id, "unlabeled")) => id.parse().ok().map(|id| (id, false)),
                    _ => None,
                }
                .ok_or_else(|| unexpected("gh api"))
            })
            .collect()
    }

    /// The open PRs that GitHub will close this issue with, from any closing
    /// word.
    pub fn open_prs_closing(&self, issue: u64) -> Result<Vec<u64>, Problem> {
        let limit = PR_LIMIT.to_string();
        let args = [
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            &limit,
            "--json",
            "number,url,closingIssuesReferences",
        ];
        let value = self.json(&args)?;
        let prs = value.as_arr().ok_or_else(|| unexpected("gh pr list"))?;
        if prs.len() >= PR_LIMIT {
            return Err(Problem(format!(
                "this repository has {PR_LIMIT} open PRs or more, so the one that closes issue {issue} could be missing. Raise `PR_LIMIT`"
            )));
        }
        let mut closing = Vec::new();
        for pr in prs {
            let (number, closes) = read_closing(pr).ok_or_else(|| unexpected("gh pr list"))?;
            if closes.contains(&issue) {
                closing.push(number);
            }
        }
        Ok(closing)
    }

    /// The PRs in this repository that GitHub links to an issue as closing
    /// it, and that closed without merging. A closed PR keeps the link.
    pub fn closed_prs_linked(&self, issue: u64) -> Result<Vec<u64>, Problem> {
        let query = format!(
            "query($owner: String!, $repo: String!, $issue: Int!) {{ repository(owner: $owner, name: $repo) {{ url issue(number: $issue) {{ closedByPullRequestsReferences(first: {LINKED_LIMIT}, includeClosedPrs: true) {{ totalCount nodes {{ number state url }} }} }} }} }}"
        );
        let value = self.json(&[
            "api",
            "graphql",
            "-F",
            "owner={owner}",
            "-F",
            "repo={repo}",
            "-F",
            &format!("issue={issue}"),
            "-f",
            &format!("query={query}"),
        ])?;
        let read = || {
            let repository = value.get("data")?.get("repository")?;
            let here = format!("{}/pull/", repository.get("url")?.as_str()?);
            let linked = repository
                .get("issue")?
                .get("closedByPullRequestsReferences")?;
            let count = linked.get("totalCount")?.as_u64()?;
            let mut prs = Vec::new();
            for pr in linked.get("nodes")?.as_arr()? {
                let closed = pr.get("state")?.as_str()? == "CLOSED";
                if closed && pr.get("url")?.as_str()?.starts_with(&here) {
                    prs.push(pr.get("number")?.as_u64()?);
                }
            }
            Some((count, prs))
        };
        let (count, prs) = read().ok_or_else(|| unexpected("gh api graphql"))?;
        if count > LINKED_LIMIT as u64 {
            return Err(Problem(format!(
                "issue {issue} has {count} linked PRs, more than the {LINKED_LIMIT} `gh` reads at once"
            )));
        }
        Ok(prs)
    }

    pub fn open_prs(&self) -> Result<Vec<OpenPr>, Problem> {
        let limit = PR_LIMIT.to_string();
        let args = [
            "pr",
            "list",
            "--state",
            "open",
            "--limit",
            &limit,
            "--json",
            "number,title,labels,url,isCrossRepository,headRefName,headRefOid,closingIssuesReferences,autoMergeRequest",
        ];
        let value = self.json(&args)?;
        let prs = value.as_arr().ok_or_else(|| unexpected("gh pr list"))?;
        if prs.len() >= PR_LIMIT {
            return Err(Problem(format!(
                "this repository has {PR_LIMIT} open PRs or more, so one could be missing. Raise `PR_LIMIT`"
            )));
        }
        prs.iter()
            .map(|pr| read_open_pr(pr).ok_or_else(|| unexpected("gh pr list")))
            .collect()
    }

    /// Works on an issue or a PR, and on one that already has the label.
    pub fn apply_label(&self, number: u64, label: &str) -> Result<(), Problem> {
        let path = format!("{ISSUES}/{number}/labels");
        let field = format!("labels[]={label}");
        self.text(&["api", "-X", "POST", &path, "-f", &field], None)?;
        Ok(())
    }

    /// Works on an issue or a PR, and on one that doesn't have the label.
    pub fn remove_label(&self, number: u64, label: &str) -> Result<(), Problem> {
        let path = format!("{ISSUES}/{number}/labels/{label}");
        let args = ["api", "-X", "DELETE", &path];
        let output = self.output(&args, None)?;
        if !output.status.success() && String::from_utf8_lossy(&output.stderr).contains("HTTP 404")
        {
            return Ok(());
        }
        self.checked(&args, output)?;
        Ok(())
    }

    /// Closes an issue as completed. One that is closed already stays so.
    pub fn close_issue(&self, number: u64) -> Result<(), Problem> {
        let path = format!("{ISSUES}/{number}");
        let fields = ["state=closed", "state_reason=completed"];
        let args = [
            "api", "-X", "PATCH", &path, "-f", fields[0], "-f", fields[1],
        ];
        self.text(&args, None)?;
        Ok(())
    }

    /// Sets a status on a commit. `said` is its description, of which GitHub
    /// takes 140 characters, and `link` is the page it leads to.
    pub fn post_status(
        &self,
        commit: &str,
        context: &str,
        state: &str,
        said: Option<&str>,
        link: Option<&str>,
    ) -> Result<(), Problem> {
        let path = format!("repos/{{owner}}/{{repo}}/statuses/{commit}");
        let mut fields = vec![format!("state={state}"), format!("context={context}")];
        if let Some(said) = said {
            let kept: String = said.chars().take(DESCRIPTION_LIMIT).collect();
            fields.push(format!("description={kept}"));
        }
        if let Some(link) = link {
            fields.push(format!("target_url={link}"));
        }
        let mut args = vec!["api", "-X", "POST", &path];
        for field in &fields {
            args.extend(["-f", field]);
        }
        self.text(&args, None)?;
        Ok(())
    }

    /// Replaces a PR's body.
    pub fn edit_pr(&self, number: u64, body: &str) -> Result<(), Problem> {
        let number = number.to_string();
        self.text(&["pr", "edit", &number, "--body-file", "-"], Some(body))?;
        Ok(())
    }

    pub fn comment_on_pr(&self, number: u64, body: &str) -> Result<(), Problem> {
        let number = number.to_string();
        self.text(&["pr", "comment", &number, "--body-file", "-"], Some(body))?;
        Ok(())
    }

    /// The bodies of every comment on an issue or a PR, one after another.
    pub fn comment_bodies(&self, number: u64) -> Result<String, Problem> {
        accepts::comments_through(self, number, ".[].body")
    }

    /// What `gh api` prints with `args`.
    pub fn api(&self, args: &[&str]) -> Result<String, Problem> {
        self.text(&[&["api"], args].concat(), None)
    }

    /// Turns auto-merge off, which `gh` does before it reads any branch.
    pub fn disable_auto_merge(&self, number: u64) -> Result<(), Problem> {
        let number = number.to_string();
        self.text(&["pr", "merge", &number, "--disable-auto"], None)?;
        Ok(())
    }

    /// The repository's page, such as `https://github.com/o/r`.
    pub fn repo_url(&self) -> Result<String, Problem> {
        let value = self.json(&["repo", "view", "--json", "url"])?;
        value
            .get("url")
            .and_then(Json::as_str)
            .map(str::to_string)
            .ok_or_else(|| unexpected("gh repo view"))
    }

    pub fn open_issues(&self) -> Result<Vec<OpenIssue>, Problem> {
        self.listed("number,title,labels,isPinned")?
            .iter()
            .map(|item| read_open_issue(item).ok_or_else(|| unexpected("gh issue list")))
            .collect()
    }

    /// The open issues.
    pub fn roadmap_issues(&self) -> Result<Vec<RoadmapIssue>, Problem> {
        self.listed("number,title,body,labels,parent,url,createdAt,subIssuesSummary")?
            .iter()
            .map(|item| read_roadmap_issue(item).ok_or_else(|| unexpected("gh issue list")))
            .collect()
    }

    /// The closed issues whose bodies hold one of these phrases, in any case
    /// and with any punctuation. GitHub searches for them, because listing
    /// every closed issue takes longer with each one that closes.
    pub fn closed_issues_with(&self, phrases: &[String]) -> Result<Vec<ClosedIssue>, Problem> {
        if phrases.is_empty() {
            return Ok(Vec::new());
        }
        let quoted: Vec<String> = phrases
            .iter()
            .map(|phrase| format!("\"{}\"", phrase.replace('"', " ")))
            .collect();
        let query = format!(
            "q=repo:{{owner}}/{{repo}} is:issue is:closed in:body ({})",
            quoted.join(" OR ")
        );
        // Only the advanced search takes more than 256 characters.
        let value = self.json(&[
            "api",
            "-X",
            "GET",
            "search/issues",
            "-f",
            "advanced_search=true",
            "-f",
            "per_page=100",
            "-F",
            &query,
        ])?;
        let (total, incomplete, found) =
            read_search(&value).ok_or_else(|| unexpected("gh api search/issues"))?;
        if incomplete || found.len() as u64 != total {
            return Err(Problem(format!(
                "GitHub's search could have left out closed issues: it gave {} of {total}, so a milestone's parent could be missing. Run this again, and if it still fails, read more than one page",
                found.len()
            )));
        }
        Ok(found)
    }

    /// Replaces an issue's body.
    pub fn edit_issue(&self, number: u64, body: &str) -> Result<(), Problem> {
        let number = number.to_string();
        self.text(&["issue", "edit", &number, "--body-file", "-"], Some(body))?;
        Ok(())
    }

    /// Returns the new issue's number.
    pub fn create_issue(&self, title: &str, body: &str) -> Result<u64, Problem> {
        let url = self.text(&["issue", "create", "--title", title, "--body", body], None)?;
        issue_number(url.trim()).ok_or_else(|| unexpected("gh issue create"))
    }

    /// Returns the new PR's number. It targets `main`, and the branch must
    /// already be pushed.
    pub fn create_pr(&self, branch: &str, title: &str, body: &str) -> Result<u64, Problem> {
        let args = [
            "pr", "create", "--base", "main", "--head", branch, "--title", title, "--body", body,
        ];
        let url = self.text(&args, None)?;
        url.trim()
            .rsplit_once("/pull/")
            .and_then(|(_, number)| number.parse().ok())
            .ok_or_else(|| unexpected("gh pr create"))
    }

    /// What `accepts::read_armed` reads of PR `number`.
    pub fn armed(&self, number: u64) -> Result<Armed, Problem> {
        let number = number.to_string();
        let value = self.json(&["pr", "view", &number, "--json", accepts::ARMED_FIELDS])?;
        accepts::read_armed(&value).ok_or_else(|| unexpected("gh pr view"))
    }

    /// Whether this status is a success on this commit.
    pub fn status_passed(&self, commit: &str, context: &str) -> Result<bool, Problem> {
        Ok(self.status(commit, context)?.as_deref() == Some("success"))
    }

    /// The newest state of this status on this commit, if it has one.
    pub fn status(&self, commit: &str, context: &str) -> Result<Option<String>, Problem> {
        Ok(self
            .described_status(commit, context)?
            .map(|(state, _)| state))
    }

    /// The newest state of this status on this commit, and what it says.
    pub fn described_status(
        &self,
        commit: &str,
        context: &str,
    ) -> Result<Option<(String, String)>, Problem> {
        let value = self.json(&[
            "api",
            &format!("repos/{{owner}}/{{repo}}/commits/{commit}/status"),
        ])?;
        let statuses = value
            .get("statuses")
            .and_then(Json::as_arr)
            .ok_or_else(|| unexpected("gh api"))?;
        let Some(status) = statuses
            .iter()
            .find(|status| status.get("context").and_then(Json::as_str) == Some(context))
        else {
            return Ok(None);
        };
        let text = |field: &str| status.get(field).and_then(Json::as_str).map(str::to_string);
        Ok(text("state").map(|state| (state, text("description").unwrap_or_default())))
    }

    /// This status on each of 100 commits that has it, newest first, and what
    /// to give as `after` for the 100 before them, if there are more. The first
    /// 100 end at `head`.
    pub fn statuses_before(
        &self,
        head: &str,
        context: &str,
        after: Option<&str>,
    ) -> Result<(Vec<LinkedStatus>, Option<String>), Problem> {
        let query = format!(
            "query($owner: String!, $repo: String!, $commit: GitObjectID!, $after: String) {{ repository(owner: $owner, name: $repo) {{ object(oid: $commit) {{ ... on Commit {{ history(first: 100, after: $after) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ oid status {{ context(name: \"{context}\") {{ targetUrl creator {{ login }} }} }} }} }} }} }} }} }}"
        );
        let mut fields = vec![
            "owner={owner}".to_string(),
            "repo={repo}".to_string(),
            format!("commit={head}"),
        ];
        fields.extend(after.map(|after| format!("after={after}")));
        let mut args = vec!["api", "graphql"];
        for field in &fields {
            // Only `-F` fills in `{owner}` and `{repo}`, and it would read an
            // all-digit commit as a number.
            let flag = if field.contains('{') { "-F" } else { "-f" };
            args.extend([flag, field]);
        }
        let query = format!("query={query}");
        args.extend(["-f", &query]);
        read_history(&self.json(&args)?).ok_or_else(|| unexpected("gh api graphql"))
    }

    /// The body of a comment on a commit, if `author` wrote it.
    pub fn commit_comment(&self, id: &str, author: &str) -> Result<Option<String>, Problem> {
        let Some(value) = self.found(&format!("repos/{{owner}}/{{repo}}/comments/{id}"))? else {
            return Ok(None);
        };
        if value
            .get("user")
            .and_then(|user| user.get("login")?.as_str())
            != Some(author)
        {
            return Ok(None);
        }
        let body = value.get("body").and_then(Json::as_str);
        body.map(|body| Some(body.to_string()))
            .ok_or_else(|| unexpected("gh api"))
    }

    pub fn pin_issue(&self, number: u64) -> Result<(), Problem> {
        self.text(&["issue", "pin", &number.to_string()], None)?;
        Ok(())
    }

    /// These fields of every open issue.
    fn listed(&self, fields: &str) -> Result<Vec<Json>, Problem> {
        let limit = ISSUE_LIMIT.to_string();
        let args = [
            "issue", "list", "--state", "open", "--limit", &limit, "--json", fields,
        ];
        let value = self.json(&args)?;
        let items = value.as_arr().ok_or_else(|| unexpected("gh issue list"))?;
        if items.len() >= ISSUE_LIMIT {
            return Err(Problem(format!(
                "this repository has {ISSUE_LIMIT} open issues or more, so one could be missing. Raise `ISSUE_LIMIT`"
            )));
        }
        Ok(items.to_vec())
    }

    /// Squash-merges only if the branch is still at `head`. Naming the
    /// repository keeps `gh` away from the local branches. `gh` keeps the merge
    /// slot until it exits, because a squash that lands after the next merge
    /// took the slot would put that merge on a `main` it wasn't tested on.
    ///
    /// GitHub can reject the squash right after the push and the green status,
    /// before it has worked out that the PR can merge, so those rejections are
    /// tried again.
    pub fn merge_pr(&self, number: u64, head: &str, slot: &Hold) -> Result<(), Problem> {
        let value = self.json(&["repo", "view", "--json", "nameWithOwner"])?;
        let name = value
            .get("nameWithOwner")
            .and_then(Json::as_str)
            .ok_or_else(|| unexpected("gh repo view"))?;
        let number = number.to_string();
        let args = [
            "pr",
            "merge",
            &number,
            "-R",
            name,
            "--squash",
            "--delete-branch",
            "--match-head-commit",
            head,
        ];
        retry_squash(
            || {
                // A group of its own, so that stopping the merge's group spares it.
                let output = Command::new("gh")
                    .args(args)
                    .current_dir(&self.root)
                    .stdin(slot.as_stdin()?)
                    .process_group(0)
                    .output()
                    .map_err(|e| Problem(format!("couldn't run `gh`: {e}")))?;
                self.checked(&args, output)?;
                Ok(())
            },
            |delay| {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "GitHub can reject a squash right after the push and status before it finds the PR mergeable, so the next try waits a moment"
                )]
                thread::sleep(delay);
            },
        )
    }
    fn owner_rest(&self) -> Result<String, Problem> {
        let value = self.json(&["api", "repos/{owner}/{repo}"])?;
        accepts::read_owner(&value).ok_or_else(|| unexpected("gh api"))
    }

    fn issues_rest(&self) -> Result<Vec<Issue>, Problem> {
        let path = format!("{ISSUES}?state=open&per_page=100");
        let value = self.json(&["api", "--paginate", "--slurp", &path])?;
        let items = slurped_pages(&value).ok_or_else(|| unexpected("gh api"))?;
        let mut issues = Vec::new();
        for item in items {
            if item.get("pull_request").is_some_and(|pr| *pr != Json::Null) {
                continue;
            }
            let (mut issue, comment_count) =
                read_rest_issue(item).ok_or_else(|| unexpected("gh api"))?;
            if comment_count > 0 && work::needs_comments(&issue) {
                issue.comments = self.rest_comments(issue.number)?;
            }
            issues.push(issue);
        }
        Ok(issues)
    }

    fn rest_comments(&self, number: u64) -> Result<Vec<Comment>, Problem> {
        let path = format!("{ISSUES}/{number}/comments?per_page=100");
        let value = self.json(&["api", "--paginate", "--slurp", &path])?;
        let items = slurped_pages(&value).ok_or_else(|| unexpected("gh api"))?;
        items
            .into_iter()
            .map(|item| read_rest_comment(item).ok_or_else(|| unexpected("gh api")))
            .collect()
    }
}

impl Forge for Gh {
    fn owner(&self) -> Result<String, Problem> {
        let value = self.json(&["repo", "view", "--json", accepts::OWNER_FIELDS])?;
        accepts::read_owner(&value).ok_or_else(|| unexpected("gh repo view"))
    }

    fn issues(&self) -> Result<Vec<Issue>, Problem> {
        self.listed(FIELDS)?
            .iter()
            .map(|item| read_issue(item).ok_or_else(|| unexpected("gh issue list")))
            .collect()
    }

    fn next_snapshot(&self) -> Result<(String, Vec<Issue>, bool), Problem> {
        let (owner, rest_only) = match self.owner() {
            Ok(owner) => (owner, false),
            Err(problem) if is_rate_limited(&problem) => (self.owner_rest()?, true),
            Err(problem) => return Err(problem),
        };
        if rest_only {
            return Ok((owner, self.issues_rest()?, true));
        }
        match self.issues() {
            Ok(issues) => Ok((owner, issues, false)),
            Err(problem) if is_rate_limited(&problem) => Ok((owner, self.issues_rest()?, true)),
            Err(problem) => Err(problem),
        }
    }

    fn issue(&self, number: u64) -> Result<Issue, Problem> {
        let value = self.json(&["issue", "view", &number.to_string(), "--json", FIELDS])?;
        read_issue(&value).ok_or_else(|| unexpected("gh issue view"))
    }

    fn branch_date(&self, branch: &str) -> Result<Option<String>, Problem> {
        let path = format!("repos/{{owner}}/{{repo}}/branches/{branch}");
        let Some(value) = self.found(&path)? else {
            return Ok(None);
        };
        let date = ["commit", "commit", "committer", "date"]
            .iter()
            .try_fold(&value, |value, key| value.get(key))
            .and_then(Json::as_str)
            .ok_or_else(|| unexpected("gh api"))?;
        Ok(Some(date.to_string()))
    }

    fn add_label(&self, number: u64, label: &str) -> Result<(), Problem> {
        let number = number.to_string();
        self.text(&["issue", "edit", &number, "--add-label", label], None)?;
        Ok(())
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<u64, Problem> {
        let number = number.to_string();
        let url = self.text(
            &["issue", "comment", &number, "--body-file", "-"],
            Some(body),
        )?;
        comment_id(url.trim()).ok_or_else(|| unexpected("gh issue comment"))
    }

    fn edit_comment(&self, id: u64, body: &str) -> Result<(), Problem> {
        let path = format!("repos/{{owner}}/{{repo}}/issues/comments/{id}");
        self.text(&["api", "-X", "PATCH", &path, "-F", "body=@-"], Some(body))?;
        Ok(())
    }
}

pub fn unexpected(command: &str) -> Problem {
    Problem(format!("`{command}` printed an unexpected shape"))
}

fn read_history(value: &Json) -> Option<(Vec<LinkedStatus>, Option<String>)> {
    let repository = value.get("data")?.get("repository")?;
    let history = repository.get("object")?.get("history")?;
    let mut statuses = Vec::new();
    for commit in history.get("nodes")?.as_arr()? {
        // A commit with no status has a null one, and one without this status
        // has a null context.
        let Some(context) = (commit.get("status")?.get("context")).filter(|c| **c != Json::Null)
        else {
            continue;
        };
        let text = |value: Option<&Json>| value.and_then(Json::as_str).unwrap_or("").to_string();
        statuses.push(LinkedStatus {
            commit: commit.get("oid")?.as_str()?.to_string(),
            author: text(context.get("creator")?.get("login")),
            link: text(context.get("targetUrl")),
        });
    }
    let page = history.get("pageInfo")?;
    let next = match page.get("hasNextPage")?.as_bool()? {
        true => Some(page.get("endCursor")?.as_str()?.to_string()),
        false => None,
    };
    Some((statuses, next))
}

/// A comment's number is only in its URL, because `--json` gives a node id.
fn comment_id(url: &str) -> Option<u64> {
    url.rsplit_once("#issuecomment-")?.1.parse().ok()
}

/// An issue's number is the end of its URL.
fn issue_number(url: &str) -> Option<u64> {
    url.rsplit_once("/issues/")?.1.parse().ok()
}

pub fn read_labels(value: &Json) -> Option<Vec<String>> {
    value
        .get("labels")?
        .as_arr()?
        .iter()
        .map(|label| Some(label.get("name")?.as_str()?.to_string()))
        .collect()
}

fn read_open_issue(value: &Json) -> Option<OpenIssue> {
    Some(OpenIssue {
        number: value.get("number")?.as_u64()?,
        title: value.get("title")?.as_str()?.to_string(),
        labels: read_labels(value)?,
        pinned: value.get("isPinned")?.as_bool()?,
    })
}

fn read_roadmap_issue(value: &Json) -> Option<RoadmapIssue> {
    Some(RoadmapIssue {
        number: value.get("number")?.as_u64()?,
        title: value.get("title")?.as_str()?.to_string(),
        body: value.get("body")?.as_str()?.to_string(),
        labels: read_labels(value)?,
        parent: parent_here(value)?,
        created: work::seconds(value.get("createdAt")?.as_str()?)?,
        sub_issues: read_sub_issues(value.get("subIssuesSummary")?)?,
    })
}

fn read_sub_issues(value: &Json) -> Option<SubIssues> {
    Some(SubIssues {
        closed: value.get("completed")?.as_u64()?,
        total: value.get("total")?.as_u64()?,
    })
}

/// How many issues GitHub says match, whether it gave up before it looked at
/// them all, and the ones it gave.
fn read_search(value: &Json) -> Option<(u64, bool, Vec<ClosedIssue>)> {
    let items = value.get("items")?.as_arr()?.iter();
    Some((
        value.get("total_count")?.as_u64()?,
        value.get("incomplete_results")?.as_bool()?,
        items.map(read_closed_issue).collect::<Option<_>>()?,
    ))
}

fn read_closed_issue(value: &Json) -> Option<ClosedIssue> {
    Some(ClosedIssue {
        number: value.get("number")?.as_u64()?,
        body: value.get("body")?.as_str()?.to_string(),
        sub_issues: read_sub_issues(value.get("sub_issues_summary")?)?,
    })
}

fn is_rate_limited(problem: &Problem) -> bool {
    problem.0.contains("failed:") && problem.0.to_ascii_lowercase().contains("rate limit")
}

/// Flattens the array of page arrays that `gh api --paginate --slurp` prints.
fn slurped_pages(value: &Json) -> Option<Vec<&Json>> {
    let mut items = Vec::new();
    for page in value.as_arr()? {
        items.extend(page.as_arr()?);
    }
    Some(items)
}

fn read_rest_body(value: &Json) -> Option<String> {
    match value.get("body") {
        Some(Json::Null) => Some(String::new()),
        Some(body) => Some(body.as_str()?.to_string()),
        None => None,
    }
}

fn read_rest_issue(value: &Json) -> Option<(Issue, u64)> {
    let open = match value.get("state")?.as_str()? {
        "open" => true,
        "closed" => false,
        _ => return None,
    };
    let issue = Issue {
        number: value.get("number")?.as_u64()?,
        open,
        body: read_rest_body(value)?,
        labels: read_labels(value)?,
        comments: Vec::new(),
        is_parent: value.get("sub_issues_summary")?.get("total")?.as_u64()? > 0,
    };
    Some((issue, value.get("comments")?.as_u64()?))
}

fn read_rest_comment(value: &Json) -> Option<Comment> {
    Some(Comment {
        id: value.get("id")?.as_u64()?,
        // A deleted account has no user.
        author: value
            .get("user")
            .and_then(|user| user.get("login"))
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        body: read_rest_body(value)?,
    })
}

fn read_issue(value: &Json) -> Option<Issue> {
    let comments = value.get("comments")?.as_arr()?;
    Some(Issue {
        number: value.get("number")?.as_u64()?,
        open: value.get("state")?.as_str()? == "OPEN",
        body: value.get("body")?.as_str()?.to_string(),
        labels: read_labels(value)?,
        comments: comments.iter().map(read_comment).collect::<Option<_>>()?,
        is_parent: value.get("subIssuesSummary")?.get("total")?.as_u64()? > 0,
    })
}

/// The issue's parent, when it is in this repository. GitHub also lets a
/// parent be in another repository, where its number means nothing here.
fn parent_here(value: &Json) -> Option<Option<u64>> {
    let parent = match value.get("parent") {
        None | Some(Json::Null) => return Some(None),
        Some(parent) => parent,
    };
    let number = parent.get("number")?.as_u64()?;
    let url = value.get("url")?.as_str()?;
    let here = format!("{}/issues/", url.rsplit_once("/issues/")?.0);
    let is_here = parent.get("url")?.as_str()?.starts_with(&here);
    Some(is_here.then_some(number))
}

/// The issues in this repository that a PR closes. GitHub also lists issues
/// in other repositories, whose numbers mean nothing here.
fn closing_here(value: &Json) -> Option<Vec<u64>> {
    let url = value.get("url")?.as_str()?;
    let here = format!("{}/issues/", url.rsplit_once("/pull/")?.0);
    let is_here = |issue: &&Json| {
        let url = issue.get("url").and_then(Json::as_str);
        url.is_some_and(|url| url.starts_with(&here))
    };
    value
        .get("closingIssuesReferences")?
        .as_arr()?
        .iter()
        .filter(is_here)
        .map(|issue| issue.get("number")?.as_u64())
        .collect()
}

fn read_closing(value: &Json) -> Option<(u64, Vec<u64>)> {
    Some((value.get("number")?.as_u64()?, closing_here(value)?))
}

fn read_open_pr(value: &Json) -> Option<OpenPr> {
    Some(OpenPr {
        number: value.get("number")?.as_u64()?,
        title: value.get("title")?.as_str()?.to_string(),
        labels: read_labels(value)?,
        from_fork: value.get("isCrossRepository")?.as_bool()?,
        head_ref: value.get("headRefName")?.as_str()?.to_string(),
        head: value.get("headRefOid")?.as_str()?.to_string(),
        closing_issues: closing_here(value)?,
        auto_merge: is_armed(value),
    })
}

/// GitHub gives `null` when auto-merge isn't armed.
fn is_armed(value: &Json) -> bool {
    value
        .get("autoMergeRequest")
        .is_some_and(|request| *request != Json::Null)
}

fn read_pull_request(value: &Json) -> Option<PullRequest> {
    let text = |key: &str| Some(value.get(key)?.as_str()?.to_string());
    Some(PullRequest {
        state: text("state")?,
        from_fork: value.get("isCrossRepository")?.as_bool()?,
        head_ref: text("headRefName")?,
        base_ref: text("baseRefName")?,
        body: text("body")?,
        closing_issues: closing_here(value)?,
        changes_requested: accepts::has_standing_request(value)?,
    })
}

fn read_comment(value: &Json) -> Option<Comment> {
    Some(Comment {
        id: comment_id(value.get("url")?.as_str()?)?,
        // A deleted account has no author.
        author: value
            .get("author")
            .and_then(|author| author.get("login"))
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        body: value.get("body")?.as_str()?.to_string(),
    })
}

/// How long `merge_pr` waits before each extra try when GitHub hasn't yet
/// found the PR mergeable.
const SQUASH_WAITS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];

/// GitHub can reject a squash right after the push and the status, before it
/// has finished working out that the PR can merge, or before the ruleset on
/// the base branch has seen the green status.
fn squash_can_pass_later(problem: &Problem) -> bool {
    problem.0.contains("Pull Request is not mergeable")
        || problem.0.contains("Base branch was modified")
        || problem
            .0
            .contains("the base branch policy prohibits the merge")
}

/// Tries a squash again while GitHub rejects it with a message that can pass
/// once it catches up with the push and the status.
fn retry_squash<T>(
    mut call: impl FnMut() -> Result<T, Problem>,
    mut wait: impl FnMut(Duration),
) -> Result<T, Problem> {
    let mut waits = SQUASH_WAITS.into_iter();
    loop {
        match call() {
            Ok(value) => return Ok(value),
            Err(problem) => {
                let Some(delay) = waits.next().filter(|_| squash_can_pass_later(&problem)) else {
                    return Err(problem);
                };
                eprintln!("merge: {}, so it is tried again", problem.0);
                wait(delay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Issue, Problem, SQUASH_WAITS, is_rate_limited, read_rest_comment, read_rest_issue,
        retry_squash, slurped_pages,
    };
    use crate::{json, work};
    use std::time::Duration;

    #[test]
    fn rate_limit_detection_matches_only_failed_rate_limit_errors() {
        for message in [
            "`gh issue list` failed: GraphQL: API rate limit already exceeded for user ID 1.",
            "`gh repo view --json owner` failed: gh: API rate limit exceeded",
            "`gh issue view 7` failed: You have exceeded a secondary rate limit.",
        ] {
            assert!(is_rate_limited(&Problem(message.to_string())), "{message}");
        }
        for message in [
            "`gh issue list` failed: HTTP 502",
            "`gh issue list` failed: nope",
            "couldn't read `gh issue list` output: rate limit at byte 1",
        ] {
            assert!(!is_rate_limited(&Problem(message.to_string())), "{message}");
        }
    }

    #[test]
    fn rest_issue_and_comment_parsing_handle_nulls_and_missing_sub_issues() {
        let parsed = json::parse(
            r#"{"number":7,"state":"open","body":null,"labels":[{"name":"auto:merge"}],"comments":2,"sub_issues_summary":{"completed":0,"percent_completed":0,"total":0}}"#,
        )
        .unwrap();
        let (issue, count) = read_rest_issue(&parsed).unwrap();
        assert_eq!(issue.number, 7);
        assert!(issue.open);
        assert_eq!(issue.body, "");
        assert_eq!(issue.labels, ["auto:merge"]);
        assert!(!issue.is_parent);
        assert_eq!(count, 2);

        let missing_summary = json::parse(
            r#"{"number":7,"state":"open","body":"","labels":[],"comments":0,"sub_issues_summary":null}"#,
        )
        .unwrap();
        assert!(read_rest_issue(&missing_summary).is_none());

        let deleted_user = json::parse(r#"{"id":42,"user":null,"body":"hello"}"#).unwrap();
        let comment = read_rest_comment(&deleted_user).unwrap();
        assert_eq!(comment.id, 42);
        assert_eq!(comment.author, "");
        assert_eq!(comment.body, "hello");

        let pages = json::parse("[[1,2],[],[3]]").unwrap();
        assert_eq!(slurped_pages(&pages).unwrap().len(), 3);
        assert!(slurped_pages(&json::parse("[1,2]").unwrap()).is_none());
    }

    #[test]
    fn rest_comment_filter_skips_parked_unlabeled_and_parent_issues() {
        let make = |items: &[&str], is_parent: bool| Issue {
            number: 1,
            open: true,
            body: String::new(),
            labels: items.iter().map(|s| (*s).to_string()).collect(),
            comments: Vec::new(),
            is_parent,
        };
        assert!(work::needs_comments(&make(&["in-progress"], false)));
        assert!(work::needs_comments(&make(&["in-progress"], true)));
        assert!(work::needs_comments(&make(&["auto:merge"], false)));
        assert!(work::needs_comments(&make(&["auto:pr"], false)));
        assert!(!work::needs_comments(&make(&["auto:merge"], true)));
        assert!(!work::needs_comments(&make(
            &["auto:merge", "land-needed"],
            false
        )));
        assert!(!work::needs_comments(&make(
            &["in-progress", "answer-needed"],
            false
        )));
        assert!(!work::needs_comments(&make(&[], false)));
    }

    #[test]
    fn a_squash_is_tried_again_when_github_is_not_ready() {
        let cases: &[(&[&str], &[Duration])] = &[
            (
                &["GraphQL: Pull Request is not mergeable (mergePullRequest)"],
                &[SQUASH_WAITS[0]],
            ),
            (
                &[
                    "GraphQL: Base branch was modified. Review and try the merge again. (mergePullRequest)",
                    "GraphQL: Pull Request is not mergeable (mergePullRequest)",
                ],
                &[SQUASH_WAITS[0], SQUASH_WAITS[1]],
            ),
            (
                &[
                    "X Pull request o/r#9 is not mergeable: the base branch policy prohibits the merge.",
                ],
                &[SQUASH_WAITS[0]],
            ),
        ];
        for (errors, expected_waits) in cases {
            let mut left = errors.iter().copied();
            let mut calls = 0;
            let mut waits = Vec::new();
            let result = retry_squash(
                || {
                    calls += 1;
                    match left.next() {
                        Some(why) => Err(Problem(format!("`gh pr merge` failed: {why}"))),
                        None => Ok(()),
                    }
                },
                |delay| waits.push(delay),
            );
            assert!(result.is_ok(), "{errors:?}: {result:?}");
            assert_eq!(calls, errors.len() + 1, "{errors:?}");
            assert_eq!(waits, *expected_waits, "{errors:?}");
        }
    }

    #[test]
    fn a_squash_stops_after_all_retries_and_keeps_the_last_error() {
        let mut calls = 0;
        let mut waits = Vec::new();
        let result: Result<(), Problem> = retry_squash(
            || {
                calls += 1;
                let why = if calls % 2 == 1 {
                    "GraphQL: Pull Request is not mergeable (mergePullRequest)"
                } else {
                    "GraphQL: Base branch was modified. Review and try the merge again. (mergePullRequest)"
                };
                Err(Problem(format!("try {calls}: {why}")))
            },
            |delay| waits.push(delay),
        );
        let Problem(message) = result.unwrap_err();
        assert!(message.starts_with("try 5: "), "{message}");
        assert_eq!(calls, SQUASH_WAITS.len() + 1);
        assert_eq!(waits, SQUASH_WAITS);
    }

    #[test]
    fn a_squash_does_not_retry_other_errors() {
        let errors = [
            "GraphQL: Head branch was modified. Review and try the merge again. (mergePullRequest)",
            "X Pull request o/r#9 is not mergeable: the head branch is not up to date with the base branch.",
            "no branch to delete",
            "no merge",
        ];
        for why in errors {
            let mut calls = 0;
            let mut waits = Vec::new();
            let result: Result<(), Problem> = retry_squash(
                || {
                    calls += 1;
                    Err(Problem(format!("`gh pr merge` failed: {why}")))
                },
                |delay| waits.push(delay),
            );
            let Problem(message) = result.unwrap_err();
            assert!(message.contains(why), "{message}");
            assert_eq!(calls, 1, "{why}");
            assert!(waits.is_empty(), "{why}: {waits:?}");
        }
    }
}
