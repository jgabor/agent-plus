//! Runs `next` and `claim` against a fake `gh` on `PATH`, so no test reaches
//! GitHub. Each fixture is an issue as `gh issue list` would print it.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

const LIVE: &str = "2099-01-01T00:00Z";
const EXPIRED: &str = "2001-01-01T00:00Z";
const BEFORE_EXPIRY: &str = "2000-06-01T00:00:00Z";
const AFTER_EXPIRY: &str = "2002-06-01T00:00:00Z";
const OWNER: &str = "jgabor";
const NO_SUB_ISSUES: &str =
    "\"subIssuesSummary\":{\"completed\":0,\"percentCompleted\":0,\"total\":0}";

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn quoted(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

fn body(touches: &str, extra: &str) -> String {
    format!("## Goal\nx\n\n## Definition of done\ny\n\n## Touches\n{touches}\n\n{extra}")
}

fn status_text(state: &str, branch: &str, lease: &str) -> String {
    format!(
        "<!-- status -->\n**State:** {state}\n**Thread:** t\n**Branch:** `{branch}`\n**Lease until:** {lease}\n**Done:** d\n**Next:** n\n**Decisions:** none\n"
    )
}

fn status(id: u64, author: &str, state: &str, branch: &str, lease: &str) -> String {
    format!(
        "{{\"id\":\"IC_x\",\"author\":{{\"login\":{}}},\"body\":{},\"url\":\"https://github.com/o/r/issues/1#issuecomment-{id}\"}}",
        quoted(author),
        quoted(&status_text(state, branch, lease))
    )
}

fn issue(number: u64, state: &str, labels: &[&str], text: &str, comments: &[String]) -> String {
    let labels: Vec<String> = labels
        .iter()
        .map(|label| format!("{{\"id\":\"L\",\"name\":{}}}", quoted(label)))
        .collect();
    format!(
        "{{\"number\":{number},\"state\":{},\"body\":{},\"labels\":[{}],\"comments\":[{}],{NO_SUB_ISSUES}}}",
        quoted(state),
        quoted(text),
        labels.join(","),
        comments.join(",")
    )
}

/// The issue with `total` sub-issues under it, `closed` of them closed.
fn parent_of(issue: &str, total: u64, closed: u64) -> String {
    let summary = format!(
        "\"subIssuesSummary\":{{\"completed\":{closed},\"percentCompleted\":0,\"total\":{total}}}"
    );
    issue.replace(NO_SUB_ISSUES, &summary)
}

fn open(number: u64, labels: &[&str], touches: &str) -> String {
    issue(number, "OPEN", labels, &body(touches, ""), &[])
}

fn claimed(number: u64, touches: &str) -> String {
    issue(
        number,
        "OPEN",
        &["auto:merge", "in-progress"],
        &body(touches, ""),
        &[status(number * 10, OWNER, "working", "b", LIVE)],
    )
}

struct Repo {
    root: PathBuf,
    bin: PathBuf,
}

impl Repo {
    fn new(name: &str, issues: &[String]) -> Repo {
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("work")
            .join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let repo = Repo {
            root: parent.join("repo"),
            bin: parent.join("bin"),
        };
        fs::create_dir_all(&repo.root).unwrap();
        fs::create_dir_all(&repo.bin).unwrap();
        fs::write(
            repo.root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\n",
        )
        .unwrap();
        common::write(
            &repo.root,
            "scripts/setup-worktree.sh",
            include_str!("../../scripts/setup-worktree.sh"),
        );
        repo.git(&["init", "-q", "-b", "main"]);
        repo.set_issues(issues);
        repo.write_gh();
        repo.set_host("Linux");
        repo
    }

    /// What the fake `uname -s` prints, which is how `xtask` knows the host.
    fn set_host(&self, name: &str) {
        common::write_tool(
            &self.bin.join("uname"),
            &format!("#!/bin/sh\necho {name}\n"),
        );
    }

    /// The fake `gh` lists only the open ones, as GitHub does for `--state open`.
    fn set_issues(&self, issues: &[String]) {
        let open: Vec<&str> = issues
            .iter()
            .filter(|issue| issue.contains("\"state\":\"OPEN\""))
            .map(String::as_str)
            .collect();
        fs::write(
            self.bin.join("issues.json"),
            format!("[{}]\n", open.join(",")),
        )
        .unwrap();
    }

    /// `branch-<name>` holds what the branch API prints. With no such file, the
    /// branch doesn't exist. Every call is written to `calls`.
    fn write_gh(&self) {
        let bin = self.bin.display();
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{bin}/calls'
case "$1 $2" in
  "repo view")
    if [ -f '{bin}/graphql-exhausted' ]; then
      echo 'GraphQL: API rate limit already exceeded for user ID 1.' >&2; exit 1
    fi
    echo '{{"owner":{{"login":"{OWNER}"}}}}' ;;
  "issue list")
    if [ -f '{bin}/graphql-exhausted' ] || [ -f '{bin}/list-rate-limited' ]; then
      echo 'GraphQL: API rate limit already exceeded for user ID 1.' >&2; exit 1
    fi
    case "$*" in
      *"--state open "*) cat '{bin}/issues.json' ;;
      *) echo "asked for more than the open issues: $*" >&2; exit 3 ;;
    esac ;;
  "issue view") cat '{bin}/view.json' ;;
  "issue edit") ;;
  "issue comment")
    if [ -f '{bin}/comment-refused' ]; then echo 'gh: comment refused' >&2; exit 1; fi
    if [ -f '{bin}/view-before' ]; then
      {{ cat '{bin}/view-before'
        awk 'BEGIN {{ ORS = "" }} {{ gsub(/\\/, "\\\\"); gsub(/"/, "\\\""); print $0 "\\n" }}'
        cat '{bin}/view-after'; }} > '{bin}/view.json'
    fi
    echo 'https://github.com/o/r/issues/1#issuecomment-500' ;;
  "api -X") ;;
  api*)
    case "$*" in
      *"repos/{{owner}}/{{repo}}/issues?state=open&per_page=100"*)
        if [ -f '{bin}/rest-issues.json' ]; then cat '{bin}/rest-issues.json'; else
          echo 'gh: REST issues missing' >&2; exit 1
        fi ;;
      *"repos/{{owner}}/{{repo}}/issues/"*"/comments?per_page=100"*)
        rest="${{*%/*}}"
        num="${{rest##*/}}"
        if [ -f "{bin}/rest-comments-$num.json" ]; then cat "{bin}/rest-comments-$num.json"; else
          echo '[[]]'
        fi ;;
      *"repos/{{owner}}/{{repo}}/branches/"*)
        name="${{2##*/}}"
        if [ -f "{bin}/branch-$name" ]; then cat "{bin}/branch-$name"; else
          echo 'gh: Branch not found (HTTP 404)' >&2; exit 1
        fi ;;
      "api repos/{{owner}}/{{repo}}")
        echo '{{"owner":{{"login":"{OWNER}"}}}}' ;;
      *) echo "unexpected gh api call: $*" >&2; exit 3 ;;
    esac ;;
  *) echo "unexpected gh call: $*" >&2; exit 3 ;;
esac
"#
        );
        let path = self.bin.join("gh");
        common::write_tool(&path, &script);
    }

    fn set_branch(&self, name: &str, date: &str) {
        fs::write(
            self.bin.join(format!("branch-{name}")),
            format!("{{\"commit\":{{\"commit\":{{\"committer\":{{\"date\":\"{date}\"}}}}}}}}\n"),
        )
        .unwrap();
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.bin.join("calls")).unwrap_or_default()
    }

    fn git(&self, args: &[&str]) {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }

    fn commit(&self) {
        let identity = ["-c", "user.name=x", "-c", "user.email=x@x"];
        self.git(&[&identity[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat());
    }

    /// A new worktree beside the main checkout, on the new branch `name`.
    fn add_worktree(&self, name: &str) -> PathBuf {
        self.commit();
        let path = fs::canonicalize(self.root.parent().unwrap())
            .unwrap()
            .join(name);
        self.git(&["worktree", "add", "-q", "-b", name, path.to_str().unwrap()]);
        path
    }

    /// Claims issue 7 in a new worktree. Says what the claim printed, and
    /// whether it set the worktree up, which links the main checkout's notes.
    fn claim_in_worktree(&self) -> (Output, bool) {
        fs::create_dir(self.root.join("notes")).unwrap();
        common::write(&self.root, ".cargo/config.toml", "");
        self.git(&["add", "Cargo.toml", "scripts", ".cargo"]);
        let worktree = self.add_worktree("7-x");
        let output = self
            .command(env!("CARGO_BIN_EXE_xtask"))
            .args(["claim", "7"])
            .current_dir(&worktree)
            .output()
            .unwrap();
        (output, fs::symlink_metadata(worktree.join("notes")).is_ok())
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env("PATH", common::path(&[&self.bin]))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("XTASK_ACTIVITY_HELD");
        command
    }

    fn xtask(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .output()
            .unwrap()
    }

    fn next(&self) -> String {
        self.next_with(&[])
    }

    fn next_with(&self, args: &[&str]) -> String {
        let mut full = vec!["next"];
        full.extend_from_slice(args);
        let output = self.xtask(&full);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    }

    fn numbers(&self) -> Vec<u64> {
        self.numbers_with(&[])
    }

    fn numbers_with(&self, args: &[&str]) -> Vec<u64> {
        let text = self.next_with(args);
        text.split("\"issue\":")
            .skip(1)
            .map(|rest| {
                let end = rest.find(',').unwrap();
                rest[..end].parse().unwrap()
            })
            .collect()
    }
}

const T: &str = "`crates/a`";

fn listed(name: &str, issues: &[String]) -> Vec<u64> {
    Repo::new(name, issues).numbers()
}

#[test]
fn an_available_issue_is_printed_in_full() {
    let repo = Repo::new(
        "full",
        &[open(7, &["auto:merge"], "`crates/a` and `xtask/`")],
    );
    assert_eq!(
        repo.next(),
        "[{\"issue\":7,\"touches\":[\"crates/a\",\"xtask/\"],\"autonomy\":\"auto:merge\",\"branch\":null,\"worktree\":null}]\n"
    );
}

#[test]
fn nothing_claimable_prints_an_empty_array() {
    assert_eq!(Repo::new("empty", &[]).next(), "[]\n");
}

#[test]
fn the_autonomy_is_the_label() {
    let repo = Repo::new("pr", &[open(7, &["auto:pr"], T)]);
    assert!(repo.next().contains("\"autonomy\":\"auto:pr\""));
}

#[test]
fn an_issue_with_no_autonomy_label_is_unavailable() {
    assert_eq!(listed("no-auto", &[open(7, &[], T)]), Vec::<u64>::new());
}

#[test]
fn a_blocked_issue_waits_for_an_open_blocker() {
    let blocked = |by: &str| {
        issue(
            8,
            "OPEN",
            &["auto:merge"],
            &body(T, &format!("Blocked by {by}.\n")),
            &[],
        )
    };
    let blocker = |state: &str| issue(3, state, &[], &body("", ""), &[]);
    assert_eq!(
        listed("blocked-open", &[blocker("OPEN"), blocked("#3")]),
        Vec::<u64>::new()
    );
    assert_eq!(
        listed("blocked-closed", &[blocker("CLOSED"), blocked("#3")]),
        vec![8]
    );
    assert_eq!(listed("blocked-unknown", &[blocked("#99")]), vec![8]);
    assert_eq!(
        listed("blocked-second", &[blocker("OPEN"), blocked("#99, #3")]),
        Vec::<u64>::new()
    );
}

#[test]
fn a_parked_issue_waits_for_the_owner() {
    for label in ["land-needed", "answer-needed"] {
        assert_eq!(
            listed(label, &[open(7, &["auto:merge", label], T)]),
            Vec::<u64>::new(),
            "{label}"
        );
    }
}

#[test]
fn a_closed_issue_is_not_listed() {
    let closed = issue(7, "CLOSED", &["auto:merge"], &body(T, ""), &[]);
    assert_eq!(listed("closed", &[closed]), Vec::<u64>::new());
}

#[test]
fn an_issue_with_no_touches_is_not_claimable() {
    let text = "## Goal\nx\n\n## Definition of done\ny\n";
    let missing = issue(7, "OPEN", &["auto:merge"], text, &[]);
    assert_eq!(listed("no-touches", &[missing]), Vec::<u64>::new());
    let empty = issue(7, "OPEN", &["auto:merge"], &body("nothing", ""), &[]);
    assert_eq!(listed("empty-touches", &[empty]), Vec::<u64>::new());
}

#[test]
fn touches_ends_at_the_next_heading() {
    let text = "## Touches\n`crates/a`\n\n## Notes\n`crates/b`\n";
    let repo = Repo::new("heading", &[issue(7, "OPEN", &["auto:merge"], text, &[])]);
    assert!(repo.next().contains("\"touches\":[\"crates/a\"]"));
}

/// A closed sub-issue isn't in the list, so only the parent says it has one.
#[test]
fn a_parent_is_not_claimable() {
    let parent = |closed| parent_of(&open(1, &["auto:merge"], T), 1, closed);
    let sub = open(5, &["auto:merge"], "`crates/b`");
    assert_eq!(listed("parent-open", &[parent(0), sub]), vec![5]);
    assert_eq!(listed("parent-closed", &[parent(1)]), Vec::<u64>::new());
}

/// A milestone's parent can't be claimed even before GitHub lists a
/// sub-issue under it, which a claim of the whole milestone would race.
#[test]
fn a_milestone_parent_is_not_claimable() {
    let parent = issue(
        1,
        "OPEN",
        &["auto:merge"],
        &body(T, "Milestone: Run.\n"),
        &[],
    );
    let indented = issue(
        2,
        "OPEN",
        &["auto:merge"],
        &body("`crates/c`", "  Milestone: Run.\n"),
        &[],
    );
    assert_eq!(
        listed("milestone-alone", &[parent.clone(), indented]),
        Vec::<u64>::new()
    );
    let sub = open(5, &["auto:merge"], "`crates/b`");
    assert_eq!(
        listed("milestone-with-sub", &[parent_of(&parent, 1, 0), sub]),
        vec![5]
    );

    let repo = Repo::new("milestone-claim", &[parent]);
    repo.git(&["checkout", "-q", "-b", "1-x"]);
    let output = repo.xtask(&["claim", "1"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let calls = repo.calls();
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(!calls.contains("issue comment"), "{calls}");
}

/// Only a line that starts with `Milestone:` names a milestone.
#[test]
fn a_mention_of_a_milestone_does_not_make_a_parent() {
    let named = issue(
        1,
        "OPEN",
        &["auto:merge"],
        &body(T, "Part of the Milestone: Run.\n"),
        &[],
    );
    assert_eq!(listed("milestone-mention", &[named]), vec![1]);
}

/// Both ways of reading an issue ask GitHub how many sub-issues it has.
#[test]
fn every_read_of_an_issue_asks_for_its_sub_issues() {
    let labels = &["auto:merge", "in-progress"][..];
    let full = issue(7, "OPEN", labels, &body(T, ""), &filler(100));
    let repo = Repo::new("sub-issues-asked", std::slice::from_ref(&full));
    fs::write(repo.bin.join("view.json"), full).unwrap();
    repo.next();
    let calls = repo.calls();
    for read in ["issue list", "issue view 7"] {
        let asked = calls.lines().find(|call| call.starts_with(read));
        let asked = asked.unwrap_or_else(|| panic!("no `{read}` in {calls}"));
        assert!(asked.contains(",subIssuesSummary"), "{asked}");
    }
}

/// GitHub's own count is the only record of a parent. A line in the body isn't.
#[test]
fn a_part_of_line_does_not_make_a_parent() {
    let named = open(1, &["auto:merge"], T);
    let naming = issue(
        5,
        "OPEN",
        &["auto:merge"],
        &body("`crates/b`", "Part of #1.\n"),
        &[],
    );
    assert_eq!(listed("part-of-line", &[named, naming]), vec![1, 5]);
}

#[test]
fn an_issue_with_no_count_of_its_sub_issues_is_a_problem() {
    let odd = open(5, &["auto:merge"], T).replace(NO_SUB_ISSUES, "\"subIssuesSummary\":null");
    let output = Repo::new("odd-sub-issues", &[odd]).xtask(&["next"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("shape"), "{}", stderr(&output));
}

#[test]
fn a_live_claim_is_not_listed() {
    assert_eq!(listed("live", &[claimed(7, T)]), Vec::<u64>::new());
}

fn abandoned(number: u64, branch: &str) -> String {
    issue(
        number,
        "OPEN",
        &["auto:merge", "in-progress"],
        &body(T, ""),
        &[status(number * 10, OWNER, "working", branch, EXPIRED)],
    )
}

#[test]
fn an_abandoned_issue_is_listed_with_its_branch() {
    let repo = Repo::new("abandoned", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    assert_eq!(
        repo.next(),
        "[{\"issue\":7,\"touches\":[\"crates/a\"],\"autonomy\":\"auto:merge\",\"branch\":\"7-x\",\"worktree\":null}]\n"
    );
}

/// The issue, on its branch, and in the worktree at `path` if there is one.
fn on_branch(path: Option<&Path>) -> String {
    let worktree = path.map_or("null".to_string(), |path| quoted(path.to_str().unwrap()));
    format!(
        "[{{\"issue\":7,\"touches\":[\"crates/a\"],\"autonomy\":\"auto:merge\",\"branch\":\"7-x\",\"worktree\":{worktree}}}]\n"
    )
}

#[test]
fn an_abandoned_issue_names_the_worktree_holding_its_branch() {
    let repo = Repo::new("worktree", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    let worktree = repo.add_worktree("7-x");
    assert_eq!(repo.next(), on_branch(Some(&worktree)));
}

/// AGENTS.md says never to work in the main checkout.
#[test]
fn the_main_checkout_is_never_named_as_a_worktree() {
    let repo = Repo::new("main-checkout", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "7-x"]);
    assert_eq!(repo.next(), on_branch(None));

    repo.set_issues(&[open(7, &["auto:merge"], T)]);
    assert_eq!(repo.next(), on_branch(None));
}

#[test]
fn an_issue_whose_worktree_was_deleted_can_be_launched_again() {
    let repo = Repo::new("deleted", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    let worktree = repo.add_worktree("7-x");
    fs::remove_dir_all(&worktree).unwrap();
    assert_eq!(repo.next(), on_branch(None));

    // The dispatcher picks another path, and git must let the branch go there.
    repo.git(&["worktree", "add", "-q", "../again", "7-x"]);
    let again = worktree.with_file_name("again");
    assert_eq!(repo.next(), on_branch(Some(&again)));
}

/// A lock says that the directory is coming back, so git keeps the worktree.
#[test]
fn a_locked_worktree_whose_directory_is_gone_is_kept_but_not_named() {
    let repo = Repo::new("locked", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    let worktree = repo.add_worktree("7-x");
    repo.git(&["worktree", "lock", "../7-x"]);
    let away = worktree.with_file_name("away");
    fs::rename(&worktree, &away).unwrap();
    assert_eq!(repo.next(), on_branch(None));

    fs::rename(&away, &worktree).unwrap();
    assert_eq!(repo.next(), on_branch(Some(&worktree)));
}

#[test]
fn an_abandoned_issue_whose_branch_is_gone_has_no_branch() {
    let repo = Repo::new("gone", &[abandoned(7, "7-x")]);
    assert!(repo.next().contains("\"branch\":null,\"worktree\":null"));
}

#[test]
fn commits_since_the_lease_keep_a_claim_alive() {
    let repo = Repo::new("commits", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", AFTER_EXPIRY);
    assert_eq!(repo.numbers(), Vec::<u64>::new());
}

#[test]
fn a_commit_in_the_minute_after_expiry_keeps_a_claim_alive() {
    let repo = Repo::new("same-minute", &[abandoned(7, "7-x")]);
    repo.set_branch("7-x", "2001-01-01T00:00:30Z");
    assert_eq!(repo.numbers(), Vec::<u64>::new());
}

#[test]
fn a_parked_status_does_not_hold_an_expired_claim() {
    let issues = [issue(
        7,
        "OPEN",
        &["auto:merge", "in-progress"],
        &body(T, ""),
        &[
            status(70, OWNER, "working", "7-x", EXPIRED),
            status(71, OWNER, "parked", "7-y", LIVE),
        ],
    )];
    let repo = Repo::new("parked-loser", &issues);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), vec![7]);
    assert!(repo.next().contains("\"branch\":\"7-x\""));
}

#[test]
fn in_progress_with_only_parked_statuses_stays_claimed() {
    let issues = [issue(
        7,
        "OPEN",
        &["auto:merge", "in-progress"],
        &body(T, ""),
        &[status(71, OWNER, "parked", "7-y", EXPIRED)],
    )];
    let repo = Repo::new("only-parked", &issues);
    let output = repo.xtask(&["next"]);
    assert_eq!(stdout(&output), "[]\n");
    assert!(stderr(&output).contains("#7"), "{}", stderr(&output));
}

#[test]
fn a_comment_from_another_account_is_ignored() {
    let label = &["auto:merge", "in-progress"][..];
    let theirs_only = |lease: &str| {
        issue(
            7,
            "OPEN",
            label,
            &body(T, ""),
            &[status(70, "stranger", "working", "b", lease)],
        )
    };
    assert_eq!(
        listed("stranger-expired", &[theirs_only(EXPIRED)]),
        Vec::<u64>::new(),
        "no lease of the owner's has expired"
    );
    let both = issue(
        7,
        "OPEN",
        label,
        &body(T, ""),
        &[
            status(70, OWNER, "working", "7-x", EXPIRED),
            status(71, "stranger", "working", "b", LIVE),
        ],
    );
    let repo = Repo::new("stranger-live", &[both]);
    repo.set_branch("7-x", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), vec![7]);
}

#[test]
fn in_progress_with_no_status_comment_stays_claimed() {
    let repo = Repo::new("no-status", &[open(7, &["auto:merge", "in-progress"], T)]);
    let output = repo.xtask(&["next"]);
    assert_eq!(stdout(&output), "[]\n");
    assert!(stderr(&output).contains("#7"), "{}", stderr(&output));
}

#[test]
fn a_lease_that_can_not_be_read_stays_claimed() {
    let bad = issue(
        7,
        "OPEN",
        &["auto:merge", "in-progress"],
        &body(T, ""),
        &[status(70, OWNER, "working", "b", "tomorrow")],
    );
    let repo = Repo::new("bad-lease", &[bad]);
    let output = repo.xtask(&["next"]);
    assert_eq!(stdout(&output), "[]\n");
    assert!(stderr(&output).contains("#7"), "{}", stderr(&output));
}

#[test]
fn a_live_claim_without_an_autonomy_label_still_counts() {
    let held = issue(
        2,
        "OPEN",
        &["in-progress"],
        &body(T, ""),
        &[status(20, OWNER, "working", "b", LIVE)],
    );
    assert_eq!(
        listed("held", &[held, open(7, &["auto:merge"], T)]),
        Vec::<u64>::new()
    );
}

#[test]
fn overlap_is_a_path_prefix_table() {
    for (case, first, second, overlap) in [
        ("equal", "`crates/a`", "`crates/a`", true),
        ("prefix", "`crates/`", "`crates/a/src/x.rs`", true),
        ("reverse", "`crates/a/src/x.rs`", "`crates/`", true),
        ("slash", "`crates/a/`", "`crates/a`", true),
        ("sibling", "`crates/a`", "`crates/b`", false),
        ("similar", "`crates/ap`", "`crates/apple`", false),
        ("second-word", "`x` `crates/a`", "`crates/a`", true),
    ] {
        let issues = [
            open(4, &["auto:merge"], first),
            open(9, &["auto:merge"], second),
        ];
        let expected = if overlap { vec![4] } else { vec![4, 9] };
        assert_eq!(
            listed(&format!("overlap-{case}"), &issues),
            expected,
            "{case}"
        );
    }
}

#[test]
fn an_issue_overlapping_a_live_claim_is_left_out() {
    assert_eq!(
        listed("over-live", &[claimed(2, T), open(9, &["auto:merge"], T)]),
        Vec::<u64>::new()
    );
}

#[test]
fn an_issue_left_out_does_not_hide_a_later_one() {
    let issues = [
        claimed(2, T),
        open(4, &["auto:merge"], T),
        open(9, &["auto:merge"], "`crates/b`"),
    ];
    assert_eq!(listed("not-hidden", &issues), vec![9]);
}

#[test]
fn an_abandoned_issue_does_not_hold_its_paths() {
    let issues = [abandoned(2, "2-x"), open(9, &["auto:merge"], "`crates/b`")];
    let repo = Repo::new("abandoned-free", &issues);
    repo.set_branch("2-x", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), vec![2, 9]);
}

#[test]
fn entries_are_in_number_order_up_to_the_free_slots() {
    let issues: Vec<String> = twelve().into_iter().rev().collect();
    assert_eq!(listed("slots-free", &issues), (5..15).collect::<Vec<_>>());

    let mut one_held = issues.clone();
    one_held.push(claimed(2, "`z`"));
    assert_eq!(listed("slots-one", &one_held), (5..14).collect::<Vec<_>>());

    // `count` claims, numbered below and above the open issues.
    let held = |count| {
        [1, 2, 3, 4]
            .into_iter()
            .chain(17..)
            .take(count)
            .map(|number| claimed(number, &format!("`q{number}`")))
    };
    let mut nine_held = issues.clone();
    nine_held.extend(held(9));
    assert_eq!(listed("slots-nine", &nine_held), vec![5]);

    let mut full = issues;
    full.extend(held(10));
    assert_eq!(listed("slots-full", &full), Vec::<u64>::new());
}

/// Twelve issues that don't overlap, two more than Linux has slots for.
fn twelve() -> Vec<String> {
    (5..17)
        .map(|number| open(number, &["auto:merge"], &format!("`p{number}`")))
        .collect()
}

impl Repo {
    /// What `workers` prints, for arguments that it takes.
    fn workers(&self, args: &[&str]) -> String {
        let output = self.xtask(&[&["workers"], args].concat());
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert_eq!(stderr(&output), "");
        stdout(&output)
    }

    /// Replaces the setting that `workers` keeps for every worktree.
    fn write_workers(&self, setting: &str) {
        common::write(&self.root, ".git/xtask/workers", setting);
    }
}

#[test]
fn with_no_setting_each_host_has_its_own_number_of_workers() {
    let repo = Repo::new("workers-none", &[]);
    assert_eq!(repo.workers(&[]), "{\"workers\":10,\"until\":null}\n");
    repo.set_host("Darwin");
    assert_eq!(repo.workers(&[]), "{\"workers\":2,\"until\":null}\n");
}

#[test]
fn a_set_number_of_workers_holds_in_every_worktree() {
    let repo = Repo::new("workers-set", &twelve());
    let set = format!("{{\"workers\":20,\"until\":\"{LIVE}\"}}\n");
    assert_eq!(repo.workers(&["20", "--until", LIVE]), set);
    assert_eq!(repo.numbers(), (5..17).collect::<Vec<_>>());

    let worktree = repo.add_worktree("other");
    fs::copy(repo.root.join("Cargo.toml"), worktree.join("Cargo.toml")).unwrap();
    let shown = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("workers")
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert_eq!(stdout(&shown), set, "{}", stderr(&shown));

    // A later setting replaces it, and can be lower than the usual number.
    repo.workers(&["1", "--until", LIVE]);
    assert_eq!(repo.numbers(), vec![5]);
    repo.workers(&["0", "--until", LIVE]);
    assert_eq!(repo.numbers(), Vec::<u64>::new());
}

#[test]
fn a_number_of_workers_whose_time_is_over_counts_as_none() {
    let repo = Repo::new("workers-over", &twelve());
    repo.write_workers(&format!("{{\"workers\":1,\"until\":\"{EXPIRED}\"}}\n"));
    assert_eq!(repo.workers(&[]), "{\"workers\":10,\"until\":null}\n");
    assert_eq!(stderr(&repo.xtask(&["next"])), "");
    assert_eq!(repo.numbers(), (5..15).collect::<Vec<_>>());
}

#[test]
fn a_number_of_workers_that_can_not_be_read_counts_as_none_and_is_reported() {
    let repo = Repo::new("workers-unreadable", &twelve());
    let no_number = format!("{{\"until\":\"{LIVE}\"}}");
    for setting in [
        "",
        "20",
        "{\"workers\":20}",
        "{\"workers\":20,\"until\":\"Monday\"}",
        "{\"workers\":20,\"until\":\"999999999999999-01-01T00:00Z\"}",
        &no_number,
    ] {
        repo.write_workers(setting);
        for command in ["next", "workers"] {
            let output = repo.xtask(&[command]);
            assert_eq!(output.status.code(), Some(0), "{setting}");
            let said = stderr(&output);
            assert!(said.contains("can't be read"), "{setting}: {said}");
        }
        assert_eq!(repo.numbers(), (5..15).collect::<Vec<_>>(), "{setting}");
    }
}

#[test]
fn workers_rejects_bad_arguments_and_keeps_the_setting() {
    let repo = Repo::new("workers-args", &[]);
    let set = repo.workers(&["3", "--until", LIVE]);
    for args in [
        &["workers", "20"][..],
        &["workers", "20", "--until"][..],
        &["workers", "20", "--until", LIVE, "extra"][..],
        &["workers", "many", "--until", LIVE][..],
        &["workers", "-1", "--until", LIVE][..],
        &["workers", "20", "--until", "Monday"][..],
        &["workers", "20", "--until", EXPIRED][..],
    ] {
        let output = repo.xtask(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let said = stderr(&output);
        assert!(said.contains("`workers"), "{args:?}: {said}");
    }
    assert_eq!(repo.workers(&[]), set);
}

#[test]
fn next_rejects_bad_arguments() {
    let repo = Repo::new("args", &[]);
    for args in [
        &["next", "extra"][..],
        &["next", "--exclude"][..],
        &["next", "--exclude", "abc"][..],
        &["next", "--exclude", "5", "extra"][..],
    ] {
        let output = repo.xtask(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains("`next"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert_eq!(repo.calls(), "");
}

#[test]
fn a_failing_gh_is_a_problem() {
    let repo = Repo::new("gh-fails", &[]);
    common::write_tool(&repo.bin.join("gh"), "#!/bin/sh\necho nope >&2\nexit 1\n");
    let output = repo.xtask(&["next"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("nope"), "{}", stderr(&output));
}

#[test]
fn claim_needs_a_number() {
    let repo = Repo::new("claim-usage", &[]);
    for args in [
        &["claim"][..],
        &["claim", "x"][..],
        &["claim", "1", "extra"][..],
        &["claim", "1", "--thread"][..],
    ] {
        let output = repo.xtask(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("`claim` takes"), "{args:?}");
    }
    assert_eq!(repo.calls(), "");
}

#[test]
fn claim_on_the_default_branch_is_a_problem() {
    let repo = Repo::new("claim-main", &[open(7, &["auto:merge"], T)]);
    let output = repo.xtask(&["claim", "7"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("branch"), "{}", stderr(&output));
    assert!(!repo.calls().contains("issue edit"), "{}", repo.calls());
}

#[test]
fn claim_of_a_claimed_issue_fails_without_writing() {
    let repo = Repo::new("claim-held", &[claimed(7, T)]);
    let (output, set_up) = repo.claim_in_worktree();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(!set_up, "the worktree may be the winner's");
    let calls = repo.calls();
    assert!(!calls.contains("issue edit"), "{calls}");
    assert!(!calls.contains("issue comment"), "{calls}");
}

/// The fake `gh` gives back the comment that the claim posts.
#[test]
fn claim_writes_through_gh_and_labels_when_it_wins() {
    let repo = Repo::new("claim-wins", &[open(7, &["auto:merge"], T)]);
    let shell = issue(
        7,
        "OPEN",
        &["auto:merge"],
        &body(T, ""),
        &["COMMENT".to_string()],
    );
    let (before, after) = shell.split_once("COMMENT").unwrap();
    let before = format!(
        "{before}{{\"id\":\"IC_x\",\"author\":{{\"login\":{}}},\"url\":\"https://github.com/o/r/issues/1#issuecomment-500\",\"body\":\"",
        quoted(OWNER)
    );
    fs::write(repo.bin.join("view-before"), before).unwrap();
    fs::write(repo.bin.join("view-after"), format!("\"}}{after}")).unwrap();
    let (output, set_up) = repo.claim_in_worktree();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(set_up);
    assert!(
        stdout(&output).contains("\"comment\":500"),
        "{}",
        stdout(&output)
    );
    let calls = repo.calls();
    assert!(calls.contains("issue comment 7 --body-file -"), "{calls}");
    assert!(
        calls.contains("issue edit 7 --add-label in-progress"),
        "{calls}"
    );
}

#[test]
fn claim_writes_through_gh_and_loses_when_its_comment_is_gone() {
    let repo = Repo::new("claim-race", &[open(7, &["auto:merge"], T)]);
    repo.git(&["checkout", "-q", "-b", "7-x"]);
    fs::write(
        repo.bin.join("view.json"),
        issue(
            7,
            "OPEN",
            &["auto:merge", "in-progress"],
            &body(T, ""),
            &[status(100, OWNER, "working", "7-y", LIVE)],
        ),
    )
    .unwrap();
    let output = repo.xtask(&["claim", "7"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let calls = repo.calls();
    assert!(calls.contains("issue comment 7 --body-file -"), "{calls}");
    assert!(!calls.contains("--add-label"), "{calls}");
}

/// A repository where a claim loses to a live status comment.
fn repo_where_a_claim_loses(name: &str) -> Repo {
    let repo = Repo::new(name, &[open(7, &["auto:merge"], T)]);
    repo.git(&["checkout", "-q", "-b", "7-x"]);
    fs::write(
        repo.bin.join("view.json"),
        issue(
            7,
            "OPEN",
            &["auto:merge", "in-progress"],
            &body(T, ""),
            &[status(100, OWNER, "working", "7-y", LIVE)],
        ),
    )
    .unwrap();
    repo
}

/// Bigger than Linux's usual 64 KiB pipe buffer, so writing it blocks until the
/// fake `gh`, which never reads its input, exits. The write then breaks.
fn unread_thread() -> String {
    "x".repeat(100_000)
}

#[test]
fn a_gh_that_exits_without_reading_its_input_still_succeeds() {
    let repo = repo_where_a_claim_loses("gh-unread");
    let output = repo.xtask(&["claim", "7", "--thread", &unread_thread()]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
}

#[test]
fn a_gh_that_fails_without_reading_its_input_reports_its_own_error() {
    let repo = repo_where_a_claim_loses("gh-unread-fails");
    fs::write(repo.bin.join("comment-refused"), "").unwrap();
    let output = repo.xtask(&["claim", "7", "--thread", &unread_thread()]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("gh: comment refused"),
        "{}",
        stderr(&output)
    );
}

const CLAIM_WAITS: &str =
    "note: waiting for the claim slot, which another claim or status on this machine holds";

#[test]
fn a_claim_waits_for_another_claim_on_this_machine() {
    let repo = Repo::new("claim-lock", &[claimed(7, T)]);
    repo.git(&["checkout", "-q", "-b", "7-x"]);
    let held = common::hold(&repo.root, "claim.lock");
    let errors = repo.root.join("claim-stderr");
    let mut child = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args(["claim", "7"])
        .stderr(fs::File::create(&errors).unwrap())
        .spawn()
        .unwrap();
    common::wait_until("the claim never said it waits for the claim slot", || {
        let said = fs::read_to_string(&errors).unwrap();
        let exited = child.try_wait().unwrap();
        assert!(exited.is_none(), "the claim didn't wait: {said}");
        said.contains(CLAIM_WAITS)
    });
    assert_eq!(repo.calls(), "");
    held.unlock().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert!(repo.calls().contains("issue list"), "{}", repo.calls());
}

fn filler(count: u64) -> Vec<String> {
    (1..=count)
        .map(|id| {
            format!(
                "{{\"id\":\"IC_x\",\"author\":{{\"login\":\"someone\"}},\"body\":\"hello\",\"url\":\"https://github.com/o/r/issues/1#issuecomment-{id}\"}}"
            )
        })
        .collect()
}

#[test]
fn an_issue_at_the_comment_limit_is_read_in_full() {
    let labels = &["auto:merge", "in-progress"][..];
    let listed = issue(7, "OPEN", labels, &body(T, ""), &filler(100));
    let mut all = filler(100);
    all.push(status(900, OWNER, "working", "7-x", EXPIRED));
    let repo = Repo::new("comment-limit", &[listed]);
    fs::write(
        repo.bin.join("view.json"),
        issue(7, "OPEN", labels, &body(T, ""), &all),
    )
    .unwrap();
    repo.set_branch("7-x", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), vec![7]);
}

#[test]
fn a_listing_at_the_issue_limit_is_a_problem() {
    let issues: Vec<String> = (1..=2000)
        .map(|number| issue(number, "OPEN", &[], "", &[]))
        .collect();
    let output = Repo::new("issue-limit", &issues).xtask(&["next"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("2000"), "{}", stderr(&output));
}

const MAC: &[&str] = &["auto:pr", "host:macos"];

fn claimed_on_a_mac(number: u64, touches: &str) -> String {
    issue(
        number,
        "OPEN",
        &["auto:pr", "host:macos", "in-progress"],
        &body(touches, ""),
        &[status(number * 10, OWNER, "working", "b", LIVE)],
    )
}

/// The numbers `next` names on Linux, then on a Mac.
fn on_each_host(name: &str, issues: &[String]) -> (Vec<u64>, Vec<u64>) {
    let repo = Repo::new(name, issues);
    let linux = repo.numbers();
    repo.set_host("Darwin");
    (linux, repo.numbers())
}

#[test]
fn an_issue_for_a_mac_is_named_only_on_a_mac() {
    let issues = [open(7, MAC, T), open(8, &["auto:pr"], "`crates/b`")];
    assert_eq!(on_each_host("host-split", &issues), (vec![8], vec![7]));
}

#[test]
fn a_mac_has_two_worker_slots() {
    let issues = [
        open(7, MAC, "`a`"),
        open(8, MAC, "`b`"),
        open(9, MAC, "`c`"),
    ];
    assert_eq!(on_each_host("host-mac-slot", &issues), (vec![], vec![7, 8]));
    let full = [
        claimed_on_a_mac(2, "`y`"),
        claimed_on_a_mac(3, "`z`"),
        open(7, MAC, "`a`"),
    ];
    assert_eq!(on_each_host("host-mac-full", &full), (vec![], vec![]));
}

#[test]
fn a_claim_takes_a_slot_only_on_its_own_host() {
    let mut issues: Vec<String> = (5..15)
        .map(|number| open(number, &["auto:merge"], &format!("`p{number}`")))
        .collect();
    issues.push(claimed_on_a_mac(2, "`z`"));
    assert_eq!(
        on_each_host("host-mac-held", &issues),
        ((5..15).collect(), vec![])
    );
    let linux_held = [claimed(2, "`z`"), open(7, MAC, "`a`"), open(8, MAC, "`b`")];
    assert_eq!(
        on_each_host("host-linux-held", &linux_held),
        (vec![], vec![7, 8])
    );
}

/// An issue whose worker handed its PR over, with a lease that ran out since.
fn handed_over(number: u64, touches: &str) -> String {
    let text = status_text("handed over", "b", EXPIRED).replace(
        "**Thread:**",
        "**Handed over:** #90 at 2001-01-01T00:00:30Z\n**Thread:**",
    );
    let comment = status(number * 10, OWNER, "working", "b", EXPIRED).replace(
        &quoted(&status_text("working", "b", EXPIRED)),
        &quoted(&text),
    );
    issue(
        number,
        "OPEN",
        &["auto:merge", "in-progress"],
        &body(touches, ""),
        &[comment],
    )
}

/// `count` issues that are handed over, from issue 100 up, each on a path of
/// its own.
fn many_handed_over(count: u64) -> Vec<String> {
    (100..100 + count)
        .map(|number| handed_over(number, &format!("`q{number}`")))
        .collect()
}

/// Its lease is over and its branch has had no commit since, which would make
/// any other claim an abandoned one.
#[test]
fn a_handed_over_issue_can_not_be_claimed() {
    let repo = Repo::new("handed-over", &[handed_over(7, T)]);
    repo.set_branch("b", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), Vec::<u64>::new());
    repo.commit();
    repo.git(&["checkout", "-q", "-b", "b"]);
    let output = repo.xtask(&["claim", "7"]);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    assert!(said.contains("#7 is handed over"), "{said}");
    let calls = repo.calls();
    assert!(!calls.contains("issue comment"), "{calls}");
    assert!(!calls.contains("PATCH"), "{calls}");
}

#[test]
fn a_handed_over_issue_holds_its_paths_and_takes_no_slot() {
    let mut issues = twelve();
    issues.push(handed_over(2, "`p6`"));
    let repo = Repo::new("handed-over-slots", &issues);
    repo.workers(&["2", "--until", LIVE]);
    assert_eq!(repo.numbers(), vec![5, 7]);
}

/// The owner takes a handed-over PR back by removing `in-progress`.
#[test]
fn a_handed_over_issue_without_in_progress_is_available_on_its_branch() {
    let back = handed_over(7, T).replace(",{\"id\":\"L\",\"name\":\"in-progress\"}", "");
    let repo = Repo::new("handed-over-back", &[back]);
    repo.set_branch("b", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), vec![7]);
    assert!(repo.next().contains("\"branch\":\"b\""));
}

/// A hand-over that can't be read counts as the claim it was, so no PR waits
/// for a merge that never comes.
#[test]
fn a_hand_over_that_can_not_be_read_counts_as_a_claim() {
    let odd = handed_over(7, T).replace("#90 at", "soon");
    let repo = Repo::new("handed-over-odd", &[odd]);
    repo.set_branch("b", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), vec![7]);
}

#[test]
fn next_names_no_issue_while_twenty_handed_over_prs_wait() {
    // The owner armed these, or will, so they don't count.
    let mut issues: Vec<String> = (300..303)
        .map(|number| open(number, &["auto:pr", "land-needed"], &format!("`r{number}`")))
        .collect();
    issues.extend([open(5, &["auto:merge"], "`a`"), open(6, MAC, "`b`")]);
    issues.extend(many_handed_over(19));
    assert_eq!(on_each_host("handed-over-19", &issues), (vec![5], vec![6]));
    issues.push(handed_over(200, "`q200`"));
    let repo = Repo::new("handed-over-20", &issues);
    for host in ["Linux", "Darwin"] {
        repo.set_host(host);
        let output = repo.xtask(&["next"]);
        assert_eq!(stdout(&output), "[]\n", "{host}");
        let said = stderr(&output);
        assert!(said.contains("20 handed-over PRs"), "{host}: {said}");
    }
}

#[test]
fn a_claim_on_either_host_holds_its_paths_on_both() {
    let issues = [claimed_on_a_mac(2, T), open(9, &["auto:pr"], T)];
    assert_eq!(on_each_host("host-paths-mac", &issues), (vec![], vec![]));
    let issues = [claimed(2, T), open(9, MAC, T)];
    assert_eq!(on_each_host("host-paths-linux", &issues), (vec![], vec![]));
}

/// Only a live claim holds paths, so an issue that waits for a host that
/// isn't working stops nothing on the other.
#[test]
fn an_unclaimed_issue_for_the_other_host_holds_no_paths() {
    let issues = [open(7, MAC, T), open(8, &["auto:pr"], T)];
    assert_eq!(
        on_each_host("host-overlap-mac", &issues),
        (vec![8], vec![7])
    );
    let issues = [open(7, &["auto:pr"], T), open(8, MAC, T)];
    assert_eq!(
        on_each_host("host-overlap-linux", &issues),
        (vec![7], vec![8])
    );
}

#[test]
fn a_claim_on_the_wrong_host_fails_without_writing() {
    for (name, host, labels) in [
        ("host-claim-linux", "Linux", MAC),
        ("host-claim-mac", "Darwin", &["auto:pr"][..]),
    ] {
        let repo = Repo::new(name, &[open(7, labels, T)]);
        repo.set_host(host);
        repo.git(&["checkout", "-q", "-b", "7-x"]);
        let output = repo.xtask(&["claim", "7"]);
        assert_eq!(output.status.code(), Some(1), "{name}: {}", stderr(&output));
        assert!(
            stderr(&output).contains("host:macos"),
            "{name}: {}",
            stderr(&output)
        );
        let calls = repo.calls();
        assert!(!calls.contains("issue edit"), "{name}: {calls}");
        assert!(!calls.contains("issue comment"), "{name}: {calls}");
    }
}

/// The worker on the Mac parks its status and removes `host:macos` and
/// `in-progress`, so that Linux takes the issue over on its branch.
#[test]
fn a_mac_hands_its_issue_over_to_linux_on_its_branch() {
    let repo = Repo::new("host-handover", &[open(7, MAC, T)]);
    repo.set_branch("7-mac", BEFORE_EXPIRY);
    assert_eq!(repo.numbers(), Vec::<u64>::new());
    repo.set_host("Darwin");
    assert_eq!(repo.numbers(), vec![7]);

    let parked = [status(70, OWNER, "parked", "7-mac", LIVE)];
    repo.set_issues(&[issue(
        7,
        "OPEN",
        &["auto:pr", "host:macos", "in-progress"],
        &body(T, ""),
        &parked,
    )]);
    assert_eq!(repo.numbers(), Vec::<u64>::new());
    repo.set_host("Linux");
    assert_eq!(repo.numbers(), Vec::<u64>::new());

    repo.set_issues(&[issue(7, "OPEN", &["auto:pr"], &body(T, ""), &parked)]);
    repo.set_host("Darwin");
    assert_eq!(repo.numbers(), Vec::<u64>::new());
    repo.set_host("Linux");
    assert_eq!(
        repo.next(),
        "[{\"issue\":7,\"touches\":[\"crates/a\"],\"autonomy\":\"auto:pr\",\"branch\":\"7-mac\",\"worktree\":null}]\n"
    );
}

#[test]
fn next_excludes_active_issues_so_limited_slots_are_not_starved() {
    let issues = [
        claimed_on_a_mac(2, "`q2`"),
        open(5, MAC, "`a`"),
        open(6, MAC, "`a`"),
        open(7, MAC, "`b`"),
        open(8, MAC, "`c`"),
    ];
    let repo = Repo::new("exclude-slots", &issues);
    repo.set_host("Darwin");

    assert_eq!(repo.numbers(), vec![5]);
    // Excluding #5 frees its slot for #7 while still holding `a` against #6.
    assert_eq!(repo.numbers_with(&["--exclude", "5"]), vec![7]);
    assert_eq!(
        repo.numbers_with(&["--exclude", "5", "--exclude", "7"]),
        vec![8]
    );
}

fn rest_comment(id: u64, author: &str, state: &str, branch: &str, lease: &str) -> String {
    format!(
        "{{\"id\":{id},\"user\":{{\"login\":{}}},\"body\":{}}}",
        quoted(author),
        quoted(&status_text(state, branch, lease))
    )
}

fn rest_issue(
    number: u64,
    labels: &[&str],
    body_json: &str,
    comments: u64,
    sub_total: u64,
) -> String {
    let labels: Vec<String> = labels
        .iter()
        .map(|label| format!("{{\"name\":{}}}", quoted(label)))
        .collect();
    format!(
        "{{\"number\":{number},\"state\":\"open\",\"body\":{body_json},\"labels\":[{}],\"comments\":{comments},\"sub_issues_summary\":{{\"completed\":0,\"percent_completed\":0,\"total\":{sub_total}}}}}",
        labels.join(",")
    )
}

#[test]
fn next_falls_back_to_rest_when_graphql_quota_is_exhausted() {
    let repo = Repo::new("graphql-rest-fallback", &[]);
    fs::write(repo.bin.join("graphql-exhausted"), "").unwrap();

    let pr = "{\"number\":1,\"state\":\"open\",\"body\":\"pr\",\"labels\":[],\"comments\":0,\"pull_request\":{\"url\":\"https://api.github.com/repos/o/r/pulls/1\"},\"sub_issues_summary\":null}";
    let live = rest_issue(
        2,
        &["auto:merge", "in-progress"],
        &quoted(&body("`crates/a`", "")),
        1,
        0,
    );
    let overlapping = rest_issue(3, &["auto:merge"], &quoted(&body("`crates/a`", "")), 0, 0);
    let parent = rest_issue(4, &["auto:merge"], &quoted(&body("`crates/p`", "")), 1, 2);
    let returning = rest_issue(7, &["auto:merge"], &quoted(&body("`crates/b`", "")), 1, 0);
    let null_body = rest_issue(8, &["auto:merge"], "null", 0, 0);
    let fresh = rest_issue(9, &["auto:pr"], &quoted(&body("`crates/c`", "")), 0, 0);

    let pages =
        format!("[[{pr},{live},{overlapping},{parent}],[{returning},{null_body},{fresh}]]\n");
    fs::write(repo.bin.join("rest-issues.json"), pages).unwrap();
    fs::write(
        repo.bin.join("rest-comments-2.json"),
        format!("[[{}]]\n", rest_comment(20, OWNER, "working", "2-x", LIVE)),
    )
    .unwrap();
    fs::write(
        repo.bin.join("rest-comments-7.json"),
        format!(
            "[[{}]]\n",
            rest_comment(70, OWNER, "parked", "7-prev", LIVE)
        ),
    )
    .unwrap();
    repo.set_branch("7-prev", BEFORE_EXPIRY);

    assert_eq!(
        repo.next(),
        "[{\"issue\":7,\"touches\":[\"crates/b\"],\"autonomy\":\"auto:merge\",\"branch\":\"7-prev\",\"worktree\":null},{\"issue\":9,\"touches\":[\"crates/c\"],\"autonomy\":\"auto:pr\",\"branch\":null,\"worktree\":null}]\n"
    );
    let calls = repo.calls();
    assert!(
        calls
            .contains("api --paginate --slurp repos/{owner}/{repo}/issues?state=open&per_page=100"),
        "{calls}"
    );
    assert!(calls.contains("issues/2/comments"), "{calls}");
    assert!(calls.contains("issues/7/comments"), "{calls}");
    assert!(!calls.contains("issues/4/comments"), "{calls}");
    assert!(!calls.contains("issue list"), "{calls}");

    // Also test falling back when `repo view` succeeds and only `issue list` hits the limit.
    fs::remove_file(repo.bin.join("graphql-exhausted")).unwrap();
    fs::write(repo.bin.join("list-rate-limited"), "").unwrap();
    assert_eq!(repo.numbers(), vec![7, 9]);
    let calls = repo.calls();
    assert!(calls.contains("issue list"), "{calls}");
    assert!(!calls.contains("issue view"), "{calls}");
}

#[test]
fn rest_fallback_rejects_an_issue_without_sub_issues_summary() {
    let repo = Repo::new("rest-missing-sub-issues", &[]);
    fs::write(repo.bin.join("graphql-exhausted"), "").unwrap();
    let bad = format!(
        "[[{}]]",
        rest_issue(5, &["auto:merge"], &quoted(&body(T, "")), 0, 0).replace(
            "\"sub_issues_summary\":{\"completed\":0,\"percent_completed\":0,\"total\":0}",
            "\"sub_issues_summary\":null"
        )
    );
    fs::write(repo.bin.join("rest-issues.json"), bad).unwrap();
    let output = repo.xtask(&["next"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("shape"), "{}", stderr(&output));
}
