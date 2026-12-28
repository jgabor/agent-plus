//! `ap rm`, from SPEC.md's `ap rm` and Build sections: it removes an agent
//! from the store, and frees the layers no other agent uses. The approval
//! stays, because it belongs to the Agentfile's path.
//!
//! It refuses while a run of the agent has pending changes, as the SHARE
//! section says. It removes the agent's persisted state too, once no run of
//! the agent is active. An agent has no kept repositories yet, so there's
//! nothing else to remove.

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
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use common::{mkfifo, open_once_read, stderr, stdout, wait_until, waits_for_a_lock};
use store::{Agents, Approvals, Repositories, Runs};

/// A test's own directory, with a home directory in it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("rm").join(name);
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

    /// Runs `ap` in `dir`, with only `HOME` in its environment and no
    /// terminal.
    fn ap_in(&self, dir: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ap(&self, args: &[&str]) -> Output {
        self.ap_in(&self.root, args)
    }

    /// Starts `ap` as [`Scratch::ap`] runs it, with its output piped, in a
    /// process group of its own, as a shell starts a job.
    fn spawn(&self, args: &[&str]) -> Started {
        let child = Command::new(env!("CARGO_BIN_EXE_ap"))
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        Started(Some(child))
    }

    /// Makes the directory `name` with this Agentfile, and a file `data`
    /// holding `data`, and returns its path.
    fn project(&self, name: &str, agentfile: &str, data: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, &dir);
        fs::write(dir.join("data"), data).unwrap();
        dir
    }

    /// Runs `ap` with these arguments in `dir`, and fails the test unless it
    /// exits 0.
    fn ok_in(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.ap_in(dir, args);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    }

    /// Builds `dir`, approving `grants`, and fails the test unless it
    /// builds.
    fn build(&self, dir: &Path, grants: &str) {
        let file = self.root.join("grants");
        fs::write(&file, grants).unwrap();
        let approve = format!("--approve={}", file.display());
        self.ok_in(dir, &["build", &approve]);
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    /// The digests of the agent's layers, in order.
    fn digests(&self, name: &str) -> Vec<String> {
        let agent = Agents::new(self.store()).get(name).unwrap().unwrap();
        agent.layers.into_iter().map(|layer| layer.digest).collect()
    }

    fn has_layer(&self, digest: &str) -> bool {
        self.store().join("zstd-layers").join(digest).exists()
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

/// The OS and the locked harness, which every agent here shares, one layer
/// from `ADD`, and the harness configuration, which agents with the same
/// harness settings share.
const SIMPLE: &str = "AGENT claude\nOS minimal\nADD ./data\nNETWORK -\nPOLICY -\n";

/// The grants that `SIMPLE` asks for.
const SIMPLE_GRANTS: &str = "AGENT claude\nNETWORK -\nPOLICY -\n";

/// An Agentfile that asks for a host variable too, and its grants.
const NOTES: &str = "AGENT claude\nOS minimal\nENV NAME $USER\nNETWORK -\nPOLICY -\n";
const NOTES_GRANTS: &str = "AGENT claude\nVARIABLE USER\nNETWORK -\nPOLICY -\n";

// spec(ap rm): `ap rm <agent>` removes an agent and its persisted state.
// spec(Build): `ap rm` and rebuilds free a layer only when no agent or active run still needs it, and no repository an agent kept still depends on it (see [REPO](#repo)).
#[test]
fn rm_removes_the_agent_and_frees_only_its_own_layers() {
    let scratch = Scratch::new("removes");
    let one = scratch.project("one", SIMPLE, "one");
    let two = scratch.project("two", SIMPLE, "two");
    scratch.build(&one, SIMPLE_GRANTS);
    scratch.build(&two, SIMPLE_GRANTS);
    let ones = scratch.digests("one");
    let twos = scratch.digests("two");
    // The OS, the harness, the `ADD` layer, and the harness configuration.
    assert_eq!(ones.len(), 4);
    assert_eq!(ones[0], twos[0]);
    assert_eq!(ones[1], twos[1]);
    assert_ne!(ones[2], twos[2]);
    assert_eq!(ones[3], twos[3]);

    let output = scratch.ap(&["rm", "one"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    let listed = scratch.ok_in(&scratch.root, &["ls"]);
    assert_eq!(listed, format!("two {}\n", two.display()));
    // The layer only it used is freed, and the ones it shared stay.
    assert!(scratch.has_layer(&ones[0]));
    assert!(scratch.has_layer(&ones[1]));
    assert!(!scratch.has_layer(&ones[2]));
    assert!(scratch.has_layer(&ones[3]));
    assert!(scratch.has_layer(&twos[2]));
    assert_eq!(scratch.digests("two"), twos);
}

// spec(ap rm): `ap rm <agent>` removes an agent and its persisted state.
#[test]
fn rm_removes_the_agent_s_persisted_state_and_no_other() {
    let scratch = Scratch::new("state");
    let store = scratch.home.join(".local/share/ap");
    for name in ["one", "two"] {
        let dir = scratch.project(name, SIMPLE, name);
        scratch.build(&dir, SIMPLE_GRANTS);
        let kept = ap::store::sessions(&store, name, "claude", None).unwrap();
        fs::write(kept.join("records"), "FILE \"s1.jsonl\" 600\n").unwrap();
    }

    // What isn't an agent's name reaches no other state.
    for name in ["", "..", "one/.."] {
        let refused = ap::store::remove_state(&store, name).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput, "{name}");
    }
    scratch.ok_in(&scratch.root, &["rm", "one"]);

    assert!(!store.join("state/one").exists());
    assert!(
        store
            .join("state/two/sessions/claude/agent/records")
            .is_file()
    );

    // State that outlived its agent and runs goes too, and only once.
    ap::store::sessions(&store, "gone", "claude", None).unwrap();
    scratch.ok_in(&scratch.root, &["rm", "gone"]);
    assert!(!store.join("state/gone").exists());
    assert_eq!(scratch.ap(&["rm", "gone"]).status.code(), Some(1));
}

// spec(ap rm): `ap rm <agent>` removes an agent and its persisted state.
#[test]
fn rm_removes_persisted_state_in_a_directory_you_can_t_write_to() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("read-only-state");
    let store = scratch.store();
    let dir = scratch.project("one", SIMPLE, "one");
    scratch.build(&dir, SIMPLE_GRANTS);
    // The agent's `chmod` is only a record, and a run makes each directory
    // of the state 0700, but something else on the host can change a mode.
    let home = ap::store::home(&store, "one").unwrap();
    for (path, mode) in [("upper/read-only", 0o555), ("upper/closed", 0)] {
        let made = home.join(path);
        fs::create_dir_all(&made).unwrap();
        fs::write(made.join("file"), "").unwrap();
        fs::set_permissions(&made, fs::Permissions::from_mode(mode)).unwrap();
    }

    scratch.ok_in(&scratch.root, &["rm", "one"]);

    assert!(!store.join("state/one").exists());
}

// spec(ap rm): While a run of the agent is active, `ap rm` keeps the agent's persisted state, as it keeps the run's log.
// spec(ap rm): Once that run has ended, `ap rm <agent>` removes both and exits 0, though the agent is gone.
#[test]
fn rm_keeps_the_persisted_state_while_a_run_of_the_agent_is_active() {
    let scratch = Scratch::new("active-state");
    let store = scratch.home.join(".local/share/ap");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let kept = ap::store::sessions(&store, "notes", "claude", None).unwrap();
    let runs = Runs::new(scratch.store());
    let active = runs.create("notes", 1).unwrap();
    let held = runs.hold(&active.name).unwrap();

    scratch.ok_in(&scratch.root, &["rm", "notes"]);
    assert!(kept.is_dir());

    drop(held);
    scratch.ok_in(&scratch.root, &["rm", "notes"]);
    assert!(!store.join("state/notes").exists());
}

/// Writes a sign-in and a file in the home that the store at `store` keeps
/// for the agent `name`.
fn sign_in(store: &Path, name: &str) {
    let login = ap::store::login(store, name, "claude").unwrap();
    fs::write(login.join(".credentials.json"), "{}").unwrap();
    let home = ap::store::home(store, name).unwrap();
    fs::write(home.join("records"), "FILE \"upper/notes\" 600\n").unwrap();
}

// spec(ap rm): An agent that you build under a removed agent's name never gets the state that `ap rm` kept, or left when it was killed, because `ap build` removes that state first.
// spec(ap rm): While a run of the removed agent is active and the store has its state, `ap build` names each active run on standard error and exits 1.
#[test]
fn an_agent_built_after_rm_never_gets_the_state_of_the_removed_one() {
    let scratch = Scratch::new("state-after-rm");
    let store = scratch.store();
    let old = scratch.project("notes", SIMPLE, "old");
    let new = scratch.project("cloned/notes", SIMPLE, "new");
    scratch.build(&old, SIMPLE_GRANTS);
    sign_in(&store, "notes");
    let runs = Runs::new(&store);
    let older = runs.create("notes", 1).unwrap().name;
    let newer = runs.create("notes", 2).unwrap().name;
    let held = [&older, &newer].map(|run| runs.hold(run).unwrap());
    scratch.ok_in(&scratch.root, &["rm", "notes"]);

    // The active runs keep their state, and no agent takes it meanwhile, from
    // whichever directory.
    let approve = format!("--approve={}", scratch.root.join("grants").display());
    for dir in [&old, &new] {
        let refused = scratch.ap_in(dir, &["build", &approve]);
        assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
        assert_eq!(
            stderr(&refused),
            format!(
                "ap: agent notes was removed, but its runs are still active and use its persisted state. Stop them first:\n{newer}\n{older}\n"
            )
        );
        assert!(store.join("state/notes/login/claude").is_dir());
        assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    }

    // `ap rm` freed the stand-in for the OS layer.
    common::seed_os(&store);
    drop(held);
    scratch.build(&new, SIMPLE_GRANTS);
    assert!(!store.join("state/notes").exists());
}

// spec(ap rm): An agent that you build under a removed agent's name never gets the state that `ap rm` kept, or left when it was killed, because `ap build` removes that state first.
#[test]
fn an_agent_built_after_a_killed_rm_never_gets_the_state_it_left() {
    let scratch = Scratch::new("state-after-killed-rm");
    let store = scratch.store();
    let old = scratch.project("notes", SIMPLE, "old");
    let new = scratch.project("cloned/notes", SIMPLE, "new");
    scratch.build(&old, SIMPLE_GRANTS);
    sign_in(&store, "notes");
    // An `ap rm` that was killed after it removed the agent's record.
    let killed_rm = || fs::remove_file(store.join("agents/notes")).unwrap();
    for dir in [&new, &old] {
        killed_rm();
        scratch.build(dir, SIMPLE_GRANTS);
        assert!(!store.join("state/notes").exists());
        sign_in(&store, "notes");
    }

    // The agent's own state survives a rebuild.
    fs::write(old.join("data"), "changed").unwrap();
    scratch.build(&old, SIMPLE_GRANTS);
    assert!(store.join("state/notes/login/claude").is_dir());

    // An active run that has no state stops no build.
    ap::store::remove_state(&store, "notes").unwrap();
    let runs = Runs::new(&store);
    let active = runs.create("notes", 1).unwrap();
    let _held = runs.hold(&active.name).unwrap();
    killed_rm();
    scratch.build(&new, SIMPLE_GRANTS);
}

#[test]
fn rm_keeps_the_approval_of_the_agentfile() {
    let scratch = Scratch::new("approval");
    let dir = scratch.project("notes", NOTES, "");
    scratch.build(&dir, NOTES_GRANTS);

    scratch.ok_in(&scratch.root, &["rm", "notes"]);

    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    let approvals = Approvals::new(scratch.store());
    let kept = approvals.get(&dir.join("Agentfile")).unwrap();
    let kept = kept.map(|grants| grants.to_string());
    assert_eq!(kept.as_deref(), Some(NOTES_GRANTS));
    // `ap rm` freed the stand-in for the OS layer, so put it back, and the
    // rebuild downloads nothing. With no terminal to ask on, the build goes
    // ahead only because the grants are still approved.
    common::seed_os(&scratch.store());
    scratch.ok_in(&dir, &["build"]);
    assert_eq!(
        scratch.ok_in(&scratch.root, &["ls"]),
        format!("notes {}\n", dir.display())
    );
}

// spec(Commands): When the agent or the run that a command acts on doesn't exist, the command says so on standard error.
// spec(Commands): It exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap mcp`, or `ap inspect --network`, and with status 1 if it is any other.
#[test]
fn rm_of_an_unknown_agent_fails_and_names_it() {
    let scratch = Scratch::new("unknown");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);

    for name in ["other", "Not-A-Name"] {
        let output = scratch.ap(&["rm", name]);

        assert_eq!(output.status.code(), Some(1), "{name}");
        assert_eq!(stdout(&output), "");
        assert_eq!(stderr(&output), format!("ap: no agent named {name}\n"));
    }
    assert_eq!(
        scratch.ok_in(&scratch.root, &["ls"]),
        format!("notes {}\n", dir.display())
    );
}

// spec(ap logs): A finished run's log is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
// spec(ap trace): A run's transcript is kept and deleted with its log, so a finished run's transcript is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
// spec(ap rm): Once that run has ended, `ap rm <agent>` removes both and exits 0, though the agent is gone.
#[test]
fn rm_deletes_the_logs_of_finished_runs_and_keeps_an_active_run_s() {
    let scratch = Scratch::new("logs");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let finished = runs.create("notes", 1).unwrap();
    runs.create_log(&finished.name).unwrap();
    runs.create_transcript(&finished.name).unwrap();
    let active = runs.create("notes", 2).unwrap();
    runs.create_log(&active.name).unwrap();
    runs.create_transcript(&active.name).unwrap();
    let held = runs.hold(&active.name).unwrap();
    let other = runs.create("other", 3).unwrap();
    runs.create_log(&other.name).unwrap();
    runs.create_transcript(&other.name).unwrap();

    scratch.ok_in(&scratch.root, &["rm", "notes"]);
    assert!(runs.log(&finished.name).unwrap().is_none());
    assert!(runs.transcript(&finished.name).unwrap().is_none());
    assert_eq!(runs.get(&finished.name).unwrap(), None);
    assert!(runs.log(&active.name).unwrap().is_some());
    assert!(runs.transcript(&active.name).unwrap().is_some());
    assert!(runs.log(&other.name).unwrap().is_some());
    assert!(runs.transcript(&other.name).unwrap().is_some());

    // Once the run ends, `ap rm` deletes its log and transcript, though the agent is gone.
    drop(held);
    scratch.ok_in(&scratch.root, &["rm", "notes"]);
    assert!(runs.log(&active.name).unwrap().is_none());
    assert!(runs.transcript(&active.name).unwrap().is_none());
    let output = scratch.ap(&["rm", "notes"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(runs.log(&other.name).unwrap().is_some());
    assert!(runs.transcript(&other.name).unwrap().is_some());
}

// spec(Build): `ap rm` and rebuilds free a layer only when no agent or active run still needs it, and no repository an agent kept still depends on it (see [REPO](#repo)).
#[cfg(target_os = "linux")]
#[test]
fn rm_waits_for_a_starting_run_to_open_its_layers() {
    let scratch = Scratch::new("starting");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let digests = scratch.digests("notes");
    // The run stops at its first layer, whose uncompressed copy is a FIFO
    // that opens once the test opens it to write. A second link keeps it
    // within the test's reach after `ap rm` frees the layer.
    let plain = scratch.store().join("plain-layers");
    fs::create_dir_all(&plain).unwrap();
    mkfifo(&plain.join(&digests[0]));
    let gate = scratch.root.join("gate");
    fs::hard_link(plain.join(&digests[0]), &gate).unwrap();
    let runs = Runs::new(scratch.store());
    let mut run = scratch.spawn(&["run", "notes", "-p", "hi"]);
    wait_until("the run's start", || {
        let listed = runs.list().unwrap().runs;
        run.exited() || listed.iter().any(|run| runs.active(&run.name).unwrap())
    });

    let mut rm = scratch.spawn(&["rm", "notes"]);
    wait_until("ap rm", || rm.exited() || waits_for_a_lock(rm.id(), None));
    // Opened once the run waits at the layer, or never if it ended first.
    drop(open_once_read("the run's first layer", &gate, || {
        run.exited()
    }));

    let run = run.output();
    let rm = rm.output();
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    // The run read every layer, so it got as far as its boot, which a
    // dynamically linked `ap` refuses.
    assert_eq!(run.status.code(), Some(125), "{}", stderr(&run));
    assert!(
        stderr(&run).contains("dynamically linked"),
        "{}",
        stderr(&run)
    );
    // `ap rm` frees the layers once the run has them open.
    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    for digest in &digests {
        assert!(!scratch.has_layer(digest), "{digest}");
    }
}

// spec(Run): While a run is suspended as it starts, `ap build`, `ap rm`, and `ap reset` of another agent don't wait for it.
#[cfg(target_os = "linux")]
#[test]
fn a_run_suspended_while_it_starts_holds_up_no_other_agent() {
    let scratch = Scratch::new("suspended");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let other = scratch.project("other", SIMPLE, "other");
    scratch.build(&other, SIMPLE_GRANTS);
    // It keeps the layers that every agent here shares, whichever command on
    // `notes` goes first.
    let kept = scratch.project("kept", SIMPLE, "kept");
    scratch.build(&kept, SIMPLE_GRANTS);
    let digests = scratch.digests("notes");
    let runs = Runs::new(scratch.store());
    // Pending changes have a lock of their own once the store has a place
    // for them.
    run_sharing(&scratch, "other", 1);
    // The run can't open its first layer, whose uncompressed copy is a FIFO,
    // until the test opens it to write.
    let plain = scratch.store().join("plain-layers");
    fs::create_dir_all(&plain).unwrap();
    let gate = plain.join(&digests[0]);
    mkfifo(&gate);
    let mut run = scratch.spawn(&["run", "notes", "-p", "hi"]);
    wait_until("the run's start", || {
        let listed = runs.list().unwrap().runs;
        run.exited() || listed.iter().any(|run| runs.active(&run.name).unwrap())
    });

    // As Ctrl-Z does.
    signal_job(&run, libc::SIGTSTP);
    wait_until("the run to stop", || run.exited() || stopped(run.id()));
    // What waits for the run, because it names its agent, holds up no other
    // agent either.
    let mut rm = scratch.spawn(&["rm", "notes"]);
    let mut replace = scratch.spawn(&["build", "--replace", "-t", "notes", "./kept"]);
    let locked = scratch.store().join("agents/.notes.lock");
    for waits in [&mut rm, &mut replace] {
        wait_until("a command on the run's agent", || {
            waits.exited() || waits_for_a_lock(waits.id(), Some(&locked))
        });
        assert!(!waits.exited());
    }
    for args in [
        &["build", "./other"][..],
        &["build", "--replace", "./other"],
        &["reset", "other"],
        &["rm", "other"],
    ] {
        // So that each build has a layer to record.
        fs::write(other.join("data"), args.join(" ")).unwrap();
        let mut command = scratch.spawn(args);
        wait_until(&args.join(" "), || command.exited());
        let output = command.output();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    assert!(stopped(run.id()));
    assert!(!rm.exited() && !replace.exited());

    // As `fg` does. The run still has every layer, so it gets as far as its
    // boot, which a dynamically linked `ap` refuses.
    signal_job(&run, libc::SIGCONT);
    drop(open_once_read("the run's first layer", &gate, || {
        run.exited()
    }));
    let run = run.output();
    assert!(
        stderr(&run).contains("dynamically linked"),
        "{}",
        stderr(&run)
    );
    for waited in [rm, replace] {
        let output = waited.output();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
}

// `ap run` starts some processes by a `vfork`, and sleeps until the new one
// begins its program. A stop that took effect there first would hold both
// for good.
//
// spec(Run): **Suspended.** While job control suspends `ap run`, the whole run is paused: the harness and its VM, its shares, and its network.
// spec(Run): When `ap run` resumes, the run goes on from where it was.
#[cfg(target_os = "linux")]
#[test]
fn a_run_suspended_as_it_starts_a_process_stops_and_goes_on() {
    let scratch = Scratch::new("suspended-in-a-start");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    // The stand-in for the OS image isn't a layer that a run can uncompress,
    // so it has an uncompressed copy.
    let plain = scratch.store().join("plain-layers");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join(&scratch.digests("notes")[0]), "").unwrap();
    let (starts, mut run) = Starts::of(|| scratch.spawn(&["run", "notes", "-p", "hi"]));

    let mut held = Vec::new();
    wait_until("the run", || {
        let Some(start) = starts.next() else {
            return run.exited();
        };
        // One that stopped with the run asks again once it resumes.
        if !held.contains(&(start.pid, start.call)) {
            held.push((start.pid, start.call));
            signal_job(&run, libc::SIGTSTP);
            wait_until("the signal to reach the process", || {
                stopped(start.pid) || blocks(start.pid, libc::SIGTSTP) || !in_job(start.pid, &run)
            });
            starts.go_on(&start);
            // The process stops with it, unless it has left the job.
            wait_until("the run to stop", || {
                // The process may have more of these calls to make before its
                // program starts, and `ap run` can't stop until then.
                if let Some(start) = starts.next() {
                    starts.go_on(&start);
                }
                run.exited()
                    || stopped(run.id()) && (stopped(start.pid) || !in_job(start.pid, &run))
            });
            if run.exited() {
                return true;
            }
            signal_job(&run, libc::SIGCONT);
        } else {
            starts.go_on(&start);
        }
        false
    });

    // It got as far as its boot, which a dynamically linked `ap` refuses.
    let run = run.output();
    assert!(
        stderr(&run).contains("dynamically linked"),
        "{}",
        stderr(&run)
    );
    // The cleanup process as it leaves the job, the network process, and the
    // run process.
    let calls: Vec<_> = held.iter().map(|(_, call)| *call).collect();
    assert_eq!(
        calls,
        [libc::SYS_setpgid, libc::SYS_execve, libc::SYS_execve]
    );
}

// A run that starts settles the agent's home, and writes which layers it
// needs, so one that ends doesn't write over that.
#[cfg(target_os = "linux")]
#[test]
fn a_run_that_ends_frees_its_home_s_layers_once_no_run_is_starting() {
    let scratch = Scratch::new("ends-while-starting");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let store = scratch.store();
    let state = store::state(&store, "notes");
    fs::create_dir_all(&state).unwrap();
    let left = store::Layers::new(&store).put(b"left", 3).unwrap();
    let mut kept = Repositories::default();
    kept.left.insert(left.clone());
    kept.write(&state).unwrap();
    let agents = Agents::new(&store);
    let starting = agents.hold_layers("notes", &[]).unwrap().unwrap();

    std::thread::scope(|scope| {
        let ending = scope.spawn(|| agents.free_left("notes"));
        let locked = store.join("agents/.notes.lock");
        wait_until("the run that ends", || {
            ending.is_finished() || waits_for_a_lock(std::process::id(), Some(&locked))
        });
        assert_eq!(Repositories::read(&state).unwrap(), kept);
        assert!(scratch.has_layer(&left));
        drop(starting);
        ending.join().unwrap().unwrap();
    });

    assert!(Repositories::read(&state).unwrap().left.is_empty());
    assert!(!scratch.has_layer(&left));
}

/// Sends `signal` to each process in the job of `ap`, as a terminal does.
fn signal_job(ap: &Started, signal: i32) {
    // SAFETY: this call takes plain integers, and `ap`, which this test
    // hasn't reaped, leads a process group of its own.
    assert_eq!(unsafe { libc::kill(-(ap.id() as i32), signal) }, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_whose_agent_is_removed_while_it_starts_fails_with_no_record() {
    let scratch = Scratch::new("removed-while-starting");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    // The test stands in for an `ap rm` that holds the agent's lock, which
    // writers take.
    let lock = Agents::new(scratch.store()).lock("notes").unwrap();
    let mut run = scratch.spawn(&["run", "notes", "-p", "hi"]);
    wait_until("the run's start", || {
        run.exited() || waits_for_a_lock(run.id(), None)
    });
    fs::remove_file(scratch.store().join("agents/notes")).unwrap();
    drop(lock);

    let run = run.output();
    assert_eq!(run.status.code(), Some(125), "{}", stderr(&run));
    assert_eq!(
        stderr(&run),
        "ap: agent notes was removed or rebuilt while the run started\n"
    );
    let runs = Runs::new(scratch.store());
    assert_eq!(runs.list().unwrap().runs, Vec::new());
}

// spec(PERSIST): Persisted state lives in the store, under the agent's name, together with the sign-in from `AUTH login`.
#[cfg(target_os = "linux")]
#[test]
fn a_run_whose_state_is_removed_while_it_starts_keeps_its_sessions_in_the_store() {
    let scratch = Scratch::new("state-removed-while-starting");
    let agentfile = format!("{SIMPLE}PERSIST sessions\n");
    let dir = scratch.project("notes", &agentfile, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    // An earlier run's sessions.
    ap::store::sessions(&scratch.store(), "notes", "claude", None).unwrap();
    // The test stands in for an `ap rm` that holds the agent's lock, and for
    // a rebuild after it that records the same layers, so the agent stays.
    let lock = Agents::new(scratch.store()).lock("notes").unwrap();
    let locked = scratch.store().join("agents/.notes.lock");
    let mut run = scratch.spawn(&["run", "notes", "-p", "hi"]);
    wait_until("the run's start", || {
        run.exited() || waits_for_a_lock(run.id(), Some(&locked))
    });
    // No run of the agent is active yet, so `ap rm` removes its state.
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
    // sessions it served in the directory it was handed: the one in the
    // store, where the next run finds them, and not the one `ap rm` removed.
    let kept = scratch.store().join("state/notes/sessions/claude/agent");
    assert!(kept.join("records").is_file(), "{}", stderr(&run));
}

// spec(ap rm): A run's record that `ap` can't read in full, as after a power loss, never stops `ap rm` or `ap reset`.
// spec(ap rm): If the record still says which agent the run started, and when, they remove the run with that agent's other runs.
// spec(ap rm): Otherwise, they leave the run as it is.
#[test]
fn a_record_that_can_t_be_read_stops_no_rm_or_reset() {
    let scratch = Scratch::new("damaged");
    let runs = Runs::new(scratch.store());
    let logged = |agent: &str| {
        let run = runs.create(agent, 1).unwrap().name;
        runs.create_log(&run).unwrap();
        run
    };
    // A power loss can leave zeros where the line `EXITED 0` was.
    let cut = |agent: &str| {
        let run = logged(agent);
        runs.appending(&run).unwrap().write_all(&[0; 9]).unwrap();
        run
    };
    let others = cut("other");
    // This one no longer says whose run it is.
    let lost = scratch.store().join("runs/lost");
    fs::write(&lost, [0; 40]).unwrap();
    runs.create_log("lost").unwrap();

    for args in [&["rm"][..], &["rm", "--force"], &["reset"]] {
        let dir = scratch.project("notes", SIMPLE, "notes");
        scratch.build(&dir, SIMPLE_GRANTS);
        let removed = [logged("notes"), cut("notes")];

        let output = scratch.ap(&[args, &["notes"]].concat());

        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert_eq!(stderr(&output), "", "{args:?}");
        for run in &removed {
            assert!(!scratch.store().join("runs").join(run).exists(), "{args:?}");
            assert!(runs.log(run).unwrap().is_none(), "{args:?}");
        }
        assert!(runs.log(&others).unwrap().is_some(), "{args:?}");
    }

    scratch.ok_in(&scratch.root, &["rm", "other"]);
    assert!(runs.log(&others).unwrap().is_none());
    assert!(lost.exists());
    assert!(runs.log("lost").unwrap().is_some());
}

/// Records a finished run of `agent` with one copy-on-write share, and
/// returns its name and the share's pending directory. The share has no
/// changes yet.
fn run_sharing(scratch: &Scratch, agent: &str, started: u128) -> (String, PathBuf) {
    let runs = Runs::new(scratch.store());
    let run = runs.create(agent, started).unwrap();
    runs.create_pending(&run.name).unwrap();
    let pending = runs.create_pending_share(&run.name, &scratch.root).unwrap();
    fs::create_dir(pending.join("tree")).unwrap();
    fs::write(pending.join("records"), "").unwrap();
    (run.name, pending)
}

// spec(SHARE): `ap rm` and `ap reset` delete pending changes too, so they refuse while an agent has any, unless you pass `--force`.
// spec(ap rm): When it refuses, it lists the runs with pending changes, newest first.
#[test]
fn rm_refuses_while_a_run_of_the_agent_has_pending_changes() {
    let scratch = Scratch::new("pending");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let (oldest, oldest_pending) = run_sharing(&scratch, "notes", 1);
    fs::write(oldest_pending.join("records"), "DELETE \"data\"\n").unwrap();
    let (clean, _) = run_sharing(&scratch, "notes", 2);
    let (newest, newest_pending) = run_sharing(&scratch, "notes", 3);
    fs::write(newest_pending.join("records"), "DELETE \"data\"\n").unwrap();
    let (other, other_pending) = run_sharing(&scratch, "other", 4);
    fs::write(other_pending.join("records"), "DELETE \"data\"\n").unwrap();

    let output = scratch.ap(&["rm", "notes"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!(
            "ap: agent notes has pending changes, so nothing is removed. Apply or discard them first:\n{newest}\n{oldest}\n"
        )
    );
    // Nothing is removed: not the agent, its runs, or their changes.
    assert_eq!(
        scratch.ok_in(&scratch.root, &["ls"]),
        format!("notes {}\n", dir.display())
    );
    for run in [&oldest, &clean, &newest] {
        assert!(runs.get(run).unwrap().is_some(), "{run}");
    }
    assert!(runs.has_pending(&oldest).unwrap());
    assert!(runs.has_pending(&newest).unwrap());

    // Once the changes are gone, and another agent's don't count, it goes.
    scratch.ok_in(&scratch.root, &["discard", &oldest]);
    scratch.ok_in(&scratch.root, &["discard", &newest]);
    scratch.ok_in(&scratch.root, &["rm", "notes"]);
    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    assert!(runs.has_pending(&other).unwrap());
}

// spec(SHARE): `ap rm` and `ap reset` delete pending changes too, so they refuse while an agent has any, unless you pass `--force`.
#[test]
fn rm_refuses_for_pending_changes_after_the_agent_is_gone() {
    let scratch = Scratch::new("pending-gone");
    let runs = Runs::new(scratch.store());
    let (run, pending) = run_sharing(&scratch, "notes", 1);
    fs::write(pending.join("records"), "DELETE \"data\"\n").unwrap();

    let output = scratch.ap(&["rm", "notes"]);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!(
            "ap: agent notes has pending changes, so nothing is removed. Apply or discard them first:\n{run}\n"
        )
    );
    assert!(runs.get(&run).unwrap().is_some());
    assert!(runs.has_pending(&run).unwrap());
}

// spec(SHARE): `ap rm` and `ap reset` delete pending changes too, so they refuse while an agent has any, unless you pass `--force`.
#[cfg(target_os = "linux")]
#[test]
fn rm_keeps_a_run_that_gains_pending_changes_while_it_removes_the_agent() {
    let scratch = Scratch::new("pending-meanwhile");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let (run, pending) = run_sharing(&scratch, "notes", 1);
    runs.create_log(&run).unwrap();
    let held = runs.hold(&run).unwrap();
    // The test holds the lock on the store's agents, so `ap rm` waits for it
    // after it found no pending changes, and before it removes the runs.
    let lock = File::open(scratch.store().join("agents/.lock")).unwrap();
    lock.lock().unwrap();
    let mut rm = scratch.spawn(&["rm", "notes"]);
    wait_until("ap rm", || rm.exited() || waits_for_a_lock(rm.id(), None));

    // Meanwhile the run changes a file, and finishes.
    fs::write(pending.join("records"), "DELETE \"data\"\n").unwrap();
    drop(held);
    drop(lock);

    let rm = rm.output();
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    assert!(runs.get(&run).unwrap().is_some());
    assert!(runs.log(&run).unwrap().is_some());
    assert!(runs.has_pending(&run).unwrap());
}

// spec(SHARE): `ap rm` and `ap reset` delete pending changes too, so they refuse while an agent has any, unless you pass `--force`.
// spec(ap rm): `ap rm --force` keeps an active run's pending changes, as it keeps the run's log.
// spec(ap trace): A run's transcript is kept and deleted with its log, so a finished run's transcript is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
#[test]
fn rm_force_deletes_the_pending_changes_of_the_agent_s_finished_runs() {
    let scratch = Scratch::new("force");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let (finished, finished_pending) = run_sharing(&scratch, "notes", 1);
    fs::write(finished_pending.join("records"), "DELETE \"data\"\n").unwrap();
    runs.create_log(&finished).unwrap();
    runs.create_transcript(&finished).unwrap();
    let (active, active_pending) = run_sharing(&scratch, "notes", 2);
    fs::write(active_pending.join("records"), "DELETE \"data\"\n").unwrap();
    runs.create_log(&active).unwrap();
    runs.create_transcript(&active).unwrap();
    let held = runs.hold(&active).unwrap();
    let (other, other_pending) = run_sharing(&scratch, "other", 3);
    fs::write(other_pending.join("records"), "DELETE \"data\"\n").unwrap();
    runs.create_transcript(&other).unwrap();

    let output = scratch.ap(&["rm", "--force", "notes"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert_eq!(stderr(&output), "");
    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    assert_eq!(runs.get(&finished).unwrap(), None);
    assert!(runs.log(&finished).unwrap().is_none());
    assert!(runs.transcript(&finished).unwrap().is_none());
    assert!(!runs.has_pending(&finished).unwrap());
    assert!(!runs.list_pending().unwrap().contains(&finished));
    // The active run's share server may still be writing, so its changes,
    // its log, and its transcript stay, and so do another agent's.
    assert!(runs.has_pending(&active).unwrap());
    assert!(runs.log(&active).unwrap().is_some());
    assert!(runs.transcript(&active).unwrap().is_some());
    assert!(runs.has_pending(&other).unwrap());
    assert!(runs.transcript(&other).unwrap().is_some());

    // Once the run ends, `ap rm --force` deletes its changes and transcript too.
    drop(held);
    scratch.ok_in(&scratch.root, &["rm", "--force", "notes"]);
    assert_eq!(runs.get(&active).unwrap(), None);
    assert!(runs.transcript(&active).unwrap().is_none());
    assert!(!runs.list_pending().unwrap().contains(&active));
    assert!(runs.has_pending(&other).unwrap());
    assert!(runs.transcript(&other).unwrap().is_some());
}

// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[cfg(target_os = "linux")]
#[test]
fn rm_force_waits_for_an_apply_that_is_landing_the_changes() {
    let scratch = Scratch::new("force-waits");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let (run, pending) = run_sharing(&scratch, "notes", 1);
    fs::write(pending.join("records"), "DELETE \"data\"\n").unwrap();
    // Held as an `ap apply` of the run holds it.
    let held = runs.hold_pending(|| {}).unwrap().unwrap();
    let pending_lock = scratch.store().join("pending");
    // Held as an `ap build` of any agent holds it.
    let agents = scratch.store().join("agents/.lock");
    let writing = File::open(&agents).unwrap();
    writing.lock().unwrap();
    let mut rm = scratch.spawn(&["rm", "--force", "notes"]);
    wait_until("ap rm", || {
        rm.exited() || waits_for_a_lock(rm.id(), Some(&pending_lock))
    });

    // Nothing is removed yet: not the changes, and not the agent.
    assert!(runs.has_pending(&run).unwrap());
    assert!(Agents::new(scratch.store()).get("notes").unwrap().is_some());
    drop(held);
    wait_until("ap rm's turn", || {
        rm.exited() || waits_for_a_lock(rm.id(), Some(&agents))
    });
    // It is its turn now, and no `ap apply` starts until it finishes.
    assert!(matches!(
        File::open(&pending_lock).unwrap().try_lock(),
        Err(TryLockError::WouldBlock)
    ));
    assert!(runs.has_pending(&run).unwrap());
    drop(writing);

    let rm = rm.output();
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    assert_eq!(
        stderr(&rm),
        "ap: waiting for another `ap` command to finish with the pending changes\n"
    );
    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
    assert_eq!(runs.get(&run).unwrap(), None);
    assert!(!runs.list_pending().unwrap().contains(&run));
}

// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[cfg(target_os = "linux")]
#[test]
fn rm_waits_for_an_apply_that_has_landed_the_changes() {
    let scratch = Scratch::new("landed-waits");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let (run, records) = common::run_that_waits_once_landed(&runs, &scratch.root, "notes");
    let mut apply = scratch.spawn(&["apply", &run]);
    let landing = open_once_read("ap apply", &records, || apply.exited());
    assert!(landing.is_some(), "{}", stderr(&apply.output()));
    assert!(!runs.has_pending(&run).unwrap());

    let mut rm = scratch.spawn(&["rm", "notes"]);
    let pending_lock = scratch.store().join("pending");
    wait_until("ap rm", || {
        rm.exited() || waits_for_a_lock(rm.id(), Some(&pending_lock))
    });
    drop(landing);

    let apply = apply.output();
    assert_eq!(apply.status.code(), Some(0), "{}", stderr(&apply));
    assert_eq!(stderr(&apply), "");
    let made = scratch.root.join("changed/made");
    assert_eq!(fs::read_to_string(made).unwrap(), "the agent's\n");
    let rm = rm.output();
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    assert_eq!(
        stderr(&rm),
        "ap: waiting for another `ap` command to finish with the pending changes\n"
    );
    assert_eq!(runs.get(&run).unwrap(), None);
    assert_eq!(scratch.ok_in(&scratch.root, &["ls"]), "");
}

// spec(SHARE): `ap rm` and `ap reset` delete pending changes too, so they refuse while an agent has any, unless you pass `--force`.
#[cfg(target_os = "linux")]
#[test]
fn a_run_stays_active_while_its_share_server_answers_a_request() {
    let scratch = Scratch::new("server-answers");
    let dir = scratch.project("notes", SIMPLE, "notes");
    scratch.build(&dir, SIMPLE_GRANTS);
    let runs = Runs::new(scratch.store());
    let run = runs.create("notes", 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    let pending = runs.create_pending_share(&run, &dir).unwrap();
    runs.create_log(&run).unwrap();
    // The test is `ap run` and its run process: it locks the record, and
    // starts the share server with a copy, as `ap run` does.
    let record = runs.lock(&run).unwrap();
    let root = File::open(&dir).unwrap();
    let kept = File::open(&pending).unwrap();
    let roots = [share::Root::new(
        root.as_fd(),
        share::Mode::CopyOnWrite(kept.as_fd()),
    )];
    let ap = Path::new(env!("CARGO_BIN_EXE_ap"));
    let share::Servers { mut started, .. } = share::start(
        ap,
        &roots,
        &[],
        Some(record.as_fd()),
        ap::output::stderr().as_fd(),
    )
    .unwrap();
    let share::Started { process, socket } = started.remove(0);
    let mut process = Killed(process);
    drop((root, kept));
    // The server holds still while the guest's request to make a directory
    // waits in its socket, and the run process exits.
    let pid = process.0.id();
    // SAFETY: this call takes plain integers, and the process is the
    // server this test started.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGSTOP) }, 0);
    wait_until("the share server to stop", || {
        stopped(pid) || process.0.try_wait().unwrap().is_some()
    });
    assert!(stopped(pid), "the share server exited");
    let mut socket = File::from(socket);
    socket.write_all(&mkdir_frame(b"made")).unwrap();
    drop(socket);
    drop(record);

    assert!(runs.active(&run).unwrap());
    scratch.ok_in(&scratch.root, &["rm", "notes"]);
    assert_eq!(runs.pending_shares(&run).unwrap().len(), 1);

    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGCONT) }, 0);
    // Its answer finds the run process gone.
    process.0.wait().unwrap();
    assert!(!runs.active(&run).unwrap());
    assert!(runs.has_pending(&run).unwrap());
    assert!(pending.join("tree/made").is_dir());
    let output = scratch.ap(&["rm", "notes"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_server_that_keeps_pending_changes_holds_the_record() {
    let scratch = Scratch::new("server-keeps");
    let runs = Runs::new(scratch.store());
    let run = runs.create("notes", 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    let pending = runs.create_pending_share(&run, &scratch.root).unwrap();
    let record = runs.lock(&run).unwrap();
    let root = File::open(&scratch.root).unwrap();
    let kept = File::open(&pending).unwrap();
    let roots = [
        share::Root::new(root.as_fd(), share::Mode::ReadWrite),
        share::Root::new(root.as_fd(), share::Mode::CopyOnWrite(kept.as_fd())),
    ];
    let ap = Path::new(env!("CARGO_BIN_EXE_ap"));
    let servers = share::start(
        ap,
        &roots,
        &[],
        Some(record.as_fd()),
        ap::output::stderr().as_fd(),
    )
    .unwrap();
    drop((root, kept, record));
    let mut held = Vec::new();
    for server in servers.started {
        let pid = server.process.id();
        let process = Killed(server.process);
        // `start` can return before `/proc` shows the server's arguments.
        // The server answers an empty frame only once it runs, and by then
        // `/proc` shows them.
        let mut socket = File::from(server.socket);
        socket.write_all(&[0; 8]).unwrap();
        let mut answer = [1; 4];
        socket.read_exact(&mut answer).unwrap();
        assert_eq!(answer, [0; 4]);
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
        held.push((args[1].to_vec(), args.contains(&&b"keep"[..])));
        drop(socket);
        drop(process);
    }

    // The `rw` share's server changes modes and times, so it holds nothing
    // but its shares.
    assert_eq!(held, [(b"rw".to_vec(), false), (b"keep".to_vec(), true)]);
}

/// A process that is killed if the test fails before it ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether the process `pid` is stopped, as `/proc/<pid>/stat` says.
fn stopped(pid: u32) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rsplit_once(") ")
        .is_some_and(|(_, state)| state.starts_with('T'))
}

/// Whether the process `pid` blocks `signal`, as `/proc/<pid>/status` says.
#[cfg(target_os = "linux")]
fn blocks(pid: u32, signal: i32) -> bool {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    (status.lines())
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .is_some_and(|mask| u64::from_str_radix(mask.trim(), 16).unwrap() & 1 << (signal - 1) != 0)
}

/// Whether the process `pid` is in the job of `ap`.
#[cfg(target_os = "linux")]
fn in_job(pid: u32, ap: &Started) -> bool {
    // SAFETY: this call takes and returns plain integers.
    unsafe { libc::getpgid(pid as i32) == ap.id() as i32 }
}

/// Holds each process that an `ap` starts at the calls that begin it:
/// `setpgid`, by which it leaves the job, and `execve`, by which it starts
/// its program. Dropped, it fails the calls that it holds.
#[cfg(target_os = "linux")]
struct Starts(File);

/// A process that [`Starts`] holds at `call`.
#[cfg(target_os = "linux")]
struct Start {
    id: u64,
    pid: u32,
    call: libc::c_long,
}

#[cfg(target_os = "linux")]
impl Starts {
    /// What `start` starts, and each later start by that.
    fn of(start: impl FnOnce() -> Started + Send) -> (Starts, Started) {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            // The filter is for a thread and what it starts, so it is on a
            // thread that does nothing else.
            let started = scope.spawn(move || {
                sender.send(Starts::hold()).unwrap();
                start()
            });
            let starts = receiver.recv().unwrap();
            // The `ap` itself, in a job of its own.
            for call in [libc::SYS_setpgid, libc::SYS_execve] {
                wait_until("the start of `ap`", || {
                    let start = starts.next();
                    start.is_some_and(|start| {
                        assert_eq!(start.call, call);
                        starts.go_on(&start);
                        true
                    })
                });
            }
            (starts, started.join().unwrap())
        })
    }

    /// Holds the calls of what this thread starts from here on.
    fn hold() -> Starts {
        let step = |code: u32, if_true, if_false, value| libc::sock_filter {
            code: code as u16,
            jt: if_true,
            jf: if_false,
            k: value,
        };
        let is = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
        // The number of the call is the first word of what the filter reads.
        let mut filter = [
            step(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
            step(is, 1, 0, libc::SYS_setpgid as u32),
            step(is, 0, 1, libc::SYS_execve as u32),
            step(libc::BPF_RET, 0, 0, libc::SECCOMP_RET_USER_NOTIF),
            step(libc::BPF_RET, 0, 0, libc::SECCOMP_RET_ALLOW),
        ];
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: `program` and the filter it points at outlive the calls,
        // and the descriptor is new, so nothing else owns it.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            let listener = libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                &raw const program,
            );
            assert!(listener >= 0, "{}", std::io::Error::last_os_error());
            Starts(File::from_raw_fd(listener as i32))
        }
    }

    /// The next process that it holds, if one waits now.
    fn next(&self) -> Option<Start> {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll` and `held` outlive the calls, and a zeroed
        // `seccomp_notif` is valid, and what the kernel asks for.
        unsafe {
            if libc::poll(&raw mut poll, 1, 0) != 1 || poll.revents & libc::POLLIN == 0 {
                return None;
            }
            let mut held: libc::seccomp_notif = std::mem::zeroed();
            let fd = self.0.as_raw_fd();
            // It fails for a process that ended meanwhile.
            (libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_RECV, &raw mut held) == 0).then(|| Start {
                id: held.id,
                pid: held.pid,
                call: libc::c_long::from(held.data.nr),
            })
        }
    }

    /// Lets a process that it holds make its call. A signal that the process
    /// took meanwhile ended the call, and then this does nothing.
    fn go_on(&self, start: &Start) {
        let mut answer = libc::seccomp_notif_resp {
            id: start.id,
            val: 0,
            error: 0,
            flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
        };
        // SAFETY: `answer` outlives the call.
        unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_SEND,
                &raw mut answer,
            )
        };
    }
}

/// A frame for the share server's socket: share 0's FUSE request to make
/// the directory `name` at the share's root.
fn mkdir_frame(name: &[u8]) -> Vec<u8> {
    const MKDIR: u32 = 9;
    const ROOT: u64 = 1;
    let mut body = 0o755_u32.to_le_bytes().to_vec();
    body.extend(0o022_u32.to_le_bytes());
    body.extend(name);
    body.push(0);
    let mut request = ((40 + body.len()) as u32).to_le_bytes().to_vec();
    request.extend(MKDIR.to_le_bytes());
    request.extend(2_u64.to_le_bytes());
    request.extend(ROOT.to_le_bytes());
    request.extend([0; 16]);
    request.extend(body);
    let mut frame = (request.len() as u32).to_le_bytes().to_vec();
    frame.extend(0_u32.to_le_bytes());
    frame.extend(request);
    frame
}

#[test]
fn rm_takes_one_agent() {
    let scratch = Scratch::new("arguments");
    for args in [
        &["rm"][..],
        &["rm", "a", "b"],
        &["rm", "--force"],
        &["rm", "--force", "a", "b"],
        &["rm", "--force", "--force", "a"],
        &["rm", "-f", "a"],
    ] {
        let output = scratch.ap(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            stderr(&output).contains("ap rm [--force] agent\n"),
            "{}",
            stderr(&output)
        );
    }
}

#[test]
fn usage_lists_rm() {
    let scratch = Scratch::new("usage");
    let output = scratch.ap(&[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("ap rm [--force] agent\n"),
        "{}",
        stderr(&output)
    );
}
