//! `ap reset`, from SPEC.md's `ap reset` and PERSIST sections: it deletes an
//! agent's persisted state, its sign-in, and its finished runs' logs, and
//! keeps the agent.
//!
//! `ap reset <digest>` does the same for an image with no local Agentfile, as
//! the Grants section says.
//!
//! It refuses while a run of the agent is active, even with `--force`, and
//! while a run of the agent has pending changes, unless it gets `--force`,
//! as the SHARE section says.

#![cfg_attr(
    not(target_os = "linux"),
    expect(
        dead_code,
        unused_imports,
        reason = "the tests that use them need Linux"
    )
)]

mod common;

use std::fs::{self, File, TryLockError};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use common::repo::limit_files;
use common::{open_once_read, wait_until, waits_for_a_lock};
use store::{Agents, Approvals, Runs, Subject, sha256};

/// A test's own directory, with a home directory in it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("reset")
            .join(name);
        // A test that failed can leave a directory you can't write to.
        let _ = store::remove_tree(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
        }
    }

    /// The command `ap` with these arguments, with only `HOME` in its
    /// environment and no terminal.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null());
        command
    }

    fn ap(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs `ap` with a limit of 256 open files, which it can't raise.
    fn limited(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        limit_files(&mut command, 256);
        command.output().unwrap()
    }

    /// Starts `ap` with these arguments, and leaves it running.
    fn spawn(&self, args: &[&str]) -> Started {
        let child = (self.command(args))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Started(Some(child))
    }

    /// Runs `ap`, and fails the test unless it exits 0.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.ap(args);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    }

    /// Builds the agent `name` from a directory of that name, and returns
    /// the directory.
    fn build(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), AGENTFILE).unwrap();
        common::pin_harness(&self.home, &dir);
        fs::write(dir.join("data"), name).unwrap();
        let grants = self.root.join("grants");
        fs::write(&grants, GRANTS).unwrap();
        let approve = format!("--approve={}", grants.display());
        let mut build = self.command(&["build", &approve]);
        let output = build.current_dir(&dir).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        dir
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    /// Writes a sign-in and a session into `agent`'s persisted state.
    fn keep_state(&self, agent: &str) {
        let login = ap::store::login(&self.store(), agent, "claude").unwrap();
        fs::write(login.join(".credentials.json"), "{}").unwrap();
        let sessions = ap::store::sessions(&self.store(), agent, "claude", None).unwrap();
        fs::write(sessions.join("records"), "FILE \"s1.jsonl\" 600\n").unwrap();
    }

    fn has_state(&self, agent: &str) -> bool {
        self.store().join("state").join(agent).exists()
    }

    /// Records a finished run of `agent` with a log and transcript, and returns its name.
    fn finished_run(&self, agent: &str, started: u128) -> String {
        let runs = Runs::new(self.store());
        let run = runs.create(agent, started).unwrap();
        runs.create_log(&run.name).unwrap();
        runs.create_transcript(&run.name).unwrap();
        run.name
    }

    /// Records a finished run of `agent` with pending changes in one
    /// copy-on-write share, and returns its name.
    fn pending_run(&self, agent: &str, started: u128) -> String {
        let runs = Runs::new(self.store());
        let run = runs.create(agent, started).unwrap();
        runs.create_log(&run.name).unwrap();
        runs.create_pending(&run.name).unwrap();
        let pending = runs.create_pending_share(&run.name, &self.root).unwrap();
        fs::create_dir(pending.join("tree")).unwrap();
        fs::write(pending.join("records"), "DELETE \"data\"\n").unwrap();
        run.name
    }
}

/// Fills `dir` with 2,500 directories, each in the one before, whose paths
/// grow longer than any that the kernel takes. The deepest one holds a file,
/// and can't be written to. Each 250 are made on their own, so that macOS
/// takes their paths, and those made before then move into the last of them.
fn nest(dir: &Path) {
    let (all, more) = (dir.join("d"), dir.join("more"));
    let deepest = more.join(vec!["d"; 249].join("/"));
    fs::create_dir_all(&deepest).unwrap();
    fs::write(deepest.join("file"), "").unwrap();
    fs::set_permissions(&deepest, fs::Permissions::from_mode(0o500)).unwrap();
    fs::rename(&more, &all).unwrap();
    for _ in 0..9 {
        fs::create_dir_all(&deepest).unwrap();
        fs::rename(&all, deepest.join("d")).unwrap();
        fs::rename(&more, &all).unwrap();
    }
}

/// An `ap` the test started, killed if the test ends before it does.
struct Started(Option<Child>);

impl Started {
    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn exited(&mut self) -> bool {
        self.0.as_mut().unwrap().try_wait().unwrap().is_some()
    }

    fn output(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const AGENTFILE: &str = "AGENT claude\nOS minimal\nADD ./data\nAUTH login\nNETWORK -\nPOLICY -\n";
const GRANTS: &str = "AGENT claude\nNETWORK -\nPOLICY -\n";

// spec(ap reset): On success, `ap reset <agent>` exits 0 and prints nothing, except on standard error when it waits (see [SHARE](#share)).
// spec(PERSIST): `ap reset <agent>` deletes it.
// spec(ap logs): A finished run's log is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
// spec(ap trace): A run's transcript is kept and deleted with its log, so a finished run's transcript is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
#[test]
fn reset_deletes_the_state_and_finished_runs_and_keeps_the_agent() {
    let scratch = Scratch::new("deletes");
    let notes = scratch.build("notes");
    let other = scratch.build("other");
    scratch.keep_state("notes");
    scratch.keep_state("other");
    let finished = scratch.finished_run("notes", 1);
    let others = scratch.finished_run("other", 2);
    let agents = Agents::new(scratch.store());
    let built = agents.get("notes").unwrap().unwrap();

    let output = scratch.ap(&["reset", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert!(!scratch.has_state("notes"));
    let runs = Runs::new(scratch.store());
    assert_eq!(runs.get(&finished).unwrap(), None);
    assert!(runs.log(&finished).unwrap().is_none());
    assert!(runs.transcript(&finished).unwrap().is_none());
    // The agent is still built, with each of its layers.
    assert_eq!(agents.get("notes").unwrap(), Some(built.clone()));
    for layer in &built.layers {
        let path = scratch.store().join("zstd-layers").join(&layer.digest);
        assert!(path.exists(), "{}", layer.digest);
    }
    assert_eq!(
        scratch.ok(&["ls"]),
        format!("notes {}\nother {}\n", notes.display(), other.display())
    );
    // Another agent keeps its state and its runs.
    assert!(
        scratch
            .store()
            .join("state/other/login/claude/.credentials.json")
            .is_file()
    );
    assert!(runs.log(&others).unwrap().is_some());
    assert!(runs.transcript(&others).unwrap().is_some());

    // An agent with nothing to reset resets too.
    scratch.ok(&["reset", "notes"]);
}

// spec(Commands): When the agent or the run that a command acts on doesn't exist, the command says so on standard error.
// spec(Commands): It exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap mcp`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn reset_of_an_unknown_agent_fails_and_names_it() {
    let scratch = Scratch::new("unknown");
    scratch.build("notes");
    // State that outlived its agent is no agent to reset.
    scratch.keep_state("gone");
    scratch.ok(&["rm", "notes"]);
    scratch.keep_state("notes");

    for name in ["notes", "gone", "Not-A-Name", ".."] {
        let output = scratch.ap(&["reset", name]);

        assert_eq!(output.status.code(), Some(1), "{name}");
        assert_eq!(stdout(&output), "");
        assert_eq!(stderr(&output), format!("ap: no agent named {name}\n"));
    }
    assert!(scratch.has_state("gone"));
    assert!(scratch.has_state("notes"));
}

// spec(ap reset): While a run of the agent is active, it refuses, even with `--force`.
// spec(ap reset): It names each active run on standard error and exits 1.
#[test]
fn reset_refuses_while_a_run_of_the_agent_is_active() {
    let scratch = Scratch::new("active");
    scratch.build("notes");
    scratch.keep_state("notes");
    let runs = Runs::new(scratch.store());
    let finished = scratch.finished_run("notes", 1);
    let oldest = runs.create("notes", 2).unwrap().name;
    let held_oldest = runs.hold(&oldest).unwrap();
    let newest = runs.create("notes", 3).unwrap().name;
    let held_newest = runs.hold(&newest).unwrap();
    let other = runs.create("other", 4).unwrap().name;
    let _held_other = runs.hold(&other).unwrap();
    // Active runs come first, even when another run has pending changes.
    scratch.pending_run("notes", 0);

    for args in [&["reset", "notes"][..], &["reset", "--force", "notes"]] {
        let output = scratch.ap(args);

        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(stdout(&output), "");
        assert_eq!(
            stderr(&output),
            format!(
                "ap: agent notes has active runs, so nothing is reset. Stop them first:\n{newest}\n{oldest}\n"
            )
        );
        assert!(scratch.has_state("notes"));
        assert!(runs.log(&finished).unwrap().is_some());
    }

    // Once they end, and another agent's active run doesn't count, it goes.
    drop(held_oldest);
    drop(held_newest);
    scratch.ok(&["reset", "--force", "notes"]);
    assert!(!scratch.has_state("notes"));
    assert_eq!(runs.get(&finished).unwrap(), None);
}

// spec(ap reset): Without `--force`, while the agent has pending changes, it lists the runs that have them on standard error, newest first, and exits 1 (see [SHARE](#share)).
// spec(SHARE): `ap rm` and `ap reset` delete pending changes too, so they refuse while an agent has any, unless you pass `--force`.
#[test]
fn reset_refuses_for_pending_changes_unless_forced() {
    let scratch = Scratch::new("pending");
    scratch.build("notes");
    scratch.keep_state("notes");
    let runs = Runs::new(scratch.store());
    let oldest = scratch.pending_run("notes", 1);
    let clean = scratch.finished_run("notes", 2);
    let newest = scratch.pending_run("notes", 3);
    let other = scratch.pending_run("other", 4);

    let output = scratch.ap(&["reset", "notes"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: agent notes has pending changes, so nothing is reset. Apply or discard them first:\n{newest}\n{oldest}\n"
        )
    );
    // Nothing is deleted: not the state, the runs, or their changes.
    assert!(scratch.has_state("notes"));
    assert!(runs.log(&clean).unwrap().is_some());
    assert!(runs.has_pending(&oldest).unwrap());
    assert!(runs.has_pending(&newest).unwrap());

    let output = scratch.ap(&["reset", "--force", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert!(!scratch.has_state("notes"));
    for run in [&oldest, &clean, &newest] {
        assert_eq!(runs.get(run).unwrap(), None, "{run}");
        assert!(!runs.list_pending().unwrap().contains(run), "{run}");
    }
    assert!(runs.has_pending(&other).unwrap());
    assert!(Agents::new(scratch.store()).get("notes").unwrap().is_some());
}

// spec(ap reset): On success, `ap reset <agent>` exits 0 and prints nothing, except on standard error when it waits (see [SHARE](#share)).
// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[cfg(target_os = "linux")]
#[test]
fn reset_force_waits_for_an_apply_that_is_landing_the_changes() {
    let scratch = Scratch::new("force-waits");
    scratch.build("notes");
    scratch.keep_state("notes");
    let runs = Runs::new(scratch.store());
    let run = scratch.pending_run("notes", 1);
    // Held as an `ap apply` of the run holds it.
    let held = runs.hold_pending(|| {}).unwrap().unwrap();
    let pending_lock = scratch.store().join("pending");
    // Held as an `ap build` of any agent holds it.
    let agents = scratch.store().join("agents/.lock");
    let writing = File::open(&agents).unwrap();
    writing.lock().unwrap();
    let mut reset = scratch.spawn(&["reset", "--force", "notes"]);
    wait_until("ap reset", || {
        reset.exited() || waits_for_a_lock(reset.id(), Some(&pending_lock))
    });

    // Nothing is deleted yet: not the changes, and not the state.
    assert!(runs.has_pending(&run).unwrap());
    assert!(scratch.has_state("notes"));
    drop(held);
    wait_until("ap reset's turn", || {
        reset.exited() || waits_for_a_lock(reset.id(), Some(&agents))
    });
    // It is its turn now, and no `ap apply` starts until it finishes.
    assert!(matches!(
        File::open(&pending_lock).unwrap().try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(runs.has_pending(&run).unwrap());
    drop(writing);

    let reset = reset.output();
    assert_eq!(reset.status.code(), Some(0), "{}", stderr(&reset));
    assert_eq!(stdout(&reset), "");
    assert_eq!(
        stderr(&reset),
        "ap: waiting for another `ap` command to finish with the pending changes\n"
    );
    assert!(!scratch.has_state("notes"));
    assert_eq!(runs.get(&run).unwrap(), None);
    assert!(!runs.list_pending().unwrap().contains(&run));
}

// spec(ap reset): On success, `ap reset <agent>` exits 0 and prints nothing, except on standard error when it waits (see [SHARE](#share)).
// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[cfg(target_os = "linux")]
#[test]
fn reset_waits_for_an_apply_that_has_landed_the_changes() {
    let scratch = Scratch::new("landed-waits");
    scratch.build("notes");
    scratch.keep_state("notes");
    let runs = Runs::new(scratch.store());
    let (run, records) = common::run_that_waits_once_landed(&runs, &scratch.root, "notes");
    let mut apply = scratch.spawn(&["apply", &run]);
    let landing = open_once_read("ap apply", &records, || apply.exited());
    assert!(landing.is_some(), "{}", stderr(&apply.output()));
    assert!(!runs.has_pending(&run).unwrap());

    let mut reset = scratch.spawn(&["reset", "notes"]);
    let pending_lock = scratch.store().join("pending");
    wait_until("ap reset", || {
        reset.exited() || waits_for_a_lock(reset.id(), Some(&pending_lock))
    });
    drop(landing);

    let apply = apply.output();
    assert_eq!(apply.status.code(), Some(0), "{}", stderr(&apply));
    assert_eq!(stderr(&apply), "");
    let made = scratch.root.join("changed/made");
    assert_eq!(fs::read_to_string(made).unwrap(), "the agent's\n");
    let reset = reset.output();
    assert_eq!(reset.status.code(), Some(0), "{}", stderr(&reset));
    assert_eq!(stdout(&reset), "");
    assert_eq!(
        stderr(&reset),
        "ap: waiting for another `ap` command to finish with the pending changes\n"
    );
    assert_eq!(runs.get(&run).unwrap(), None);
    assert!(!scratch.has_state("notes"));
}

// spec(ap reset): While a run of the agent is active, it refuses, even with `--force`.
// spec(ap reset): It names each active run on standard error and exits 1.
#[cfg(target_os = "linux")]
#[test]
fn reset_finds_a_run_that_started_before_it_took_the_lock() {
    let scratch = Scratch::new("starting");
    scratch.build("notes");
    scratch.keep_state("notes");
    let runs = Runs::new(scratch.store());
    // A run that is starting holds its agent's lock until it is active, so
    // `ap reset` waits for it.
    let lock = Agents::new(scratch.store())
        .hold_layers("notes", &[])
        .unwrap()
        .unwrap();
    let mut reset = scratch.spawn(&["reset", "--force", "notes"]);
    wait_until("ap reset", || {
        reset.exited() || waits_for_a_lock(reset.id(), None)
    });

    let run = runs.create("notes", 1).unwrap().name;
    let _held = runs.hold(&run).unwrap();
    drop(lock);

    let output = reset.output();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!("ap: agent notes has active runs, so nothing is reset. Stop them first:\n{run}\n")
    );
    assert!(scratch.has_state("notes"));
}

// spec(PERSIST): Persisted state lives in the store, under the agent's name, together with the sign-in from `AUTH login`.
#[cfg(target_os = "linux")]
#[test]
fn a_run_that_starts_while_reset_deletes_the_state_keeps_its_sign_in_in_the_store() {
    let scratch = Scratch::new("signing-in");
    scratch.build("notes");
    scratch.keep_state("notes");
    // The test stands in for an `ap reset` that holds the agent's lock,
    // because a real one and the run, both waiting for the lock, would take
    // it in no fixed order.
    let lock = Agents::new(scratch.store()).lock("notes").unwrap();
    let locked = scratch.store().join("agents/.notes.lock");
    let mut run = scratch.spawn(&["run", "notes", "-p", "hi"]);
    wait_until("the run's start", || {
        run.exited() || waits_for_a_lock(run.id(), Some(&locked))
    });
    // No run of the agent is active yet, so `ap reset` deletes its state.
    assert!(ap::store::remove_state(&scratch.store(), "notes").unwrap());
    drop(lock);

    let run = run.output();
    // The run got as far as its layers, and the OS layer is a stand-in that
    // it can't read.
    assert_eq!(run.status.code(), Some(125), "{}", stderr(&run));
    assert!(
        stderr(&run).contains("can't read the layer for OS minimal"),
        "{}",
        stderr(&run)
    );
    // `ap run` waited for its share server, which made the records of the
    // sign-in it served in the directory it was handed: the one in the
    // store, where the next run finds it, and not the one `ap reset`
    // deleted.
    let kept = scratch.store().join("state/notes/login/claude");
    assert!(kept.join("records").is_file(), "{}", stderr(&run));
}

#[test]
fn reset_takes_one_agent() {
    let scratch = Scratch::new("arguments");
    for args in [
        &["reset"][..],
        &["reset", "a", "b"],
        &["reset", "--force"],
        &["reset", "--force", "a", "b"],
        &["reset", "--force", "--force", "a"],
        &["reset", "-f", "a"],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains("ap reset [--force] agent|digest\n"),
            "{}",
            stderr(&output)
        );
    }
}

// spec(Grants): `ap reset` also takes a digest, so you can delete an old version's state.
// spec(ap reset): `ap reset <digest>` does the same for an image with no local Agentfile, with the same exit statuses, and keeps the image's approval.
#[test]
fn reset_takes_a_digest_and_keeps_the_image_s_approval() {
    let scratch = Scratch::new("digest");
    scratch.build("notes");
    let (old, new) = (sha256(b"old"), sha256(b"new"));
    let approvals = Approvals::new(scratch.store());
    let runs = Runs::new(scratch.store());
    for name in ["notes", &old, &new] {
        scratch.keep_state(name);
    }
    for digest in [&old, &new] {
        let grants = "NETWORK -\nPOLICY -\n".parse().unwrap();
        let image = Subject::Image(digest.clone());
        approvals.put(image, &grants).unwrap();
    }
    let finished = scratch.finished_run(&old, 1);
    let kept = [
        scratch.finished_run("notes", 2),
        scratch.finished_run(&new, 3),
    ];
    // It refuses while a run is active, even with `--force`, and while
    // changes are pending.
    let active = runs.create(&old, 4).unwrap().name;
    let held = runs.hold(&active).unwrap();
    for args in [&["reset", &old][..], &["reset", "--force", &old]] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(
            stderr(&output),
            format!(
                "ap: image {old} has active runs, so nothing is reset. Stop them first:\n{active}\n"
            )
        );
    }
    drop(held);
    let pending = scratch.pending_run(&old, 5);
    let output = scratch.ap(&["reset", &old]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        format!(
            "ap: image {old} has pending changes, so nothing is reset. Apply or discard them first:\n{pending}\n"
        )
    );
    assert!(scratch.has_state(&old));
    assert!(runs.get(&finished).unwrap().is_some());

    let output = scratch.ap(&["reset", "--force", &old]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert!(!scratch.has_state(&old));
    for run in [&finished, &active, &pending] {
        assert_eq!(runs.get(run).unwrap(), None);
    }
    assert!(runs.list_pending().unwrap().is_empty());
    // An agent, and another version, keep theirs.
    assert!(scratch.has_state("notes"));
    assert!(scratch.has_state(&new));
    for run in &kept {
        assert!(runs.get(run).unwrap().is_some());
    }
    // The approval stays, so the store knows the image, and it resets again.
    let image = Subject::Image(old.clone());
    assert!(approvals.get(image).unwrap().is_some());
    assert_eq!(scratch.ok(&["reset", &old]), "");
}

// spec(ap reset): If the store has no approval, state, or run under the digest, it says so on standard error and exits 1.
#[test]
fn reset_of_a_digest_the_store_has_nothing_under_fails() {
    let scratch = Scratch::new("digest-unknown");
    let digest = sha256(b"image");
    let refused = |name: &str, message: String| {
        let output = scratch.ap(&["reset", name]);
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert_eq!(stdout(&output), "");
        assert_eq!(stderr(&output), message);
    };
    let nothing = || format!("ap: the store has nothing under {digest}\n");
    refused(&digest, nothing());
    // Not a digest, so an agent's name.
    let upper = digest.to_uppercase();
    refused(&upper, format!("ap: no agent named {upper}\n"));

    // Any one of them is enough, and once it is gone, nothing is there.
    scratch.keep_state(&digest);
    scratch.ok(&["reset", &digest]);
    refused(&digest, nothing());
    scratch.finished_run(&digest, 1);
    scratch.ok(&["reset", &digest]);
    refused(&digest, nothing());
}

/// From #3431: `ap` held a directory open for each level it went down.
#[test]
fn reset_deletes_state_nested_deeper_than_the_limit_on_open_files() {
    let scratch = Scratch::new("deep");
    scratch.build("notes");
    scratch.keep_state("notes");
    nest(&scratch.store().join("state/notes"));

    let output = scratch.limited(&["reset", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!scratch.has_state("notes"));
}

/// As above, for a run's pending changes, which `ap rm --force` and
/// `ap reset --force` remove as `ap discard` does.
#[test]
fn discard_deletes_changes_nested_deeper_than_the_limit_on_open_files() {
    let scratch = Scratch::new("deep-discard");
    scratch.build("notes");
    let run = scratch.pending_run("notes", 1);
    let pending = scratch.store().join("pending").join(&run);
    nest(&pending.join("1/tree"));

    let output = scratch.limited(&["discard", &run]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!pending.exists());
}
