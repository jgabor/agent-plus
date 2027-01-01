//! Runs `report` and `nightly` in real git repositories, with a fake `gh` on
//! `PATH` standing in for GitHub, so no test reaches it.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

mod common;

const BUDGETS: &str = "[[budget]]\nkey = \"version_ms\"\nname = \"Boot\"\ntarget = 150.0\n\n[[budget]]\nkey = \"binary_bytes\"\nname = \"Size\"\n";
const JOURNEY: &str = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"first\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 2\nname = \"model\"\nmilestone = \"m\"\nneeds = [1]\nscript = \"harness/journey/ok.sh\"\nspend = true\n\n[[step]]\nid = 3\nname = \"after the model\"\nmilestone = \"m\"\nneeds = [2]\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 4\nname = \"last\"\nmilestone = \"m\"\nneeds = [1]\nscript = \"harness/journey/bad.sh\"\n";
/// An `ap` whose one test fails, so that the gate does.
const BROKEN: &str = "fn main() {}\n\n#[test]\nfn broken() {\n    panic!();\n}\n";
const NO_ISSUES: &str = "[]";
const REPORT_ISSUE: &str =
    "[{\"number\":12,\"title\":\"Nightly report\",\"labels\":[],\"isPinned\":true}]";
const WAITING: &str = "[{\"number\":30,\"title\":\"Promises that end in a colon\",\"labels\":[{\"name\":\"land-needed\"}],\"isPinned\":false},{\"number\":31,\"title\":\"Something else\",\"labels\":[{\"name\":\"auto:pr\"}],\"isPinned\":false}]";
const WAITING_FOR_EITHER: &str = "[{\"number\":30,\"title\":\"Ready\",\"labels\":[{\"name\":\"land-needed\"}],\"isPinned\":false},{\"number\":32,\"title\":\"Stuck\",\"labels\":[{\"name\":\"answer-needed\"}],\"isPinned\":false}]";
const CHECKS_PASSED: &str = "\nChecks: 3 passed, 10 skipped (`t2`, `release`, `cargo-install`, `harnesses`, `mcp`, `t3`, `fuzz`, `mutation`, `sandbox`, `vm`)\n";

/// The fake `boat`, first on `PATH` in every test, so that no test reaches
/// boat.dev. It records each call in `boat-calls`, with its `BOAT_NO_UPDATE`,
/// and keeps the account's sandboxes in `sandboxes`, a line for each with its
/// id, name, state, and when it was made. A sandbox's `setup` label, if it
/// has one, is in `setup-<id>`. `boat new` makes `bx_new`, and
/// waits at the FIFO `hold-new`, if there is one, before it is ready, with
/// its stderr closed, so that it doesn't hold the night's. Call `n` of `exec`
/// prints `exec-<n>`, or `exec` when there is none, and then waits at the
/// FIFO `hold-<n>` if there is one. Look `n` at a stop gives
/// `stop-status-<n>`, or `stop-status`, and once that says `completed`, the
/// sandbox is stopped.
const BOAT: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "${BOAT_NO_UPDATE-unset} $*" >> "$d/boat-calls"
answer() {
  n=$(($(cat "$d/$1.count" 2>/dev/null || echo 0) + 1))
  echo "$n" > "$d/$1.count"
  if [ -f "$d/$1-$n" ]; then cat "$d/$1-$n"; else cat "$d/$1"; fi
}
now() { sed -i "s/^$1 \([^ ]*\) [^ ]* /$1 \1 $2 /" "$d/sandboxes"; }
case "$1" in
  status)
    if [ -p "$d/hold-status" ]; then read _ < "$d/hold-status"; fi
    exit "$(cat "$d/boat-status")" ;;
  new)
    name= label=
    while [ $# -gt 0 ]; do
      case "$1" in --name) name=$2 ;; --label) label=$2 ;; esac
      shift
    done
    echo "bx_new $name running 2026-12-09T03:00:00.000Z" >> "$d/sandboxes"
    [ -z "$label" ] || echo "${label#setup=}" > "$d/setup-bx_new"
    echo '{"event":"created","id":"bx_new"}'
    if [ -p "$d/hold-new" ]; then exec 2>&-; read _ < "$d/hold-new"; fi
    echo '{"event":"ready","id":"bx_new","state":"ready"}' ;;
  exec)
    case " $* " in
      *" --stream "*)
        answer exec
        if [ -p "$d/hold-$n" ]; then read _ < "$d/hold-$n"; fi ;;
      *)
        if [ -p "$d/hold-probe" ]; then read _ < "$d/hold-probe"; fi
        exit "$(cat "$d/probe-status" 2>/dev/null || echo 0)" ;;
    esac ;;
  stop)
    if [ -p "$d/hold-stop" ]; then read _ < "$d/hold-stop"; fi
    if [ "$3" = --status ]; then
      s="$(answer stop-status)"
      [ "$s" != completed ] || now "$2" stopped
      echo "{\"id\":\"$2\",\"stop\":{\"id\":\"$4\",\"status\":\"$s\"}}"
    else
      now "$2" stopping
      echo "{\"id\":\"$2\",\"operation\":{\"id\":\"stop_1\",\"status\":\"pending\"},\"status\":\"stopping\"}"
    fi ;;
  rename)
    if [ -p "$d/hold-rename" ]; then read _ < "$d/hold-rename"; fi
    sed -i "s/^$2 [^ ]* /$2 $3 /" "$d/sandboxes" ;;
  list)
    printf '{"sandboxes":['
    sep=
    while read -r id name state made; do
      [ "$state" = stopped ] || continue
      labels={}
      if [ -f "$d/setup-$id" ]; then labels="{\"setup\":\"$(cat "$d/setup-$id")\"}"; fi
      printf '%s{"id":"%s","name":"%s","state":"%s","createdAt":"%s","labels":%s}' "$sep" "$id" "$name" "$state" "$made" "$labels"
      sep=,
    done < "$d/sandboxes"
    echo ']}' ;;
  delete)
    if [ -p "$d/hold-delete" ]; then read _ < "$d/hold-delete"; fi
    sed -i "/^$2 /d" "$d/sandboxes" ;;
  fork)
    echo '{"event":"created","id":"bx_fork"}'
    echo '{"event":"ready","id":"bx_fork","state":"ready"}' ;;
  *) echo "unexpected boat call: $*" >&2; exit 3 ;;
esac
"#;

/// The account's sandboxes before a night. Two stopped ones have the warm
/// sandbox's name, and the newer is warm. An earlier build left one, and the
/// last is someone else's.
const SANDBOXES: &str = "bx_old agent-plus-warm stopped 2026-12-07T03:00:00.000Z
bx_warm agent-plus-warm stopped 2026-12-08T03:00:00.000Z
bx_left agent-plus-build stopped 2026-12-06T03:00:00.000Z
bx_other something-else stopped 2026-12-08T10:00:00.000Z
";

/// The fake `gh`. Its pages of a commit's history hold one commit each, so that
/// a test with two commits reads two pages.
const GH: &str = r#"printf '%s\n' "$*" >> "$(dirname "$0")/calls"
case "$1 $2" in
  "issue list")
    case "$*" in
      *"--state all"*) cat "$(dirname "$0")/all-issues.json" 2>/dev/null || echo '[]' ;;
      *createdAt*) cat "$(dirname "$0")/open-issues.json" 2>/dev/null || echo '[]' ;;
      *) cat "$(dirname "$0")/issues.json" ;;
    esac ;;
  "pr list") echo '[]' ;;
  "issue edit")
    if [ -e "$(dirname "$0")/no-edits" ]; then echo "edits are off" >&2; exit 1; fi
    cat > "$(dirname "$0")/edited-$3" ;;
  "issue view") cat "$(dirname "$0")/issue.json" ;;
  "repo view") echo '{"owner":{"login":"o"},"url":"https://github.com/o/r"}' ;;
  "issue create")
    printf '%s' "$4" > "$(dirname "$0")/created-title"
    printf '%s' "$6" > "$(dirname "$0")/created-body"
    echo "https://github.com/o/r/issues/77" ;;
  "api repos/modelcontextprotocol/"*)
    cat "$(dirname "$0")/mcp-$(basename "${2%%\?*}")" 2>/dev/null && exit
    if [ -e "$(dirname "$0")/mcp-releases" ]; then echo "gh: Not Found (HTTP 404)" >&2; else echo "error connecting to api.github.com" >&2; fi
    exit 1 ;;
  "api repos/{owner}/{repo}/comments/"*)
    cat "$(dirname "$0")/commit-comment-$(basename "$2")" 2>/dev/null && exit
    echo "gh: Not Found (HTTP 404)" >&2
    exit 1 ;;
  "api graphql")
    d="$(dirname "$0")"
    if [ -e "$d/no-history" ]; then echo "gh: HTTP 502" >&2; exit 1; fi
    commit= after=0
    for a do
      case "$a" in commit=*) commit="${a#commit=}" ;; after=*) after="${a#after=}" ;; esac
    done
    at="$(git rev-list --skip="$after" --max-count=1 "$commit")"
    next=false
    if [ "$(git rev-list --count "$commit")" -gt $((after + 1)) ]; then next=true; fi
    status="$(cat "$d/mac-status-$at" 2>/dev/null || echo null)"
    printf '{"data":{"repository":{"object":{"history":{"pageInfo":{"hasNextPage":%s,"endCursor":"%s"},"nodes":[{"oid":"%s","status":%s}]}}}}}' \
      "$next" "$((after + 1))" "$at" "$status" ;;
  "api repos/"*)
    if grep -qx "$(echo "$2" | cut -d/ -f5)" "$(dirname "$0")/passing" 2>/dev/null; then
      echo '{"statuses":[{"context":"xtask/nightly","state":"success"}]}'
    else
      echo '{"statuses":[]}'
    fi ;;
  "api -X")
    case "$4" in
      search/issues) cat "$(dirname "$0")/search.json" 2>/dev/null || echo '{"total_count":0,"incomplete_results":false,"items":[]}' ;;
      *statuses/*) if [ -e "$(dirname "$0")/no-status" ]; then echo "statuses are off" >&2; exit 1; fi ;;
    esac ;;
  "issue pin") ;;
  "issue comment")
    n="$(cat "$(dirname "$0")/comments" 2>/dev/null || echo 0)"
    echo $((n + 1)) > "$(dirname "$0")/comments"
    cat > "$(dirname "$0")/comment-$((n + 1))"
    if [ -e "$(dirname "$0")/no-comments" ]; then echo "comments are off" >&2; exit 1; fi
    echo "https://github.com/o/r/issues/$3#issuecomment-5" ;;
  *) echo "unexpected gh call: $*" >&2; exit 3 ;;
esac
"#;

/// What a posted report's checks line says of one check: `fail` or `skip`
/// when it names the check there, and `pass` when it names it in neither.
/// The line counts every check the nightly runs, so none was left out.
#[track_caller]
fn check_state(comment: &str, name: &str) -> &'static str {
    let Some(line) = comment.lines().find_map(|l| l.strip_prefix("Checks: ")) else {
        panic!("no checks line: {comment}");
    };
    let words: Vec<&str> = line.split(' ').collect();
    let counted: usize = words
        .windows(2)
        .filter(|w| ["passed", "failed", "skipped"].contains(&w[1].trim_end_matches(',')))
        .filter_map(|w| w[0].parse::<usize>().ok())
        .sum();
    assert_eq!(counted, 13, "{comment}");
    let name = format!("`{name}`");
    for (word, state) in [("failed", "fail"), ("skipped", "skip")] {
        let names = line
            .split_once(&format!(" {word} ("))
            .and_then(|(_, rest)| rest.split_once(')'))
            .map_or("", |(names, _)| names);
        if names.split(", ").any(|n| n == name) {
            return state;
        }
    }
    "pass"
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct Recorded<'a> {
    issue: usize,
    pr: usize,
    proven: usize,
    passing: usize,
    version_ms: f64,
    reason: &'a str,
    /// `spec_promises`, `spec_general`, and `spec_unproven`, if it has them.
    sizes: Option<[usize; 3]>,
}

/// Where the owner puts each paid-check key, under `HOME`.
const PAID_KEYS: &str = ".config/agent-plus/paid-checks";

/// A journey step that records the keys it was given, and passes.
const KEY_SCRIPT: &str = "#!/bin/sh\nprintf '%s %s %s' \"${ANTHROPIC_API_KEY-none}\" \"${CODEX_API_KEY-none}\" \"${GEMINI_API_KEY-none}\" > \"$HOME/../key\"\n";

/// Step 1 spends nothing, step 2 spends on Anthropic, which a step that
/// names no provider spends on, step 3 on OpenAI, and step 4 on Google.
const THREE_KEYS: &str = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"free\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 2\nname = \"claude\"\nmilestone = \"m\"\nneeds = [1]\nscript = \"harness/journey/ok.sh\"\nspend = true\n\n[[step]]\nid = 3\nname = \"codex\"\nmilestone = \"m\"\nneeds = [2]\nscript = \"harness/journey/ok.sh\"\nspend = true\nprovider = \"openai\"\n\n[[step]]\nid = 4\nname = \"antigravity\"\nmilestone = \"m\"\nneeds = [2]\nscript = \"harness/journey/ok.sh\"\nspend = true\nprovider = \"google\"\n";

/// A journey whose step 30 judges the Mac's record with the repository's own
/// script. Steps 1 and 2 come before Release, and step 29 is Release's own.
const HOSTS: &str = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n[[milestone]]\nname = \"Release\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"first\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 2\nname = \"second\"\nmilestone = \"m\"\nneeds = [1]\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 29\nname = \"release\"\nmilestone = \"Release\"\nneeds = [1]\nscript = \"harness/journey/ok.sh\"\n\n[[step]]\nid = 30\nname = \"hosts\"\nmilestone = \"Release\"\nneeds = [1, 2, 29]\nscript = \"harness/journey/30-hosts.sh\"\n";

/// A journey step that records the Mac's record it was given, and passes.
const RECORD_SCRIPT: &str = "#!/bin/sh\nprintf '%s' \"${MAC_RECORD-none}\" > \"$HOME/../record\"\n";

const CLEAN: Recorded = Recorded {
    issue: 5,
    pr: 9,
    proven: 1,
    passing: 1,
    version_ms: 100.0,
    reason: "",
    sizes: None,
};

/// Logs its arguments, and enforces the time limit as a real scope would.
/// A scope kills every process in the job. A process group is the simplest
/// stand-in that covers these fake jobs, though a process that left the group
/// would escape it. `timeout` can't be trusted with the group: on
/// `ubuntu-latest` it leaves the job's descendants running. The job starts its
/// own timer once it has a group, so the group always exists at the limit, and
/// one kill reaches every process at once. Two kills could be split by the
/// `wait` below waking between them. When `limit-waits` is a FIFO, the kill
/// also waits for the job to open it, so a test can know what the job did
/// first, however long it took to start.
const SYSTEMD_RUN: &str = r#"#!/bin/sh
d="$(dirname "$0")"
printf '%s\n' "$*" >> "$d/systemd-calls"
limit=
while [ "$1" != "--" ]; do
    case "$1" in RuntimeMaxSec=*) limit="${1#RuntimeMaxSec=}";; esac
    shift
done
shift
[ -n "$limit" ] || exec "$@"
exec 3<&0
setsid sh -c 'limit="$1"; waits="$2"; shift 2
(sleep "$limit"; if [ -p "$waits" ]; then cat "$waits"; fi; kill -KILL 0) </dev/null >/dev/null 2>&1 &
exec "$@"' sh "$limit" "$d/limit-waits" "$@" <&3 3<&- &
job=$!
exec 3<&-
wait "$job"
status=$?
kill -KILL "-$job" 2>/dev/null
exit "$status"
"#;

/// A `systemd-run` that runs the job in a real scope, with the options it is
/// given, and holds the scope's time limit itself. A real scope counts its
/// limit from its start, can't wait for the job, and can't be given a limit
/// once it runs. So this gives the scope none, and stops it once the limit
/// has passed and the job has opened `limit-waits`, as [`SYSTEMD_RUN`] kills
/// its group. A stop kills every process in the scope, as the limit does.
const REAL_SCOPE: &str = r#"#!/bin/sh
d="$(dirname "$0")"
real="$(PATH="${PATH#*:}" command -v systemd-run)"
unit="xtask-test-$$.scope"
limit=
for a do
    shift
    case "$a" in RuntimeMaxSec=*) limit="${a#RuntimeMaxSec=}"; a=RuntimeMaxSec=infinity;; esac
    set -- "$@" "$a"
done
[ -n "$limit" ] || exec "$real" "$@"
setsid sh -c 'sleep "$1"; cat "$2"; systemctl --user stop "$3"' sh "$limit" "$d/limit-waits" "$unit" </dev/null >/dev/null 2>&1 &
timer=$!
"$real" --unit="$unit" "$@"
status=$?
kill -KILL "$timer" "-$timer" 2>/dev/null
exit "$status"
"#;

struct Repo {
    root: PathBuf,
    bin: PathBuf,
}

impl Repo {
    fn new(name: &str) -> Repo {
        Repo::with(name, "fn main() {}\n", &[])
    }

    /// A workspace whose one commit is too old for any report.
    fn with(name: &str, ap: &str, extra: &[(&str, &str)]) -> Repo {
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("nightly")
            .join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let repo = Repo {
            root: parent.join("repo"),
            bin: parent.join("bin"),
        };
        fs::create_dir_all(&repo.bin).unwrap();
        let gh = repo.bin.join("gh");
        common::write_tool(&gh, &format!("#!/bin/sh\n{GH}"));
        let systemd = repo.bin.join("systemd-run");
        common::write_tool(&systemd, SYSTEMD_RUN);
        common::write_tool(&repo.bin.join("boat"), BOAT);
        repo.set_issues(NO_ISSUES);
        repo.set_report_comments(&[]);
        // The nightly asks for `cargo mutants` before any step, so a test
        // doesn't depend on whether this machine has it.
        repo.set_mutants("echo \"this test runs no mutants\" >&2\nexit 1\n");
        let files = [
            ("SPEC.md", "# A\n\nOne.\n"),
            ("harness/budgets.toml", BUDGETS),
            ("harness/journey.toml", JOURNEY),
            ("harness/journey/ok.sh", "#!/bin/sh\nexit 0\n"),
            ("harness/journey/bad.sh", "#!/bin/sh\nexit 1\n"),
        ];
        common::workspace(&repo.root, ap, files.iter().chain(extra));
        repo.git(&["init", "-q", "-b", "main"]);
        repo.commit("Start", 72);
        repo.sync();
        repo
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env("PATH", common::path(&[&self.bin]))
            .env("CARGO_HOME", common::cargo_home())
            // The nightly reads the paid checks' key from `HOME`, so a test
            // must never see the owner's. The toolchain stays where it is.
            .env("HOME", self.home())
            .env("RUSTUP_HOME", common::rustup_home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("BOAT_NO_UPDATE")
            .env_remove("XTASK_SANDBOX_CALL_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_STATUS_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_READY_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_CREATED_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_PROBE_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_SILENCE_SECONDS")
            .env_remove("XTASK_SANDBOX_FALLBACK_SECONDS")
            .env_remove("XTASK_ACTIVITY_HELD")
            .env_remove("XTASK_FUZZ_SECONDS")
            .env_remove("XTASK_MUTATION_SECONDS")
            .env_remove("XTASK_NIGHTLY_SECONDS")
            .env_remove("XTASK_NIGHTLY_PLACE_SECONDS")
            .env_remove("XTASK_PLACES");
        command
    }

    fn home(&self) -> PathBuf {
        self.root.parent().unwrap().join("home")
    }

    /// Puts a key where the nightly looks for `provider`'s paid-check key.
    fn set_paid_key(&self, provider: &str, key: &str) {
        let path = format!("{PAID_KEYS}/{provider}-api-key");
        common::write(&self.home(), &path, key);
    }

    /// What a step running [`KEY_SCRIPT`] saw of the Anthropic key, the
    /// OpenAI key, and the Google key.
    fn key_seen(&self, step: u32) -> String {
        fs::read_to_string(self.root.join(format!("target/journey/step-{step}/key"))).unwrap()
    }

    /// Posts a Mac's record on `commit`, as a status by `author` that links to
    /// a comment there by `commenter`.
    fn post_mac_record(&self, commit: &str, author: &str, commenter: &str, record: &str) {
        let id = self.git(&["rev-list", "--count", commit]);
        fs::write(
            self.bin.join(format!("mac-status-{commit}")),
            format!(
                "{{\"context\":{{\"creator\":{{\"login\":\"{author}\"}},\"targetUrl\":\"https://github.com/o/r/commit/{commit}#commitcomment-{id}\"}}}}"
            ),
        )
        .unwrap();
        fs::write(
            self.bin.join(format!("commit-comment-{id}")),
            format!("{{\"user\":{{\"login\":\"{commenter}\"}},\"body\":{record:?}}}"),
        )
        .unwrap();
    }

    fn write(&self, path: &str, content: &str) {
        common::write(&self.root, path, content);
    }

    #[track_caller]
    fn git(&self, args: &[&str]) -> String {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        stdout(&output).trim().to_string()
    }

    fn short(&self, name: &str) -> String {
        self.git(&["rev-parse", "--short", name])
    }

    /// Makes `origin/main` the current commit.
    fn sync(&self) {
        self.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    /// Commits everything, dated this many hours ago.
    fn commit(&self, subject: &str, age_hours: u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let date = format!("{} +0000", now - age_hours * 3600);
        self.git(&["add", "-A"]);
        let output = self
            .command("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                subject,
            ])
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
    }

    /// Commits a ledger record, dated this many hours ago.
    fn merge(&self, subject: &str, age_hours: u64, record: &Recorded) {
        let sizes = record.sizes.map_or(String::new(), |[promises, general, unproven]| {
            format!(
                "spec_general = {general}\nspec_promises = {promises}\nspec_unproven = {unproven}\n"
            )
        });
        self.write(
            &format!("harness/ledger/{}.toml", record.issue),
            &format!(
                "issue = {}\npr = {}\ncommit = \"gated\"\ndate = \"2026-01-01\"\nhost = \"h\"\nspec = {{ proven = {}, promises = 7 }}\njourney = {{ passing = {}, steps = 4 }}\nreason = \"{}\"\n\n[budgets]\n{sizes}version_ms = {}\n",
                record.issue,
                record.pr,
                record.proven,
                record.passing,
                record.reason,
                record.version_ms,
            ),
        );
        self.commit(subject, age_hours);
    }

    fn set_issues(&self, json: &str) {
        fs::write(self.bin.join("issues.json"), json).unwrap();
    }

    /// Gives the report issue these comments, oldest first.
    fn set_report_comments(&self, comments: &[(&str, &str)]) {
        let comments: Vec<String> = comments
            .iter()
            .enumerate()
            .map(|(id, (author, body))| {
                format!(
                    "{{\"url\":\"https://github.com/o/r/issues/12#issuecomment-{id}\",\"author\":{{\"login\":\"{author}\"}},\"body\":{body:?}}}"
                )
            })
            .collect();
        fs::write(
            self.bin.join("issue.json"),
            format!(
                "{{\"number\":12,\"state\":\"OPEN\",\"body\":\"b\",\"labels\":[],\"comments\":[{}],\"subIssuesSummary\":{{\"total\":0}}}}",
                comments.join(",")
            ),
        )
        .unwrap();
    }

    /// Makes the report issue's newest comment a report on this commit.
    fn set_last_report(&self, commit: &str) {
        self.set_issues(REPORT_ISSUE);
        self.set_report_comments(&[
            ("o", "# Nightly report for `0000000`\n"),
            (
                "o",
                &format!("# Nightly report for `{commit}`\n\nspec 1 of 7\n"),
            ),
            ("o", "A remark from the owner."),
        ]);
    }

    /// Puts a fake `cargo-mutants` on the path. It answers `--version`, and
    /// otherwise logs its arguments and limits, and then runs `body`, with `$d`
    /// as this directory.
    fn set_mutants(&self, body: &str) {
        let path = self.bin.join("cargo-mutants");
        let script = format!(
            "#!/bin/sh\nif [ \"$2\" = --version ]; then echo cargo-mutants 0.0.0; exit 0; fi\nd=\"$(dirname \"$0\")\"\nprintf '%s\\n' \"$*\" >> \"$d/mutants-calls\"\necho \"$TMPDIR\" > \"$d/mutants-tmp\"\nmkdir -p target/mutants/mutants.out\n{body}"
        );
        common::write_tool(&path, &script);
    }

    /// A fake `cargo-mutants` that reports these survivors.
    fn set_survivors(&self, missed: &str) {
        fs::write(self.bin.join("missed.txt"), missed).unwrap();
        self.set_mutants("cat \"$d/missed.txt\" > target/mutants/mutants.out/missed.txt\nexit 2\n");
    }

    /// Sets the fake `boat`'s file `name`.
    fn set_boat(&self, name: &str, content: &str) {
        fs::write(self.bin.join(name), content).unwrap();
    }

    /// Each call to the fake `boat`, as `BOAT_NO_UPDATE` and the arguments.
    fn boat_calls(&self) -> Vec<String> {
        self.lines("boat-calls")
    }

    /// Whether any call to the fake `boat` ran `command`. The other arguments
    /// can hold the worktree's path, and so any word that a branch's name does.
    fn boat_ran(&self, command: &str) -> bool {
        let calls = self.boat_calls();
        calls
            .iter()
            .any(|call| call.split(' ').nth(1) == Some(command))
    }

    /// The lines of the file `name`, or none when it isn't there.
    fn lines(&self, name: &str) -> Vec<String> {
        match fs::read_to_string(self.bin.join(name)) {
            Ok(text) => text.lines().map(str::to_string).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn read_bin(&self, name: &str) -> String {
        fs::read_to_string(self.bin.join(name))
            .unwrap()
            .trim()
            .to_string()
    }

    /// Commits a change to these crates, recent enough to be mutated.
    fn touch(&self, crates: &[&str]) {
        for name in crates {
            self.write(&format!("crates/{name}/note.txt"), "changed\n");
        }
        self.commit("Touch crates", 1);
        self.sync();
    }

    /// Makes this the one issue with the roadmap's title, open or closed.
    fn set_roadmap_issue(&self, state: &str, body: &str) {
        self.set_roadmap_issues(state, body, None);
    }

    /// The roadmap issue, and the open issue with its details if they have a
    /// body.
    fn set_roadmap_issues(&self, state: &str, body: &str, details: Option<&str>) {
        let mut issues = vec![(158, state, "Roadmap", body)];
        issues.extend(details.map(|body| (159, "OPEN", "Roadmap details", body)));
        self.set_listed(&issues);
    }

    /// Every issue on GitHub, as the roadmap lists them: each one's number,
    /// state, title, and body.
    fn set_listed(&self, issues: &[(u64, &str, &str, &str)]) {
        let write = |name: &str, listed: &dyn Fn(&str) -> bool| {
            let rows: Vec<String> = issues
                .iter()
                .filter(|(_, state, _, _)| listed(state))
                .map(|(number, state, title, body)| format!(
                    "{{\"number\":{number},\"state\":\"{state}\",\"title\":\"{title}\",\"body\":{body:?},\"labels\":[],\"url\":\"https://github.com/o/r/issues/{number}\",\"parent\":null,\"createdAt\":\"2026-01-01T00:00:00Z\",\"subIssuesSummary\":{{\"total\":0,\"completed\":0}}}}"
                ))
                .collect();
            fs::write(self.bin.join(name), format!("[{}]", rows.join(","))).unwrap();
        };
        write("all-issues.json", &|_| true);
        write("open-issues.json", &|state| state == "OPEN");
    }

    fn edits(&self) -> Vec<String> {
        let edits = self.calls().into_iter();
        edits
            .filter(|call| call.starts_with("issue edit"))
            .collect()
    }

    fn calls(&self) -> Vec<String> {
        self.lines("calls")
    }

    /// The report that the night posted. One whose gate fails can comment on
    /// that first.
    #[track_caller]
    fn comment(&self) -> String {
        (1..)
            .map_while(|n| fs::read_to_string(self.bin.join(format!("comment-{n}"))).ok())
            .find(|body| body.starts_with("# Nightly report for "))
            .expect("the night posted no report")
    }

    fn xtask(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .output()
            .unwrap()
    }

    #[track_caller]
    fn report(&self) -> String {
        let output = self.xtask(&["report"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    }
}

#[test]
fn the_report_covers_the_last_day_of_main() {
    let repo = Repo::new("day");
    repo.merge(
        "Too old (#2)",
        25,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    repo.merge("Add a thing (#9)", 23, &CLEAN);
    repo.commit("Push straight to main", 1);
    let unrecorded = repo.short("HEAD");
    repo.set_issues(WAITING);

    assert_eq!(
        repo.report(),
        format!(
            "# Nightly report for `{unrecorded}`\n\nspec 1 of 7, journey 1 of 4, budgets 1 of 1\n\nJourney steps that spend money, and weren't run: 2\n\n## Not in the ledger\n\n- `{unrecorded}` Push straight to main\n\n## Waiting on the owner\n\n- [Promises that end in a colon](https://github.com/o/r/issues/30)\n\n<details>\n<summary>Merged: 1</summary>\n\n- [Add a thing](https://github.com/o/r/pull/9)\n\n</details>\n"
        )
    );
    assert_eq!(
        repo.calls(),
        [
            "issue list --state open --limit 2000 --json number,title,labels,isPinned",
            "repo view --json url",
        ]
    );
}

#[test]
fn a_quiet_day_says_so() {
    let repo = Repo::new("quiet");
    repo.merge("Too old (#9)", 30, &CLEAN);
    let head = repo.short("HEAD");
    assert_eq!(
        repo.report(),
        format!(
            "# Nightly report for `{head}`\n\nspec 1 of 7, journey 1 of 4, budgets 1 of 1\n\nJourney steps that spend money, and weren't run: 2\n"
        )
    );
}

#[test]
fn a_repository_with_no_record_has_no_scores() {
    let repo = Repo::new("no-record");
    let report = repo.report();
    assert!(
        report.contains("`\n\nNo record in the ledger yet, so there are no scores.\n\n"),
        "{report}"
    );
    let output = repo.xtask(&["report", "--json"]);
    assert!(
        stdout(&output).contains("\"scores\":null"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn a_reason_given_is_listed_as_a_regression() {
    let repo = Repo::new("reason");
    repo.merge(
        "Start scoring (#2)",
        30,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    repo.merge(
        "Slower for now (#9)",
        2,
        &Recorded {
            reason: "Worth it",
            ..CLEAN
        },
    );
    let head = repo.short("HEAD");
    let report = repo.report();
    assert!(
        report.contains(&format!(
            "## Regressed\n\n- `{head}` a budget went past its band: Worth it\n\n"
        )),
        "{report}"
    );
}

#[test]
fn a_lower_score_than_the_record_before_is_a_regression() {
    let repo = Repo::new("fell");
    let before = Recorded {
        issue: 1,
        pr: 2,
        proven: 3,
        passing: 2,
        ..CLEAN
    };
    repo.merge("Better (#2)", 30, &before);
    repo.merge(
        "Worse (#9)",
        2,
        &Recorded {
            version_ms: 200.0,
            ..CLEAN
        },
    );
    let head = repo.short("HEAD");
    let report = repo.report();
    assert!(
        report.contains(&format!(
            "## Regressed\n\n- `{head}` spec fell from 3 to 1\n- `{head}` journey fell from 2 to 1\n- `{head}` budgets fell from 1 to 0\n\n"
        )),
        "{report}"
    );
}

#[test]
fn a_level_day_has_no_regression() {
    let repo = Repo::new("level");
    repo.merge(
        "First (#2)",
        30,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    repo.merge("Same (#9)", 2, &CLEAN);
    let report = repo.report();
    assert!(!report.contains("## Regressed"), "{report}");
}

/// `harness/budgets.toml` with a target for `spec_general`.
fn general_target(target: &str) -> String {
    format!(
        "{BUDGETS}\n[[budget]]\nkey = \"spec_general\"\nname = \"General\"\ntarget = {target}\n"
    )
}

/// A record with spec sizes, which has its own issue and PR.
fn sized(issue: usize, sizes: [usize; 3]) -> Recorded<'static> {
    Recorded {
        issue,
        pr: issue + 100,
        sizes: Some(sizes),
        ..CLEAN
    }
}

/// Checks the `size` that `report --json` gives.
#[track_caller]
fn assert_json_size(repo: &Repo, size: &str) {
    let output = repo.xtask(&["report", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let json = stdout(&output);
    assert!(
        json.contains(&format!(",\"size\":{size},\"left_out\":")),
        "{json}"
    );
}

/// The sizes come from the newest record that has them, and each change is
/// since the newest record from before the last 7 days. The room under the
/// target lasts as long as the week's growth of the general contract says. The
/// JSON gives the same sizes and target.
#[test]
fn the_report_gives_the_spec_size_and_its_room() {
    let repo = Repo::new("spec-size");
    repo.write("harness/budgets.toml", &general_target("2000.0"));
    repo.merge("Long before (#101)", 300, &sized(1, [1000, 900, 300]));
    repo.merge("Before the week (#102)", 200, &sized(2, [1764, 1544, 416]));
    repo.merge("In the week (#103)", 150, &sized(3, [1800, 1600, 400]));
    repo.merge("Newest sized (#104)", 2, &sized(4, [1912, 1640, 398]));
    repo.merge("No sizes (#9)", 1, &CLEAN);
    let report = repo.report();
    assert!(
        report.contains(
            "budgets 1 of 2\nspec 1,912 promises (+148), 1,640 general (+96), 398 unproven (-18)\ngeneral has 360 under its target of 2,000, about 26 days at this pace\n\nJourney steps"
        ),
        "{report}"
    );
    assert_json_size(
        &repo,
        r#"{"spec_promises":{"now":1912,"change":148},"spec_general":{"now":1640,"change":96,"target":2000},"spec_unproven":{"now":398,"change":-18}}"#,
    );
}

/// With no record from before the week, each change is since the oldest in
/// it. With no target there is no line for one, and the JSON's is null. A
/// general contract that didn't grow gives its room and no days.
#[test]
fn the_room_needs_a_target_and_its_days_need_growth() {
    let repo = Repo::new("spec-flat");
    repo.merge(
        "First of the week (#101)",
        150,
        &sized(1, [1764, 1544, 416]),
    );
    repo.merge("Newest (#102)", 2, &sized(2, [1800, 1544, 420]));
    let report = repo.report();
    assert!(
        report.contains(
            "budgets 1 of 1\nspec 1,800 promises (+36), 1,544 general (+0), 420 unproven (+4)\n\nJourney steps"
        ),
        "{report}"
    );
    assert_json_size(
        &repo,
        r#"{"spec_promises":{"now":1800,"change":36},"spec_general":{"now":1544,"change":0,"target":null},"spec_unproven":{"now":420,"change":4}}"#,
    );
    repo.write("harness/budgets.toml", &general_target("2000.0"));
    repo.commit("Give general a target", 1);
    let report = repo.report();
    assert!(
        report.contains("420 unproven (+4)\ngeneral has 456 under its target of 2,000\n\nJourney"),
        "{report}"
    );
}

/// A newest record older than the week changed nothing in it. A general
/// contract past its target says how far, and one at it says so.
#[test]
fn a_spec_size_older_than_the_week_changed_nothing() {
    let repo = Repo::new("spec-old");
    repo.write("harness/budgets.toml", &general_target("5.0"));
    repo.merge("Old (#101)", 200, &sized(1, [10, 8, 2]));
    repo.merge("No sizes (#9)", 1, &CLEAN);
    let report = repo.report();
    assert!(
        report.contains(
            "spec 10 promises (+0), 8 general (+0), 2 unproven (+0)\ngeneral is 3 over its target of 5\n\nJourney"
        ),
        "{report}"
    );
    repo.write("harness/budgets.toml", &general_target("8.0"));
    repo.commit("Raise the target", 1);
    let report = repo.report();
    assert!(
        report.contains("(+0)\ngeneral is at its target of 8\n\nJourney"),
        "{report}"
    );
}

/// Room that the week's pace uses up in under a day still counts as one.
#[test]
fn room_for_less_than_a_day_is_about_one_day() {
    let repo = Repo::new("spec-tight");
    repo.write("harness/budgets.toml", &general_target("1001.0"));
    repo.merge("First of the week (#101)", 150, &sized(1, [100, 100, 0]));
    repo.merge("Newest (#102)", 2, &sized(2, [1000, 1000, 0]));
    let report = repo.report();
    assert!(
        report.contains("general has 1 under its target of 1,001, about 1 day at this pace\n"),
        "{report}"
    );
}

#[test]
fn the_first_commit_can_carry_a_record() {
    let repo = Repo::new("first");
    repo.merge("Second (#9)", 2, &CLEAN);
    repo.git(&["checkout", "-q", "--orphan", "alone"]);
    repo.commit("Everything at once (#9)", 2);
    let report = repo.report();
    assert!(
        report.contains("[Everything at once](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("## Regressed"), "{report}");
}

#[test]
fn the_report_as_json() {
    let repo = Repo::new("json");
    repo.merge(
        "First (#2)",
        30,
        &Recorded {
            issue: 1,
            pr: 2,
            proven: 2,
            ..CLEAN
        },
    );
    repo.merge("The \"new\" one (#9)", 2, &CLEAN);
    let merged = repo.short("HEAD");
    repo.commit("By hand", 1);
    let head = repo.short("HEAD");
    repo.set_issues(WAITING);
    let output = repo.xtask(&["report", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "{{\"commit\":\"{head}\",\"scores\":{{\"spec\":{{\"proven\":1,\"promises\":7}},\"journey\":{{\"passing\":1,\"steps\":4}},\"budgets\":{{\"met\":1,\"targets\":1}}}},\"size\":null,\"left_out\":2,\"merged\":[{{\"commit\":\"{merged}\",\"subject\":\"The \\\"new\\\" one (#9)\",\"issue\":5,\"pr\":9}}],\"regressed\":[{{\"commit\":\"{merged}\",\"issue\":5,\"pr\":9,\"what\":\"spec fell from 2 to 1\"}}],\"unrecorded\":[{{\"commit\":\"{head}\",\"subject\":\"By hand\"}}],\"waiting\":[{{\"issue\":30,\"title\":\"Promises that end in a colon\"}}],\"spec_changes\":[],\"rule_changes\":[]}}\n"
        )
    );
}

#[test]
fn the_report_lists_an_issue_waiting_for_a_landing_or_an_answer() {
    let repo = Repo::new("waiting-for-either");
    repo.set_issues(WAITING_FOR_EITHER);
    let output = repo.xtask(&["report"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let report = stdout(&output);
    assert!(
        report.contains("[Ready](https://github.com/o/r/issues/30)"),
        "{report}"
    );
    assert!(
        report.contains("[Stuck](https://github.com/o/r/issues/32)"),
        "{report}"
    );
}

#[test]
fn the_report_takes_only_json() {
    let repo = Repo::new("usage");
    let output = repo.xtask(&["report", "--html"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("`report` takes only `--json`"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_report_that_cant_reach_github_is_an_error() {
    let repo = Repo::new("offline");
    fs::remove_file(repo.bin.join("issues.json")).unwrap();
    let output = repo.xtask(&["report"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert_eq!(stdout(&output), "");
}

#[test]
fn nightly_refuses_anything_but_main() {
    let repo = Repo::new("off-main");
    repo.commit("Ahead of main", 1);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("origin/main"),
        "{}",
        stderr(&output)
    );
    assert_eq!(repo.calls(), Vec::<String>::new());
}

#[test]
fn nightly_refuses_a_changed_tree() {
    let repo = Repo::new("dirty");
    repo.write("note.txt", "a change\n");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("note.txt"), "{}", stderr(&output));
    assert_eq!(repo.calls(), Vec::<String>::new());
}

#[test]
fn nightly_takes_no_arguments() {
    let repo = Repo::new("args");
    let output = repo.xtask(&["nightly", "--t3"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(repo.calls(), Vec::<String>::new());
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_files_and_pins_the_report_issue_the_first_time() {
    let repo = Repo::new("first-night");
    let head = repo.git(&["rev-parse", "HEAD"]);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let calls = repo.calls();
    let reads = ["--json", "modelcontextprotocol", " query=query("];
    let posted: Vec<&str> = calls
        .iter()
        .map(String::as_str)
        .filter(|call| !reads.iter().any(|read| call.contains(read)))
        .collect();
    assert_eq!(posted.len(), 4, "{calls:?}");
    assert!(
        posted[0].starts_with("issue create --title Nightly report "),
        "{calls:?}"
    );
    assert_eq!(posted[1], "issue pin 77");
    assert_eq!(posted[2], "issue comment 77 --body-file -");
    assert_eq!(
        posted[3],
        format!(
            "api -X POST repos/{{owner}}/{{repo}}/statuses/{head} -f state=success -f context=xtask/nightly"
        )
    );
    let comment = repo.comment();
    assert!(comment.starts_with("# Nightly report for `"), "{comment}");
    assert!(
        comment.contains("`\n\n**All checks passed.** "),
        "{comment}"
    );
    assert!(comment.ends_with(CHECKS_PASSED), "{comment}");
    assert!(
        stdout(&output).ends_with("nightly: pass\n"),
        "{}",
        stdout(&output)
    );
    // The fake GitHub has no MCP project, which the night says and allows.
    assert!(
        stderr(&output).contains("nightly: couldn't reach the MCP project's repository, so its versions weren't checked: "),
        "{}",
        stderr(&output)
    );
    // Without the script that sets one up, no sandbox is built.
    assert_eq!(repo.boat_calls(), Vec::<String>::new());
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_reuses_the_pinned_report_issue() {
    let repo = Repo::new("pinned");
    repo.set_issues(
        "[{\"number\":12,\"title\":\"Nightly report\",\"labels\":[],\"isPinned\":true}]",
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let calls = repo.calls();
    assert!(
        calls.contains(&"issue comment 12 --body-file -".to_string()),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("issue create")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("issue pin")),
        "{calls:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_pins_a_report_issue_that_lost_its_pin() {
    let repo = Repo::new("unpinned");
    repo.set_issues(
        "[{\"number\":12,\"title\":\"Nightly report\",\"labels\":[],\"isPinned\":false}]",
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let calls = repo.calls();
    assert!(calls.contains(&"issue pin 12".to_string()), "{calls:?}");
    assert!(
        calls.contains(&"issue comment 12 --body-file -".to_string()),
        "{calls:?}"
    );
}

/// Each issue's body is what `cargo xtask roadmap` prints, from the same run
/// of the journey that the night's check used.
#[cfg(target_os = "linux")]
#[test]
fn nightly_writes_the_roadmap_and_its_details_to_their_issues() {
    let repo = Repo::new("roadmap-written");
    repo.set_roadmap_issues("OPEN", "typed by hand", Some("written last night"));
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // The roadmap links to its details, so they are written first.
    assert_eq!(
        repo.edits(),
        [
            "issue edit 159 --body-file -",
            "issue edit 158 --body-file -"
        ]
    );
    let calls = repo.calls();
    assert!(
        !calls.iter().any(|call| call.contains("--title Roadmap")),
        "{calls:?}"
    );

    let written = fs::read_to_string(repo.bin.join("edited-158")).unwrap();
    assert!(
        written.starts_with("This page shows what works in Agent+ today"),
        "{written}"
    );
    assert!(written.contains("Milestones done: 0 of 1.\n"), "{written}");
    assert!(
        written.contains("| 1 | m | s | In progress |\n"),
        "{written}"
    );
    assert!(written.ends_with("see #159.\n"), "{written}");
    assert!(!written.contains("Step"), "{written}");
    assert_eq!(stdout(&repo.xtask(&["roadmap"])), written);

    let details = fs::read_to_string(repo.bin.join("edited-159")).unwrap();
    assert!(
        details
            .starts_with("The nightly job writes this issue from `cargo xtask roadmap --details`"),
        "{details}"
    );
    assert!(details.contains("\njourney 1 of 4\n"), "{details}");
    assert!(
        details.contains(
            "- [x] Step 1: first\n- [ ] Step 2: model (skipped)\n- [ ] Step 3: after the model (skipped)\n- [ ] Step 4: last (fails)\n"
        ),
        "{details}"
    );
    assert_eq!(stdout(&repo.xtask(&["roadmap", "--details"])), details);
}

/// The night finds a milestone's closed parent without listing closed issues.
#[cfg(target_os = "linux")]
#[test]
fn nightly_writes_the_roadmap_past_2000_issues() {
    let repo = Repo::new("roadmap-thousands");
    let mut issues = vec![
        (158, "OPEN", "Roadmap", "typed by hand"),
        (159, "OPEN", "Roadmap details", "written last night"),
        (160, "CLOSED", "Deliver m", "Milestone: m."),
    ];
    issues.extend((200..2_300).map(|number| (number, "CLOSED", "t", "")));
    repo.set_listed(&issues);
    let found = "{\"total_count\":1,\"incomplete_results\":false,\"items\":[{\"number\":160,\"state\":\"closed\",\"body\":\"Milestone: m.\",\"sub_issues_summary\":{\"total\":3,\"completed\":2}}]}";
    fs::write(repo.bin.join("search.json"), found).unwrap();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        repo.edits(),
        [
            "issue edit 159 --body-file -",
            "issue edit 158 --body-file -"
        ]
    );
    let details = fs::read_to_string(repo.bin.join("edited-159")).unwrap();
    assert!(
        details.contains("Parent: #160, closed, with 2 of 3 sub-issues closed.\n"),
        "{details}"
    );
}

/// The first night after the roadmap issue is opened, its details have no
/// issue yet.
#[cfg(target_os = "linux")]
#[test]
fn nightly_files_the_details_issue_when_there_is_none() {
    let repo = Repo::new("roadmap-details-filed");
    repo.set_roadmap_issue("OPEN", "typed by hand");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let calls = repo.calls();
    let filed: Vec<&String> = calls
        .iter()
        .filter(|call| call.starts_with("issue create --title Roadmap details --body "))
        .collect();
    assert_eq!(filed.len(), 1, "{calls:?}");
    assert!(
        filed[0].contains("cargo xtask roadmap --details"),
        "{calls:?}"
    );
    // The fake `gh` numbers every new issue 77.
    assert_eq!(repo.edits(), ["issue edit 158 --body-file -"]);
    let written = fs::read_to_string(repo.bin.join("edited-158")).unwrap();
    assert!(written.ends_with("see #77.\n"), "{written}");
}

/// Writing the same roadmap again would only add an edit to the issue.
#[cfg(target_os = "linux")]
#[test]
fn nightly_leaves_an_unchanged_roadmap_alone() {
    let repo = Repo::new("roadmap-unchanged");
    repo.set_roadmap_issues("OPEN", "", Some(""));
    let printed = stdout(&repo.xtask(&["roadmap"]));
    assert!(printed.ends_with("see #159.\n"), "{printed}");
    let details = stdout(&repo.xtask(&["roadmap", "--details"]));
    assert!(details.contains("journey 1 of 4"), "{details}");
    // GitHub's website saves line ends as `\r\n`, and may drop the last one.
    repo.set_roadmap_issues(
        "OPEN",
        printed.replace('\n', "\r\n").trim_end(),
        Some(details.replace('\n', "\r\n").trim_end()),
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(repo.edits(), Vec::<String>::new());
    let calls = repo.calls();
    assert!(
        !calls.iter().any(|call| call.contains("--title Roadmap")),
        "{calls:?}"
    );
}

/// Closing the roadmap issue is how the owner turns the roadmap off.
#[cfg(target_os = "linux")]
#[test]
fn nightly_writes_no_roadmap_without_an_open_issue_for_it() {
    let repo = Repo::new("roadmap-closed");
    repo.set_roadmap_issue("CLOSED", "typed by hand");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let calls = repo.calls();
    assert_eq!(repo.edits(), Vec::<String>::new());
    assert!(
        !calls.iter().any(|call| call.contains("--title Roadmap")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("pr list")),
        "{calls:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_roadmap_that_cant_be_written_is_an_error() {
    let repo = Repo::new("roadmap-refused");
    repo.set_roadmap_issue("OPEN", "typed by hand");
    fs::write(repo.bin.join("no-edits"), "").unwrap();
    let head = repo.git(&["rev-parse", "HEAD"]);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("edits are off"),
        "{}",
        stderr(&output)
    );
    // The night's result is still on the commit, and the report still went out.
    let status = format!("statuses/{head} -f state=success -f context=xtask/nightly");
    let calls = repo.calls();
    assert!(
        calls.iter().any(|call| call.ends_with(&status)),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("issue comment 77")),
        "{calls:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_failing_gate_still_posts_the_report() {
    let repo = Repo::with("gate-fails", BROKEN, &[]);
    let head = repo.git(&["rev-parse", "HEAD"]);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "bench"), "pass", "{comment}");
    assert_eq!(check_state(&comment, "gate"), "fail", "{comment}");
    assert!(comment.contains("`\n\n**Failed: gate.** "), "{comment}");
    let status = format!("statuses/{head} -f state=failure -f context=xtask/nightly");
    assert!(
        repo.calls().iter().any(|call| call.ends_with(&status)),
        "{:?}",
        repo.calls()
    );
    assert!(
        stdout(&output).ends_with("nightly: fail\n"),
        "{}",
        stdout(&output)
    );
}

/// The gate of the bisect's first step hangs, and so does the fuzzer, so only
/// the night's limit ends this night in time. The bisect goes first and stops
/// there, and what comes after it still runs: the issue hears how far the
/// bisect got, the report goes out, and the roadmap is written.
#[cfg(target_os = "linux")]
#[test]
fn a_night_whose_gate_fails_ends_its_response_and_its_roadmap_within_its_limit() {
    let seconds = common::LIMIT.as_secs();
    let repo = with_fuzz(
        "gate-fails-late",
        &format!(
            "fn main() {{\n    std::thread::sleep(std::time::Duration::from_secs({seconds}));\n}}\n"
        ),
    );
    repo.set_issues(REPORT_ISSUE);
    repo.set_roadmap_issues("OPEN", "typed by hand", Some("written last night"));
    repo.set_mutants("exit 0\n");
    let passing = format!("{}\n", repo.git(&["rev-parse", "HEAD"]));
    fs::write(repo.bin.join("passing"), passing).unwrap();
    repo.write(
        "crates/ap/src/main.rs",
        &format!(
            "fn main() {{}}\n\n#[test]\nfn hangs() {{\n    std::thread::sleep(std::time::Duration::from_secs({seconds}));\n    std::fs::write({:?}, \"\").unwrap();\n}}\n",
            repo.bin.join("ran-on")
        ),
    );
    repo.commit("Hang", 2);
    let hangs = repo.git(&["rev-parse", "HEAD"]);
    repo.write("crates/ap/src/main.rs", BROKEN);
    repo.commit("Break the gate", 1);
    repo.sync();
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_NIGHTLY_SECONDS", "630")
        .output()
        .unwrap();
    assert_stopped(&repo.bin);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).ends_with("nightly: fail\n"),
        "{}",
        stdout(&output)
    );

    // The fake GitHub gives each new issue the number 77.
    assert_eq!(repo.read_bin("created-title"), "`main` fails the gate");
    let mut comments = repo.calls();
    comments.retain(|call| call.starts_with("issue comment"));
    assert_eq!(
        comments,
        [
            "issue comment 77 --body-file -",
            "issue comment 12 --body-file -"
        ]
    );
    let response = repo.read_bin("comment-1");
    assert!(
        response.starts_with("<!-- nightly response -->\nThe bisect ran out of time"),
        "{response}"
    );
    assert!(
        response.contains(&format!("from `{hangs}` to `")),
        "{response}"
    );
    let report = repo.comment();
    assert_eq!(check_state(&report, "gate"), "fail", "{report}");
    assert_eq!(check_state(&report, "fuzz"), "skip", "{report}");
    assert_eq!(check_state(&report, "mutation"), "skip", "{report}");
    assert_eq!(
        repo.edits(),
        [
            "issue edit 159 --body-file -",
            "issue edit 158 --body-file -"
        ]
    );
}

/// Once an issue says how a response ended, the nights after it fuzz and
/// mutate again, because they respond to nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_night_whose_failing_gate_has_its_response_still_fuzzes_and_mutates() {
    let repo = with_fuzz("gate-fails-again", "fn main() {}\n");
    repo.set_mutants("exit 0\n");
    repo.write("crates/ap/src/main.rs", BROKEN);
    repo.commit("Break the gate", 1);
    repo.sync();
    repo.set_issues(
        "[{\"number\":50,\"title\":\"`main` fails the gate\",\"labels\":[],\"isPinned\":false}]",
    );
    repo.set_report_comments(&[("o", "<!-- nightly response -->\nBisected.")]);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "gate"), "fail", "{comment}");
    assert_eq!(check_state(&comment, "fuzz"), "pass", "{comment}");
    assert_eq!(check_state(&comment, "mutation"), "pass", "{comment}");
}

#[test]
fn a_step_that_cant_run_counts_as_failed() {
    let repo = Repo::with("cant-run", "fn main() { not rust }\n", &[]);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "bench"), "fail", "{comment}");
    assert_eq!(check_state(&comment, "gate"), "fail", "{comment}");
    assert_eq!(check_state(&comment, "journey"), "fail", "{comment}");
    assert!(
        comment.contains("**Failed: bench, gate, journey."),
        "{comment}"
    );
}

#[test]
fn a_journey_below_the_ledger_fails() {
    let repo = Repo::new("journey-fell");
    repo.merge(
        "Claims two (#9)",
        30,
        &Recorded {
            proven: 0,
            passing: 2,
            ..CLEAN
        },
    );
    repo.sync();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "gate"),
        "pass",
        "{}",
        repo.comment()
    );
    assert_eq!(
        check_state(&repo.comment(), "journey"),
        "fail",
        "{}",
        repo.comment()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_journey_level_with_the_ledger_passes() {
    let repo = Repo::new("journey-level");
    repo.merge("Claims one (#9)", 30, &Recorded { proven: 0, ..CLEAN });
    repo.sync();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "journey"),
        "pass",
        "{}",
        repo.comment()
    );
}

/// The fixture's step 2 spends. With the key, it runs and counts like any
/// other step, and so does step 3, which needs it. The key is a word that no
/// path in the output holds, so finding it there means it leaked.
#[cfg(target_os = "linux")]
#[test]
fn nightly_runs_the_spend_steps_with_the_paid_checks_key() {
    let repo = Repo::with(
        "paid-key",
        "fn main() {}\n",
        &[("harness/journey/ok.sh", KEY_SCRIPT)],
    );
    repo.set_paid_key("anthropic", "sk-key-0xf7a1\n");
    repo.set_roadmap_issues("OPEN", "typed by hand", Some("typed by hand"));
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("journey 3 of 4\n"),
        "{}",
        stdout(&output)
    );
    assert!(
        !stdout(&output).contains("sk-key-0xf7a1"),
        "{}",
        stdout(&output)
    );
    assert!(
        !stderr(&output).contains("sk-key-0xf7a1"),
        "{}",
        stderr(&output)
    );
    // Only a step that spends gets the key.
    assert_eq!(repo.key_seen(1), "none none none");
    assert_eq!(repo.key_seen(2), "sk-key-0xf7a1 none none");
    assert_eq!(repo.key_seen(3), "none none none");
    let comment = repo.comment();
    assert!(
        comment.contains("Journey steps that spend money, and weren't run: 0\n"),
        "{comment}"
    );
    let details = fs::read_to_string(repo.bin.join("edited-159")).unwrap();
    assert!(
        details
            .contains("- [x] Step 1: first\n- [x] Step 2: model\n- [x] Step 3: after the model\n"),
        "{details}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_without_the_paid_checks_key_runs_no_spend_step() {
    let repo = Repo::with(
        "no-paid-key",
        "fn main() {}\n",
        &[("harness/journey/ok.sh", KEY_SCRIPT)],
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("journey 1 of 4\n"),
        "{}",
        stdout(&output)
    );
    assert!(!repo.root.join("target/journey/step-2/key").exists());
    assert!(
        repo.comment()
            .contains("Journey steps that spend money, and weren't run: 2\n"),
        "{}",
        repo.comment()
    );
}

/// Each spend step gets its own provider's key, and no other.
#[cfg(target_os = "linux")]
#[test]
fn nightly_gives_each_spend_step_only_its_own_key() {
    let repo = Repo::with(
        "three-keys",
        "fn main() {}\n",
        &[
            ("harness/journey.toml", THREE_KEYS),
            ("harness/journey/ok.sh", KEY_SCRIPT),
        ],
    );
    repo.set_paid_key("anthropic", "sk-ant-0xf7a1\n");
    repo.set_paid_key("openai", "sk-proj-0x3c9e\n");
    repo.set_paid_key("google", "AIza-0x5be2\n");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("journey 4 of 4\n"),
        "{}",
        stdout(&output)
    );
    for key in ["sk-ant-0xf7a1", "sk-proj-0x3c9e", "AIza-0x5be2"] {
        assert!(!stdout(&output).contains(key), "{}", stdout(&output));
        assert!(!stderr(&output).contains(key), "{}", stderr(&output));
    }
    assert_eq!(repo.key_seen(1), "none none none");
    assert_eq!(repo.key_seen(2), "sk-ant-0xf7a1 none none");
    assert_eq!(repo.key_seen(3), "none sk-proj-0x3c9e none");
    assert_eq!(repo.key_seen(4), "none none AIza-0x5be2");
}

/// A spend step whose provider has no key, or an empty one, is skipped, even
/// when the other providers have one.
#[cfg(target_os = "linux")]
#[test]
fn nightly_skips_a_spend_step_without_its_own_key() {
    for (provider, step, key) in [
        ("openai", 3, None),
        ("openai", 3, Some(" \n")),
        ("google", 4, None),
    ] {
        skips_without_its_own_key(provider, step, key);
    }
}

/// Runs the nightly with every key but `missing`'s, which is `key` if given.
fn skips_without_its_own_key(missing: &str, step: u32, key: Option<&str>) {
    let repo = Repo::with(
        &format!("no-{missing}-key-{}", key.is_some()),
        "fn main() {}\n",
        &[
            ("harness/journey.toml", THREE_KEYS),
            ("harness/journey/ok.sh", KEY_SCRIPT),
        ],
    );
    for provider in ["anthropic", "openai", "google"] {
        if provider != missing {
            repo.set_paid_key(provider, &format!("key-{provider}"));
        }
    }
    if let Some(key) = key {
        repo.set_paid_key(missing, key);
    }
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("journey 3 of 4\n"),
        "{}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains(&format!("skip step {step}\n")),
        "{}",
        stderr(&output)
    );
    let seen = repo.root.join(format!("target/journey/step-{step}/key"));
    assert!(!seen.exists(), "{}", seen.display());
    assert!(
        repo.comment()
            .contains("Journey steps that spend money, and weren't run: 1\n"),
        "{}",
        repo.comment()
    );
}

/// A Mac's record of `commit` that ended `hours` ago, in which steps 1 and 2
/// passed.
fn mac_record(commit: &str, hours: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    format!(
        "commit = \"{commit}\"\nended = {}\ntests = \"pass\"\n\n[steps]\n1 = \"pass\"\n2 = \"pass\"\n\n[budgets]\nversion_ms = 12.5\n",
        now.as_secs() - hours * 3600
    )
}

/// One repository serves each case, so only the first builds `ap`.
#[cfg(target_os = "linux")]
#[test]
fn step_30_passes_or_fails_by_the_newest_record_of_a_mac_on_main() {
    let script = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/journey/30-hosts.sh"),
    )
    .unwrap();
    let repo = Repo::with(
        "mac-record",
        "fn main() {}\n",
        &[
            ("harness/journey.toml", HOSTS),
            ("harness/journey/ok.sh", RECORD_SCRIPT),
            ("harness/journey/30-hosts.sh", &script),
        ],
    );
    let tested = repo.git(&["rev-parse", "HEAD"]);
    repo.commit("Off main", 2);
    let off_main = repo.git(&["rev-parse", "HEAD"]);
    repo.git(&["reset", "-q", "--hard", &tested]);
    repo.commit("Newest", 1);
    repo.sync();
    let newest = repo.git(&["rev-parse", "HEAD"]);
    // Runs the night, and checks step 30's state and what it says.
    let judged = |case: &str, state: &str, said: &[&str]| {
        let output = repo.xtask(&["nightly"]);
        let log = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{case}: {log}");
        assert!(log.contains(&format!("{state} step 30\n")), "{case}: {log}");
        for words in said {
            assert!(log.contains(words), "{case}: no `{words}` in: {log}");
        }
        assert!(repo.comment().starts_with("# Nightly report"), "{case}");
        log
    };
    let good = mac_record(&tested, 35);

    let none = "found no record of a Mac's run on main\n";
    judged("none", "fail", &[none]);
    repo.post_mac_record(&off_main, "o", "o", &mac_record(&off_main, 1));
    judged("off main", "fail", &[none]);

    // The newest commit has no record of its own.
    repo.post_mac_record(&tested, "o", "o", &good);
    judged("good", "pass", &[]);
    for step in [1, 2, 29] {
        let path = format!("target/journey/step-{step}/record");
        assert_eq!(fs::read_to_string(repo.root.join(path)).unwrap(), "none");
    }

    // One that someone else posted, in either half, hides no record of the
    // owner's.
    let bad = mac_record(&newest, 1).replace("2 = \"pass\"", "2 = \"fail\"");
    repo.post_mac_record(&newest, "mallory", "o", &bad);
    judged("someone else's status", "pass", &[]);
    repo.post_mac_record(&newest, "o", "mallory", &bad);
    judged("someone else's comment", "pass", &[]);
    repo.post_mac_record(&newest, "o", "o", &bad);
    judged(
        "a failed step",
        "fail",
        &["step 2 didn't pass on the Mac: fail"],
    );
    repo.post_mac_record(&newest, "o", "o", &good);
    let of_another = judged(
        "another commit's record",
        "fail",
        &["couldn't read the Mac's record"],
    );
    assert!(!of_another.contains(none), "{of_another}");

    fs::write(repo.bin.join("no-history"), "").unwrap();
    let unread = judged(
        "no answer",
        "fail",
        &["couldn't read the Mac's record", "HTTP 502"],
    );
    assert!(!unread.contains(none), "{unread}");
}

/// The ledger counts no step that spends, so a passing one can't hide a step
/// that fell.
#[cfg(target_os = "linux")]
#[test]
fn a_passing_spend_step_does_not_hide_a_fall() {
    let repo = Repo::new("paid-hides-fall");
    repo.set_paid_key("anthropic", "sk-key-0xf7a1");
    repo.merge(
        "Claims two (#9)",
        30,
        &Recorded {
            proven: 0,
            passing: 2,
            ..CLEAN
        },
    );
    repo.sync();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("journey 3 of 4\n"),
        "{}",
        stdout(&output)
    );
    assert_eq!(
        check_state(&repo.comment(), "journey"),
        "fail",
        "{}",
        repo.comment()
    );
}

#[test]
fn a_t2_package_runs_and_can_fail() {
    let manifest = common::manifest("t2");
    let repo = Repo::with(
        "t2",
        "fn main() {}\n",
        &[
            ("crates/t2/Cargo.toml", &manifest),
            (
                "crates/t2/src/lib.rs",
                "#[test]\nfn adapter() {\n    panic!();\n}\n",
            ),
        ],
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "t2"),
        "fail",
        "{}",
        repo.comment()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_passing_t2_package_is_reported() {
    let manifest = common::manifest("t2");
    let repo = Repo::with(
        "t2-passes",
        "fn main() {}\n",
        &[
            ("crates/t2/Cargo.toml", &manifest),
            ("crates/t2/src/lib.rs", "#[test]\nfn adapter() {}\n"),
        ],
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "t2"),
        "pass",
        "{}",
        repo.comment()
    );
}

/// A spec finding stops the gate before the tests, so no `t2` ran, and no
/// score earned can go on the roadmap.
#[test]
fn a_gate_stopped_before_the_tests_fails_t2_and_writes_no_roadmap() {
    let manifest = common::manifest("t2");
    let repo = Repo::with(
        "t2-stopped",
        "fn main() {}\n",
        &[
            ("crates/t2/Cargo.toml", &manifest),
            (
                "crates/t2/src/lib.rs",
                "// spec(A): Gone.\n#[test]\nfn adapter() {}\n",
            ),
        ],
    );
    repo.set_roadmap_issues("OPEN", "typed by hand", Some("written last night"));
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "gate"), "fail", "{comment}");
    assert_eq!(check_state(&comment, "t2"), "fail", "{comment}");
    assert_eq!(repo.edits(), Vec::<String>::new());
}

/// The gate's run of `t2` is the nightly job's T2 check, so `t2` runs once.
#[cfg(target_os = "linux")]
#[test]
fn t2_runs_once() {
    let manifest = common::manifest("t2");
    let counts = include_str!("fixtures/nightly/t2_counts.rs");
    let repo = Repo::with(
        "t2-once",
        "fn main() {}\n",
        &[
            ("crates/t2/Cargo.toml", &manifest),
            ("crates/t2/src/lib.rs", counts),
        ],
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "t2"),
        "pass",
        "{}",
        repo.comment()
    );
    let runs = fs::read_to_string(repo.root.join("target/t2-runs")).unwrap();
    assert_eq!(runs, "ran\n");
}

#[test]
fn a_t1_package_s_ignored_tests_run_and_can_fail() {
    let manifest = common::manifest("t1");
    let repo = Repo::with(
        "t1-release",
        "fn main() {}\n",
        &[
            ("crates/t1/Cargo.toml", &manifest),
            (
                "crates/t1/src/lib.rs",
                "#[test]\n#[ignore = \"downloads\"]\nfn download() {\n    panic!();\n}\n",
            ),
        ],
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "release"),
        "fail",
        "{}",
        repo.comment()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_passing_t1_release_test_is_reported() {
    let manifest = common::manifest("t1");
    let repo = Repo::with(
        "t1-release-passes",
        "fn main() {}\n",
        &[
            ("crates/t1/Cargo.toml", &manifest),
            (
                "crates/t1/src/lib.rs",
                "#[test]\n#[ignore = \"downloads\"]\nfn download() {}\n",
            ),
        ],
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "release"),
        "pass",
        "{}",
        repo.comment()
    );
}

/// The pins a proof tests, as the real file has them.
const PINS: &str = "HARNESS claude 2.1.323 604d29a6869409106b6a1110bdadcc8b72e8654a5a865d23258f938a696e348e\n\
HARNESS codex 0.171.0 0fd9ae1125788932131a29e296c4fef9995fc4f0c2a2ef6161221786e45ffa8c 8db4b4899dd36d24defa4a0c4f431e9db527fb689e017c88be9f54ea2949e674 6f122933bd4cb7113d11aec2db1b8ba2977ff11b961b26fec65950057aafe28c\n\
HARNESS antigravity 1.5.30 716f4af3c71492cb6b42a71bce39cce7f861c301f6919ba5348c295adb036060\n\
HARNESS opencode 2.5.1 44fb9fb3de611c98ea42a1f5b5fc016952044f69afafd392b86f867b64291def\n";

/// A stand-in for journey step 8, which the nightly runs with `channel`. It
/// locks Claude Code ahead of the pin and Codex at it, and records how it
/// was started, in a home and a cache of its own, with only `ap` added to
/// `PATH`.
const CHANNELS: &str = r#"#!/bin/sh
printf '%s|%s|%s|%s|%s\n' "$*" "$HOME" "$XDG_CACHE_HOME" "$PATH" "${CODEX_API_KEY-none}" > "$HOME/../started"
[ "$1" = channel ] || exit 3
command -v ap >/dev/null || exit 4
mkdir claude codex
echo "HARNESS claude 2.1.330 $(printf '%064d' 1)" > claude/Agentfile.lock
echo "HARNESS codex 0.171.0 $(printf '%064d' 2) - -" > codex/Agentfile.lock
"#;

/// A stand-in for journey step 19, which the nightly runs with `channel`.
const ANTIGRAVITY_CHANNELS: &str = r#"#!/bin/sh
[ "$1" = channel ] || exit 3
command -v ap >/dev/null || exit 4
mkdir antigravity
echo "HARNESS antigravity 1.5.31 $(printf '%064d' 3)" > antigravity/Agentfile.lock
"#;

/// A stand-in for journey step 22, which the nightly runs with `channel`.
const OPENCODE_CHANNELS: &str = r#"#!/bin/sh
[ "$1" = channel ] || exit 3
command -v ap >/dev/null || exit 4
mkdir opencode
echo "HARNESS opencode 2.5.2 $(printf '%064d' 4)" > opencode/Agentfile.lock
"#;

/// A repository whose journey steps 8, 19, and 22 are `step`, `antigravity`,
/// and [`OPENCODE_CHANNELS`], with a `t2` package, so that the workspace can
/// hold the pins.
fn channels_repo(name: &str, ap: &str, step: &str, antigravity: &str) -> Repo {
    let manifest = common::manifest("t2");
    Repo::with(
        name,
        ap,
        &[
            ("crates/t2/Cargo.toml", &manifest),
            ("crates/t2/src/lib.rs", "//! Holds the pins.\n"),
            ("crates/t2/harnesses.lock", PINS),
            ("harness/journey/08-harnesses.sh", step),
            ("harness/journey/19-antigravity.sh", antigravity),
            ("harness/journey/22-opencode.sh", OPENCODE_CHANNELS),
        ],
    )
}

#[cfg(target_os = "linux")]
#[test]
fn the_nightly_builds_each_harness_from_its_channel_and_names_its_version() {
    let repo = channels_repo("channels", "fn main() {}\n", CHANNELS, ANTIGRAVITY_CHANNELS);
    repo.set_paid_key("openai", "sk-test");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "harnesses"), "pass", "{comment}");
    assert!(
        comment.contains(
            "\n## Harness channels\n\n\
             - `claude:stable` gave 2.1.330, ahead of the pin at 2.1.323\n\
             - `codex:latest` gave 0.171.0, the pinned version\n\
             - `antigravity:latest` gave 1.5.31, ahead of the pin at 1.5.30\n\
             - `opencode:latest` gave 2.5.2, ahead of the pin at 2.5.1\n"
        ),
        "{comment}"
    );
    let at = repo.root.join("target/harnesses");
    let started = fs::read_to_string(at.join("started")).unwrap();
    assert_eq!(
        started,
        format!(
            "channel|{}|{}|{}:/usr/bin:/bin|none\n",
            at.join("home").display(),
            at.join("cache").display(),
            at.join("bin").display()
        )
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_harness_channel_that_fails_its_check_fails_the_nightly() {
    // Claude Code comes out behind the pin, Codex never gets locked, and
    // Antigravity matches the pin.
    let fails = CHANNELS
        .replace("2.1.330", "2.1.300")
        .replace("> codex/Agentfile.lock", "> /dev/null; exit 1");
    let pinned_agy = ANTIGRAVITY_CHANNELS.replace("1.5.31", "1.5.30");
    let repo = channels_repo("channels-fail", "fn main() {}\n", &fails, &pinned_agy);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "harnesses"), "fail", "{comment}");
    assert!(comment.contains("**Failed: harnesses.** "), "{comment}");
    assert!(
        comment.contains(
            "\n## Harness channels\n\n\
             - `claude:stable` gave 2.1.300, behind the pin at 2.1.323\n\
             - `codex:latest` gave no version\n\
             - `antigravity:latest` gave 1.5.30, the pinned version\n\
             - `opencode:latest` gave 2.5.2, ahead of the pin at 2.5.1\n"
        ),
        "{comment}"
    );
}

/// The script takes the README's command itself, so the nightly only runs it
/// and reports how it ended.
#[cfg(target_os = "linux")]
#[test]
fn the_nightly_runs_the_readme_s_cargo_install_command() {
    for (name, script, exit, state) in [
        ("cargo-install", "#!/bin/sh\n", 0, "pass"),
        ("cargo-install-fails", "#!/bin/sh\nexit 1\n", 1, "fail"),
    ] {
        let repo = Repo::with(
            name,
            "fn main() {}\n",
            &[("harness/cargo-install.sh", script)],
        );
        let output = repo.xtask(&["nightly"]);
        assert_eq!(output.status.code(), Some(exit), "{}", stderr(&output));
        let comment = repo.comment();
        assert_eq!(check_state(&comment, "cargo-install"), state, "{comment}");
        let calls = fs::read_to_string(repo.bin.join("systemd-calls")).unwrap();
        assert!(calls.contains("RuntimeMaxSec=900 "), "{calls}");
    }
}

/// Starts the real script in `scratch`, with a `cargo` that waits where it
/// would install, and returns the script and the directory it made. That
/// `cargo` fails once the script's stdin closes, which waiting for the script
/// does.
fn start_cargo_install(scratch: &Path, name: &str) -> (common::Ends, PathBuf) {
    let bin = scratch.join(name);
    fs::create_dir(&bin).unwrap();
    common::write_tool(
        &bin.join("cargo"),
        "#!/bin/sh\nd=$(dirname \"$0\")\nmkdir \"$CARGO_HOME\"\necho \"${CARGO_HOME%/*}\" > \"$d/work\"\necho > \"$d/started\"\nread _\nexit 1\n",
    );
    common::fifo(&bin.join("started"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let script = common::Ends(
        Command::new("/bin/sh")
            .arg(root.join("harness/cargo-install.sh"))
            .arg(scratch)
            .env("PATH", common::path(&[&bin]))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    common::meet(&bin.join("started"), false);
    let work = fs::read_to_string(bin.join("work")).unwrap();
    (script, PathBuf::from(work.trim_end()))
}

/// A killed run can't clean up, so the next one does. It keeps the directory
/// of a run that still goes on, and one that no run made.
#[test]
fn a_cargo_install_run_deletes_what_a_killed_one_left() {
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cargo-install-killed");
    let _ = fs::remove_dir_all(&scratch);
    let unrelated = scratch.join("cargo-install.7z.notes");
    fs::create_dir_all(&unrelated).unwrap();
    let (mut killed, left) = start_cargo_install(&scratch, "killed");
    let (mut other, others) = start_cargo_install(&scratch, "other");
    assert!(left.join("cargo").is_dir(), "a live run lost its directory");
    assert_eq!(other.0.wait().unwrap().code(), Some(1));
    assert!(!others.exists(), "{} is left", others.display());

    killed.0.kill().unwrap();
    killed.0.wait().unwrap();
    assert!(left.is_dir(), "the kill left nothing to delete");
    let (mut next, nexts) = start_cargo_install(&scratch, "next");
    assert!(!left.exists(), "{} is left", left.display());
    assert_eq!(next.0.wait().unwrap().code(), Some(1));
    assert!(!nexts.exists(), "{} is left", nexts.display());
    assert!(unrelated.is_dir(), "a run deleted what no run made");
}

#[test]
fn a_night_whose_ap_doesnt_build_reports_no_earlier_channel() {
    let repo = channels_repo(
        "channels-stale",
        "fn main() {\n    compile_error!(\"broken\");\n}\n",
        CHANNELS,
        ANTIGRAVITY_CHANNELS,
    );
    // An earlier night's check left its lockfiles.
    repo.write(
        "target/harnesses/work/claude/Agentfile.lock",
        &format!("HARNESS claude 2.1.330 {:064}\n", 1),
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "harnesses"), "fail", "{comment}");
    assert!(
        comment.contains("\n- `claude:stable` gave no version\n"),
        "{comment}"
    );
}

#[test]
fn a_channel_check_that_locks_nothing_fails() {
    let locks_nothing = CHANNELS.replace("> codex/Agentfile.lock", "> /dev/null");
    let repo = channels_repo(
        "channels-unlocked",
        "fn main() {}\n",
        &locks_nothing,
        ANTIGRAVITY_CHANNELS,
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "harnesses"), "fail", "{comment}");
    assert!(
        comment.contains("\n- `codex:latest` gave no version\n"),
        "{comment}"
    );
}

/// The MCP project's releases and dated folders, as GitHub gave them on
/// 2026-12-16 to the nightly's two calls.
const MCP_RELEASES: &str = "2026-07-28\n2026-07-28-RC\n2025-11-25\n2025-11-25-RC\n2025-06-18\n2025-03-26\n2024-11-05-final\n2024-11-05\n2024-10-07\n";
const MCP_FOLDERS: &str = "2024-11-05\n2025-03-26\n2025-06-18\n2025-11-25\n2026-07-28\ndraft\n";

/// A repository whose MCP protocol lists these versions, on a night when the
/// MCP project's repository answers.
fn mcp_repo(name: &str, versions: &str) -> Repo {
    let source = format!("pub const VERSIONS: [&str; 2] = [{versions}];\n");
    let files = [
        ("crates/mcp/Cargo.toml", &*common::manifest("mcp")),
        ("crates/mcp/src/lib.rs", &source),
    ];
    let repo = Repo::with(name, "fn main() {}\n", &files);
    fs::write(repo.bin.join("mcp-releases"), MCP_RELEASES).unwrap();
    fs::write(repo.bin.join("mcp-schema"), MCP_FOLDERS).unwrap();
    repo
}

#[cfg(target_os = "linux")]
#[test]
fn a_new_mcp_version_fails_the_night_and_blames_no_commit() {
    let repo = mcp_repo("mcp-new", "\"2025-11-25\", \"2025-06-18\"");
    let head = repo.git(&["rev-parse", "HEAD"]);
    let output = repo.xtask(&["nightly"]);
    let (out, err) = (stdout(&output), stderr(&output));
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(out.contains("\nfail mcp\n"), "{out}");
    assert!(
        err.contains("mcp: MCP published 2026-07-28, newer than any version in `crates/mcp/src/lib.rs`. What changed: https://modelcontextprotocol.io/specification/2026-07-28/changelog\n"),
        "{err}"
    );
    let comment = repo.comment();
    assert!(comment.contains("**Failed: mcp.**"), "{comment}");
    assert_eq!(check_state(&comment, "mcp"), "fail");
    // The commit's status stays green, so that a later bisect can start from
    // it, and the job answers no failed gate.
    let calls = repo.calls();
    assert!(
        calls
            .iter()
            .any(|call| call.contains(&format!("statuses/{head} -f state=success"))),
        "{calls:?}"
    );
    let created: Vec<&String> = calls
        .iter()
        .filter(|call| call.contains(" create "))
        .collect();
    assert_eq!(created.len(), 1, "{calls:?}");
    assert!(created[0].contains("--title Nightly report "), "{calls:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_guest_that_lists_the_newest_mcp_version_passes() {
    let repo = mcp_repo("mcp-listed", "\"2026-07-28\", \"2025-11-25\"");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(check_state(&repo.comment(), "mcp"), "pass");
}

/// A folder that moved isn't a repository that can't be reached. Skipped, the
/// check would never notice another version.
#[cfg(target_os = "linux")]
#[test]
fn an_mcp_repository_without_its_dated_folders_fails() {
    let repo = mcp_repo("mcp-moved", "\"2026-07-28\", \"2025-11-25\"");
    fs::remove_file(repo.bin.join("mcp-schema")).unwrap();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Not Found (HTTP 404)"),
        "{}",
        stderr(&output)
    );
    assert_eq!(check_state(&repo.comment(), "mcp"), "fail");
}

/// A frame of `boat exec` in which the command printed `data` on `stream`.
fn printed(stream: &str, data: &str) -> String {
    format!("{{\"type\":\"{stream}\",\"data\":{data:?}}}\n")
}

/// What the gate prints in the sandbox, with a line split across frames, and
/// how it ends. Its result lines read as the night's own, unless the log
/// marks them.
fn gate_there(code: u8) -> String {
    let word = if code == 0 { "pass" } else { "fail" };
    [
        printed("stdout", "pass flo"),
        printed("stdout", "ors\n"),
        printed("stderr", "t2: it said \"no\"\n"),
        printed("stdout", &format!("{word} t2\ngate: {word}\n")),
        common::exited(code),
    ]
    .concat()
}

/// A repository with the script that sets up a sandbox, and the fake `boat`
/// signed in to an account with [`SANDBOXES`], whose warm sandbox the same
/// setup script set up. The setup and the gate in a new sandbox pass, and its
/// stop is pending at the first look, then completed.
fn sandbox_repo(name: &str) -> Repo {
    let setup = ("harness/sandbox/setup.sh", "#!/bin/sh\n");
    let repo = Repo::with(name, "fn main() {}\n", &[setup]);
    repo.set_boat("boat-status", "0\n");
    repo.set_boat("sandboxes", SANDBOXES);
    let blob = repo.git(&["hash-object", "--", setup.0]);
    repo.set_boat("setup-bx_warm", &blob);
    let set_up = printed("stdout", "set up\n") + &common::exited(0);
    repo.set_boat("exec-1", &set_up);
    repo.set_boat("exec-3", &gate_there(0));
    repo.set_boat("exec", &common::exited(0));
    repo.set_boat("stop-status-1", "pending\n");
    repo.set_boat("stop-status", "completed\n");
    repo
}

/// The calls that build a sandbox and run the gate there, at `head`, up to
/// the end of the gate. The sandbox is labeled with the blob id of the setup
/// script it runs, which each fork compares with its own.
fn build_calls(repo: &Repo) -> Vec<String> {
    let script = repo.root.join("harness/sandbox/setup.sh");
    let blob = repo.git(&["hash-object", "--", "harness/sandbox/setup.sh"]);
    let exec = "exec bx_new --timeout 0 --stream --json --";
    vec![
        "status --check".to_string(),
        format!(
            "new --no-env --name agent-plus-build --ttl 6600 --file /tmp/setup.sh={} --label setup={blob} --json",
            script.display()
        ),
        format!("{exec} sh /tmp/setup.sh"),
        format!("{exec} sh -c "),
        format!("{exec} sh -c "),
    ]
}

/// Asserts that the build checked out `HEAD` in its sandbox, with `main` at
/// it, and ran the gate there, in calls 4 and 5.
#[track_caller]
fn assert_gated_at_head(repo: &Repo) {
    let head = repo.git(&["rev-parse", "HEAD"]);
    let calls = repo.boat_calls();
    let checkout = format!(" sh {head} {head}");
    assert!(calls[3].ends_with(&checkout), "{}", calls[3]);
    assert!(calls[4].ends_with(" sh gate"), "{}", calls[4]);
}

/// Asserts that the night's log has each of `marked` as a line marked as the
/// sandbox's, and no line that is `unmarked`, which would read as the night's
/// own.
#[track_caller]
fn assert_marked(output: &Output, marked: &[&str], unmarked: &str) {
    let printed = stdout(output) + &stderr(output);
    for line in marked {
        let line = format!("sandbox: {line}");
        assert!(printed.lines().any(|each| each == line), "{printed}");
    }
    assert!(!printed.lines().any(|each| each == unmarked), "{printed}");
}

/// Asserts that a fork, after the night, forks `warm`. The fork's gate
/// fetches `HEAD` from GitHub, so `origin` gets it first.
#[track_caller]
fn assert_forks(repo: &Repo, warm: &str) {
    let origin = repo.root.parent().unwrap().join("origin.git");
    let origin = origin.to_str().unwrap();
    repo.git(&["init", "-q", "--bare", "-b", "main", origin]);
    repo.git(&["remote", "add", "origin", origin]);
    repo.git(&["push", "-q", "origin", "main"]);
    let calls = repo.boat_calls().len();
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args(["gate", "--sandbox"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let forked = format!("1 fork {warm} ");
    let after = &repo.boat_calls()[calls..];
    assert!(
        after.iter().any(|call| call.starts_with(&forked)),
        "{after:#?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_nightly_makes_the_warm_sandbox_again_once_its_gate_passes_on_main() {
    let repo = sandbox_repo("sandbox");
    let output = repo.xtask(&["nightly"]);
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "sandbox"), "pass", "{comment}");
    let mut expected = build_calls(&repo);
    expected.extend(
        [
            "exec bx_new --timeout 0 --stream --json -- sh -c ",
            "stop bx_new --json",
            "stop bx_new --status stop_1 --json",
            "stop bx_new --status stop_1 --json",
            "rename bx_new agent-plus-warm --json",
            "list --filter se --json",
            "delete bx_old --yes --json",
            "delete bx_warm --yes --json",
            "delete bx_left --yes --json",
        ]
        .map(str::to_string),
    );
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    common::assert_boat_calls(repo.boat_calls(), &expected);
    assert_gated_at_head(&repo);
    assert_eq!(
        repo.read_bin("sandboxes"),
        "bx_other something-else stopped 2026-12-08T10:00:00.000Z\n\
         bx_new agent-plus-warm stopped 2026-12-09T03:00:00.000Z"
    );
    // What the sandbox printed is in the log, each line marked.
    let marked = ["set up", "pass floors", "t2: it said \"no\"", "pass t2"];
    assert_marked(&output, &marked, "pass t2");
}

#[cfg(target_os = "linux")]
#[test]
fn a_gate_that_fails_in_the_new_sandbox_keeps_the_warm_sandbox_from_before() {
    let repo = sandbox_repo("sandbox-gate-fails");
    repo.set_boat("exec-3", &gate_there(1));
    let output = repo.xtask(&["nightly"]);
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "sandbox"), "fail", "{comment}");
    assert!(comment.contains("**Failed: sandbox.** "), "{comment}");
    let mut expected = build_calls(&repo);
    expected.push("delete bx_new --yes --json".to_string());
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    common::assert_boat_calls(repo.boat_calls(), &expected);
    assert_gated_at_head(&repo);
    assert_eq!(repo.read_bin("sandboxes"), SANDBOXES.trim_end());
    // The log says why, and the gate's result lines there don't read as the
    // night's own, which the nightly task looks for.
    assert_marked(&output, &["fail t2", "gate: fail"], "fail t2");
    assert!(said.contains("the gate on main failed in bx_new"), "{said}");
    assert_forks(&repo, "bx_warm");
}

/// The second machine's warm disk is made again beside the warm sandbox, and
/// how that ends is a check of its own. The fake `ssh` answers as the script
/// there does, after the token that the script gets.
#[cfg(target_os = "linux")]
#[test]
fn the_nightly_makes_the_second_machines_warm_disk_again() {
    let gate = "started\nstep the gate on main";
    let cases = [
        ("pass", format!("{gate}\nended 0\nused 0 0\nwarm"), 0),
        ("fail", format!("{gate}\nended 1"), 1),
        ("skip", "refused another check runs there".to_string(), 0),
        // As when it can't be reached: `ssh` says nothing.
        ("skip", String::new(), 0),
    ];
    common::each(&cases, |(state, said, code)| {
        let repo = sandbox_repo(&format!("vm-{state}-{}", said.len()));
        common::write(&repo.root, ".git/xtask/sandbox-host", "owners-desktop\n");
        let lines: String = said.lines().map(|line| format!("{line}\n")).collect();
        repo.set_boat("vm-says", &lines);
        common::write_tool(
            &repo.bin.join("ssh"),
            "#!/bin/sh\nfor last; do :; done\n\
             printf '%s\\n' \"$last\" > \"$(dirname \"$0\")/ssh-call\"\n\
             token=$(printf '%s' \"$last\" | grep -o 'agent-plus-check-[0-9]*-[0-9]*' | head -n 1)\n\
             sed \"s/^/$token /\" \"$(dirname \"$0\")/vm-says\" >&2\n",
        );
        let output = repo.xtask(&["nightly"]);
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(*code), "{said}");
        let comment = repo.comment();
        assert_eq!(check_state(&comment, "vm"), *state, "{comment}");
        assert_eq!(check_state(&comment, "sandbox"), "pass", "{comment}");
        let call = repo.read_bin("ssh-call");
        let head = repo.git(&["rev-parse", "HEAD"]);
        assert!(call.contains("'vm' 'build'"), "{call}");
        assert!(call.contains(&head), "{call}");
        assert!(!said.contains("owners-desktop"), "{said}");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_build_killed_before_its_snapshot_is_done_keeps_the_warm_sandbox_from_before() {
    let repo = sandbox_repo("sandbox-killed");
    // The stop never finishes while the build looks.
    repo.set_boat("stop-status-1", "pending\n");
    repo.set_boat("stop-status", "pending\n");
    let xtask = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut xtask = common::Ends(xtask);
    common::wait_until("the build never looked at its stop", || {
        let calls = repo.boat_calls();
        calls.iter().any(|call| call.contains(" --status "))
    });
    xtask.0.kill().unwrap();
    xtask.0.wait().unwrap();
    // Its stop finishes after all, and nothing renames it.
    let sandboxes = repo.read_bin("sandboxes").replace(
        "bx_new agent-plus-build stopping",
        "bx_new agent-plus-build stopped",
    );
    assert_eq!(
        sandboxes,
        format!("{SANDBOXES}bx_new agent-plus-build stopped 2026-12-09T03:00:00.000Z")
    );
    repo.set_boat("sandboxes", &format!("{sandboxes}\n"));
    let changed = repo.boat_ran("rename") || repo.boat_ran("delete");
    assert!(!changed, "{:#?}", repo.boat_calls());
    assert_forks(&repo, "bx_warm");
}

#[cfg(target_os = "linux")]
#[test]
fn a_build_stops_at_the_night_s_limit_and_keeps_the_warm_sandbox_from_before() {
    let repo = sandbox_repo("sandbox-limit");
    // The gate in the sandbox runs on.
    common::fifo(&repo.bin.join("hold-3"));
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_NIGHTLY_SECONDS", "615")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "sandbox"), "fail", "{comment}");
    let why = "nightly: the warm sandbox stays as it was, because ";
    let stopped = said
        .lines()
        .any(|line| line.starts_with(why) && line.ends_with("the night's limit"));
    assert!(stopped, "{said}");
    // A busy machine can leave the build no time to make a sandbox at all.
    assert_eq!(repo.read_bin("sandboxes"), SANDBOXES.trim_end());
    let calls = repo.boat_calls();
    if calls.len() > 1 {
        let made = "1 new --no-env --name agent-plus-build --ttl 615 ";
        assert!(calls[1].starts_with(made), "{calls:#?}");
        assert_eq!(calls.last().unwrap(), "1 delete bx_new --yes --json");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_call_to_boat_that_hangs_ends_the_build_and_deletes_its_sandbox() {
    // Each case shortens the limit of the call that hangs, and of no call
    // before it, so that a slow start of the fake can't end another call first.
    // For `new`, that is what is left once the sandbox's id is printed, and
    // the reason still names the whole limit.
    let limit = common::LIMIT.as_secs().to_string();
    let cases = [
        (
            "new",
            "XTASK_SANDBOX_CREATED_TIMEOUT_SECONDS",
            format!("`boat new` timed out after {limit} seconds"),
        ),
        (
            "stop",
            "XTASK_SANDBOX_CALL_TIMEOUT_SECONDS",
            "`boat stop bx_new --json` timed out after 1 seconds".to_string(),
        ),
    ];
    common::each(&cases, |(hung, short, why)| {
        let repo = sandbox_repo(&format!("sandbox-hangs-{hung}"));
        common::fifo(&repo.bin.join(format!("hold-{hung}")));
        let output = repo
            .command(env!("CARGO_BIN_EXE_xtask"))
            .arg("nightly")
            .env("XTASK_SANDBOX_STATUS_TIMEOUT_SECONDS", &limit)
            .env("XTASK_SANDBOX_CALL_TIMEOUT_SECONDS", &limit)
            .env("XTASK_SANDBOX_READY_TIMEOUT_SECONDS", &limit)
            .env(short, "1")
            .output()
            .unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{said}");
        let comment = repo.comment();
        assert_eq!(check_state(&comment, "sandbox"), "fail", "{comment}");
        assert!(said.contains(why), "{said}");
        let calls = repo.boat_calls();
        assert!(!repo.boat_ran("rename"), "{calls:#?}");
        assert_eq!(calls.last().unwrap(), "1 delete bx_new --yes --json");
        assert_eq!(repo.read_bin("sandboxes"), SANDBOXES.trim_end());
        assert_forks(&repo, "bx_warm");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn the_sandbox_check_fails_and_says_why_when_boat_isnt_signed_in() {
    let repo = sandbox_repo("sandbox-signed-out");
    repo.set_boat("boat-status", "1\n");
    let output = repo.xtask(&["nightly"]);
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "sandbox"), "fail", "{comment}");
    assert!(said.contains("boat isn't signed in"), "{said}");
    common::assert_boat_calls(repo.boat_calls(), &["status --check"]);
    assert_eq!(repo.read_bin("sandboxes"), SANDBOXES.trim_end());
}

/// Makes the latest nightly report say that only the `sandbox` check failed.
#[cfg(target_os = "linux")]
fn fail_sandbox_last_night(repo: &Repo) {
    let head = repo.short("HEAD");
    repo.set_report_comments(&[(
        "o",
        &format!("# Nightly report for `{head}`\n\nChecks: 2 passed, 1 failed (`sandbox`)\n"),
    )]);
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_files_an_action_needed_issue_after_two_failing_sandbox_nights() {
    let repo = sandbox_repo("sandbox-two-nights");
    repo.set_boat("boat-status", "1\n");
    let head = repo.short("HEAD");
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[(
        "o",
        &format!(
            "# Nightly report for `{head}`\n\n**Failed: sandbox.** spec 1 of 7\n\nChecks: 2 passed, 1 failed (`sandbox`), 7 skipped (`t2`, `release`, `harnesses`, `t3`, `fuzz`, `mutation`, `journey`)\n"
        ),
    )]);
    let output = repo.xtask(&["nightly"]);
    let said = stderr(&output);
    let out = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert_eq!(check_state(&repo.comment(), "sandbox"), "fail");
    assert!(
        out.contains("nightly: filed action-needed #77 for the failing sandbox"),
        "{out}"
    );
    let title = repo.read_bin("created-title");
    assert!(title.contains("on the Linux machine"), "{title}");
    let body = fs::read_to_string(repo.bin.join("created-body")).unwrap();
    assert!(body.lines().count() <= 20, "body over 20 lines:\n{body}");
    assert!(!body.contains("<details>"), "{body}");
    let do_this = body.find("## Do this").expect(&body);
    let until = body.find("## Until you do").expect(&body);
    let how = body.find("## How to check").expect(&body);
    assert!(do_this < until && until < how, "{body}");
    let do_section = &body[do_this..until];
    assert!(do_section.contains("```"), "{do_section}");
    assert!(do_section.contains("boat login"), "{do_section}");
    assert!(do_section.contains("boat logout"), "{do_section}");
    let how_section = &body[how..];
    assert!(how_section.contains("boat status --check"), "{how_section}");
    let calls = repo.calls();
    assert!(
        calls.iter().any(|call| call
            == "api -X POST repos/{owner}/{repo}/issues/77/labels -f labels[]=action-needed"),
        "{calls:#?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_does_not_file_a_sandbox_action_on_one_failure_or_when_one_is_open() {
    // One failing night after a passing night files nothing.
    let repo = sandbox_repo("sandbox-one-night");
    repo.set_boat("boat-status", "1\n");
    let head = repo.short("HEAD");
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[
        (
            "o",
            &format!("# Nightly report for `{head}`\n\nChecks: 2 passed, 1 failed (`sandbox`)\n"),
        ),
        (
            "o",
            &format!("# Nightly report for `{head}`\n\nChecks: 3 passed\n"),
        ),
        (
            "stranger",
            &format!("# Nightly report for `{head}`\n\nChecks: 2 passed, 1 failed (`sandbox`)\n"),
        ),
    ]);
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(!repo.bin.join("created-title").exists());

    // Two failing nights when the action-needed issue is already open files
    // nothing a second time.
    let repo = sandbox_repo("sandbox-action-open");
    repo.set_boat("boat-status", "1\n");
    repo.set_issues(
        "[{\"number\":12,\"title\":\"Nightly report\",\"labels\":[],\"isPinned\":true},\
         {\"number\":88,\"title\":\"Sign boat in again or turn sandbox checks off, on the Linux machine\",\"labels\":[{\"name\":\"action-needed\"}],\"isPinned\":false}]",
    );
    fail_sandbox_last_night(&repo);
    let output = repo.xtask(&["nightly"]);
    let out = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(!repo.bin.join("created-title").exists());
    assert!(
        out.contains("nightly: #88 already covers the failing sandbox"),
        "{out}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_files_no_sandbox_action_after_two_failing_nights_while_boat_is_signed_in() {
    // The gate fails in the new sandbox but passes here, so tonight's
    // `sandbox` check fails for a reason that signing in doesn't fix.
    let repo = sandbox_repo("sandbox-signed-in-two-nights");
    repo.set_boat("exec-3", &gate_there(1));
    repo.set_issues(REPORT_ISSUE);
    fail_sandbox_last_night(&repo);
    let output = repo.xtask(&["nightly"]);
    let out = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "sandbox"), "fail", "{comment}");
    assert!(comment.contains("**Failed: sandbox.** "), "{comment}");
    assert!(!repo.bin.join("created-title").exists(), "{out}");
    assert!(
        out.contains("nightly: boat is signed in, so the failing sandbox files no issue"),
        "{out}"
    );
    let calls = repo.boat_calls();
    assert_eq!(calls.last().unwrap(), "1 status --check", "{calls:#?}");
}

#[cfg(target_os = "linux")]
#[test]
fn nightly_files_no_sandbox_action_when_it_cant_tell_whether_boat_is_signed_in() {
    // Every `boat status --check` hangs until its time limit. The status it
    // would end with says signed out, which must not count.
    let repo = sandbox_repo("sandbox-cant-tell");
    repo.set_boat("boat-status", "1\n");
    common::fifo(&repo.bin.join("hold-status"));
    repo.set_issues(REPORT_ISSUE);
    fail_sandbox_last_night(&repo);
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_SANDBOX_CALL_TIMEOUT_SECONDS", "1")
        .output()
        .unwrap();
    let out = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "sandbox"), "fail", "{comment}");
    assert!(comment.contains("**Failed: sandbox.** "), "{comment}");
    assert!(!repo.bin.join("created-title").exists(), "{out}");
    let why = "nightly: the failing sandbox files no issue, because \
               `boat status --check` timed out after 1 seconds";
    assert!(out.contains(why), "{out}");
}

#[test]
fn a_report_that_cant_be_posted_is_an_error() {
    let repo = Repo::new("no-comments");
    fs::write(repo.bin.join("no-comments"), "").unwrap();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("comments are off"),
        "{}",
        stderr(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_reporting_error_still_prints_check_summaries() {
    let assert_summary = |repo: &Repo, error: &str, gate_state: &str| {
        let output = repo.xtask(&["nightly"]);
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(stderr(&output).contains(error), "{}", stderr(&output));
        let expected = format!(
            "pass bench\n{gate_state} gate\nskip t2\nskip release\nskip cargo-install\nskip harnesses\nskip mcp\nskip t3\npass journey\nskip fuzz\nskip mutation\nskip sandbox\nskip vm\n"
        );
        assert!(stdout(&output).ends_with(&expected), "{}", stdout(&output));
    };

    // Report and bisect comment failure (`posted?` / `responded?`).
    let repo = Repo::with("summary-no-comments", BROKEN, &[]);
    fs::write(repo.bin.join("no-comments"), "").unwrap();
    assert_summary(&repo, "comments are off", "fail");

    // Commit status posting failure (`post_status`).
    let repo = Repo::with("summary-no-status", BROKEN, &[]);
    fs::write(repo.bin.join("no-status"), "").unwrap();
    assert_summary(&repo, "statuses are off", "fail");

    // Roadmap edit failure (`written?`).
    let repo = Repo::new("summary-no-edits");
    repo.set_roadmap_issue("OPEN", "typed by hand");
    fs::write(repo.bin.join("no-edits"), "").unwrap();
    assert_summary(&repo, "edits are off", "pass");
}

#[test]
fn a_commit_that_removes_a_record_wrote_none() {
    let repo = Repo::new("removed");
    repo.merge("First (#9)", 30, &CLEAN);
    fs::remove_file(repo.root.join("harness/ledger/5.toml")).unwrap();
    repo.commit("Drop the record", 2);
    let head = repo.short("HEAD");
    let report = repo.report();
    assert!(
        report.contains(&format!(
            "## Not in the ledger\n\n- `{head}` Drop the record\n"
        )),
        "{report}"
    );
}

#[test]
fn a_night_that_never_ran_loses_nothing() {
    let repo = Repo::new("missed-night");
    repo.merge(
        "Reported (#2)",
        60,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    let reported = repo.short("HEAD");
    repo.merge("Landed the night it was off (#9)", 40, &CLEAN);
    repo.set_last_report(&reported);
    let report = repo.report();
    assert!(
        report.contains("[Landed the night it was off](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("/pull/2)"), "{report}");
}

#[test]
fn a_commit_already_reported_isnt_repeated() {
    let repo = Repo::new("already");
    repo.merge(
        "Reported (#2)",
        3,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    let reported = repo.short("HEAD");
    repo.merge("New (#9)", 1, &CLEAN);
    repo.set_last_report(&reported);
    let report = repo.report();
    assert!(
        report.contains("[New](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("/pull/2)"), "{report}");
}

/// A report as `report` prints it today, folds and all, still marks its commit.
#[test]
fn a_folded_report_marks_its_commit() {
    let repo = Repo::new("folded");
    repo.merge(
        "Reported (#2)",
        3,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    let posted = repo.report();
    assert!(posted.contains("<summary>Merged: 1</summary>"), "{posted}");
    repo.merge("New (#9)", 1, &CLEAN);
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[("o", &posted)]);
    let report = repo.report();
    assert!(
        report.contains("[New](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("/pull/2)"), "{report}");
}

#[test]
fn a_last_report_that_cant_be_used_falls_back_to_a_day() {
    for (name, commit) in [
        ("gone", "deadbee"),
        ("option", "--output=x"),
        ("name", "HEAD"),
        ("empty", ""),
    ] {
        let repo = Repo::new(&format!("fallback-{name}"));
        repo.merge(
            "Too old (#2)",
            25,
            &Recorded {
                issue: 1,
                pr: 2,
                ..CLEAN
            },
        );
        repo.merge("Today (#9)", 1, &CLEAN);
        repo.set_last_report(commit);
        let report = repo.report();
        assert!(
            report.contains("[Today](https://github.com/o/r/pull/9)"),
            "{name}: {report}"
        );
        assert!(!report.contains("/pull/2)"), "{name}: {report}");
    }
}

#[test]
fn a_last_report_off_this_history_falls_back_to_a_day() {
    let repo = Repo::new("off-history");
    repo.git(&["checkout", "-q", "-b", "side"]);
    repo.commit("Elsewhere", 1);
    let elsewhere = repo.short("HEAD");
    repo.git(&["checkout", "-q", "main"]);
    repo.merge(
        "Too old (#2)",
        25,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    repo.merge("Today (#9)", 1, &CLEAN);
    repo.set_last_report(&elsewhere);
    let report = repo.report();
    assert!(
        report.contains("[Today](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("/pull/2)"), "{report}");
}

#[test]
fn a_report_that_cant_be_built_still_fails_the_commit() {
    let repo = Repo::new("broken-record");
    repo.write("harness/ledger/5.toml", "issue = \"not a number\"\n");
    repo.commit("Bad record (#9)", 2);
    repo.merge(
        "Good record (#10)",
        1,
        &Recorded {
            issue: 6,
            pr: 10,
            proven: 0,
            ..CLEAN
        },
    );
    repo.sync();
    let head = repo.git(&["rev-parse", "HEAD"]);
    let output = repo.xtask(&["nightly"]);
    assert!(
        stdout(&output).contains("gate: pass\n"),
        "{}",
        stdout(&output)
    );
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("harness/ledger/5.toml"),
        "{}",
        stderr(&output)
    );
    let status = format!("statuses/{head} -f state=failure -f context=xtask/nightly");
    assert!(
        repo.calls().iter().any(|call| call.ends_with(&status)),
        "{:?}",
        repo.calls()
    );
    assert!(!repo.bin.join("comment-1").exists());
}

#[test]
fn a_report_heading_from_someone_else_is_ignored() {
    let repo = Repo::new("forged");
    repo.merge(
        "Reported (#2)",
        30,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    let reported = repo.short("HEAD");
    repo.merge("Landed since (#9)", 2, &CLEAN);
    let head = repo.short("HEAD");
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[
        ("o", &format!("# Nightly report for `{reported}`\n")),
        ("someone", &format!("# Nightly report for `{head}`\n")),
    ]);
    let report = repo.report();
    assert!(
        report.contains("[Landed since](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("/pull/2)"), "{report}");
}

#[test]
fn a_tighter_target_later_doesnt_blame_an_earlier_commit() {
    let repo = Repo::new("tighter");
    repo.merge(
        "Before (#2)",
        30,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    repo.merge(
        "Slower, inside the target (#9)",
        3,
        &Recorded {
            version_ms: 140.0,
            ..CLEAN
        },
    );
    repo.write("harness/budgets.toml", &BUDGETS.replace("150.0", "125.0"));
    repo.commit("Tighten the target", 1);
    let report = repo.report();
    assert!(!report.contains("## Regressed"), "{report}");
}

#[test]
fn a_commit_with_no_budget_file_compares_no_budgets() {
    let repo = Repo::new("no-budget-file");
    fs::remove_file(repo.root.join("harness/budgets.toml")).unwrap();
    repo.merge(
        "Before (#2)",
        30,
        &Recorded {
            issue: 1,
            pr: 2,
            ..CLEAN
        },
    );
    repo.merge(
        "Without the file (#9)",
        3,
        &Recorded {
            version_ms: 200.0,
            ..CLEAN
        },
    );
    repo.write("harness/budgets.toml", BUDGETS);
    repo.commit("Add the file", 1);
    let report = repo.report();
    assert!(
        report.contains("[Without the file](https://github.com/o/r/pull/9)"),
        "{report}"
    );
    assert!(!report.contains("## Regressed"), "{report}");
}

#[test]
fn a_missing_tool_stops_nightly_before_any_check() {
    let repo = Repo::new("no-clippy");
    let shim = repo.bin.join("cargo");
    common::write_tool(
        &shim,
        &format!(
            "#!/bin/sh\nif [ \"$1 $2\" = \"clippy --version\" ]; then echo \"no clippy here\" >&2; exit 1; fi\nexec \"{}\" \"$@\"\n",
            env::var("CARGO").expect("cargo sets CARGO for tests")
        ),
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("no clippy here"),
        "{}",
        stderr(&output)
    );
    assert_eq!(repo.calls(), Vec::<String>::new());
    assert!(!repo.root.join("target/bench").exists());
}

#[test]
fn missing_cargo_mutants_stops_nightly_before_any_step() {
    let repo = Repo::new("no-mutants");
    let shim = repo.bin.join("cargo");
    common::write_tool(
        &shim,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = mutants ]; then echo \"error: no such command: \\`mutants\\`\" >&2; exit 101; fi\nexec \"{}\" \"$@\"\n",
            env::var("CARGO").expect("cargo sets CARGO for tests")
        ),
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains("no such command: `mutants`"), "{stderr}");
    assert!(
        stderr.contains("Install it with `cargo install --locked cargo-mutants`"),
        "{stderr}"
    );
    assert_eq!(repo.calls(), Vec::<String>::new());
    assert!(!repo.root.join("target/bench").exists());
}

const MISSED: &str = "crates/ap/src/main.rs:1:1: replace main with ()\n";
#[track_caller]
fn assert_mutation_ran(repo: &Repo, output: &Output, code: i32, state: &str) {
    assert_eq!(output.status.code(), Some(code), "{}", stderr(output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "mutation"), state, "{comment}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_surviving_mutant_opens_an_issue() {
    let repo = Repo::new("survivor");
    repo.set_survivors(MISSED);
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let mutants = repo.read_bin("mutants-calls");
    let runner = repo.root.join("target/mutants/runner");
    assert_eq!(
        mutants,
        format!(
            "mutants --colors never --no-shuffle --cargo-arg=--config=target.{}-unknown-linux-gnu.runner=[{:?}] -o target/mutants -p ap",
            env::consts::ARCH,
            runner.display().to_string()
        )
    );
    let calls = repo.calls().join("\n");
    assert!(
        calls.contains("issue create --title Mutants survive in ap --body "),
        "{calls}"
    );
    assert!(calls.contains(MISSED.trim()), "{calls}");
    assert!(calls.contains("## Definition of done"), "{calls}");
    assert!(!calls.contains("--label"), "{calls}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_mutants_issue_folds_its_list() {
    let repo = Repo::new("folded-survivors");
    repo.set_survivors(&format!(
        "{MISSED}crates/ap/src/main.rs:2:1: replace main with ()\n"
    ));
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let calls = repo.calls().join("\n");
    // The blank line after the summary is what makes GitHub render the list.
    let fold = "no longer reports these as missed:\n\n\
        <details>\n<summary>2 missed mutants</summary>\n\n\
        - `crates/ap/src/main.rs:1:1: replace main with ()`\n\
        - `crates/ap/src/main.rs:2:1: replace main with ()`\n\n\
        </details>\n\n\
        ## Touches\n`crates/ap`";
    assert!(calls.contains(fold), "{calls}");
}

#[cfg(target_os = "linux")]
#[test]
fn one_missed_mutant_is_counted_as_one() {
    let repo = Repo::new("one-survivor");
    repo.set_survivors(MISSED);
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let calls = repo.calls().join("\n");
    assert!(
        calls.contains("<summary>1 missed mutant</summary>"),
        "{calls}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn mutants_run_as_one_contained_job() {
    let repo = Repo::new("memory");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let calls = repo.read_bin("systemd-calls");
    for part in [
        flags().as_str(),
        "TimeoutStopSec=30",
        "MemoryMax=8G",
        "MemorySwapMax=0",
        "OOMPolicy=continue",
        "RuntimeMaxSec=3600",
        "-- cargo mutants ",
    ] {
        assert!(calls.contains(part), "{part} in {calls}");
    }
}

/// The flags each job starts with. A job joins its caller's slice where the
/// caller has one, which this test's caller shares.
fn flags() -> String {
    let own = fs::read_to_string("/proc/self/cgroup").unwrap();
    let inherit = if own.contains("/user@") {
        " --slice-inherit"
    } else {
        ""
    };
    format!("--user --scope --quiet --collect --expand-environment=no{inherit} -p ")
}

/// Finds the runner in the fake's arguments, and runs `cargo test` with it. The
/// test runs away only if `RUNAWAY_HERE` is set.
const TEST_WITH_RUNNER: &str = r#"for a in "$@"; do case "$a" in --cargo-arg=*) arg="${a#--cargo-arg=}";; esac; done
if [ -n "$RUNAWAY_HERE" ]; then export RUNAWAY="$d"; fi
cargo test --quiet --package ap --test runaway ${arg:+"$arg"} >/dev/null 2>&1
echo $? > "$d/tested"
"#;

/// Starts a process that only sleeps, and then allocates 2 GiB, but only when
/// `RUNAWAY` names a directory to say so in.
const RUNAWAY_TEST: &str = include_str!("fixtures/nightly/runaway.rs");

/// `cargo mutants` gives `cargo` the runner for each test binary, which comes
/// before the runner that a worker's worktree has.
#[cfg(target_os = "linux")]
#[test]
fn each_test_of_mutants_is_a_job_of_its_own() {
    let repo = Repo::with(
        "test-job",
        "fn main() {}\n",
        &[("crates/ap/tests/runaway.rs", RUNAWAY_TEST)],
    );
    repo.write(
        ".cargo/config.toml",
        "[target.'cfg(target_os = \"linux\")']\nrunner = [\"env\"]\n",
    );
    repo.set_mutants(TEST_WITH_RUNNER);
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert_eq!(repo.read_bin("tested"), "0");
    let calls = repo.read_bin("systemd-calls");
    let job = calls
        .lines()
        .find(|line| line.contains("/runaway-"))
        .unwrap_or_else(|| panic!("no job ran the test in {calls}"));
    for part in [
        flags().as_str(),
        "MemoryMax=8G",
        "MemorySwapMax=0",
        "OOMPolicy=kill",
        "BindsTo=",
    ] {
        assert!(job.contains(part), "{part} in {job}");
    }
}

/// Mutants crash on purpose, so a test binary's job may write a core of at
/// most 1 byte. When `core_pattern` is a pipe, the kernel skips the dump at
/// that limit, where at 0 it still records the crash.
#[cfg(target_os = "linux")]
#[test]
fn a_test_job_dumps_no_core() {
    let repo = Repo::new("test-core");
    repo.set_mutants(
        r#"for a in "$@"; do case "$a" in --cargo-arg=*) runner="${a#*runner=[\"}"; runner="${runner%\"]}";; esac; done
"$runner" sh -c 'grep "^Max core file size" /proc/self/limits > "$1/core"' sh "$d"
"#,
    );
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let core: Vec<String> = repo
        .read_bin("core")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    assert_eq!(core[4..], ["1", "1", "bytes"], "{core:?}");
}

/// When the kernel kills a test over the memory limit, a process it started
/// mustn't live on into the next mutant, and `cargo mutants` must go on. One
/// that did took the rest of a nightly run with it.
#[cfg(target_os = "linux")]
#[test]
fn a_mutant_over_the_memory_limit_takes_only_its_own_processes() {
    let repo = Repo::with(
        "test-oom",
        "fn main() {}\n",
        &[("crates/ap/tests/runaway.rs", RUNAWAY_TEST)],
    );
    fs::remove_file(repo.bin.join("systemd-run")).unwrap();
    repo.set_mutants(TEST_WITH_RUNNER);
    repo.touch(&["ap"]);
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_MEMORY_MAX", "512M")
        .env("RUNAWAY_HERE", "1")
        .output()
        .unwrap();
    let child = ids(&repo, "child");
    let _reap = Reap(child[0], child[1]);
    common::wait_until(
        &format!("process {} outlived the test that started it", child[0]),
        || !is_alive(child[0], child[1]),
    );
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert_eq!(repo.read_bin("tested"), "101", "the test failed");
}

#[cfg(target_os = "linux")]
#[test]
fn mutants_build_in_the_target_directory() {
    let repo = Repo::new("mutants-tmp");
    repo.set_mutants("test -d \"$TMPDIR\" || exit 9\nexit 0\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let tmp = repo.read_bin("mutants-tmp");
    assert!(tmp.ends_with("/target/mutants/tmp"), "{tmp}");
}

#[cfg(target_os = "linux")]
#[test]
fn no_survivors_open_no_issue() {
    let repo = Repo::new("no-survivors");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(
        !repo.calls().join("\n").contains("Mutants survive"),
        "{:?}",
        repo.calls()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn only_changed_crates_of_the_product_are_mutated() {
    let (demo, fake, t1, other) = (
        common::manifest("demo"),
        common::manifest("fake-x"),
        common::manifest("t1"),
        common::manifest("other"),
    );
    let tasks = common::manifest("xtask");
    let repo = Repo::with(
        "changed-crates",
        "fn main() {}\n",
        &[
            ("crates/demo/Cargo.toml", &demo),
            ("crates/demo/src/lib.rs", "pub fn f() {}\n"),
            ("crates/fake-x/Cargo.toml", &fake),
            ("crates/fake-x/src/lib.rs", "pub fn f() {}\n"),
            ("crates/xtask/Cargo.toml", &tasks),
            ("crates/xtask/src/lib.rs", "pub fn f() {}\n"),
            ("crates/t1/Cargo.toml", &t1),
            ("crates/t1/src/lib.rs", "pub fn f() {}\n"),
            ("crates/other/Cargo.toml", &other),
            ("crates/other/src/lib.rs", "pub fn f() {}\n"),
        ],
    );
    repo.set_mutants("exit 0\n");
    repo.touch(&["demo", "fake-x", "t1", "xtask"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let calls = repo.read_bin("mutants-calls");
    assert!(calls.ends_with(" -o target/mutants -p demo"), "{calls}");
}

#[cfg(target_os = "linux")]
#[test]
fn each_crate_gets_its_own_issue() {
    let demo = common::manifest("demo");
    let repo = Repo::with(
        "two-crates",
        "fn main() {}\n",
        &[
            ("crates/demo/Cargo.toml", &demo),
            ("crates/demo/src/lib.rs", "pub fn f() {}\n"),
        ],
    );
    repo.set_survivors(&format!(
        "{MISSED}crates/demo/src/lib.rs:1:1: replace f with ()\n"
    ));
    repo.touch(&["ap", "demo"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let calls = repo.calls().join("\n");
    assert!(calls.contains("--title Mutants survive in ap "), "{calls}");
    assert!(
        calls.contains("--title Mutants survive in demo "),
        "{calls}"
    );
    assert!(repo.read_bin("mutants-calls").ends_with(" -p ap -p demo"));
}

#[cfg(target_os = "linux")]
#[test]
fn an_open_issue_for_a_crate_isnt_filed_again() {
    let repo = Repo::new("survivor-open");
    repo.set_survivors(MISSED);
    repo.touch(&["ap"]);
    repo.set_issues(
        "[{\"number\":40,\"title\":\"Mutants survive in ap\",\"labels\":[],\"isPinned\":false}]",
    );
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(
        !repo.calls().join("\n").contains("--title Mutants"),
        "{:?}",
        repo.calls()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_long_list_of_survivors_is_cut_short() {
    let repo = Repo::new("many-survivors");
    let missed: String = (0..150)
        .map(|n| format!("crates/ap/src/main.rs:{n}:1: replace main with ()\n"))
        .collect();
    repo.set_survivors(&missed);
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let calls = repo.calls().join("\n");
    assert!(calls.contains("main.rs:99:1"), "{calls}");
    assert!(!calls.contains("main.rs:100:1"), "{calls}");
    assert!(calls.contains("and 50 more"), "{calls}");
    // The summary counts every survivor, and not only the ones listed.
    assert!(
        calls.contains("<summary>150 missed mutants</summary>"),
        "{calls}"
    );
}

/// A shell job's hang, once it has done what its test needs, after which it
/// leaves `ran-on` in `$d`. Its limit is a second, so a job that reaches the
/// end of a hang as long as `common::LIMIT` ran past its limit.
fn hang() -> String {
    format!("sleep {}\n: > \"$d/ran-on\"\n", common::LIMIT.as_secs())
}

/// A job that outlives its limit leaves `ran-on` in `directory` when its hang
/// ends, and `xtask` waits for the job. So when `xtask` returns, `ran-on` is
/// missing only if the limit stopped the job.
#[track_caller]
fn assert_stopped(directory: &Path) {
    assert!(
        !directory.join("ran-on").exists(),
        "the job ran past its limit"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn mutation_stops_at_its_limit_and_keeps_what_it_found() {
    let repo = Repo::new("mutation-limit");
    fs::write(repo.bin.join("missed.txt"), MISSED).unwrap();
    // The limit stops the job only once it has found a survivor. The job opens
    // the FIFO in the background, because an open blocks until the limit reads
    // it, so that a job no limit stops still reaches the end of its hang.
    let waits = repo.bin.join("limit-waits");
    common::fifo(&waits);
    repo.set_mutants(&format!(
        "cat \"$d/missed.txt\" > target/mutants/mutants.out/missed.txt\n(: > \"$d/limit-waits\") </dev/null >/dev/null 2>&1 &\n{}",
        hang()
    ));
    repo.touch(&["ap"]);
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_MUTATION_SECONDS", "1")
        .output()
        .unwrap();
    assert_stopped(&repo.bin);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(
        stdout(&output).contains("second limit"),
        "{}",
        stdout(&output)
    );
    assert!(
        repo.calls().join("\n").contains("Mutants survive in ap"),
        "{:?}",
        repo.calls()
    );
}

/// The ids of a process, as the fake recorded them: its pid, group, session,
/// and start time.
fn ids(repo: &Repo, name: &str) -> Vec<u64> {
    repo.read_bin(name)
        .split_whitespace()
        .map(|id| id.parse().unwrap())
        .collect()
}

/// The start time tells the process from a later one given the same pid.
fn is_alive(pid: u64, start: u64) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| alive(&stat, start))
}

/// Whether the process whose `/proc` stat line reads `stat` started at
/// `start`, which `exec` keeps, and hasn't ended. One that has is a zombie,
/// `Z`, until it is reaped, and then dead, `X`, until the kernel releases it.
fn alive(stat: &str, start: u64) -> bool {
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields.get(19).and_then(|started| started.parse().ok()) == Some(start)
        && !matches!(fields[0], "Z" | "X")
}

/// A check can read a process while its reaper reaps it: first as a zombie,
/// and then as dead. Each of those readings says it ended.
#[cfg(target_os = "linux")]
#[test]
fn a_process_that_its_reaper_is_reaping_has_ended() {
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let (command, rest) = stat.rsplit_once(") ").unwrap();
    let start = rest.split_whitespace().nth(19).unwrap().parse().unwrap();
    assert!(alive(&stat, start), "{stat}");
    for state in ['Z', 'X'] {
        let ended = format!("{command}) {state}{}", &rest[1..]);
        assert!(!alive(&ended, start), "{ended}");
    }
}

/// Kills the escaped process if the test ends with it still alive.
struct Reap(u64, u64);

impl Drop for Reap {
    fn drop(&mut self) {
        if is_alive(self.0, self.1) {
            let _ = Command::new("kill")
                .args(["-KILL", &self.0.to_string()])
                .status();
        }
    }
}

/// The fake `systemd-run` kills a process group, which a process can leave.
/// `cargo mutants` starts its workers in groups of their own, so only a real
/// scope contains them. This job starts one in a new session and group, and
/// the scope stops once the job has recorded it, however long that takes.
#[cfg(target_os = "linux")]
#[test]
fn a_real_scope_stops_a_process_that_left_the_job_group() {
    let repo = Repo::new("real-scope");
    common::write_tool(&repo.bin.join("systemd-run"), REAL_SCOPE);
    common::fifo(&repo.bin.join("limit-waits"));
    repo.set_mutants(&format!(
        r#"setsid sh -c 'echo $$ $(ps -o pgid=,sid= -p $$) $(cut -d")" -f2 /proc/$$/stat | cut -d" " -f21) > "$1/escaped.new"
mv "$1/escaped.new" "$1/escaped"
exec sleep 3607' sh "$d" </dev/null >/dev/null 2>&1 &
while [ ! -e "$d/escaped" ]; do sleep 0.1; done
echo $$ $(ps -o pgid=,sid= -p $$) > "$d/job"
(: > "$d/limit-waits") </dev/null >/dev/null 2>&1 &
{}"#,
        hang()
    ));
    repo.touch(&["ap"]);
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_MUTATION_SECONDS", "1")
        .output()
        .unwrap();
    let escaped = ids(&repo, "escaped");
    let _reap = Reap(escaped[0], escaped[3]);
    assert_stopped(&repo.bin);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let job = ids(&repo, "job");
    assert_ne!(escaped[1], job[1], "it left the job's group");
    assert_ne!(escaped[2], job[2], "it left the job's session");
    common::wait_until(
        &format!("process {} outlived the job's limit", escaped[0]),
        || !is_alive(escaped[0], escaped[3]),
    );
}

/// A test binary's job stays in the slice of the job that runs `cargo mutants`,
/// and stops when that job stops. This job starts one with the runner that
/// `cargo` would use, and ends once that one has started, however long it
/// takes. The limit only guards against a hang.
#[cfg(target_os = "linux")]
#[test]
fn a_test_job_stays_in_the_slice_of_its_outer_job() {
    let repo = Repo::new("real-slice");
    fs::remove_file(repo.bin.join("systemd-run")).unwrap();
    repo.set_mutants(
        r#"for a in "$@"; do case "$a" in --cargo-arg=*) runner="${a#*runner=[\"}"; runner="${runner%\"]}";; esac; done
cut -d: -f3 /proc/self/cgroup > "$d/outer"
"$runner" sh -c 'cut -d: -f3 /proc/self/cgroup > "$1/inner.new"
echo $$ $(cut -d")" -f2 /proc/$$/stat | cut -d" " -f21) >> "$1/inner.new"
mv "$1/inner.new" "$1/inner"
exec sleep 3609' sh "$d" </dev/null >/dev/null 2>&1 &
while [ ! -e "$d/inner" ]; do sleep 0.1; done
"#,
    );
    repo.touch(&["ap"]);
    let slice = common::Slice::new("nightly");
    let output = repo
        .command("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--slice={}", slice.name()))
        .args(["--", env!("CARGO_BIN_EXE_xtask"), "nightly"])
        .env(
            "XTASK_MUTATION_SECONDS",
            common::LIMIT.as_secs().to_string(),
        )
        .output()
        .unwrap();
    let inner = repo.read_bin("inner");
    let (cgroup, ids) = inner.split_once('\n').unwrap();
    let ids: Vec<u64> = ids
        .split_whitespace()
        .map(|id| id.parse().unwrap())
        .collect();
    let _reap = Reap(ids[0], ids[1]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let outer = repo.read_bin("outer");
    let parent = |path: &str| path.trim().rsplit_once('/').unwrap().0.to_string();
    assert!(
        parent(&outer).ends_with(&format!("/{}", slice.name())),
        "{outer}"
    );
    assert_eq!(parent(cgroup), parent(&outer), "{cgroup}");
    common::wait_until(
        &format!("process {} outlived its outer job", ids[0]),
        || !is_alive(ids[0], ids[1]),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn mutation_that_cant_test_the_baseline_fails() {
    let repo = Repo::new("baseline");
    repo.set_mutants("exit 4\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 1, "fail");
    assert!(
        stderr(&output).contains("cargo mutants"),
        "{}",
        stderr(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_earlier_result_isnt_read_again() {
    let repo = Repo::new("stale");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    repo.write("target/mutants/mutants.out/missed.txt", MISSED);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(
        !repo.calls().join("\n").contains("Mutants survive"),
        "{:?}",
        repo.calls()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_earlier_run_s_restricted_directories_are_cleared() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Restore(Vec<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
            }
        }
    }

    let repo = Repo::new("restricted-mutants");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);

    let tmp = repo.root.join("target/mutants/tmp");
    let mut restore = Restore(Vec::new());
    for (name, mode) in [
        ("listless", 0o311),
        ("sealed", 0o555),
        ("closed", 0o500),
        ("noaccess", 0o000),
    ] {
        let dir = tmp.join(name).join("inner");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        fs::write(&file, "x\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        restore.0.push(dir.clone());
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
    }
    let nested_outer = tmp.join("nested");
    let nested_inner = nested_outer.join("inner");
    fs::create_dir_all(&nested_inner).unwrap();
    fs::write(nested_inner.join("file"), "x\n").unwrap();
    // Unlock outer before inner on drop if clearing fails.
    restore.0.push(nested_outer.clone());
    restore.0.push(nested_inner.clone());
    fs::set_permissions(&nested_inner, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&nested_outer, fs::Permissions::from_mode(0o000)).unwrap();

    let outside = repo.root.join("target/outside-readonly");
    fs::create_dir_all(&outside).unwrap();
    restore.0.push(outside.clone());
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
    symlink(&outside, tmp.join("link")).unwrap();

    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(
        stdout(&output).lines().any(|line| line == "pass mutation"),
        "{}",
        stdout(&output)
    );
    assert_eq!(
        fs::symlink_metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o555,
        "clearing target/mutants must not follow symlinks"
    );
}

fn with_fuzz(name: &str, main: &str) -> Repo {
    let fuzz = common::manifest("fuzz");
    Repo::with(
        name,
        "fn main() {}\n",
        &[
            ("crates/fuzz/Cargo.toml", &fuzz),
            ("crates/fuzz/src/main.rs", main),
        ],
    )
}

#[cfg(target_os = "linux")]
#[test]
fn fuzzing_runs_for_an_hour_within_the_memory_limit() {
    let repo = with_fuzz(
        "fuzz-runs",
        "fn main() {\n    let seconds = std::env::args().nth(1).unwrap();\n    assert_eq!(seconds, \"3300\");\n}\n",
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "fuzz"),
        "pass",
        "{}",
        repo.comment()
    );
    let calls = repo.read_bin("systemd-calls");
    assert!(
        calls.lines().all(|line| line.contains("MemoryMax=8G")),
        "{calls}"
    );
    // The gate step runs each package's tests under a limit of its own.
    let lines: Vec<&str> = calls
        .lines()
        .filter(|line| !line.contains(" cargo test "))
        .collect();
    assert_eq!(lines.len(), 2, "{calls}");
    assert!(lines[0].contains("RuntimeMaxSec=300 "), "{calls}");
    assert!(lines[0].contains("-- cargo build --release"), "{calls}");
    assert!(lines[1].contains("RuntimeMaxSec=3600 "), "{calls}");
    assert!(lines[1].ends_with("/release/fuzz 3300"), "{calls}");
}

/// With the limit at 0 seconds, a bench that waits while the fuzzer runs gets
/// the activity lock, and the fuzzer is held still until the bench ends. Then
/// the fuzzer goes on, and the night passes. The night says why it paused,
/// and that it went on.
#[cfg(target_os = "linux")]
#[test]
fn a_bench_that_waits_past_the_limit_pauses_the_fuzzer() {
    let repo = with_fuzz(
        "fuzz-gives-way",
        "fn main() {\n    let pid = std::process::id().to_string();\n    std::fs::write(\"target/fuzz-pid\", pid).unwrap();\n    std::fs::read(\"target/fuzz-go\").unwrap();\n}\n",
    );
    let target = repo.root.join("target");
    fs::create_dir_all(&target).unwrap();
    common::fifo(&target.join("fuzz-go"));
    // A file, which a pipe that nobody reads yet can't fill.
    let said = repo.root.parent().unwrap().join("stderr");
    let mut night = common::Ends(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("nightly")
            .env("XTASK_GIVE_WAY_SECONDS", "0")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&said).unwrap())
            .spawn()
            .unwrap(),
    );
    let mut fuzzer = String::new();
    common::wait_until("the fuzzer never started", || {
        fuzzer = fs::read_to_string(target.join("fuzz-pid")).unwrap_or_default();
        !fuzzer.is_empty()
    });

    let pending = common::hold(&repo.root, "turnstile.lock");
    let bench = fs::File::create(repo.root.join(".git/xtask/activity.lock")).unwrap();
    common::wait_until("the bench never got the lock", || bench.try_lock().is_ok());
    // A process can be in uninterruptible sleep for a moment, and stop as it
    // wakes.
    common::wait_until("the fuzzer ran during the bench", || {
        common::state(&fuzzer) == "T"
    });
    drop((bench, pending));
    common::meet(&target.join("fuzz-go"), true);

    let status = night.0.wait().unwrap();
    let said = fs::read_to_string(said).unwrap();
    assert_eq!(status.code(), Some(0), "{said}");
    assert!(
        said.contains("note: pauses the command, because a bench has waited"),
        "{said}"
    );
    assert!(
        said.contains("note: the command goes on, after a pause of"),
        "{said}"
    );
    assert_eq!(
        check_state(&repo.comment(), "fuzz"),
        "pass",
        "{}",
        repo.comment()
    );
}

/// The seconds a job was given, from its line in `systemd-calls`.
fn runtime(line: &str) -> u64 {
    let value = line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("RuntimeMaxSec="))
        .unwrap_or_else(|| panic!("no limit in {line}"));
    value.parse().unwrap()
}

/// The night keeps 600 seconds for the report, so a night of 800 leaves the
/// steps at most 200 between them, however long the steps before took. That's
/// shorter than the fuzzer's build gets on its own. Fuzzing leaves half of it
/// to mutation testing, whose own share would be longer.
#[cfg(target_os = "linux")]
#[test]
fn a_step_gets_only_the_time_the_night_has_left() {
    let repo = with_fuzz(
        "night-left",
        "fn main() {\n    let seconds = std::env::args().nth(1).unwrap();\n    std::fs::write(\"target/fuzz-seconds\", seconds).unwrap();\n}\n",
    );
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_NIGHTLY_SECONDS", "800")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "fuzz"), "pass", "{comment}");
    assert_eq!(check_state(&comment, "mutation"), "pass", "{comment}");
    let calls = repo.read_bin("systemd-calls");
    let line = |job: &str| {
        calls
            .lines()
            .find(|line| line.contains(job))
            .unwrap_or_else(|| panic!("no {job} in {calls}"))
    };
    let build = runtime(line("-- cargo build --release"));
    let fuzz = runtime(line("/release/fuzz "));
    let mutation = runtime(line("-- cargo mutants "));
    assert!(0 < build && build <= 100, "{calls}");
    assert!(0 < fuzz && fuzz <= build, "{calls}");
    assert!(fuzz < mutation && mutation <= 200, "{calls}");
    // The fuzzer stops on its own before the shorter limit, as it does before
    // its own.
    let ran = fs::read_to_string(repo.root.join("target/fuzz-seconds")).unwrap();
    assert_eq!(ran, (fuzz - fuzz / 2).to_string(), "{calls}");
}

/// A night of 600 seconds is all the report's, so a step with a limit of its
/// own has no time left. It fails without starting, and the report still goes.
#[cfg(target_os = "linux")]
#[test]
fn a_step_with_no_time_left_fails_and_the_report_goes_out() {
    let repo = with_fuzz("night-over", "fn main() {}\n");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_NIGHTLY_SECONDS", "600")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no time is left before the night's limit"),
        "{}",
        stderr(&output)
    );
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "fuzz"), "fail", "{comment}");
    assert_eq!(check_state(&comment, "mutation"), "fail", "{comment}");
    let calls = repo.read_bin("systemd-calls");
    assert!(!calls.contains("RuntimeMaxSec="), "{calls}");
    assert!(!repo.bin.join("mutants-calls").exists());
}

/// Other runs hold every place all night, as they can when no sandbox takes
/// the workers' checks. The job stops waiting at its limit, runs no check that
/// needs a place, and posts the report. The commit isn't to blame, so nothing
/// bisects it.
#[cfg(target_os = "linux")]
#[test]
fn a_night_that_gets_no_place_ends_with_a_report() {
    let repo = with_fuzz("no-place", "fn main() {}\n");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let places = ["place-0.lock", "place-1.lock"].map(|name| common::hold(&repo.root, name));
    // A file, which a pipe that nobody reads yet can't fill.
    let said = repo.root.parent().unwrap().join("stderr");
    let mut night = common::Ends(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .arg("nightly")
            .env("XTASK_NIGHTLY_PLACE_SECONDS", "1")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&said).unwrap())
            .spawn()
            .unwrap(),
    );
    let mut ended = None;
    common::wait_until("the job still waits for a place", || {
        ended = night.0.try_wait().unwrap();
        ended.is_some()
    });
    drop(places);
    let said = fs::read_to_string(&said).unwrap();
    assert_eq!(ended.unwrap().code(), Some(1), "{said}");
    assert!(
        said.contains("nightly: no place was free for 1 seconds\n"),
        "{said}"
    );
    let comment = repo.comment();
    assert_eq!(check_state(&comment, "gate"), "fail", "{comment}");
    for name in ["t2", "journey", "fuzz", "mutation"] {
        assert_eq!(check_state(&comment, name), "skip", "{comment}");
    }
    assert!(!repo.bin.join("mutants-calls").exists());
    let calls = repo.read_bin("calls");
    assert!(!calls.contains("`main` fails the gate"), "{calls}");
}

/// Only a wait that ran out says that no place was free. One that couldn't
/// start is an error, and the night posts nothing about the commit.
#[test]
fn a_night_that_cant_wait_for_a_place_posts_no_report() {
    let repo = with_fuzz("places-invalid", "fn main() {}\n");
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_PLACES", "0")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("XTASK_PLACES must be a number above 0"),
        "{}",
        stderr(&output)
    );
    assert!(!repo.bin.join("comments").exists(), "it posted a report");
}

#[test]
fn a_fuzz_failure_fails_the_step() {
    let repo = with_fuzz("fuzz-fails", "fn main() {\n    panic!(\"found one\");\n}\n");
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "fuzz"),
        "fail",
        "{}",
        repo.comment()
    );
}

#[test]
fn a_hung_fuzz_target_is_killed_and_fails() {
    let repo = with_fuzz(
        "fuzz-hangs",
        &format!(
            "fn main() {{\n    std::thread::sleep(std::time::Duration::from_secs({}));\n    std::fs::write(\"ran-on\", \"\").unwrap();\n}}\n",
            common::LIMIT.as_secs()
        ),
    );
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .env("XTASK_FUZZ_SECONDS", "1")
        .output()
        .unwrap();
    assert_stopped(&repo.root);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "fuzz"),
        "fail",
        "{}",
        repo.comment()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn code_a_report_covered_isnt_mutated_again() {
    let repo = Repo::new("mutation-reported");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    repo.set_last_report(&repo.short("HEAD"));
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "skip");
    assert!(!repo.bin.join("mutants-calls").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_change_older_than_a_day_is_mutated_if_no_report_covered_it() {
    let repo = Repo::new("mutation-unreported");
    repo.set_mutants("exit 0\n");
    let start = repo.short("HEAD");
    repo.write("crates/ap/note.txt", "changed\n");
    repo.commit("Touch ap", 48);
    repo.sync();
    repo.set_last_report(&start);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(repo.bin.join("mutants-calls").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn mutants_run_under_the_activity_lock() {
    let repo = Repo::new("mutation-lock");
    repo.set_mutants(
        "flock -n -x .git/xtask/activity.lock true && echo free > \"$d/lock\" || echo held > \"$d/lock\"\nexit 0\n",
    );
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert_eq!(repo.read_bin("lock"), "held");
}

#[cfg(target_os = "linux")]
#[test]
fn the_fuzzer_is_built_to_panic_on_overflow() {
    let repo = with_fuzz(
        "fuzz-checks",
        "fn main() {\n    let args = std::env::args().count();\n    assert!(std::panic::catch_unwind(|| debug_assert_eq!(args, 0)).is_err());\n    assert!(std::panic::catch_unwind(|| u8::MAX + args as u8).is_err());\n}\n",
    );
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        check_state(&repo.comment(), "fuzz"),
        "pass",
        "{}",
        repo.comment()
    );
}

#[test]
fn a_mutation_run_killed_before_its_limit_fails() {
    let repo = Repo::new("mutation-killed");
    repo.set_mutants("kill -KILL $$\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 1, "fail");
}

#[cfg(target_os = "linux")]
#[test]
fn a_night_mutation_failed_is_tried_again() {
    let repo = Repo::new("mutation-retried");
    repo.set_mutants("exit 0\n");
    let start = repo.short("HEAD");
    repo.write("crates/ap/note.txt", "changed\n");
    repo.commit("Touch ap", 48);
    repo.sync();
    let failed = repo.short("HEAD");
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[
        (
            "o",
            &format!("# Nightly report for `{start}`\n\n- pass mutation\n"),
        ),
        (
            "o",
            &format!("# Nightly report for `{failed}`\n\n- fail mutation\n"),
        ),
    ]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(repo.bin.join("mutants-calls").exists());
}

/// The same, when the report folds its checks.
#[cfg(target_os = "linux")]
#[test]
fn a_night_mutation_failed_is_tried_again_from_a_folded_report() {
    let repo = Repo::new("mutation-retried-folded");
    repo.set_mutants("exit 0\n");
    let start = repo.short("HEAD");
    repo.write("crates/ap/note.txt", "changed\n");
    repo.commit("Touch ap", 48);
    repo.sync();
    let failed = repo.short("HEAD");
    let folded = |commit: &str, verdict: &str, state: &str| {
        format!(
            "# Nightly report for `{commit}`\n\n{verdict} spec 1 of 7\n\n<details>\n<summary>Checks: 1</summary>\n\n- pass bench\n- {state} mutation\n\n</details>\n"
        )
    };
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[
        ("o", &folded(&start, "**All checks passed.**", "pass")),
        ("o", &folded(&failed, "**Failed: mutation.**", "fail")),
    ]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(repo.bin.join("mutants-calls").exists());
}

/// The same, when the report puts its checks on one line.
#[cfg(target_os = "linux")]
#[test]
fn a_night_mutation_failed_is_tried_again_from_a_checks_line() {
    let repo = Repo::new("mutation-retried-line");
    repo.set_mutants("exit 0\n");
    let start = repo.short("HEAD");
    repo.write("crates/ap/note.txt", "changed\n");
    repo.commit("Touch ap", 48);
    repo.sync();
    let failed = repo.short("HEAD");
    let posted = |commit: &str, verdict: &str, checks: &str| {
        format!("# Nightly report for `{commit}`\n\n{verdict} spec 1 of 7\n\nChecks: {checks}\n")
    };
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[
        ("o", &posted(&start, "**All checks passed.**", "2 passed")),
        (
            "o",
            &posted(
                &failed,
                "**Failed: mutation.**",
                "1 passed, 1 failed (`mutation`), 1 skipped (`t3`)",
            ),
        ),
    ]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(repo.bin.join("mutants-calls").exists());
}

/// A night that bisects a failing gate skips its mutation step, so the next
/// night covers what that one didn't.
#[cfg(target_os = "linux")]
#[test]
fn a_night_mutation_was_skipped_is_tried_again() {
    let repo = Repo::new("mutation-skipped");
    repo.set_mutants("exit 0\n");
    let start = repo.short("HEAD");
    repo.write("crates/ap/note.txt", "changed\n");
    repo.commit("Touch ap", 48);
    repo.sync();
    let skipped = repo.short("HEAD");
    let posted = |commit: &str, checks: &str| {
        format!("# Nightly report for `{commit}`\n\nspec 1 of 7\n\nChecks: {checks}\n")
    };
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[
        ("o", &posted(&start, "2 passed")),
        (
            "o",
            &posted(
                &skipped,
                "1 passed, 1 failed (`gate`), 2 skipped (`t3`, `mutation`)",
            ),
        ),
    ]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    assert!(repo.bin.join("mutants-calls").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn the_job_itself_keeps_the_activity_lock() {
    let repo = Repo::new("mutation-lock-passed");
    repo.set_mutants("readlink /proc/$$/fd/0 > \"$d/stdin\"\nexit 0\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "pass");
    let stdin = repo.read_bin("stdin");
    assert!(stdin.ends_with("/.git/xtask/activity.lock"), "{stdin}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_waiting_issue_that_mentions_failure_isnt_a_failed_night() {
    let repo = Repo::new("mutation-title");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let head = repo.short("HEAD");
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[(
        "o",
        &format!("# Nightly report for `{head}`\n\n- #30 Investigate - fail mutation\n"),
    )]);
    let output = repo.xtask(&["nightly"]);
    assert_mutation_ran(&repo, &output, 0, "skip");
}

#[cfg(target_os = "linux")]
#[test]
fn a_hold_inherited_from_a_parent_still_runs_the_job() {
    let repo = Repo::new("mutation-inherited");
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    let output = repo.xtask(&["run", env!("CARGO_BIN_EXE_xtask"), "nightly"]);
    assert_mutation_ran(&repo, &output, 1, "pass");
    let calls = repo.read_bin("systemd-calls");
    let run = calls.lines().next().unwrap();
    assert!(run.contains("MemoryMax=8G"), "{run}");
    assert!(!run.contains("RuntimeMaxSec"), "{run}");
}

#[test]
fn a_record_merged_after_main_moved_is_listed_as_not_in_the_ledger() {
    let repo = Repo::new("stale-record");
    repo.merge("First (#9)", 3, &CLEAN);
    let text = fs::read_to_string(repo.root.join("harness/ledger/5.toml"))
        .unwrap()
        .replace("pr = 9", "pr = 10")
        .replace("proven = 1", "proven = 6")
        .replace("date =", &format!("base = \"{}\"\ndate =", "0".repeat(40)));
    repo.write("harness/ledger/6.toml", &text);
    // The record names its PR, so the subject needn't.
    repo.commit("Late", 2);
    let head = repo.short("HEAD");
    let report = repo.report();
    assert!(report.starts_with(&format!("# Nightly report for `{head}`\n\nspec 1 of 7")));
    assert!(
        report.contains(&format!(
            "## Not in the ledger\n\n- `{head}` [Late](https://github.com/o/r/pull/10), merged after `main` moved\n"
        )),
        "{report}"
    );
    assert!(
        report.contains(
            "<summary>Merged: 1</summary>\n\n- [First](https://github.com/o/r/pull/9)\n\n</details>\n"
        ),
        "{report}"
    );
}

/// SPEC.md and the rules as they were before the report's day.
fn with_rules(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.write("SPEC.md", "# A\n\nOne.\n\nGone.\n");
    repo.write(
        "AGENTS.md",
        "# Agent+\n\nIntro.\n\n## Ways\n\nOld.\n\n## Other\n\nSame words here.\n",
    );
    repo.commit("Write the rules", 30);
    repo
}

/// Under its heading and its PR, a sentence is added, changed, or removed.
/// Under each PR, each file of the rules names the headings it changed.
#[test]
fn the_report_lists_spec_and_rule_changes() {
    let repo = with_rules("spec-changes");
    repo.write("SPEC.md", "# A\n\nUno.\n\nGone.\n\n# B\n\nNew.\n");
    repo.write(
        "AGENTS.md",
        "# Agent+\n\nIntro.\n\n## Ways\n\nNewer.\n\n## Other\n\nSame words\nhere.\n",
    );
    repo.merge("Change things (#9)", 3, &CLEAN);
    repo.write("SPEC.md", "# A\n\nUno.\n\n# B\n\nNew.\n");
    repo.write(
        "AGENTS.md",
        "# Agent+\n\nIntro.\n\n## Ways\n\nNewest.\n\n## Other\n\nSame words\nhere.\n",
    );
    repo.write("HARNESS.md", "# Harness\n\nText.\n");
    repo.merge(
        "Change more (#10)",
        2,
        &Recorded {
            issue: 6,
            pr: 10,
            ..CLEAN
        },
    );
    let report = repo.report();
    assert!(
        report.contains(
            "\n## SPEC.md\n\n### A\n\n- [Change things](https://github.com/o/r/pull/9)\n  - Changed:\n    - Was: One.\n    - Now: Uno.\n- [Change more](https://github.com/o/r/pull/10)\n  - Removed: Gone.\n\n### B\n\n- [Change things](https://github.com/o/r/pull/9)\n  - New.\n\n## Rules\n\n- [Change things](https://github.com/o/r/pull/9)\n  - `AGENTS.md`: Ways\n- [Change more](https://github.com/o/r/pull/10)\n  - `AGENTS.md`: Ways\n  - `HARNESS.md`: Harness\n\nMerged: 2, 2 of them above\n"
        ),
        "{report}"
    );
    let output = repo.xtask(&["report", "--json"]);
    let json = stdout(&output);
    assert!(
        json.contains("\"spec_changes\":[{\"heading\":\"A\",\"pr\":\"#9\",\"was\":\"One.\",\"now\":\"Uno.\"},{\"heading\":\"A\",\"pr\":\"#10\",\"was\":\"Gone.\",\"now\":null},{\"heading\":\"B\",\"pr\":\"#9\",\"was\":null,\"now\":\"New.\"}],\"rule_changes\":[{\"pr\":\"#9\",\"file\":\"AGENTS.md\",\"headings\":[\"Ways\"]},{\"pr\":\"#10\",\"file\":\"AGENTS.md\",\"headings\":[\"Ways\"]},{\"pr\":\"#10\",\"file\":\"HARNESS.md\",\"headings\":[\"Harness\"]}]}"),
        "{json}"
    );
}

/// A PR is named once in each section, as a link whose text is its title.
/// Under it, SPEC.md lists its sentences, and the rules list each file once
/// with the headings that changed. What merged leaves out a PR named above.
#[test]
fn a_pr_is_named_once_in_each_section() {
    let repo = with_rules("named-once");
    repo.write("SPEC.md", "# A\n\nOne.\n\nGone.\n\n# B\n\nNew.\n\nNewer.\n");
    repo.write(
        "AGENTS.md",
        "# Agent+\n\nIntro.\n\n## Ways\n\nNew.\n\n## Other\n\nOther words.\n",
    );
    repo.write("HARNESS.md", "# Harness\n\nText.\n");
    repo.merge("Change things (#9)", 3, &CLEAN);
    repo.merge(
        "Quiet (#10)",
        2,
        &Recorded {
            issue: 6,
            pr: 10,
            ..CLEAN
        },
    );
    let report = repo.report();
    assert!(
        report.contains(
            "\n## SPEC.md\n\n### B\n\n- [Change things](https://github.com/o/r/pull/9)\n  - New.\n  - Newer.\n\n## Rules\n\n- [Change things](https://github.com/o/r/pull/9)\n  - `AGENTS.md`: Ways, Other\n  - `HARNESS.md`: Harness\n\n<details>\n<summary>Merged: 2, 1 of them above</summary>\n\n- [Quiet](https://github.com/o/r/pull/10)\n\n</details>\n"
        ),
        "{report}"
    );
    assert_eq!(report.matches("/pull/9)").count(), 2, "{report}");
    assert!(!report.contains("#9"), "{report}");
}

/// A commit with no record has no PR to name, so the report names the commit.
#[test]
fn a_change_with_no_record_names_its_commit() {
    let repo = with_rules("spec-unrecorded");
    repo.write("SPEC.md", "# A\n\nOne.\n");
    repo.commit("Push straight to main", 1);
    let head = repo.short("HEAD");
    let report = repo.report();
    assert!(
        report.contains(&format!(
            "\n## SPEC.md\n\n### A\n\n- `{head}`\n  - Removed: Gone.\n"
        )),
        "{report}"
    );
    assert!(!report.contains("## Rules"), "{report}");
}

/// Reflowing a paragraph changes no rule and no sentence.
#[test]
fn a_reflow_changes_nothing() {
    let repo = with_rules("reflow");
    repo.write("SPEC.md", "# A\n\nOne.\nGone.\n");
    repo.write(
        "AGENTS.md",
        "# Agent+\n\nIntro.\n\n## Ways\n\nOld.\n\n## Other\n\nSame\nwords here.\n",
    );
    repo.merge("Reflow (#9)", 2, &CLEAN);
    let report = repo.report();
    assert!(!report.contains("## SPEC.md"), "{report}");
    assert!(!report.contains("## Rules"), "{report}");
}

/// The comment for a report with a change ends at its checks, as any other
/// does, and asks nothing of its reader.
#[cfg(target_os = "linux")]
#[test]
fn nightly_ends_a_report_with_changes_at_its_checks() {
    let repo = with_rules("last-line");
    repo.write("SPEC.md", "# A\n\nOne.\n");
    // Nothing proves a sentence here, so the record proves none.
    let record = Recorded { proven: 0, ..CLEAN };
    repo.merge("Drop a sentence (#9)", 2, &record);
    repo.sync();
    let output = repo.xtask(&["nightly"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let comment = repo.comment();
    assert!(comment.contains("\n## SPEC.md\n"), "{comment}");
    assert!(comment.ends_with(CHECKS_PASSED), "{comment}");
}

/// An earlier report that asked for a reaction is a report like any other.
/// The next one starts after it, nothing reads its reactions, and nothing
/// lists it.
#[test]
fn the_report_reads_no_reactions() {
    let repo = Repo::new("reactions");
    let earlier = Recorded {
        issue: 1,
        pr: 2,
        ..CLEAN
    };
    repo.merge("Reported (#2)", 3, &earlier);
    let reported = repo.short("HEAD");
    repo.merge("Add a thing (#9)", 2, &CLEAN);
    repo.set_issues(REPORT_ISSUE);
    repo.set_report_comments(&[(
        "o",
        &format!(
            "# Nightly report for `{reported}`\n\nWords.\n\nMark this report read by reacting with :eyes:.\n"
        ),
    )]);
    let report = repo.report();
    assert!(report.contains("<summary>Merged: 1</summary>"), "{report}");
    assert!(!report.contains(&reported), "{report}");
    let calls = repo.calls();
    assert!(!calls.iter().any(|c| c.contains("reactions")), "{calls:?}");
}

/// A marked sentence is still a sentence of SPEC.md, and so is one that
/// shares its paragraph.
#[test]
fn a_change_to_a_marked_paragraph_is_listed() {
    let repo = with_rules("marked");
    repo.write("SPEC.md", "# A\n\nOne. *Proposed:* Later.\n\nGone.\n");
    repo.commit("Mark one", 30);
    repo.write("SPEC.md", "# A\n\nUno. *Proposed:* Later.\n\nGone.\n");
    repo.merge("Change a marked paragraph (#9)", 2, &CLEAN);
    let report = repo.report();
    assert!(
        report
            .contains("\n## SPEC.md\n\n### A\n\n- [Change a marked paragraph](https://github.com/o/r/pull/9)\n  - Changed:\n    - Was: One.\n    - Now: Uno.\n"),
        "{report}"
    );
}

/// Between its checks, the nightly job lets a bench that waits for the
/// activity lock go first. The journey's one step waits at a FIFO, so the test
/// knows the job holds the lock, and keeps the turnstile, as a bench does,
/// before the step ends. Mutation testing comes later, and writes
/// `mutants-calls` when it runs.
#[cfg(target_os = "linux")]
#[test]
fn nightly_lets_a_waiting_bench_go_between_its_checks() {
    let name = "bench-between";
    let bin = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("nightly")
        .join(name)
        .join("bin");
    let (ready, go) = (bin.join("ready"), bin.join("go"));
    let journey = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"meets\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/meet.sh\"\n";
    let meets = format!(
        "#!/bin/sh\necho > '{}'\nread -r _ < '{}'\n",
        ready.display(),
        go.display()
    );
    let repo = Repo::with(
        name,
        "fn main() {}\n",
        &[
            ("harness/journey.toml", journey),
            ("harness/journey/meet.sh", &meets),
        ],
    );
    repo.set_mutants("exit 0\n");
    repo.touch(&["ap"]);
    common::fifo(&ready);
    common::fifo(&go);
    let mut nightly = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("nightly")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    common::meet(&ready, false);
    let lock = |name: &str| {
        fs::OpenOptions::new()
            .write(true)
            .open(repo.root.join(".git/xtask").join(name))
            .unwrap()
    };
    let turnstile = lock("turnstile.lock");
    turnstile.lock().unwrap();
    common::meet(&go, true);
    let activity = lock("activity.lock");
    let (taken, held) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        activity.lock().unwrap();
        let _ = taken.send(activity);
    });
    let Ok(bench) = held.recv_timeout(common::LIMIT) else {
        let _ = nightly.kill();
        let _ = nightly.wait();
        panic!("the job kept the activity lock after the journey");
    };
    assert!(
        !repo.bin.join("mutants-calls").exists(),
        "mutation testing ran before the bench"
    );
    drop((bench, turnstile));
    assert!(nightly.wait().unwrap().code().is_some());
    assert!(repo.bin.join("mutants-calls").exists());
}
