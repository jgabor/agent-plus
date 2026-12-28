//! Runs `gate --sandbox` and `run --sandbox` against a fake `boat` on `PATH`,
//! which records each call and plays back the service's answers, in a
//! repository whose `origin` is a bare repository beside it. No test reaches
//! boat.dev, and none finds the real `boat` on `PATH`. A test with a second
//! machine has a fake `ssh` too, which runs the real script for that machine
//! here, with a fake of each program that would start a VM.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

#![cfg(target_os = "linux")]

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

mod common;
#[allow(dead_code, reason = "tests use only the JSON parser and value helpers")]
#[path = "../src/json.rs"]
mod json;

/// The fake `boat`. It records each call with its `BOAT_NO_UPDATE`, and
/// answers from the files beside it. A file whose name ends in the number of
/// the call, such as `fork-2` for the second fork, answers that call alone.
/// An `exec` records its process id, as `exec-1.pid` for the first, and waits
/// at the FIFO with its number, such as `hold-3`, if there is one. If there is
/// a script `there`, the `exec` first runs it with its arguments. The first
/// `exec` in a fork waits for the home directory, the second checks out
/// `HEAD`, and the third runs the command. A non-streaming `exec` is a
/// liveness probe, answered by `probe.*` and `hold-probe`. A `new` keeps a
/// copy of the file that it sends as `sent-setup`.
const BOAT: &str = r#"#!/bin/sh
d="$(dirname "$0")"
echo "${BOAT_NO_UPDATE-unset} $*" >> "$d/calls"
count() {
  n=$(($(cat "$d/$1.count" 2>/dev/null || echo 0) + 1))
  echo "$n" > "$d/$1.count"
}
answer() {
  if [ -f "$d/$1-$n" ]; then cat "$d/$1-$n"; else cat "$d/$1"; fi
}
maybe() {
  if [ -f "$d/$1-$n" ]; then cat "$d/$1-$n"; elif [ -f "$d/$1" ]; then cat "$d/$1"; else return 1; fi
}
case "$1" in
  status)
    if [ -p "$d/hold-status" ]; then read _ < "$d/hold-status"; fi
    if [ -f "$d/status.err" ]; then cat "$d/status.err" >&2; fi
    exit "$(cat "$d/status")" ;;
  list)
    count list
    if [ -p "$d/hold-list" ]; then read _ < "$d/hold-list"; fi
    answer list
    maybe list.err >&2
    exit "$(maybe list.status || echo 0)" ;;
  fork)
    count fork
    answer fork
    if [ -p "$d/hold-fork" ]; then read _ < "$d/hold-fork"; fi
    maybe fork.err >&2
    exit "$(answer fork.status)" ;;
  exec)
    case " $* " in
      *" --stream "*)
        count exec
        echo $$ > "$d/exec-$n.pid"
        printf '%s\n' "$@" > "$d/exec-$n.argv"
        if [ -f "$d/there" ]; then "$d/there" "$@" || exit; fi
        answer exec
        if [ -p "$d/hold-$n" ]; then read _ < "$d/hold-$n"; fi
        exit "$(answer exec.status)" ;;
      *)
        count probe
        if [ -p "$d/hold-probe" ]; then read _ < "$d/hold-probe"; fi
        maybe probe.err >&2
        exit "$(maybe probe.status || echo 0)" ;;
    esac ;;
  new)
    for a; do if [ "$prev" = --file ]; then cp "${a#*=}" "$d/sent-setup"; fi; prev=$a; done
    echo '{"event":"created","id":"bx_new"}'
    echo '{"event":"ready","id":"bx_new","state":"ready"}' ;;
  stop)
    if [ "$3" = --status ]; then
      echo "{\"id\":\"$2\",\"stop\":{\"id\":\"$4\",\"status\":\"completed\"}}"
    else
      echo "{\"id\":\"$2\",\"operation\":{\"id\":\"stop_1\",\"status\":\"pending\"},\"status\":\"stopping\"}"
    fi ;;
  rename)
    exit 0 ;;
  delete)
    if [ -p "$d/hold-delete" ]; then read _ < "$d/hold-delete"; fi
    exit "$(cat "$d/delete.status" 2>/dev/null || echo 0)" ;;
  *) echo "unexpected boat call: $*" >&2; exit 3 ;;
esac
"#;

/// Two stopped sandboxes have the warm sandbox's name, and the newer one is
/// warm. Neither the one with another name nor the running one counts. The
/// warm one's `setup` label is [`SETUP_BLOB`], which [`Repo::list`] replaces
/// with the blob id of the setup script at `HEAD`.
const LIST: &str = r#"{"pageInfo":{"hasMore":false,"limit":200,"nextCursor":null},"sandboxes":[
{"id":"bx_other","name":"something-else","state":"stopped","createdAt":"2026-12-08T10:00:00.000Z","labels":{}},
{"id":"bx_old","name":"agent-plus-warm","state":"stopped","createdAt":"2026-12-07T03:00:00.000Z","labels":{"setup":"0000000000000000000000000000000000000000"}},
{"id":"bx_warm","name":"agent-plus-warm","state":"stopped","createdAt":"2026-12-08T03:00:00.000Z","labels":{"setup":"SETUP_BLOB"}},
{"id":"bx_building","name":"agent-plus-warm","state":"running","createdAt":"2026-12-08T09:00:00.000Z"}]}
"#;

/// The script that sets the warm sandbox up, and what [`LIST`] says in its
/// place until [`Repo::list`] puts the script's blob id there.
const SETUP: &str = "harness/sandbox/setup.sh";
const SETUP_BLOB: &str = "SETUP_BLOB";

const FORK: &str = r#"{"event":"created","id":"bx_fork"}
{"event":"state","id":"bx_fork","state":"provisioning"}
{"event":"state","id":"bx_fork","state":"ready"}
{"event":"ready","id":"bx_fork","state":"ready","url":"https://box.example"}
"#;

/// The command's output in the fork, in chunks that split its lines.
const PRINTED: &str = r#"{"processId":7,"stderrOffset":0,"stdoutOffset":0,"type":"attached"}
{"data":"pass flo","nextOffset":8,"type":"stdout"}
{"data":"ors\n","nextOffset":12,"type":"stdout"}
{"data":"lint: it said \"no\"\n","nextOffset":19,"type":"stderr"}
{"data":"fail lint\n","nextOffset":22,"type":"stdout"}
"#;

/// What a lost fork says, as `boat` 1.0.129 said it.
const LOST: &str = r#"{"error":"box_direct_failed","message":"HTTP error! status: 404","stderrOffset":0,"stdoutOffset":22,"type":"error"}
"#;

struct Repo {
    root: PathBuf,
    bin: PathBuf,
    temp: PathBuf,
}

impl Repo {
    /// A workspace on branch `1-work`, which is pushed to `origin`, as `main`
    /// is, with the fake `boat` set to fork the warm sandbox, check out `HEAD`
    /// there, and print [`PRINTED`] there, then exit 0.
    fn new(name: &str) -> Repo {
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("sandbox")
            .join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let repo = Repo {
            root: parent.join("repo"),
            bin: parent.join("bin"),
            temp: parent.join("temp"),
        };
        fs::create_dir_all(&repo.bin).unwrap();
        fs::create_dir_all(repo.temp.join("home")).unwrap();
        common::write_tool(&repo.bin.join("boat"), BOAT);
        repo.answer("status", "0\n");
        repo.answer("fork", FORK);
        repo.answer("fork.status", "0\n");
        repo.answer("exec-1", &common::exited(0));
        repo.answer("exec-2", &common::exited(0));
        repo.answer("exec", &format!("{PRINTED}{}", common::exited(0)));
        repo.answer("exec.status", "0\n");
        common::write(
            &repo.root,
            "Cargo.toml",
            "[workspace]\nmembers = []\nresolver = \"3\"\n",
        );
        common::write(&repo.root, ".gitignore", "/target\n");
        common::write(&repo.root, SETUP, "#!/bin/sh\n");
        let origin = parent.join("origin.git");
        let origin = origin.to_str().unwrap();
        repo.git(&["init", "-q", "--bare", "-b", "main", origin]);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["remote", "add", "origin", origin]);
        repo.commit("Start");
        repo.git(&["push", "-q", "origin", "main"]);
        repo.git(&["fetch", "-q", "origin"]);
        repo.git(&["switch", "-q", "-c", "1-work"]);
        common::write(&repo.root, "work.txt", "work\n");
        repo.commit("Work");
        repo.git(&["push", "-q", "origin", "1-work"]);
        repo.answer("list", &repo.list());
        repo
    }

    /// [`LIST`], with the warm sandbox set up by the script at `HEAD`.
    fn list(&self) -> String {
        let blob = self.git(&["rev-parse", &format!("HEAD:{SETUP}")]);
        LIST.replace(SETUP_BLOB, &blob)
    }

    /// Sets the fake `boat`'s answer `name`.
    fn answer(&self, name: &str, content: &str) {
        fs::write(self.bin.join(name), content).unwrap();
    }

    /// A command with a `PATH` that finds the fake `boat` first, and no other
    /// `boat`, and a `HOME` of its own, where no `boat` is signed in.
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env("PATH", without_boat(Some(&self.bin)))
            .env("HOME", self.temp.join("home"))
            .env("RUSTUP_HOME", common::rustup_home())
            .env("CARGO_HOME", common::cargo_home())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env_remove("BOAT_NO_UPDATE")
            .env_remove("XTASK_MERGE_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_CALL_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_STATUS_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_READY_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_CREATED_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_PROBE_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_SETTLE_TIMEOUT_SECONDS")
            .env_remove("XTASK_SANDBOX_SILENCE_SECONDS")
            .env_remove("XTASK_SANDBOX_FALLBACK_SECONDS")
            .env_remove("XTASK_NIGHTLY_SECONDS")
            .env_remove("XTASK_FUZZ_SECONDS")
            .env_remove("XTASK_MUTATION_SECONDS")
            .env_remove("XTASK_ACTIVITY_HELD")
            .env_remove("XTASK_PLACE_HELD")
            .env_remove("XTASK_PLACES")
            .env_remove("CARGO_TARGET_DIR");
        command
    }

    fn xtask(&self, args: &[&str]) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_xtask"));
        command.args(args);
        command
    }

    fn git(&self, args: &[&str]) -> String {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output).trim().to_string()
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// Each call to the fake `boat`, as `BOAT_NO_UPDATE` and the arguments.
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.bin.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// How the call that checks out `HEAD` in the fork ends: with `HEAD`,
    /// and `origin/main` to compare it with.
    fn checkout(&self) -> String {
        let head = self.git(&["rev-parse", "HEAD"]);
        let base = self.git(&["rev-parse", "origin/main"]);
        format!(" sh {head} {base}")
    }

    /// The process id of the `exec` call `n`, once it has run so far.
    fn exec_pid(&self, n: u32) -> String {
        let pid = fs::read_to_string(self.bin.join(format!("exec-{n}.pid"))).unwrap();
        pid.trim().to_string()
    }

    /// Whether this run took a place, a lock, or a target directory here, or
    /// left any file behind in `.git/xtask` other than `sandbox.log`.
    fn took_anything_here(&self) -> bool {
        let other_xtask_file = fs::read_dir(self.root.join(".git/xtask"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.file_name() != "sandbox.log");
        other_xtask_file || self.root.join("target").exists()
    }
}

/// `first`, then the toolchain and the caller's `PATH`, with no directory
/// that holds a `boat`.
fn without_boat(first: Option<&Path>) -> OsString {
    let path = common::path(&[]);
    let others = env::split_paths(&path).filter(|dir| !dir.join("boat").exists());
    let dirs = first.map(Path::to_path_buf).into_iter().chain(others);
    env::join_paths(dirs).expect("no directory on PATH holds a colon")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_gate_in_a_fork_prints_what_it_printed_there_and_ends_as_it_ended() {
    common::each(&[0, 1, 2], |&code| {
        let repo = Repo::new(&format!("gate-{code}"));
        repo.answer("exec", &format!("{PRINTED}{}", common::exited(code)));
        let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(i32::from(code)), "{said}");
        assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");
        assert!(said.contains("lint: it said \"no\"\n"), "{said}");
        common::assert_boat_calls(
            repo.calls(),
            &[
                "status --check",
                "list --filter s --json",
                "fork bx_warm --no-env --no-snapshots --ttl 4200 --wait --json",
                "exec bx_fork --timeout 0 --stream --json -- sh -c ",
                "exec bx_fork --timeout 0 --stream --json -- sh -c ",
                "exec bx_fork --timeout 0 --stream --json -- sh -c ",
                "delete bx_fork --yes --json",
            ],
        );
        let calls = repo.calls();
        assert!(calls[4].ends_with(&repo.checkout()), "{}", calls[4]);
        assert!(calls[5].ends_with(" sh gate"), "{}", calls[5]);
        assert!(!repo.took_anything_here(), "{said}");
    });
}

#[test]
fn a_run_in_a_fork_runs_xtask_run_there() {
    let repo = Repo::new("run");
    repo.answer("exec", &format!("{PRINTED}{}", common::exited(1)));
    let output = repo
        .xtask(&["run", "--sandbox", "cargo", "test", "--workspace"])
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");
    common::assert_boat_calls(
        repo.calls(),
        &[
            "status --check",
            "list --filter s --json",
            "fork bx_warm ",
            "exec bx_fork ",
            "exec bx_fork ",
            "exec bx_fork ",
            "delete bx_fork --yes --json",
        ],
    );
    let calls = repo.calls();
    assert!(calls[4].ends_with(&repo.checkout()), "{}", calls[4]);
    let command = " sh run cargo test --workspace";
    assert!(calls[5].ends_with(command), "{}", calls[5]);
    assert!(!repo.took_anything_here(), "{said}");
}

#[test]
fn a_worktree_with_changes_is_refused_before_any_fork() {
    common::each(&["changed", "untracked"], |&change| {
        let repo = Repo::new(&format!("refused-{change}"));
        let file = if change == "changed" {
            "work.txt"
        } else {
            "new.txt"
        };
        common::write(&repo.root, file, "more\n");
        let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{said}");
        assert!(said.contains("commit and push them first"), "{said}");
        common::assert_boat_calls(repo.calls(), &[]);
    });
}

#[test]
fn a_head_that_github_doesnt_have_is_refused_before_any_fork() {
    let repo = Repo::new("refused-unpushed");
    common::write(&repo.root, "work.txt", "more\n");
    repo.commit("More");
    let output = repo
        .xtask(&["run", "--sandbox", "cargo", "test"])
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains("push it first"), "{said}");
    common::assert_boat_calls(repo.calls(), &[]);
}

#[test]
fn a_command_that_runs_out_of_the_sandbox_timeout_fails_and_doesnt_run_here() {
    let repo = Repo::new("timeout");
    // The command prints, and runs on.
    repo.answer("exec", PRINTED);
    common::fifo(&repo.bin.join("hold-3"));
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .env("XTASK_SANDBOX_TIMEOUT_SECONDS", "1")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("1 second timeout"), "{said}");
    assert!(!stdout(&output).contains("here"), "{said}");
    // The timeout can stop the command's `boat exec` before it records its
    // call, so only the calls around it are certain.
    let calls = (repo.calls().into_iter())
        .filter(|call| !call.starts_with("1 exec bx_fork "))
        .collect();
    common::assert_boat_calls(
        calls,
        &[
            "status --check",
            "list --filter s --json",
            "fork bx_warm --no-env --no-snapshots --ttl 601 --wait --json",
            "delete bx_fork --yes --json",
        ],
    );
    // Or before it records its process id, or while it writes it.
    if let Ok(exec) = fs::read_to_string(repo.bin.join("exec-3.pid"))
        && !exec.trim().is_empty()
    {
        let exec = exec.trim();
        assert!(!common::running(exec), "`boat exec` outlived its timeout");
    }
}

#[test]
fn sandbox_timeout_is_independent_of_merge_timeout_and_clamps_zero() {
    let repo = Repo::new("timeout-independent");
    let output = repo
        .xtask(&["gate", "--sandbox"])
        .env("XTASK_MERGE_TIMEOUT_SECONDS", "1")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(
        repo.calls().iter().any(|call| {
            call == "1 fork bx_warm --no-env --no-snapshots --ttl 4200 --wait --json"
        }),
        "{:?}",
        repo.calls()
    );

    let repo = Repo::new("timeout-clamp-zero");
    repo.answer("exec", PRINTED);
    common::fifo(&repo.bin.join("hold-3"));
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .env("XTASK_SANDBOX_TIMEOUT_SECONDS", "0")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("1 second timeout"), "{said}");
    assert!(!stdout(&output).contains("here"), "{said}");
    assert!(
        repo.calls().iter().any(|call| {
            call == "1 fork bx_warm --no-env --no-snapshots --ttl 601 --wait --json"
        }),
        "{:?}",
        repo.calls()
    );
}

#[test]
fn a_fork_is_deleted_when_xtask_is_killed_while_its_command_runs() {
    let repo = Repo::new("killed");
    // The command prints, and runs on.
    repo.answer("exec", PRINTED);
    common::fifo(&repo.bin.join("hold-3"));
    let mut xtask = repo
        .xtask(&["gate", "--sandbox"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(xtask.stdout.take().unwrap());
    let xtask = common::Ends(xtask);
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, "pass floors\n");
    // The `exec` recorded its process id before it printed.
    let _exec = common::Killed(repo.exec_pid(3));
    let killed = Command::new("kill")
        .args(["-KILL", &xtask.0.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    common::wait_until("the fork outlived its xtask", || {
        repo.calls()
            .last()
            .is_some_and(|call| call == "1 delete bx_fork --yes --json")
    });
}

/// Runs `run --sandbox sh -c 'echo here'`, and asserts that it said why on
/// stderr, ran here, and passed.
fn assert_runs_here(repo: &Repo, path: OsString, why: &str) -> String {
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .env("PATH", path)
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(stdout(&output).ends_with("here\n"), "{said}");
    assert!(said.contains(why), "{said}");
    said
}

#[test]
fn without_boat_the_command_runs_here() {
    let repo = Repo::new("no-boat");
    assert_runs_here(&repo, without_boat(None), "no `boat` on PATH");
    common::assert_boat_calls(repo.calls(), &[]);
}

/// `sudo` is setuid root. It says that this flag is why it isn't root, before
/// it asks for a password or runs anything, and `true` would change nothing.
#[test]
fn a_command_that_runs_here_cant_gain_privileges() {
    common::each(&[&["run"][..], &["run", "--sandbox"]], |&run| {
        let repo = Repo::new(&format!("no-root-{}", run.len()));
        let output = repo
            .xtask(&[run, &["sudo", "-n", "true"]].concat())
            .env("PATH", without_boat(None))
            .output()
            .unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{said}");
        assert!(said.contains("no new privileges"), "{said}");
    });
}

/// After a fallback, `--sandbox` commands skip boat.dev for a while. This one
/// has nowhere else to run, so it tries boat.dev again.
#[test]
fn a_sandbox_only_command_fails_with_a_message_in_place_of_running_here() {
    let repo = Repo::new("sandbox-only");
    let head = repo.git(&["rev-parse", "HEAD"]);
    let command = ["run", "--sandbox-only", "sh", "-c", "echo here"];
    repo.answer("status", "1\n");
    for flags in [&command[..1], &["run", "--sandbox"]] {
        let output = repo.xtask(&[flags, &command[1..]].concat()).output();
        let output = output.unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{said}");
        assert_eq!(stdout(&output), "", "{said}");
        assert!(said.contains("signed in"), "{said}");
        assert!(said.contains("`--sandbox-only` never runs"), "{said}");
        assert!(!said.contains("runs here"), "{said}");
    }
    common::assert_boat_calls(repo.calls(), &["status --check", "status --check"]);

    repo.answer("status", "0\n");
    let output = repo.xtask(&command).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");

    let records = sandbox_records(&repo);
    let on: Vec<_> = (records.iter())
        .map(|record| record.get("on").and_then(json::Json::as_str))
        .collect();
    assert_eq!(on, [Some("nowhere"), Some("nowhere"), Some("boat.dev")]);
    let reason = records[0].get("reason").and_then(json::Json::as_str);
    assert!(reason.unwrap().contains("signed in"), "{records:?}");
    assert_record(&records[2], Some("bx_fork"), &command, &head, 0, false);
}

/// In the sandbox, `run` would keep the command from root, as it does here.
#[test]
fn a_sandbox_only_command_runs_there_without_xtask() {
    let repo = Repo::new("sandbox-only-there");
    let print = "echo \"$CARGO_INCREMENTAL $1 ${PWD##*/}\"";
    let command = [
        "run",
        "--sandbox-only",
        "sh",
        "-c",
        print,
        "sh",
        "two words",
    ];
    let output = repo.xtask(&command).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    fs::create_dir_all(repo.temp.join("home/agent-plus")).unwrap();
    let argv = fs::read_to_string(repo.bin.join("exec-3.argv")).unwrap();
    let there = repo
        .command("sh")
        .args(argv.lines().skip_while(|arg| *arg != "-c"))
        .env_remove("CARGO_INCREMENTAL")
        .output()
        .unwrap();
    let said = stderr(&there);
    assert_eq!(stdout(&there), "0 two words agent-plus\n", "{said}");
}

#[test]
fn a_sandbox_only_run_needs_a_command() {
    let repo = Repo::new("sandbox-only-nothing");
    let output = repo.xtask(&["run", "--sandbox-only"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{said}");
    assert!(said.contains("needs a command"), "{said}");
    common::assert_boat_calls(repo.calls(), &[]);
}

#[test]
fn when_boat_isnt_signed_in_the_command_runs_here() {
    let repo = Repo::new("signed-out");
    repo.answer("status", "1\n");
    assert_runs_here(&repo, without_boat(Some(&repo.bin)), "signed in");
    common::assert_boat_calls(repo.calls(), &["status --check"]);
}

#[test]
fn without_a_warm_sandbox_the_command_runs_here() {
    let repo = Repo::new("no-warm");
    repo.answer(
        "list",
        &repo
            .list()
            .replace(
                "\"bx_old\",\"name\":\"agent-plus-warm\"",
                "\"bx_old\",\"name\":\"x\"",
            )
            .replace(
                "\"bx_warm\",\"name\":\"agent-plus-warm\"",
                "\"bx_warm\",\"name\":\"y\"",
            ),
    );
    assert_runs_here(&repo, without_boat(Some(&repo.bin)), "agent-plus-warm");
    common::assert_boat_calls(repo.calls(), &["status --check", "list --filter s --json"]);
}

#[test]
fn a_warm_sandbox_set_up_by_another_script_forks_nothing_and_the_command_runs_here() {
    let repo = Repo::new("other-setup");
    let why = "bx_warm wasn't set up with HEAD's harness/sandbox/setup.sh";
    let blob = repo.git(&["rev-parse", &format!("HEAD:{SETUP}")]);
    let other_label = repo.list().replace(&blob, &"1".repeat(40));
    let no_label = repo
        .list()
        .replace(&format!("{{\"setup\":\"{blob}\"}}"), "{}");
    assert_ne!(no_label, repo.list());
    for list in [other_label, no_label] {
        repo.answer("list", &list);
        fs::remove_file(repo.bin.join("calls")).ok();
        assert_runs_here(&repo, without_boat(Some(&repo.bin)), why);
        common::assert_boat_calls(repo.calls(), &["status --check", "list --filter s --json"]);
    }

    // A HEAD that changes the script falls back from the warm sandbox that the
    // script before it set up.
    repo.answer("list", &repo.list());
    common::write(&repo.root, SETUP, "#!/bin/sh\napt-get install -y ffmpeg\n");
    repo.commit("Change the setup");
    repo.git(&["push", "-q", "origin", "1-work"]);
    fs::remove_file(repo.bin.join("calls")).ok();
    assert_runs_here(&repo, without_boat(Some(&repo.bin)), why);
    common::assert_boat_calls(repo.calls(), &["status --check", "list --filter s --json"]);

    // It depends on HEAD alone, so it starts no time of skipping boat.dev,
    // and the next command whose script set the warm sandbox up forks it.
    let record = repo.root.join(".git/xtask/sandbox-fallback");
    assert!(!record.exists(), "a setup mismatch recorded a fallback");
    repo.answer("list", &repo.list());
    let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");
}

#[test]
fn after_three_tries_to_fork_fail_the_command_runs_here() {
    let repo = Repo::new("forks-fail");
    for n in 1..=3 {
        repo.answer(
            &format!("list-{n}"),
            &repo.list().replace("bx_warm", &format!("bx_warm{n}")),
        );
        repo.answer(&format!("fork.status-{n}"), "1\n");
    }
    let refused =
        "{\"code\":\"no_ready_machine\",\"error\":\"no machine is ready\",\"event\":\"error\"}\n";
    repo.answer("fork", refused);
    // The second try made a fork before it failed.
    repo.answer(
        "fork-2",
        &format!("{{\"event\":\"created\",\"id\":\"bx_lost\"}}\n{refused}"),
    );
    let said = assert_runs_here(&repo, without_boat(Some(&repo.bin)), "3 tries");
    assert!(said.contains("no machine is ready"), "{said}");
    common::assert_boat_calls(
        repo.calls(),
        &[
            "status --check",
            "list --filter s --json",
            "fork bx_warm1 ",
            "list --filter s --json",
            "fork bx_warm2 ",
            "delete bx_lost --yes --json",
            "list --filter s --json",
            "fork bx_warm3 ",
        ],
    );
}

#[test]
fn a_fork_lost_before_its_command_ends_is_deleted_and_the_command_runs_here() {
    let repo = Repo::new("lost");
    repo.answer("exec", &format!("{PRINTED}{LOST}"));
    repo.answer("exec.status", "1\n");
    let said = assert_runs_here(&repo, without_boat(Some(&repo.bin)), "lost");
    assert!(said.contains("HTTP error! status: 404"), "{said}");
    common::assert_boat_calls(
        repo.calls(),
        &[
            "status --check",
            "list --filter s --json",
            "fork bx_warm ",
            "exec bx_fork ",
            "exec bx_fork ",
            "exec bx_fork ",
            "delete bx_fork --yes --json",
        ],
    );
}

#[test]
fn a_fork_that_cant_check_out_head_is_deleted_and_the_command_runs_here() {
    let repo = Repo::new("no-checkout");
    let refused = "{\"data\":\"fatal: not a git repository\\n\",\"type\":\"stderr\"}\n";
    repo.answer("exec-2", &format!("{refused}{}", common::exited(128)));
    repo.answer("exec.status-2", "128\n");
    let said = assert_runs_here(&repo, without_boat(Some(&repo.bin)), "checkout of HEAD");
    assert!(said.contains("fatal: not a git repository\n"), "{said}");
    common::assert_boat_calls(
        repo.calls(),
        &[
            "status --check",
            "list --filter s --json",
            "fork bx_warm ",
            "exec bx_fork ",
            "exec bx_fork ",
            "delete bx_fork --yes --json",
        ],
    );
}

/// What each `exec` in the fork does in the test below, in the mount namespace
/// that the test runs `xtask` in. The checkout and the gate say what is
/// mounted at the home directory as they start, and any other command runs.
const THERE: &str = r#"#!/bin/sh
d="$(dirname "$0")"
while [ "$1" != -- ]; do shift; done
shift
case "$*" in
  *"git fetch"*) findmnt -no SOURCE --target "$HOME" > "$d/checkout-home" ;;
  *" sh gate") findmnt -no SOURCE --target "$HOME" > "$d/gate-home" ;;
  *) "$@" ;;
esac
"#;

/// Moves the home directory's mount away, as a fork does, in place of the
/// sleep between two looks at it, so the move always comes after a look that
/// found the mount. As in a fork, a mount of the same file system stays below
/// the home directory.
const MOVES: &str = r#"#!/bin/sh
set -e
mount --move "$HOME" "$RETIRED"
mkdir -p "$HOME/.cargo"
mount -t tmpfs ascii-lazyfs "$HOME/.cargo"
"#;

#[test]
fn a_command_in_a_fork_starts_only_once_the_home_directory_has_moved() {
    let repo = Repo::new("settles");
    common::write_tool(&repo.bin.join("there"), THERE);
    common::write_tool(&repo.bin.join("sleep"), MOVES);
    let retired = repo.temp.join("retired");
    fs::create_dir_all(&retired).unwrap();
    let output = repo
        .command("unshare")
        .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
        .arg("mount -t tmpfs ascii-lazyfs \"$HOME\" && exec \"$@\"")
        .args(["sh", env!("CARGO_BIN_EXE_xtask"), "gate", "--sandbox"])
        .env("RETIRED", &retired)
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    for step in ["checkout", "gate"] {
        let home = fs::read_to_string(repo.bin.join(format!("{step}-home"))).unwrap();
        assert!(
            !home.starts_with("ascii-lazyfs"),
            "the {step} started before the home directory moved: {home}"
        );
    }
}

#[test]
fn a_fork_whose_home_directory_keeps_moving_is_deleted_and_the_command_runs_here() {
    let repo = Repo::new("never-settles");
    common::fifo(&repo.bin.join("hold-1"));
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .env("XTASK_SANDBOX_SETTLE_TIMEOUT_SECONDS", "1")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(stdout(&output).ends_with("here\n"), "{said}");
    let why = "the wait for the home directory in bx_fork took over 1 seconds";
    assert!(said.contains(why), "{said}");
    let calls = repo.calls();
    // The limit can stop the wait before it records its call, but nothing
    // else runs in the fork.
    assert!(
        !calls.iter().any(|call| call.contains("git fetch")),
        "{calls:#?}"
    );
    assert!(
        !calls.iter().any(|call| call.contains("cargo xtask")),
        "{calls:#?}"
    );
    assert_eq!(
        calls.last().map(String::as_str),
        Some("1 delete bx_fork --yes --json"),
        "{calls:#?}"
    );
}

/// The gate here stops at its first check of the tools, because it can't
/// run `RUSTC`, which no other step runs.
#[test]
fn a_gate_that_no_sandbox_runs_is_the_gate_here() {
    let repo = Repo::new("gate-here");
    repo.answer("status", "1\n");
    let output = repo
        .xtask(&["gate", "--sandbox"])
        .env("RUSTC", "no-such-rustc")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{said}");
    let why = said.find("signed in").expect(&said);
    let here = said.find("couldn't run `no-such-rustc`").expect(&said);
    assert!(why < here, "{said}");
}

#[test]
fn an_error_a_retry_cant_fix_falls_back_after_one_try() {
    let cases = [
        (
            "sign-in",
            "{\"code\":\"unauthorized\",\"error\":\"HTTP 401: sign-in expired\",\"event\":\"error\"}\n",
            "sign-in expired",
        ),
        (
            "payment",
            "{\"code\":\"payment_required\",\"error\":\"HTTP 402: payment cancelled\",\"event\":\"error\"}\n",
            "payment cancelled",
        ),
        (
            "plan",
            "{\"code\":\"plan_limit\",\"error\":\"your plan does not allow sandboxes\",\"event\":\"error\"}\n",
            "plan",
        ),
        (
            "permission",
            "{\"code\":\"forbidden\",\"error\":\"HTTP 403: permission denied\",\"event\":\"error\"}\n",
            "permission denied",
        ),
        (
            "unknown",
            "{\"code\":\"other\",\"error\":\"something unexpected\",\"event\":\"error\"}\n",
            "something unexpected",
        ),
    ];
    common::each(&cases, |&(name, refused, expected)| {
        let repo = Repo::new(&format!("permanent-{name}"));
        repo.answer("fork", refused);
        repo.answer("fork.status", "1\n");
        let said = assert_runs_here(&repo, without_boat(Some(&repo.bin)), expected);
        assert!(!said.contains("try 2"), "{said}");
        common::assert_boat_calls(
            repo.calls(),
            &["status --check", "list --filter s --json", "fork bx_warm "],
        );
    });
}

#[test]
fn a_transient_error_is_tried_again_and_recovers_when_it_passes() {
    let cases = [
        ("busy", "HTTP 503 Service Unavailable\n"),
        ("connection", "error: connection reset by peer\n"),
    ];
    common::each(&cases, |&(name, err)| {
        let repo = Repo::new(&format!("transient-{name}"));
        repo.answer("fork-1", "");
        repo.answer("fork.err-1", err);
        repo.answer("fork.status-1", "1\n");
        let output = repo
            .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
            .output()
            .unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{said}");
        assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");
        assert!(said.contains("try 1 of 3"), "{said}");
        common::assert_boat_calls(
            repo.calls(),
            &[
                "status --check",
                "list --filter s --json",
                "fork bx_warm ",
                "list --filter s --json",
                "fork bx_warm ",
                "exec bx_fork ",
                "exec bx_fork ",
                "exec bx_fork ",
                "delete bx_fork --yes --json",
            ],
        );
    });
}

#[test]
fn after_a_fallback_later_commands_run_here_at_once_for_thirty_minutes() {
    let repo = Repo::new("cooldown");
    repo.answer("status", "1\n");
    assert_runs_here(&repo, without_boat(Some(&repo.bin)), "signed in");
    assert_eq!(repo.calls().len(), 1);

    // A second worktree of the same repository skips boat.dev immediately and
    // says on stderr why and since when.
    let worktree = repo.temp.join("worktree-2");
    repo.git(&["worktree", "add", "-q", worktree.to_str().unwrap(), "HEAD"]);
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(stdout(&output).ends_with("here\n"), "{said}");
    assert!(said.contains("signed in"), "{said}");
    assert!(said.contains("since 20"), "{said}");
    assert_eq!(repo.calls().len(), 1, "skipped command called boat");

    // 29 minutes later, it still runs locally without calling boat.dev.
    let record = repo.root.join(".git/xtask/sandbox-fallback");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let write_since = |since: u64| {
        let body = format!("{{\"since\":{since},\"why\":\"boat isn't signed in\"}}\n");
        fs::write(&record, body).unwrap();
    };
    write_since(now - 29 * 60);
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(repo.calls().len(), 1, "still inside the 30 minute window");

    // Past 30 minutes, the next command tries boat.dev again.
    write_since(now - 31 * 60);
    repo.answer("status", "0\n");
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");
    assert!(
        repo.calls().len() > 1,
        "expected boat.dev to be tried again"
    );
    assert!(
        !record.exists(),
        "successful try clears the fallback record"
    );
}

/// The system's `timeout`, called as `timeout -s KILL LIMIT <command>`, which
/// gives the command 1 second in place of `LIMIT`, so that only a fork's
/// delete has a short limit. It ends with `KILLED` for a command that ran out
/// of time: GNU's `timeout` says 137, and uutils' 0.10, which Ubuntu 26.04
/// has, says 124.
const TIMEOUT: &str = r#"#!/bin/sh
if [ "$1 $2 $3" != "-s KILL LIMIT" ]; then exit 125; fi
shift 3
"$(PATH="${PATH#*:}" command -v timeout)" -s KILL 1 "$@"
status=$?
case "$status" in 124 | 137) exit KILLED ;; esac
exit "$status"
"#;

#[test]
fn a_hung_boat_call_before_or_after_the_command_times_out_and_falls_back() {
    // Each case shortens the limit of the call that hangs, and of no call
    // before it, so that a slow start of the fake can't end another call first.
    // A fork's is what is left once its id is printed, and `TIMEOUT` shortens
    // a delete's.
    let cases = [
        (
            "status",
            "status --check",
            "hold-status",
            Some("XTASK_SANDBOX_STATUS_TIMEOUT_SECONDS"),
        ),
        (
            "list",
            "list --filter s --json",
            "hold-list",
            Some("XTASK_SANDBOX_CALL_TIMEOUT_SECONDS"),
        ),
        (
            "fork",
            "fork",
            "hold-fork",
            Some("XTASK_SANDBOX_CREATED_TIMEOUT_SECONDS"),
        ),
        ("delete", "delete bx_fork", "hold-delete", None),
        ("delete-124", "delete bx_fork", "hold-delete", None),
    ];
    let limit = common::LIMIT.as_secs().to_string();
    common::each(&cases, |&(name, hung, hold, short)| {
        let repo = Repo::new(&format!("hung-{name}"));
        common::fifo(&repo.bin.join(hold));
        if name == "fork" {
            repo.answer("fork", "{\"event\":\"created\",\"id\":\"bx_fork\"}\n");
        }
        if name.starts_with("delete") {
            let killed = if name == "delete-124" { "124" } else { "137" };
            let timeout = TIMEOUT.replace("LIMIT", &limit).replace("KILLED", killed);
            common::write_tool(&repo.bin.join("timeout"), &timeout);
            repo.answer("exec", &format!("{PRINTED}{LOST}"));
            repo.answer("exec.status", "1\n");
        }
        let mut command = repo.xtask(&["run", "--sandbox", "sh", "-c", "echo here"]);
        command
            .env("XTASK_SANDBOX_STATUS_TIMEOUT_SECONDS", &limit)
            .env("XTASK_SANDBOX_CALL_TIMEOUT_SECONDS", &limit)
            .env("XTASK_SANDBOX_READY_TIMEOUT_SECONDS", &limit);
        if let Some(short) = short {
            command.env(short, "1");
        }
        let output = command.output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{said}");
        assert!(stdout(&output).ends_with("here\n"), "{said}");
        // Each names its own limit, and what shortens a fork's or a delete's
        // here leaves that as it was.
        let named = if matches!(name, "status" | "list") {
            "1"
        } else {
            &limit
        };
        let why = format!("`boat {hung}` timed out after {named} seconds");
        assert!(said.contains(&why), "{said}");
        assert!(!said.contains("try 2"), "{said}");
        if name == "fork" {
            // A fork created before hanging is still deleted by the guard.
            let calls = repo.calls();
            let deleted = calls.iter().any(|c| c == "1 delete bx_fork --yes --json");
            assert!(deleted, "{calls:?}");
        }
    });
}

#[test]
fn a_service_that_stops_answering_during_a_fork_falls_back_before_the_sandbox_timeout() {
    common::each(&["fails", "hangs"], |&mode| {
        let repo = Repo::new(&format!("silent-{mode}"));
        repo.answer("exec", PRINTED);
        common::fifo(&repo.bin.join("hold-3"));
        let mut command = repo.xtask(&["run", "--sandbox", "sh", "-c", "echo here"]);
        command
            .env("XTASK_SANDBOX_TIMEOUT_SECONDS", "60")
            .env("XTASK_SANDBOX_SILENCE_SECONDS", "1");
        if mode == "fails" {
            repo.answer("probe.status", "1\n");
            repo.answer("probe.err", "HTTP 503 Service Unavailable\n");
        } else {
            common::fifo(&repo.bin.join("hold-probe"));
            command.env("XTASK_SANDBOX_PROBE_TIMEOUT_SECONDS", "1");
        }
        let output = command.output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{said}");
        assert!(stdout(&output).ends_with("here\n"), "{said}");
        assert!(said.contains("lost"), "{said}");
        let calls = repo.calls();
        assert!(
            calls
                .iter()
                .any(|call| call == "1 delete bx_fork --yes --json"),
            "{calls:?}"
        );
    });
}

/// How many liveness probes ran after the fork's command `exec` started.
fn probes_during_command(repo: &Repo) -> usize {
    let calls = repo.calls();
    let Some(command) = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call.contains(" --stream "))
        .nth(2)
        .map(|(i, _)| i)
    else {
        return 0;
    };
    calls[command + 1..]
        .iter()
        .filter(|call| call.starts_with("1 exec bx_fork --timeout ") && call.ends_with(" -- true"))
        .count()
}

#[test]
fn a_command_that_the_gate_keeps_busy_still_gets_the_sandbox_timeout() {
    common::each(&["probe", "timeout"], |&mode| {
        let repo = Repo::new(&format!("busy-gate-{mode}"));
        common::fifo(&repo.bin.join("hold-3"));
        // The probe succeeds, showing the service and fork are alive while the
        // command is busy without printing.
        repo.answer("probe.status", "0\n");
        if mode == "probe" {
            let mut child = repo
                .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
                .env("XTASK_SANDBOX_TIMEOUT_SECONDS", "60")
                .env("XTASK_SANDBOX_SILENCE_SECONDS", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut out = child.stdout.take().unwrap();
            let mut err = child.stderr.take().unwrap();
            let mut xtask = common::Ends(child);
            // Wait for two probes after the command starts: the second proves
            // the first succeeded without falling back or stopping the command.
            common::wait_until(
                "expected two probes while the command stayed silent",
                || {
                    if probes_during_command(&repo) >= 2 {
                        return true;
                    }
                    if let Some(status) = xtask.0.try_wait().unwrap() {
                        let mut said = String::new();
                        let _ = err.read_to_string(&mut said);
                        panic!(
                            "xtask ended with {status} before two probes ran: {said}\ncalls: {:?}",
                            repo.calls()
                        );
                    }
                    false
                },
            );
            common::meet(&repo.bin.join("hold-3"), true);
            let status = xtask.0.wait().unwrap();
            let (mut printed, mut said) = (String::new(), String::new());
            out.read_to_string(&mut printed).unwrap();
            err.read_to_string(&mut said).unwrap();
            assert_eq!(status.code(), Some(0), "{said}");
            assert_eq!(printed, "pass floors\nfail lint\n", "{said}");
        } else {
            repo.answer("exec", PRINTED);
            let output = repo
                .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
                .env("XTASK_SANDBOX_TIMEOUT_SECONDS", "3")
                .env("XTASK_SANDBOX_SILENCE_SECONDS", "1")
                .output()
                .unwrap();
            let said = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{said}");
            assert!(said.contains("3 second timeout"), "{said}");
            assert!(!stdout(&output).contains("here"), "{said}");
        }
    });
}

fn fork_metadata_path(repo: &Repo, pid: u32) -> PathBuf {
    repo.root
        .join(".git/xtask")
        .join(format!("sandbox-fork-{pid}.json"))
}

fn fork_metadata_files(repo: &Repo) -> Vec<PathBuf> {
    fs::read_dir(repo.root.join(".git/xtask"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sandbox-fork-"))
        })
        .collect()
}

fn wait_for_exec(repo: &Repo, n: u32) -> common::Killed {
    let pid_file = repo.bin.join(format!("exec-{n}.pid"));
    common::wait_until("fork command never started", || {
        pid_file.is_file()
            && !fs::read_to_string(&pid_file)
                .unwrap_or_default()
                .trim()
                .is_empty()
    });
    common::Killed(repo.exec_pid(n))
}

#[test]
fn active_fork_metadata_is_written_while_running_and_removed_on_success() {
    let repo = Repo::new("active-fork-ok");
    common::fifo(&repo.bin.join("hold-3"));
    let child = repo
        .xtask(&["run", "--sandbox", "cargo", "test", "--workspace"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut xtask = common::Ends(child);
    let _exec = wait_for_exec(&repo, 3);
    let path = fork_metadata_path(&repo, pid);
    assert!(
        path.is_file(),
        "active fork metadata was not written before command started: {}",
        path.display()
    );
    let text = fs::read_to_string(&path).unwrap();
    let head = repo.git(&["rev-parse", "HEAD"]);
    assert!(text.contains("\"fork\":\"bx_fork\""), "{text}");
    assert!(
        text.contains("\"command\":[\"run\",\"cargo\",\"test\",\"--workspace\"]"),
        "{text}"
    );
    assert!(text.contains(&format!("\"commit\":\"{head}\"")), "{text}");
    assert!(text.contains(&format!("\"pid\":{pid}")), "{text}");
    assert!(text.contains("\"started\":\"20"), "{text}");

    common::meet(&repo.bin.join("hold-3"), true);
    let status = xtask.0.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    assert!(
        !path.exists(),
        "active fork metadata remained after success: {}",
        path.display()
    );
    assert!(fork_metadata_files(&repo).is_empty());
}

#[test]
fn active_fork_metadata_is_removed_on_failure_fallback_and_kill() {
    // 1. Command exits non-zero inside the fork.
    let repo = Repo::new("active-fork-fail");
    repo.answer("exec", &format!("{PRINTED}{}", common::exited(1)));
    common::fifo(&repo.bin.join("hold-3"));
    let child = repo
        .xtask(&["gate", "--sandbox"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut xtask = common::Ends(child);
    let _exec = wait_for_exec(&repo, 3);
    let path = fork_metadata_path(&repo, pid);
    assert!(path.is_file(), "active fork metadata was not written");
    common::meet(&repo.bin.join("hold-3"), true);
    let status = xtask.0.wait().unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(!path.exists(), "metadata remained after failed command");

    // 2. Fork is lost and falls back to running locally.
    let repo = Repo::new("active-fork-lost");
    repo.answer("exec", &format!("{PRINTED}{LOST}"));
    repo.answer("exec.status", "1\n");
    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        fork_metadata_files(&repo).is_empty(),
        "metadata remained after fallback: {:?}",
        fork_metadata_files(&repo)
    );

    // 3. `xtask` is killed with SIGKILL while the fork command runs.
    assert_deleted_when_stopped("active-fork-kill", |pid| {
        let killed = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap();
        assert!(killed.success());
    });
}

/// Stops a gate in a fork with `stop`, given the process id of its `xtask`,
/// and asserts that the guard deletes the fork and its metadata.
fn assert_deleted_when_stopped(name: &str, stop: fn(u32)) {
    let repo = Repo::new(name);
    repo.answer("exec", PRINTED);
    common::fifo(&repo.bin.join("hold-3"));
    let xtask = repo
        .xtask(&["gate", "--sandbox"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = xtask.id();
    let path = fork_metadata_path(&repo, pid);
    let _xtask = common::Ends(xtask);
    let _exec = wait_for_exec(&repo, 3);
    assert!(path.is_file(), "active fork metadata was not written");
    stop(pid);
    common::wait_until("guard did not delete the fork and metadata", || {
        !path.exists()
            && repo
                .calls()
                .last()
                .is_some_and(|call| call == "1 delete bx_fork --yes --json")
    });
}

/// Claude Code stops a background command by walking its process tree, so the
/// guard has to be outside it.
#[test]
fn a_fork_is_deleted_when_the_command_and_its_process_tree_are_killed() {
    assert_deleted_when_stopped("tree-killed", common::stop_tree);
}

#[test]
fn a_fork_that_could_not_be_deleted_is_named() {
    let repo = Repo::new("delete-fails");
    repo.answer("delete.status", "1\n");
    let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(said.contains("`boat delete bx_fork` failed"), "{said}");
}

fn setup_warm_up_repo(name: &str) -> Repo {
    let repo = Repo::new(name);
    repo.git(&["switch", "-q", "main"]);
    common::workspace(
        &repo.root,
        "fn main() {}\n",
        &[
            ("SPEC.md", "# A\n\nOne.\n"),
            ("harness/budgets.toml", ""),
            ("harness/journey.toml", ""),
            ("harness/sandbox/setup.sh", "#!/bin/sh\n"),
        ],
    );
    repo.git(&["add", "-A"]);
    let old = "2020-01-01T00:00:00Z";
    let output = repo
        .command("git")
        .args(["commit", "-q", "-m", "Warm up workspace"])
        .env("GIT_AUTHOR_DATE", old)
        .env("GIT_COMMITTER_DATE", old)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    repo.git(&["push", "-q", "origin", "main"]);
    repo.git(&["fetch", "-q", "origin"]);
    // Fake `gh` and `cargo-mutants` so `cargo xtask nightly` runs `warm_up`.
    common::write_tool(
        &repo.bin.join("gh"),
        r#"#!/bin/sh
case "$1 $2" in
  "repo view") echo '{"owner":{"login":"o"},"url":"https://github.com/o/r"}' ;;
  "issue list"|"pr list") echo '[]' ;;
  "api repos/modelcontextprotocol/"*) exit 1 ;;
  "api repos/"*) echo '{"statuses":[]}' ;;
  "issue create") echo "https://github.com/o/r/issues/12" ;;
  "issue comment") echo "https://github.com/o/r/issues/$3#issuecomment-1" ;;
  "issue pin"|"api -X") ;;
  *) exit 0 ;;
esac
"#,
    );
    common::write_tool(&repo.bin.join("cargo-mutants"), "#!/bin/sh\nexit 0\n");
    repo.answer("exec", &common::exited(0));
    repo
}

/// The script of the `exec` numbered `n`, as the sandbox's `sh -c` gets it.
fn exec_script(repo: &Repo, n: u32) -> String {
    let argv = fs::read_to_string(repo.bin.join(format!("exec-{n}.argv"))).unwrap();
    let mut args = argv.lines().skip_while(|arg| *arg != "-c");
    args.nth(1).expect("the exec runs `sh -c <script>`").into()
}

#[test]
fn a_command_in_a_sandbox_has_no_incremental_cache_and_the_one_place() {
    let forked = Repo::new("incremental-fork");
    let output = forked.xtask(&["gate", "--sandbox"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let built = setup_warm_up_repo("incremental-build");
    let output = built.xtask(&["nightly"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // Run each recorded gate command with a fake `cargo` that says what it got.
    for (repo, n) in [(&forked, 3), (&built, 3)] {
        fs::create_dir_all(repo.temp.join("home/agent-plus")).unwrap();
        common::write_tool(
            &repo.bin.join("cargo"),
            "#!/bin/sh\necho \"${CARGO_INCREMENTAL-unset} ${XTASK_PLACES-unset} $*\"\n",
        );
        let output = repo
            .command("sh")
            .args(["-c", &exec_script(repo, n), "sh", "gate"])
            .env_remove("CARGO_INCREMENTAL")
            .output()
            .unwrap();
        assert_eq!(stdout(&output), "0 1 xtask gate\n", "{}", stderr(&output));
    }
}

#[test]
fn warm_up_runs_cleanup_before_stopping_the_sandbox() {
    use std::os::unix::fs::PermissionsExt;

    let repo = setup_warm_up_repo("warm-up-clean");
    let output = repo.xtask(&["nightly"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    let calls = repo.calls();
    let gate_pos = calls
        .iter()
        .position(|call| call.contains("exec bx_new ") && call.ends_with(" sh gate"))
        .unwrap_or_else(|| panic!("no gate exec in {calls:#?}"));
    let stop_pos = calls
        .iter()
        .position(|call| call == "1 stop bx_new --json")
        .unwrap_or_else(|| panic!("no stop call in {calls:#?}"));
    assert!(
        stop_pos == gate_pos + 2 && calls[gate_pos + 1].starts_with("1 exec bx_new "),
        "expected cleanup exec between gate and stop: {calls:#?}"
    );

    // Run the recorded cleanup command against a synthetic `target/` tree to
    // prove it trims disposable scratch while keeping build artifacts and caches.
    let clean_script = exec_script(&repo, 4);

    let fake_home = repo.temp.join("clean-home");
    let target = fake_home.join("agent-plus/target");
    let kept = [
        "debug/.cargo-lock",
        "debug/deps/libap.rlib",
        "aarch64-apple-darwin/debug/.cargo-lock",
        "aarch64-apple-darwin/debug/ap",
        "t1-guest/x86_64-unknown-linux-musl/debug/.cargo-lock",
        "t1-guest/x86_64-unknown-linux-musl/debug/ap",
        "guest/vmlinux",
        "guest/os-abc/plain-layers/abc",
        "tmp/t2-cache/ap/digest",
        "CACHEDIR.TAG",
        ".rustc_info.json",
    ];
    let removed = [
        "tmp/merge/scratch",
        "tmp/diff/sparse",
        "tmp/.hidden/file",
        "tmp/readonly/file",
        "tmp/noaccess/file",
        "unit/case/data",
        "floor-guest-host/planted",
        "fuzz-git/seed",
        "bench/base/0b/target/release/.cargo-lock",
        "tests.lock",
    ];
    for rel in kept.iter().chain(&removed) {
        common::write(&target, rel, "x\n");
    }
    // Make scratch directories read-only and mode 000 to prove cleanup still
    // removes them.
    fs::set_permissions(
        target.join("tmp/readonly"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    fs::set_permissions(
        target.join("tmp/noaccess"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();

    let cleaned = Command::new("sh")
        .args(["-c", &clean_script])
        .env("HOME", &fake_home)
        .output()
        .unwrap();
    assert!(
        cleaned.status.success(),
        "cleanup script failed: {}",
        stderr(&cleaned)
    );
    for rel in kept {
        assert!(target.join(rel).exists(), "cleanup removed kept path {rel}");
    }
    for rel in removed {
        assert!(
            !target.join(rel).exists(),
            "cleanup left disposable path {rel}"
        );
    }

    // When cleanup exits non-zero, warm_up does not stop or rename the sandbox
    // and deletes it instead.
    let fail_repo = setup_warm_up_repo("warm-up-clean-fails");
    fail_repo.answer("exec-4", &common::exited(1));
    let output = fail_repo.xtask(&["nightly"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let calls = fail_repo.calls();
    assert!(
        !calls
            .iter()
            .any(|call| call.contains("stop bx_new") || call.contains("rename bx_new")),
        "failed cleanup still stopped or renamed sandbox: {calls:#?}"
    );
    assert_eq!(
        calls.last().map(String::as_str),
        Some("1 delete bx_new --yes --json"),
        "{calls:#?}"
    );
}

/// A repository whose branch `1-work` changes the setup script, and whose
/// `main` on GitHub is a commit ahead of its `origin/main`, with the fake
/// `boat` set to pass each step of the build. Returns it with `main`'s commit
/// and setup script there.
fn warm_repo(name: &str) -> (Repo, String, String) {
    let repo = Repo::new(name);
    common::write(&repo.root, SETUP, "#!/bin/sh\necho work\n");
    repo.commit("Change the setup script");
    repo.git(&["push", "-q", "origin", "1-work"]);
    let script = "#!/bin/sh\necho main\n";
    let origin = repo.root.parent().unwrap().join("origin.git");
    let other = repo.root.parent().unwrap().join("other");
    let origin = origin.to_str().unwrap();
    let other = other.to_str().unwrap();
    repo.git(&["clone", "-q", origin, other]);
    common::write(Path::new(other), SETUP, script);
    repo.git(&["-C", other, "commit", "-q", "-am", "Change it on main"]);
    repo.git(&["-C", other, "push", "-q", "origin", "main"]);
    let main = repo.git(&["-C", other, "rev-parse", "HEAD"]);
    repo.answer("exec", &common::exited(0));
    // What `boat list --filter se` says once the build's sandbox is warm: the
    // stopped and failed sandboxes, and no running one. The one made later is
    // another build's, and stays.
    repo.answer(
        "list",
        r#"{"sandboxes":[
{"id":"bx_other","name":"something-else","state":"stopped","createdAt":"2026-12-08T10:00:00.000Z"},
{"id":"bx_old","name":"agent-plus-warm","state":"stopped","createdAt":"2026-12-07T03:00:00.000Z"},
{"id":"bx_failed","name":"agent-plus-build","state":"error","createdAt":"2026-12-06T03:00:00.000Z"},
{"id":"bx_warm","name":"agent-plus-warm","state":"stopped","createdAt":"2026-12-08T03:00:00.000Z"},
{"id":"bx_new","name":"agent-plus-warm","state":"stopped","createdAt":"2026-12-09T03:00:00.000Z"},
{"id":"bx_later","name":"agent-plus-build","state":"stopped","createdAt":"2026-12-09T04:00:00.000Z"}]}
"#,
    );
    (repo, main, script.to_string())
}

#[test]
fn warm_builds_the_warm_sandbox_again_at_main_and_replaces_the_old_one() {
    let (repo, main, script) = warm_repo("warm-passes");
    let output = repo.xtask(&["warm"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(said.contains("bx_new is the warm sandbox now"), "{said}");
    let blob = repo.git(&["rev-parse", &format!("{main}:{SETUP}")]);
    let sent = fs::read_to_string(repo.bin.join("sent-setup")).unwrap();
    assert_eq!(sent, script, "the build sent another setup script");
    let calls: Vec<String> = repo
        .calls()
        .into_iter()
        .filter(|call| !call.starts_with("1 status"))
        .map(|call| {
            // The file's path here and the lifetime vary from run to run.
            let words: Vec<&str> = call.split(' ').collect();
            let shown: Vec<&str> = words
                .iter()
                .enumerate()
                .map(|(i, word)| match words.get(i.wrapping_sub(1)) {
                    Some(&"--ttl") => "<ttl>",
                    Some(&"--file") => "<file>",
                    _ => word,
                })
                .collect();
            shown.join(" ")
        })
        .collect();
    let exec = "1 exec bx_new --timeout 0 --stream --json -- ";
    let checkout = format!("{exec}sh -c {} sh {main} {main}", checkout_script());
    assert_eq!(
        calls[0],
        format!(
            "1 new --no-env --name agent-plus-build --ttl <ttl> --file <file> --label setup={blob} --json"
        )
    );
    assert_eq!(calls[1], format!("{exec}sh /tmp/setup.sh"));
    assert_eq!(calls[2], checkout);
    assert!(
        calls[3].starts_with(exec) && calls[3].ends_with(" sh gate"),
        "{calls:#?}"
    );
    assert!(
        calls[4].starts_with(&format!("{exec}sh -c set -e;")),
        "{calls:#?}"
    );
    assert_eq!(
        calls[5..],
        [
            "1 stop bx_new --json",
            "1 stop bx_new --status stop_1 --json",
            "1 rename bx_new agent-plus-warm --json",
            "1 list --filter se --json",
            "1 delete bx_old --yes --json",
            "1 delete bx_failed --yes --json",
            "1 delete bx_warm --yes --json",
        ]
    );
    assert!(!repo.took_anything_here(), "the build took something here");
}

#[test]
fn warm_whose_gate_fails_deletes_its_sandbox_and_keeps_the_old_one() {
    let (repo, _, _) = warm_repo("warm-gate-fails");
    repo.answer("exec-3", &common::exited(1));
    let output = repo.xtask(&["warm"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(
        said.contains(
            "the warm sandbox stays as it was, because the gate on main failed in bx_new"
        ),
        "{said}"
    );
    let calls = repo.calls();
    assert!(
        !calls.iter().any(|call| call.contains(" stop ")
            || call.contains(" rename ")
            || call.contains(" list --filter se")),
        "{calls:#?}"
    );
    assert_eq!(
        calls.last().map(String::as_str),
        Some("1 delete bx_new --yes --json"),
        "{calls:#?}"
    );
    assert!(!repo.took_anything_here(), "the build took something here");
}

/// The script that checks out a commit in a sandbox's clone, as `xtask`
/// sends it.
fn checkout_script() -> &'static str {
    "cd \"$HOME/agent-plus\" && git fetch --quiet origin \"$1\" \"$2\" && git checkout --quiet --detach \"$1\" && git update-ref refs/remotes/origin/main \"$2\""
}

fn sandbox_log_path(repo: &Repo) -> PathBuf {
    repo.root.join(".git/xtask/sandbox.log")
}

fn sandbox_records(repo: &Repo) -> Vec<json::Json> {
    let path = sandbox_log_path(repo);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("couldn't read {}: {e}", path.display()));
    text.lines()
        .map(|line| json::parse(line).unwrap_or_else(|e| panic!("bad JSON {line:?}: {e}")))
        .collect()
}

fn assert_utc_stamp(value: Option<&str>) {
    let stamp = value.expect("started timestamp");
    let bytes = stamp.as_bytes();
    assert_eq!(bytes.len(), 20, "unexpected timestamp {stamp:?}");
    assert!(stamp.starts_with("20"), "unexpected timestamp {stamp:?}");
    assert_eq!(bytes[4], b'-', "unexpected timestamp {stamp:?}");
    assert_eq!(bytes[7], b'-', "unexpected timestamp {stamp:?}");
    assert_eq!(bytes[10], b'T', "unexpected timestamp {stamp:?}");
    assert_eq!(bytes[13], b':', "unexpected timestamp {stamp:?}");
    assert_eq!(bytes[16], b':', "unexpected timestamp {stamp:?}");
    assert_eq!(bytes[19], b'Z', "unexpected timestamp {stamp:?}");
}

fn command_words(record: &json::Json) -> Vec<&str> {
    record
        .get("command")
        .and_then(json::Json::as_arr)
        .expect("command array")
        .iter()
        .map(|item| item.as_str().expect("command word"))
        .collect()
}

fn assert_record(
    record: &json::Json,
    fork: Option<&str>,
    command: &[&str],
    commit: &str,
    exit: u64,
    fallback: bool,
) -> Option<String> {
    assert_eq!(
        record.get("fork").and_then(json::Json::as_str),
        fork,
        "{record:?}"
    );
    if fork.is_none() {
        assert_eq!(record.get("fork"), Some(&json::Json::Null), "{record:?}");
    }
    assert_eq!(command_words(record), command, "{record:?}");
    assert_eq!(
        record.get("commit").and_then(json::Json::as_str),
        Some(commit),
        "{record:?}"
    );
    assert_utc_stamp(record.get("started").and_then(json::Json::as_str));
    assert!(
        record
            .get("duration_ms")
            .and_then(json::Json::as_u64)
            .is_some(),
        "{record:?}"
    );
    assert_eq!(
        record.get("exit").and_then(json::Json::as_u64),
        Some(exit),
        "{record:?}"
    );
    assert_eq!(
        record.get("fallback").and_then(json::Json::as_bool),
        Some(fallback),
        "{record:?}"
    );
    if fallback {
        Some(
            record
                .get("reason")
                .and_then(json::Json::as_str)
                .expect("fallback reason")
                .to_string(),
        )
    } else {
        assert_eq!(record.get("reason"), Some(&json::Json::Null), "{record:?}");
        None
    }
}

#[test]
fn sandbox_runs_in_a_fork_leave_a_record_in_sandbox_log() {
    let repo = Repo::new("log-fork");
    let head = repo.git(&["rev-parse", "HEAD"]);

    // 1. Passing `gate --sandbox`.
    let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    // 2. Failing `run --sandbox`.
    repo.answer("exec-6", &format!("{PRINTED}{}", common::exited(1)));
    let output = repo
        .xtask(&["run", "--sandbox", "cargo", "test", "--workspace"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));

    // 3. Refused command (dirty worktree) writes no record.
    common::write(&repo.root, "work.txt", "dirty\n");
    let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));

    let records = sandbox_records(&repo);
    assert_eq!(records.len(), 2, "{records:?}");
    assert_record(&records[0], Some("bx_fork"), &["gate"], &head, 0, false);
    assert_record(
        &records[1],
        Some("bx_fork"),
        &["run", "cargo", "test", "--workspace"],
        &head,
        1,
        false,
    );
}

#[test]
fn sandbox_fallbacks_record_the_fallback_and_its_reason() {
    // 1. Primary fallback before any fork, then cooldown-skipped fallback.
    let repo = Repo::new("log-fallback-cooldown");
    let head = repo.git(&["rev-parse", "HEAD"]);
    repo.answer("status", "1\n");

    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let output = repo
        .xtask(&["run", "--sandbox", "sh", "-c", "exit 1"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));

    let records = sandbox_records(&repo);
    assert_eq!(records.len(), 2, "{records:?}");
    let reason0 = assert_record(
        &records[0],
        None,
        &["run", "sh", "-c", "echo here"],
        &head,
        0,
        true,
    )
    .unwrap();
    assert!(reason0.contains("signed in"), "{reason0}");

    let reason1 = assert_record(
        &records[1],
        None,
        &["run", "sh", "-c", "exit 1"],
        &head,
        1,
        true,
    )
    .unwrap();
    assert!(reason1.contains("skipping boat.dev since 20"), "{reason1}");
    assert!(reason1.contains("signed in"), "{reason1}");

    // 2. Fallback after a fork was created keeps the fork id and the loss reason.
    let lost_repo = Repo::new("log-fallback-lost");
    let lost_head = lost_repo.git(&["rev-parse", "HEAD"]);
    lost_repo.answer("exec", &format!("{PRINTED}{LOST}"));
    lost_repo.answer("exec.status", "1\n");
    let output = lost_repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let records = sandbox_records(&lost_repo);
    assert_eq!(records.len(), 1, "{records:?}");
    let lost_reason = assert_record(
        &records[0],
        Some("bx_fork"),
        &["run", "sh", "-c", "echo here"],
        &lost_head,
        0,
        true,
    )
    .unwrap();
    assert!(lost_reason.contains("lost"), "{lost_reason}");
    assert!(
        lost_reason.contains("HTTP error! status: 404"),
        "{lost_reason}"
    );

    // 3. Fallback when try 1 creates a fork and fails transiently, then try 2
    // fails permanently before creating a fork, still keeps try 1's fork id.
    let retry_repo = Repo::new("log-fallback-retry-fork");
    let retry_head = retry_repo.git(&["rev-parse", "HEAD"]);
    retry_repo.answer(
        "fork-1",
        "{\"event\":\"created\",\"id\":\"bx_lost\"}\n\
         {\"code\":\"no_ready_machine\",\"error\":\"no machine is ready\",\"event\":\"error\"}\n",
    );
    retry_repo.answer("fork.status-1", "1\n");
    retry_repo.answer(
        "fork-2",
        "{\"code\":\"forbidden\",\"error\":\"HTTP 403: permission denied\",\"event\":\"error\"}\n",
    );
    retry_repo.answer("fork.status-2", "1\n");
    let output = retry_repo
        .xtask(&["run", "--sandbox", "sh", "-c", "echo here"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let records = sandbox_records(&retry_repo);
    assert_eq!(records.len(), 1, "{records:?}");
    let retry_reason = assert_record(
        &records[0],
        Some("bx_lost"),
        &["run", "sh", "-c", "echo here"],
        &retry_head,
        0,
        true,
    )
    .unwrap();
    assert!(retry_reason.contains("permission denied"), "{retry_reason}");

    // 4. Fallback on `gate --sandbox` whose local run returns exit 2.
    let gate_repo = Repo::new("log-fallback-gate");
    let gate_head = gate_repo.git(&["rev-parse", "HEAD"]);
    gate_repo.answer("status", "1\n");
    let output = gate_repo
        .xtask(&["gate", "--sandbox"])
        .env("RUSTC", "no-such-rustc")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let records = sandbox_records(&gate_repo);
    assert_eq!(records.len(), 1, "{records:?}");
    let gate_reason = assert_record(&records[0], None, &["gate"], &gate_head, 2, true).unwrap();
    assert!(gate_reason.contains("signed in"), "{gate_reason}");
}

#[test]
fn sandbox_log_write_failure_warns_and_keeps_exit_status() {
    let repo = Repo::new("log-write-error");
    fs::create_dir_all(sandbox_log_path(&repo)).unwrap();
    let output = repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(said.contains("sandbox.log"), "{said}");
}

/// The name in `sandbox-host`, which nothing that `xtask` says may give away.
const HOST: &str = "owners-desktop";
/// What runs on the second machine.
const VM: &str = include_str!("../../harness/sandbox/vm.sh");

/// The fake `ssh`, in `bin`. A connection to the guest runs its command here,
/// in the home directory `guest`. Any other runs the command as the second
/// machine would, in the home directory `machine`, and in a session of its
/// own, so that only the end of its input tells it that `ssh` was killed. It
/// can't connect when there is a file `down`.
const SSH: &str = r#"#!/bin/sh
d="$(dirname "$0")/.."
host=
for last; do before=$host; host=$last; done
case "$before" in
  user@127.0.0.1)
    # The guest answers once its VM runs.
    [ -s "$d/qemu.pid" ] || exit 255
    HOME="$d/guest" PATH="$d/guest-bin:$PATH" exec sh -c "$last" ;;
  owners-desktop) ;;
  *) echo "not the host: $before" >&2; exit 3 ;;
esac
if [ -e "$d/down" ]; then exit 255; fi
HOME="$d/machine" PATH="$d/machine-bin:$PATH" exec setsid --wait sh -c "$last"
"#;

/// The second machine's programs. `systemd-run` and `pasta` run what follows
/// `--`, and the scope is the session. A new scope forgets the last VM, or the
/// guest would answer before its own VM runs. `systemctl` finds the scope active
/// while there is a file `busy`, and its stop ends the session.
const MACHINE: [(&str, &str); 10] = [
    (
        "systemd-run",
        "rm -f \"$d/qemu.pid\"; echo \"$*\" > \"$d/scope\"; ps -o sid= -p $$ > \"$d/session\"\nwhile [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"",
    ),
    (
        "systemctl",
        "case \"$*\" in\n*DelegateControllers*) echo \"DelegateControllers=$(cat \"$d/controllers\")\" ;;\n*is-active*) [ -e \"$d/busy\" ] ;;\n*stop*) pkill -TERM -s $(cat \"$d/session\") ;;\nesac",
    ),
    (
        "free",
        "echo '      total used free shared buff/cache available'\necho \"Mem: 30 9 9 0 9 $(cat \"$d/memory\")\"",
    ),
    ("df", "echo ' Avail'; echo \"  $(cat \"$d/disk\")\""),
    (
        "ip",
        "case \"$*\" in\n*route\\ show*) echo 'default via 203.0.113.1 dev lan'; echo '203.0.113.0/24 dev lan'; echo '0.0.0.0/1 dev vpn' ;;\n*address*) echo '2: wan inet 198.51.100.7/32 scope global wan' ;;\n*) echo \"$*\" >> \"$d/closed\" ;;\nesac",
    ),
    (
        "qemu-system-x86_64",
        "echo \"$*\" > \"$d/qemu\"; trap 'exit 0' TERM; sleep 1000 &\necho $$ > \"$d/qemu.pid\"; wait",
    ),
    ("qemu-img", "exit 0"),
    ("zstd", "echo unexpected >&2; exit 3"),
    // Only the page that names the router's address is asked for.
    ("curl", "cat \"$d/router\""),
    ("ssh-keygen", "echo unexpected >&2; exit 3"),
];

/// The guest's programs. Its `cargo` records its arguments, prints `out` and
/// `err`, waits at the FIFO `hold` if there is one, and exits with `status`.
const GUEST: [(&str, &str); 3] = [
    (
        "cargo",
        "echo \"$*\" >> \"$d/cargo\"; cat \"$d/out\"; cat \"$d/err\" >&2\nif [ -p \"$d/hold\" ]; then read _ < \"$d/hold\"; fi\nexit \"$(cat \"$d/status\")\"",
    ),
    ("cloud-init", "exit 0"),
    (
        "sudo",
        "echo \"$*\" >> \"$d/sudo\"; kill \"$(cat \"$d/qemu.pid\")\"",
    ),
];

/// The hash that the script pins for its download `what`.
fn pin(what: &str) -> &'static str {
    let name = format!("{what}_hash=");
    VM.lines()
        .find_map(|line| line.strip_prefix(&name))
        .unwrap()
}

/// A [`Repo`] whose owner has a second machine.
struct Machine {
    repo: Repo,
    /// Holds what the fakes read and record.
    dir: PathBuf,
}

impl Machine {
    /// A machine that nothing keeps from running a VM, with a warm disk that
    /// the setup script at `HEAD` set up, and a guest whose `cargo` prints
    /// what the fork's does, and passes.
    fn new(name: &str) -> Machine {
        let repo = Repo::new(name);
        let dir = repo.root.parent().unwrap().to_path_buf();
        common::write(&repo.root, ".git/xtask/sandbox-host", &format!("{HOST}\n"));
        let machine = Machine { repo, dir };
        common::write_tool(&machine.repo.bin.join("ssh"), SSH);
        for (bin, tools) in [("machine-bin", &MACHINE[..]), ("guest-bin", &GUEST[..])] {
            fs::create_dir_all(machine.dir.join(bin)).unwrap();
            for (tool, body) in tools {
                let body = format!("#!/bin/sh\nd=\"$(dirname \"$0\")/..\"\n{body}\n");
                common::write_tool(&machine.dir.join(bin).join(tool), &body);
            }
        }
        fs::create_dir_all(machine.files()).unwrap();
        machine.add_pasta("");
        common::write(&machine.files(), "key", "");
        common::write(&machine.files(), "key.pub", "key\n");
        let blob = machine.repo.git(&["rev-parse", &format!("HEAD:{SETUP}")]);
        common::write(&machine.files(), &format!("warm-{blob}.qcow2"), "warm\n");
        for (name, content) in [
            ("memory", "10\n"),
            ("disk", "100\n"),
            ("controllers", "cpu io memory pids\n"),
            ("router", "ip=198.51.100.9\n"),
            ("out", "pass floors\nfail lint\n"),
            ("err", "lint: it said \"no\"\n"),
            ("status", "0\n"),
        ] {
            machine.set(name, content);
        }
        let origin = machine.dir.join("origin.git");
        let clone = machine.dir.join("guest/agent-plus");
        machine.repo.git(&[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ]);
        machine
    }

    fn files(&self) -> PathBuf {
        self.dir.join("machine/agent-plus-checks")
    }

    fn set(&self, name: &str, content: &str) {
        fs::write(self.dir.join(name), content).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    /// The names of the warm disks there.
    fn warm(&self) -> Vec<String> {
        let mut disks: Vec<String> = fs::read_dir(self.files())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with("warm-"))
            .collect();
        disks.sort();
        disks
    }

    /// Runs the script there as the owner does, from the copy that a check
    /// leaves.
    fn turn(&self, to: &str) {
        let mut path = OsString::from(self.dir.join("machine-bin"));
        path.push(":");
        path.push(common::path(&[]));
        let status = Command::new(self.files().join("checks"))
            .arg(to)
            .env("HOME", self.dir.join("machine"))
            .env("PATH", path)
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Puts a `pasta` there that runs what follows `--`, through `wrapper`.
    fn add_pasta(&self, wrapper: &str) {
        let pasta = self.files().join(format!("pasta-{}", pin("pasta")));
        fs::create_dir_all(&pasta).unwrap();
        let body = format!(
            "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done; shift; exec {wrapper} \"$@\"\n"
        );
        common::write_tool(&pasta.join("pasta"), &body);
    }

    /// Puts the image there that a build copies, as if one had downloaded it.
    fn add_image(&self) {
        let image = format!("image-{}.img", pin("image"));
        common::write(&self.files(), &image, "image\n");
    }

    /// Makes the next VM start in the order in which a guest that answers too
    /// early loses its command: QEMU empties `qemu.pid` once the guest has
    /// taken or refused a first connection, and writes it after a second.
    fn boot_between_connections(&self) {
        common::fifo(&self.dir.join("turn"));
        let bin = self.dir.join("machine-bin");
        let qemu = bin.join("qemu-system-x86_64");
        fs::rename(&qemu, bin.join("qemu")).unwrap();
        common::write_tool(
            &qemu,
            r#"#!/bin/sh
bin="$(dirname "$0")"; turn="$bin/../turn"
read _ < "$turn"; : > "$bin/../qemu.pid"; echo > "$turn"
# The name goes before the second connection ends, so a third doesn't wait.
read _ < "$turn"; exec 4> "$turn"; rm "$turn"; echo >&4; exec 4>&-
exec "$bin/qemu" "$@"
"#,
        );
        // Only the machine finds this one, so it only connects to the guest.
        common::write_tool(
            &bin.join("ssh"),
            r#"#!/bin/sh
d="$(dirname "$0")/.."
"$d/bin/ssh" "$@"; status=$?
if [ -p "$d/turn" ]; then echo > "$d/turn"; read _ < "$d/turn"; fi
exit $status
"#,
        );
    }

    /// Starts `cargo xtask <arguments>`, whose `cargo` waits in the guest,
    /// and returns once it does.
    fn hold(&self, arguments: &[&str]) -> common::Ends {
        common::fifo(&self.dir.join("hold"));
        let xtask = self
            .repo
            .xtask(arguments)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let xtask = common::Ends(xtask);
        common::wait_until("the command in the VM never started", || {
            !self.read("cargo").is_empty()
        });
        xtask
    }

    /// Waits until the VM is gone.
    fn assert_gone(&self) {
        let qemu = self.read("qemu.pid");
        assert!(!qemu.is_empty(), "no VM ran");
        common::wait_until("the VM outlived its command", || {
            !common::running(qemu.trim())
        });
    }

    /// Asserts that the last record says that the command ran `on` a place,
    /// and why it ran in none before it, and that nothing `said` or recorded
    /// names the machine.
    #[track_caller]
    fn assert_ran(&self, on: &str, why: &str, said: &str) {
        let records = sandbox_records(&self.repo);
        let record = records.last().unwrap();
        let text = |key: &str| record.get(key).and_then(json::Json::as_str);
        assert_eq!(text("on"), Some(on), "{record:?}\n{said}");
        assert!(
            text("reason").unwrap_or_default().contains(why),
            "{record:?}"
        );
        assert_eq!(text("reason").is_none(), why.is_empty(), "{record:?}");
        assert!(said.contains(why), "{said}");
        assert!(!said.contains(HOST) && !format!("{record:?}").contains(HOST));
    }
}

#[test]
fn a_command_runs_in_the_vm_first_and_ends_as_it_ended_there() {
    common::each(&[0, 1, 255], |&code| {
        let machine = Machine::new(&format!("vm-{code}"));
        machine.set("status", &format!("{code}\n"));
        let output = machine.repo.xtask(&["gate", "--sandbox"]).output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(code), "{said}");
        assert_eq!(stdout(&output), "pass floors\nfail lint\n", "{said}");
        assert!(said.contains("lint: it said \"no\"\n"), "{said}");
        assert_eq!(machine.read("cargo"), "xtask gate\n");
        let guest = machine.dir.join("guest/agent-plus");
        let there = machine
            .repo
            .git(&["-C", guest.to_str().unwrap(), "rev-parse", "HEAD"]);
        assert_eq!(there, machine.repo.git(&["rev-parse", "HEAD"]));
        machine.assert_ran("vm", "", &said);
        assert_eq!(machine.repo.calls(), Vec::<String>::new());
        machine.assert_gone();
    });
}

#[test]
fn the_vm_has_its_limits_and_reaches_no_network_of_the_machine() {
    let machine = Machine::new("vm-limits");
    let output = machine.repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let scope = machine.read("scope");
    for limit in [
        "--user --scope",
        "--unit=agent-plus-check.scope",
        "-p CPUWeight=idle -p IOWeight=1 -p MemoryMax=9G -p MemorySwapMax=0",
        "-p IOWriteBandwidthMax=",
        "-p RuntimeMaxSec=3780 ",
    ] {
        assert!(scope.contains(limit), "no {limit} in {scope}");
    }
    let qemu = machine.read("qemu");
    // `snapshot=on` is an overlay whose name QEMU deletes as it opens it.
    for option in ["-smp 6 -m 8G", ",snapshot=on"] {
        assert!(qemu.contains(option), "no {option} in {qemu}");
    }
    let closed = machine.read("closed");
    for network in [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "203.0.113.0/24",
        // The machine's own address on the internet, and its router's.
        "198.51.100.7",
        "198.51.100.9",
    ] {
        let route = format!("route replace unreachable {network}\n");
        assert!(closed.contains(&route), "{network} is open: {closed}");
    }
    assert!(!closed.contains("0.0.0.0/1\n"), "{closed}");
}

#[test]
fn a_machine_that_cant_take_the_command_sends_it_on_to_boat() {
    type Case = (&'static str, fn(&Machine), &'static str);
    let cases: [Case; 8] = [
        (
            "off",
            |m| common::write(&m.files(), "off", ""),
            "turned off",
        ),
        ("busy", |m| m.set("busy", ""), "another check runs there"),
        ("memory", |m| m.set("memory", "9\n"), "only 9 GiB of memory"),
        ("disk", |m| m.set("disk", "99\n"), "only 99 GiB of disk"),
        (
            "controllers",
            |m| m.set("controllers", "cpu memory pids\n"),
            "limit the use of the disk",
        ),
        // Without the router's address, it can't be closed to the VM.
        (
            "router",
            |m| m.set("router", ""),
            "the internet can't be reached there",
        ),
        (
            "setup",
            |m| {
                let warm = m.files().join(&m.warm()[0]);
                fs::rename(warm, m.files().join("warm-0.qcow2")).unwrap();
            },
            "no warm disk there was set up with HEAD's setup script",
        ),
        (
            "down",
            |m| m.set("down", ""),
            "couldn't reach the second machine",
        ),
    ];
    common::each(&cases, |(name, make, why)| {
        let machine = Machine::new(&format!("vm-out-{name}"));
        make(&machine);
        let output = machine.repo.xtask(&["gate", "--sandbox"]).output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{said}");
        machine.assert_ran("boat.dev", why, &said);
        assert_eq!(machine.read("qemu"), "", "a VM started");
    });
}

#[test]
fn a_command_that_neither_the_vm_nor_boat_runs_runs_here_and_says_why() {
    let machine = Machine::new("vm-none");
    machine.set("busy", "");
    machine.repo.answer("status", "1\n");
    let path = without_boat(Some(&machine.repo.bin));
    let said = assert_runs_here(&machine.repo, path, "signed in");
    machine.assert_ran("here", "another check runs there", &said);
    let records = sandbox_records(&machine.repo);
    let reason = records[0].get("reason").and_then(json::Json::as_str);
    assert!(reason.unwrap().contains("signed in"), "{reason:?}");
}

#[test]
fn a_vm_that_cant_check_out_head_sends_the_command_on_to_boat() {
    let machine = Machine::new("vm-checkout");
    fs::remove_dir_all(machine.dir.join("guest/agent-plus")).unwrap();
    let output = machine.repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    machine.assert_ran("boat.dev", "the checkout of HEAD in the VM", &said);
    machine.assert_gone();
}

#[test]
fn turning_checks_off_stops_the_vm_until_they_are_on_again() {
    let machine = Machine::new("vm-turned-off");
    let mut xtask = machine.hold(&["gate", "--sandbox"]);
    machine.turn("off");
    let status = xtask.0.wait().unwrap();
    let mut said = String::new();
    let mut err = xtask.0.stderr.take().unwrap();
    err.read_to_string(&mut said).unwrap();
    // The command went on to boat.dev, and passed there.
    assert_eq!(status.code(), Some(0), "{said}");
    machine.assert_ran("boat.dev", "checks were turned off there", &said);
    machine.assert_gone();

    fs::remove_file(machine.dir.join("hold")).unwrap();
    let output = machine.repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    machine.assert_ran("boat.dev", "turned off", &stderr(&output));
    machine.turn("on");
    machine.boot_between_connections();
    let output = machine.repo.xtask(&["gate", "--sandbox"]).output().unwrap();
    machine.assert_ran("vm", "", &stderr(&output));
}

#[test]
fn a_vm_lost_halfway_sends_the_command_on_to_boat() {
    let machine = Machine::new("vm-lost");
    let mut xtask = machine.hold(&["gate", "--sandbox"]);
    let session = machine.read("session");
    let mut kill = Command::new("pkill");
    let killed = kill.args(["-KILL", "-s", session.trim()]).status().unwrap();
    assert!(killed.success());
    let status = xtask.0.wait().unwrap();
    let mut said = String::new();
    let mut err = xtask.0.stderr.take().unwrap();
    err.read_to_string(&mut said).unwrap();
    assert_eq!(status.code(), Some(0), "{said}");
    machine.assert_ran("boat.dev", "was lost before its command ended", &said);
    machine.assert_gone();
}

/// Nothing in `xtask` can act on a kill, so the script notices that the
/// connection is gone. A build's disk goes with its VM, even when the shell
/// reports the jobs that it killed, to nobody, before it deletes the disk.
#[test]
fn a_killed_command_leaves_no_vm_and_no_half_made_disk() {
    common::each(&[&["gate", "--sandbox"][..], &["warm"][..]], |&arguments| {
        let machine = Machine::new(&format!("vm-killed-{}", arguments[0]));
        // Bash imports this as a function, whose `wait` makes the shell report
        // its jobs before `rm` starts.
        machine.add_pasta("env 'BASH_FUNC_rm%%=() { wait; command rm \"$@\"; }'");
        machine.add_image();
        let xtask = machine.hold(arguments);
        let warm = machine.warm();
        let mut kill = Command::new("kill");
        let pid = xtask.0.id().to_string();
        assert!(kill.args(["-KILL", &pid]).status().unwrap().success());
        machine.assert_gone();
        common::wait_until("the build's disk stayed", || {
            !machine.files().join("build.qcow2").exists()
        });
        assert_eq!(machine.warm(), warm);
    });
}

#[test]
fn a_command_that_runs_out_of_time_in_the_vm_fails_there() {
    let machine = Machine::new("vm-timeout");
    common::fifo(&machine.dir.join("hold"));
    let output = machine
        .repo
        .xtask(&["gate", "--sandbox"])
        .env("XTASK_SANDBOX_TIMEOUT_SECONDS", "3")
        .output()
        .unwrap();
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{said}");
    assert!(said.contains("3 second timeout"), "{said}");
    machine.assert_ran("vm", "", &said);
    assert_eq!(machine.repo.calls(), Vec::<String>::new());
    machine.assert_gone();
}

/// The machine's warm disk is made again only once the gate passes on the new
/// one, and is named for the setup script on `main`.
#[test]
fn warm_makes_the_warm_disk_again_once_its_gate_passes() {
    common::each(&[0, 1], |&code| {
        let machine = Machine::new(&format!("vm-warm-{code}"));
        machine.set("status", &format!("{code}\n"));
        machine.add_image();
        common::write(&machine.files(), "warm-0.qcow2", "older\n");
        let before = machine.warm();
        let output = machine.repo.xtask(&["warm"]).output().unwrap();
        let said = stderr(&output);
        assert_eq!(output.status.code(), Some(code), "{said}");
        assert!(said.lines().any(|line| line == "vm: pass floors"), "{said}");
        assert!(!said.contains(HOST), "{said}");
        assert_eq!(machine.read("cargo"), "xtask gate\n");
        if code == 0 {
            let blob = machine
                .repo
                .git(&["rev-parse", &format!("origin/main:{SETUP}")]);
            let disk = format!("warm-{blob}.qcow2");
            assert_eq!(machine.warm(), [disk.as_str()], "{said}");
            let content = fs::read_to_string(machine.files().join(disk)).unwrap();
            assert_eq!(content, "image\n");
            assert_eq!(machine.read("sudo"), "systemctl poweroff\n");
        } else {
            assert_eq!(machine.warm(), before, "{said}");
            assert!(said.contains("the gate on main failed there"), "{said}");
        }
        machine.assert_gone();
        assert!(!machine.files().join("build.qcow2").exists(), "{said}");
    });
}
