use super::*;

/// The program on `PATH`, not a shell builtin of the same name.
fn external(program: &str) -> String {
    let path = env::var("PATH").expect("PATH is set");
    env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|file| file.is_file())
        .unwrap_or_else(|| panic!("no `{program}` on PATH"))
        .display()
        .to_string()
}

/// Runs `command` with stdout and stderr going to files in `repo.temp`, so a
/// test that waits before reading them never fills a pipe buffer.
struct Running {
    child: Option<std::process::Child>,
    out: std::path::PathBuf,
    err: std::path::PathBuf,
}

impl Running {
    fn spawn(repo: &Repo, command: &mut Command) -> Running {
        let out = repo.temp.join("merge.out");
        let err = repo.temp.join("merge.err");
        let child = command
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .spawn()
            .unwrap();
        Running {
            child: Some(child),
            out,
            err,
        }
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.as_mut().unwrap().try_wait().unwrap()
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.err).unwrap()
    }

    #[track_caller]
    fn fail(&mut self, why: &str) -> ! {
        let mut child = self.child.take().unwrap();
        let _ = child.kill();
        let status = child.wait().unwrap();
        panic!(
            "{why}: {status}\n{}\n{}",
            fs::read_to_string(&self.out).unwrap(),
            fs::read_to_string(&self.err).unwrap()
        );
    }

    #[track_caller]
    fn wait_until(&mut self, why: &str, mut ready: impl FnMut(&Running) -> bool) {
        let mut exited = false;
        common::wait_until(why, || {
            if ready(self) {
                return true;
            }
            if self.try_wait().is_some() {
                exited = true;
                return true;
            }
            false
        });
        if exited {
            self.fail(why);
        }
    }

    fn end(mut self, repo: &Repo) -> Output {
        let status = repo.ended(self.child.take().unwrap()).status;
        Output {
            status,
            stdout: fs::read(&self.out).unwrap(),
            stderr: fs::read(&self.err).unwrap(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Creates a pair of FIFOs in `repo.temp` and a shell snippet that signals
/// `ready` and waits for `go`.
fn fifo_pause(repo: &Repo) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let ready = repo.temp.join("ready");
    let go = repo.temp.join("go");
    common::fifo(&ready);
    common::fifo(&go);
    let wait = format!(
        "echo > '{}'; read -r _ < '{}'",
        ready.display(),
        go.display()
    );
    (ready, go, wait)
}

/// What a merge posts while it waits for the activity lock.
const WAITING: &str = "pending Waiting: the activity lock";
/// What the proof does while the PR's own xtask proves it, as a post says it.
const ITS_OWN: &str = "Proving: its own xtask";

/// The newest status posted on `repo`, if any has been posted yet.
fn latest_post(repo: &Repo) -> Option<String> {
    posts(repo).pop().map(|(_, said)| said)
}

/// Advances `clock` past the remaining timeout while the merge waits, and
/// confirms the supervisor kept waiting with the same time left and the merge
/// is still running. Returns the remaining seconds.
#[track_caller]
fn assert_waits_off_the_clock(clock: &mut Clock, merge: &mut Running, why: &str) -> u64 {
    let reply = clock.advance(0);
    let Some(('w', left)) = reply else {
        merge.fail(&format!(
            "expected supervisor to wait ({why}), got {reply:?}"
        ));
    };
    assert_eq!(clock.advance(left + 2), Some(('w', left)));
    if merge.try_wait().is_some() {
        merge.fail(why);
    }
    left
}

/// Advances `clock` to 1 second left, confirms the merge is still running if
/// `merge` is given, then advances the final second so the supervisor stops
/// the merge at the timeout. Returns the timeout seconds the supervisor held.
#[track_caller]
fn expire_on_clock(clock: &mut Clock, merge: Option<&mut Running>) -> u64 {
    let reply = clock.advance(0);
    let Some(('s', whole)) = reply else {
        let why = format!("expected supervisor to count timeout, got {reply:?}");
        if let Some(merge) = merge {
            merge.fail(&why);
        }
        panic!("{why}");
    };
    assert_eq!(clock.advance(whole - 1), Some(('s', 1)));
    if let Some(merge) = merge
        && merge.try_wait().is_some()
    {
        merge.fail("the merge ended before the timeout reached zero");
    }
    let timed_out = clock.advance(1);
    assert!(
        matches!(timed_out, Some(('t', 0)) | None),
        "unexpected clock reply at timeout: {timed_out:?}"
    );
    whole
}

#[cfg(target_os = "linux")]
#[test]
fn a_merge_past_its_timeout_stops_and_can_restart() {
    let repo = Repo::new("timeout");
    // On a loaded machine, whatever stops the merge at its timeout can be slow
    // to go on after the kill lands. This `kill` is that slow, once. It runs
    // the real one, because dash's builtin refuses `--`.
    let bin = repo.bin.display();
    let kill = external("kill");
    common::write_tool(
        &repo.bin.join("kill"),
        &format!(
            "#!/bin/sh\n'{kill}' \"$@\"\ncode=$?\nif [ \"$1\" = -KILL ] && [ ! -f '{bin}/slowed' ]; then : > '{bin}/slowed'; sleep 2; fi\nexit $code\n"
        ),
    );
    // The hang outlasts the timeout by far, so the merge stops at the timeout
    // wherever it is when that fires.
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "9"])
            .env("HANG_ON", "cargo fmt")
            .env("HANG_FOR", "60")
            .env("XTASK_MERGE_TIMEOUT_SECONDS", "1"),
    );
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stderr(&output).contains("timeout"), "{}", stderr(&output));
    assert!(!repo.bin.join("merged").exists());
    assert_eq!(
        posts(&repo).pop(),
        Some((repo.head(), "failure Stopped at the timeout".to_string()))
    );
    assert_merged(&repo, &repo.merge());
}

/// The supervisor says that it stopped the merge even when GitHub takes no
/// status, and the merge ends as it would have.
#[test]
fn a_timeout_that_can_not_be_posted_is_still_a_timeout() {
    let repo = Repo::new("timeout-unposted");
    fs::write(repo.bin.join("status-fails"), "").unwrap();
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "9"])
            .env("HANG_ON", "cargo fmt")
            .env("HANG_FOR", "60")
            .env("XTASK_MERGE_TIMEOUT_SECONDS", "1"),
    );
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let said = stderr(&output);
    let (_, after) = said.split_once("second timeout").expect(&said);
    assert!(after.contains("couldn't post `xtask/gate`"), "{said}");
    assert!(!repo.bin.join("merged").exists());
}

/// A PR's code runs in its builds and tests, whose input mustn't reach the
/// supervisor. Every cargo call tries to pause the timeout, so one that could
/// would stop it while the hang runs. The hang is at the proof's last cargo
/// call, and the clock moves past the timeout once it hangs.
#[test]
fn a_command_the_proof_runs_cannot_pause_the_timeout() {
    let repo = Repo::new("timeout-paused");
    let mut clock = Clock::new(&repo);
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("PAUSE_ON", "cargo ")
            .env("HANG_ON", "cargo build --release")
            .env("HANG_FOR", "120"),
    );
    clock.connect();
    merge.wait_until("the proof never reached `cargo build --release`", |_| {
        repo.bin.join("hung").exists()
    });
    expire_on_clock(&mut clock, Some(&mut merge));
    let output = merge.end(&repo);
    assert!(
        repo.calls().contains("cargo build --release"),
        "{}",
        repo.calls()
    );
    let paused = fs::read_to_string(repo.bin.join("paused")).unwrap_or_default();
    assert!(paused.is_empty(), "{paused}");
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stderr(&output).contains("timeout"), "{}", stderr(&output));
}

/// A PR that changes xtask is proven twice, and each proof gets the whole
/// timeout, so the two together may take longer. Each proof pauses at its doc
/// tests while the clock moves past half the timeout, so the two proofs use
/// more than a whole timeout in all and still merge.
#[test]
fn each_proof_of_a_pr_that_changes_xtask_gets_the_timeout() {
    let repo = changing(
        "timeout-twice",
        &[],
        &[
            ("xtask/src/report.rs", "// a clearer report\n"),
            ("crates/demo/tests/one.rs", "#[test]\nfn one() {}\n"),
        ],
    );
    let mut clock = Clock::new(&repo);
    let (ready, go, wait) = fifo_pause(&repo);
    let hang = "--no-fail-fast --doc";
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock).env("RUN_ON", hang).env(
            "RUN_COMMAND",
            format!("{wait}; rm '{}'", repo.bin.join("ran").display()),
        ),
    );
    clock.connect();
    common::meet(&ready, false);
    let reply = clock.advance(0);
    let Some(('s', whole)) = reply else {
        merge.fail(&format!(
            "expected supervisor to count timeout in first proof, got {reply:?}"
        ));
    };
    let more_than_half = whole / 2 + 2;
    assert_eq!(
        clock.advance(more_than_half),
        Some(('s', whole - more_than_half))
    );
    common::meet(&go, true);
    common::meet(&ready, false);
    assert_eq!(clock.advance(0), Some(('s', whole)));
    assert_eq!(
        clock.advance(more_than_half),
        Some(('s', whole - more_than_half))
    );
    common::meet(&go, true);
    let output = merge.end(&repo);
    assert_eq!(
        repo.calls().matches(hang).count(),
        2,
        "{}\nstdout: {}\nstderr: {}",
        repo.calls(),
        stdout(&output),
        stderr(&output)
    );
    assert_merged(&repo, &output);
}

/// A batch that splits has used part of the timeout, and the merge in the slot
/// then proves its own PR alone with all of it. The clock moves past half the
/// timeout in the batch's format check, which then fails, and again in the
/// next one, so the two proofs use more than a whole timeout in all, and the
/// PR still merges. The test keeps the turnstile between them, as a bench
/// does, so the merge waits for the activity lock with what the split left.
#[test]
fn a_pr_proven_alone_after_its_batch_splits_gets_the_whole_timeout() {
    let repo = Repo::new("timeout-split");
    let queued = Pr {
        closes: &[10],
        ..Pr::default()
    };
    repo.other_pr(10, "8-y", &queued);
    repo.set_issue_of(10, &["auto:merge"], None);
    let mut clock = Clock::new(&repo);
    let (ready, go, wait) = fifo_pause(&repo);
    let format = format!(
        "{wait}; if [ ! -e '{failed}' ]; then : > '{failed}'; rm '{ran}'; exit 1; fi",
        failed = repo.bin.join("failed").display(),
        ran = repo.bin.join("ran").display()
    );
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .args(["--batch", "10"])
            .env("RUN_ON", "cargo fmt --all")
            .env("RUN_COMMAND", format),
    );
    clock.connect();
    common::meet(&ready, false);
    let reply = clock.advance(0);
    let Some(('s', whole)) = reply else {
        merge.fail(&format!(
            "expected supervisor to count timeout in the batch's proof, got {reply:?}"
        ));
    };
    let more_than_half = whole / 2 + 2;
    let left = Some(('s', whole - more_than_half));
    assert_eq!(clock.advance(more_than_half), left);
    let turnstile = repo.hold("turnstile.lock");
    common::meet(&go, true);
    merge.wait_until("the merge never waited for the activity lock", |_| {
        latest_post(&repo).as_deref() == Some(WAITING)
    });
    let kept = assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't wait for the activity lock",
    );
    assert_eq!(kept, whole, "the split didn't start the timeout again");
    turnstile.unlock().unwrap();
    common::meet(&ready, false);
    assert_eq!(clock.advance(0), Some(('s', whole)));
    assert_eq!(clock.advance(more_than_half), left);
    common::meet(&go, true);
    let output = merge.end(&repo);
    assert_merged(&repo, &output);
    let split = "merge: PR 9's batch splits, because its proof failed: format";
    assert!(stderr(&output).contains(split), "{}", stderr(&output));
    assert!(!repo.bin.join("merged-10").exists(), "{}", repo.calls());
}

/// The timeout starts again once the merge has a place, so a merge that waits
/// for one longer than the timeout still merges.
#[test]
fn the_wait_for_a_place_does_not_count_against_the_timeout() {
    let repo = Repo::new("place-wait");
    let mut clock = Clock::new(&repo);
    let place = repo.hold("place-0.lock");
    let (ready, go, wait) = fifo_pause(&repo);
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("XTASK_PLACES", "1")
            .env("RUN_ON", "cargo fmt --all")
            .env("RUN_COMMAND", wait),
    );
    clock.connect();
    let ahead = repo.root.join(".git/xtask/ahead.lock");
    merge.wait_until("the merge never waited for a place", |_| {
        common::locked(&ahead) && latest_post(&repo).as_deref() == Some("pending Waiting: a place")
    });
    let whole = assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't wait for the place",
    );
    assert_eq!(last_post(&repo), "pending Waiting: a place");
    place.unlock().unwrap();
    common::meet(&ready, false);
    assert_eq!(clock.advance(0), Some(('s', whole)));
    common::meet(&go, true);
    assert_merged(&repo, &merge.end(&repo));
    let said: Vec<String> = posts(&repo).into_iter().map(|(_, said)| said).collect();
    assert_eq!(
        said,
        [
            "pending Proving: lint",
            "pending Waiting: a place",
            "pending Proving: lint",
            "pending Proving: tests",
            "pending Proving: journey",
            "success spec 0 of 2, journey 1 of 1",
        ]
    );
}

/// The proof waits for the activity lock once it has its place, as it does
/// behind a pending bench, and that wait doesn't count against the timeout
/// either. The test keeps the one place until the merge waits for it, which
/// the merge shows by keeping `ahead.lock`. Then it keeps the turnstile, as a
/// bench would, frees the place, and waits until the merge has taken it.
#[test]
fn the_proofs_wait_for_the_activity_lock_does_not_count_against_the_timeout() {
    let repo = Repo::new("activity-wait");
    let mut clock = Clock::new(&repo);
    let place = repo.hold("place-0.lock");
    let mut merge = Running::spawn(&repo, clocked_merge(&repo, &clock).env("XTASK_PLACES", "1"));
    clock.connect();
    let ahead = repo.root.join(".git/xtask/ahead.lock");
    merge.wait_until("the merge never waited for a place", |_| {
        common::locked(&ahead)
    });
    let turnstile = repo.hold("turnstile.lock");
    place.unlock().unwrap();
    merge.wait_until("the merge never waited for the activity lock", |_| {
        !common::locked(&ahead) && latest_post(&repo).as_deref() == Some(WAITING)
    });
    assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't wait for the activity lock",
    );
    assert_eq!(last_post(&repo), WAITING);
    turnstile.unlock().unwrap();
    let output = merge.end(&repo);
    assert_merged(&repo, &output);
    let said: Vec<String> = posts(&repo).into_iter().map(|(_, said)| said).collect();
    assert_eq!(
        said[..6],
        [
            "pending Proving: lint",
            "pending Waiting: a place",
            "pending Proving: lint",
            WAITING,
            "pending Proving: lint",
            "pending Proving: tests",
        ]
    );
}

/// The proof of a PR's own xtask builds it under a shared hold of the activity
/// lock, and that wait doesn't count against the timeout either. The PR
/// changes what the journey reads, and the journey step of `main`'s proof
/// waits at a FIFO, so the test knows that proof holds the lock. The test
/// keeps the turnstile, as a bench does, lets the step end, and takes the
/// lock once `main`'s proof lets it go.
#[test]
fn the_build_of_its_own_xtask_waits_for_the_activity_lock_off_the_timeout() {
    let name = "own-build-wait";
    let bin = tmp().join("merge").join(name).join("bin");
    let (ready, go, once) = (bin.join("ready"), bin.join("go"), bin.join("once"));
    let step = format!(
        "#!/bin/sh\nif [ ! -e '{once}' ]; then : > '{once}'; echo > '{ready}'; read -r _ < '{go}'; fi\nexit 0\n",
        once = once.display(),
        ready = ready.display(),
        go = go.display()
    );
    let repo = changing(
        name,
        &[("harness/journey/one.sh", &step)],
        &[
            ("xtask/src/limit.rs", "// a tighter limit\n"),
            (JOURNEY_READS, "x\n"),
        ],
    );
    common::fifo(&ready);
    common::fifo(&go);
    let mut clock = Clock::new(&repo);
    let mut merge = Running::spawn(&repo, &mut clocked_merge(&repo, &clock));
    clock.connect();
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
    activity.lock().unwrap();
    merge.wait_until(
        "the build of its own xtask never waited for the activity lock",
        |_| latest_post(&repo).as_deref() == Some(WAITING),
    );
    assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't wait for the activity lock",
    );
    drop((activity, turnstile));
    let output = merge.end(&repo);
    assert_merged(&repo, &output);
    assert_eq!(repo.calls().matches("cargo fmt --all").count(), 2);
}

/// A PR that changes xtask is proven twice. With no bench between them, the
/// proof of its own xtask keeps the place of the proof before it, so a run
/// that waits for a place goes only after both. The run starts to wait in the
/// first proof's format check, which waits at a FIFO until it does.
#[cfg(target_os = "linux")]
#[test]
fn the_proof_of_its_own_xtask_keeps_the_place_of_the_proof_before_it() {
    let repo = changing(
        "own-keeps-place",
        &[],
        &[("xtask/src/limit.rs", "// a tighter limit\n")],
    );
    let (ready, go, wait) = fifo_pause(&repo);
    let merge = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args(["merge", "9"])
        .env("XTASK_PLACES", "1")
        .env("RUN_ON", "cargo fmt --all")
        .env("RUN_COMMAND", wait)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    common::meet(&ready, false);
    let calls = repo.bin.join("calls");
    let waiter = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args(["run", "sh", "-c", "echo 'waiter ran' >> \"$0\""])
        .arg(&calls)
        .env("XTASK_PLACES", "1")
        .spawn()
        .unwrap();
    let queue = repo.root.join(".git/xtask/places.lock");
    common::wait_until("the run never waited for a place", || {
        common::locked(&queue)
    });
    common::meet(&go, true);
    let output = repo.ended(merge);
    assert!(repo.ended(waiter).status.success());
    assert_merged(&repo, &output);
    let calls = repo.calls();
    let ran = calls.find("waiter ran").expect("the run never ran");
    let own = calls.rfind("cargo fmt --all").unwrap();
    assert!(own > calls.find("cargo fmt --all").unwrap(), "{calls}");
    assert!(ran > own, "the run went between the two proofs:\n{calls}");
}

/// The build of the xtask of `main` before the slot can wait behind other
/// work, as a wait for the slot does, so it doesn't count against the timeout
/// either.
#[cfg(target_os = "linux")]
#[test]
fn the_build_before_the_slot_does_not_count_against_the_timeout() {
    let repo = Repo::new("build-before-slot");
    let mut clock = Clock::new(&repo);
    let (ready, go, wait) = fifo_pause(&repo);
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("RUN_ON", "cargo build --quiet --package xtask")
            .env("RUN_COMMAND", wait),
    );
    clock.connect();
    common::meet(&ready, false);
    assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't stay off the timeout while building before the slot",
    );
    common::meet(&go, true);
    assert_merged(&repo, &merge.end(&repo));
}

/// The merge removes its proof's tree once it has its verdict, which takes
/// seconds, and can end past the timeout. That doesn't stop a merge that
/// passed.
#[cfg(target_os = "linux")]
#[test]
fn the_removal_after_the_verdict_does_not_count_against_the_timeout() {
    let repo = Repo::new("removal-after-verdict");
    let mut clock = Clock::new(&repo);
    let (ready, go, wait) = fifo_pause(&repo);
    let removed = format!(
        "worktree remove --force --force {}/xtask-merge-",
        repo.temp.display()
    );
    // The first removal clears what an earlier attempt left, and the second
    // removes the proof's tree.
    let slow = format!(
        "if [ $(grep -c -- '{removed}' '{}') -ge 2 ]; then {wait}; else rm '{}'; fi",
        repo.bin.join("calls").display(),
        repo.bin.join("ran").display()
    );
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("RUN_ON", &removed)
            .env("RUN_COMMAND", slow),
    );
    clock.connect();
    common::meet(&ready, false);
    assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't stay off the timeout while removing its tree",
    );
    common::meet(&go, true);
    assert_merged(&repo, &merge.end(&repo));
    assert!(!last_post(&repo).starts_with("failure"), "{}", repo.calls());
}

/// The merge runs again in the xtask of `main`, which takes the slot again,
/// and another merge can take it in between. That wait doesn't count against
/// the timeout either. The merge lets the slot go before it runs the xtask of
/// `main`. That xtask waits to try the slot until this test holds it.
#[test]
fn the_wait_for_the_slot_in_the_xtask_of_main_does_not_count_against_the_timeout() {
    let repo = Repo::new("slot-wait-again");
    let mut clock = Clock::new(&repo);
    let before = repo.temp.join("before-the-slot");
    let held = repo.temp.join("held");
    // Each xtask first asks cargo where the workspace is. Only the xtask of
    // `main` names itself in `XTASK_MERGE_WORKER_OF`, so the hook arms itself
    // again after every other call, and holds only that xtask.
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("RUN_ON", "cargo locate-project")
            .env(
                "RUN_COMMAND",
                format!(
                    "if [ \"$XTASK_MERGE_WORKER_OF\" = \"$PPID\" ]; then {}; else rm '{}'; fi",
                    pause(&before, &held),
                    repo.bin.join("ran").display()
                ),
            ),
    );
    clock.connect();
    merge.wait_until("the merge never ran the xtask of `main`", |_| {
        before.exists()
    });
    // The merge reads `main` under the slot before it runs the xtask of `main`.
    if !repo.calls().contains(MAIN_UNDER_THE_SLOT) {
        merge.fail("the hook held the merge, not the xtask of `main`");
    }
    let slot = fs::OpenOptions::new()
        .write(true)
        .open(repo.root.join(".git/xtask/merge.lock"))
        .unwrap();
    if slot.try_lock().is_err() {
        merge.fail("the merge kept the slot as it ran the xtask of `main`");
    }
    fs::write(&held, "").unwrap();
    merge.wait_until("the xtask of `main` never waited for the slot", |merge| {
        merge.stderr_text().contains("waits for the merge slot")
    });
    assert_waits_off_the_clock(&mut clock, &mut merge, "the merge didn't wait for the slot");
    slot.unlock().unwrap();
    assert_merged(&repo, &merge.end(&repo));
}

/// Other work holds the activity lock for as long as it runs, so the wait of a
/// merge's bench to hold it alone doesn't count against the timeout either.
#[test]
fn a_benchs_wait_for_the_activity_lock_does_not_count_against_the_timeout() {
    let base = record(0, 1, "");
    let repo = Repo::with(
        "bench-wait",
        &[("harness/ledger/3.toml", base.as_str())],
        &[("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n")],
    );
    let output = outwait_the_timeout(&repo, None, "Proving: bench");
    assert_merged(&repo, &output);
    assert!(stdout(&output).contains("bench: pass"), "{output:?}");
}

/// The bench of a PR's own xtask waits for the lock too. Its first proof has
/// benched by the time it starts, so the lock is taken then, and only the
/// second bench waits.
#[test]
fn a_benchs_wait_for_the_activity_lock_in_its_own_xtask_does_not_count_either() {
    let repo = benching_twice("own-bench-wait");
    let output = outwait_the_timeout(&repo, Some(ITS_OWN), ITS_OWN);
    assert_merged(&repo, &output);
    assert_eq!(
        stdout(&output).matches("bench: pass").count(),
        2,
        "{output:?}"
    );
}

/// A PR's own xtask can exit before the merge hears that its bench's wait
/// ended, and the merge still posts that the proof goes on. This test holds
/// the merge as it posts the wait, until that xtask has exited.
#[test]
fn a_benchs_wait_ends_when_its_own_xtask_exits_before_the_merge_hears() {
    let repo = benching_twice("own-bench-wait-unheard");
    let activity = activity_lock(&repo);
    let mut clock = Clock::new(&repo);
    let (ready, go, wait) = fifo_pause(&repo);
    let own = repo.temp.join("own");
    // `RUN_ON` runs this once, unless it removes `ran`. The merge posts one
    // status at a time, so nothing else reads `ran` meanwhile.
    let pause = format!(
        "case \"$call\" in
          *'{ITS_OWN}'*) {wait}; rm '{ran}' ;;
          *'Waiting: the activity lock'*) pgrep -P \"$PPID\" -f ' prove 9 ' > '{own}'; {wait} ;;
          *) rm '{ran}' ;;
        esac",
        ran = repo.bin.join("ran").display(),
        own = own.display(),
    );
    let merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("RUN_ON", "context=xtask/gate")
            .env("RUN_COMMAND", pause),
    );
    clock.connect();
    common::meet(&ready, false);
    activity.lock_shared().unwrap();
    common::meet(&go, true);
    common::meet(&ready, false);
    let own = fs::read_to_string(&own).unwrap();
    activity.unlock().unwrap();
    common::wait_until("its own xtask never exited", || {
        !common::running(own.trim())
    });
    common::meet(&go, true);
    assert_merged(&repo, &merge.end(&repo));
    assert_goes_on_after_the_wait(&repo, ITS_OWN);
}

/// A PR's own xtask can say that its bench waits for the lock when it holds
/// the lock itself. The xtask of `main` sees that the bench doesn't wait, so
/// the timeout runs on, and stops the merge long before the bench would end.
#[test]
fn a_benchs_wait_that_its_own_xtask_only_claims_counts_against_the_timeout() {
    lying();
    let repo = changing(
        "own-bench-lies",
        &[],
        &[
            ("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n"),
            ("xtask/src/bench.rs", "// variant: lying\n"),
        ],
    );
    let mut clock = Clock::new(&repo);
    let lied = repo.bin.join("lied");
    let mut merge = Running::spawn(&repo, clocked_merge(&repo, &clock).env("LIED", &lied));
    clock.connect();
    merge.wait_until("its own bench never said it waits", |_| lied.exists());
    expire_on_clock(&mut clock, Some(&mut merge));
    let output = merge.end(&repo);
    assert!(
        lied.exists(),
        "its own bench never said it waits:\n{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stderr(&output).contains("timeout"), "{}", stderr(&output));
    assert!(!repo.bin.join("merged").exists());
}

/// A PR that changes what the bench measures and the bench itself, so its own
/// xtask benches it again.
fn benching_twice(name: &str) -> Repo {
    changing(
        name,
        &[],
        &[
            ("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n"),
            ("xtask/src/bench.rs", "// a better measurer\n"),
        ],
    )
}

/// The file of the activity lock, which the test can hold shared.
fn activity_lock(repo: &Repo) -> fs::File {
    let directory = repo.root.join(".git/xtask");
    fs::create_dir_all(&directory).unwrap();
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join("activity.lock"))
        .unwrap()
}

/// Once the wait for the activity lock ends, the merge posts `proving` again.
#[track_caller]
fn assert_goes_on_after_the_wait(repo: &Repo, proving: &str) {
    let said: Vec<String> = posts(repo).into_iter().map(|(_, said)| said).collect();
    let after = said
        .iter()
        .position(|said| said == WAITING)
        .and_then(|at| said.get(at + 1));
    assert_eq!(after, Some(&format!("pending {proving}")), "{said:?}");
}

/// Runs a merge on a test-moved clock, and holds the activity lock shared
/// from when the calls hold `holding_from`, or from before the merge, until a
/// bench that starts after `bench_from` waits for it and the clock moves past
/// the timeout. Returns how the merge ended.
fn outwait_the_timeout(repo: &Repo, holding_from: Option<&str>, bench_from: &str) -> Output {
    let activity = activity_lock(repo);
    let mut clock = Clock::new(repo);
    let mut command = clocked_merge(repo, &clock);
    let pause = holding_from.map(|from| {
        let (ready, go, wait) = fifo_pause(repo);
        command.env("RUN_ON", from).env("RUN_COMMAND", wait);
        (ready, go)
    });
    if pause.is_none() {
        activity.lock_shared().unwrap();
    }
    let mut merge = Running::spawn(repo, &mut command);
    clock.connect();
    if let Some((ready, go)) = pause {
        common::meet(&ready, false);
        activity.lock_shared().unwrap();
        common::meet(&go, true);
    }
    merge.wait_until("the merge's bench never waited for the lock", |_| {
        repo.calls().contains(bench_from) && latest_post(repo).as_deref() == Some(WAITING)
    });
    assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't wait for the activity lock",
    );
    assert_eq!(last_post(repo), WAITING);
    activity.unlock().unwrap();
    let output = merge.end(repo);
    assert_goes_on_after_the_wait(repo, bench_from);
    output
}

#[test]
fn a_merge_past_its_timeout_stops_what_it_started() {
    let repo = Repo::new("timeout-stray");
    // The stray starts before the merge takes the slot, which starts the
    // timer, and the hang outlasts the timeout by far. So the timeout is what
    // stops the merge, wherever the merge is when it fires.
    let output = repo.output(
        repo.command(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "9"])
            .env("RUN_ON", "gh pr view")
            .env("RUN_COMMAND", stray(&repo))
            .env("HANG_ON", "cargo fmt")
            .env("HANG_FOR", "60")
            .env("XTASK_MERGE_TIMEOUT_SECONDS", "1"),
    );
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stderr(&output).contains("timeout"), "{}", stderr(&output));
    assert_stray_stopped(&repo);
}

#[cfg(target_os = "linux")]
#[test]
fn a_merge_that_ends_stops_what_it_started() {
    let repo = Repo::new("ended-stray");
    let output = repo.merge_running("cargo fmt", &stray(&repo));
    assert_merged(&repo, &output);
    assert_stray_stopped(&repo);
}

/// As when a test gives up on a merge that hangs, so that the test fails, and
/// the merge whose proof runs the tests goes on. A merge that a merge's tests
/// start keeps its supervisor in the process that the test starts, so that
/// killing that process stops the merge.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_whose_caller_is_killed_stops_what_it_started() {
    let repo = Repo::new("caller-killed");
    let mut merge = repo.command(env!("CARGO_BIN_EXE_xtask"));
    merge
        .args(["merge", "9"])
        .env("RUN_ON", "cargo fmt")
        .env("RUN_COMMAND", format!("{}; sleep 30", stray(&repo)));
    let started = Instant::now();
    let killed = ended_unless(piped(&mut merge), || {
        stray_pid(&repo).is_some() || started.elapsed() > HUNG
    });
    assert!(killed.is_err(), "the merge ended on its own: {killed:?}");
    assert_stray_stopped(&repo);
    assert_merged(&repo, &repo.merge());
}

/// A merge as a worker runs it, with its supervisor in a session of its own,
/// whose proof stands in for cargo's work, and whose cargo has a home of its
/// own.
fn detached(repo: &Repo, program: &str) -> Command {
    let mut command = repo.command(program);
    command
        .env_remove("XTASK_MERGE_WORKER_OF")
        .env("STAND_IN_PROOF", "1")
        .env("CARGO_HOME", own_cargo_home(repo));
    command
}

/// What the next merge of PR 9 says while it waits for one that goes on
/// without its command.
const JOINS: &str =
    "merge: PR 9 waits for the run that an earlier command started, and ends as that run ends";

/// Kills each process in the session that `leader` leads, and again until
/// none is left, as Claude Code stops a background command by session.
fn stop_session(leader: u32) {
    loop {
        let members: Vec<u32> = common::live_processes()
            .into_iter()
            .filter(|&(_, _, sid)| sid == leader)
            .map(|(pid, _, _)| pid)
            .collect();
        if members.is_empty() {
            return;
        }
        for pid in members {
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }
}

/// Starts a merge of PR 9 with `env` as a harness starts a background command,
/// in a session of its own, and stops it with `stop` once the proof begins its
/// format check, where the proof then runs `then`. The command's output goes
/// with it, so the merge that goes on writes to closed pipes. Then starts the
/// next merge of PR 9, as the worker does, and returns once that one says it
/// waits for the first.
fn stopped_during_the_proof(
    repo: &Repo,
    env: &[(&str, &str)],
    then: &str,
    stop: fn(u32),
    clock: Option<&mut Clock>,
) -> Waiter {
    let proving = repo.bin.join("proving");
    let mut caller = piped(
        detached(repo, "setsid")
            .arg(env!("CARGO_BIN_EXE_xtask"))
            .args(["merge", "9"])
            .envs(env.iter().copied())
            .env("RUN_ON", "cargo fmt --all")
            .env(
                "RUN_COMMAND",
                format!(": > '{}'; {then}", proving.display()),
            ),
    );
    let mut ended_early = None;
    // The supervisor's reader claims the run when the merge reports the slot,
    // so the proof can begin before the run is held.
    let run = repo.root.join(".git/xtask/merge-runs/merge-9.lock");
    common::wait_until("the proof never began", || {
        ended_early = caller.try_wait().unwrap();
        (proving.exists() && run.exists() && common::locked(&run)) || ended_early.is_some()
    });
    if ended_early.is_some() {
        let output = repo.ended(caller);
        panic!(
            "the first merge ended on its own\n{}\n{}",
            stdout(&output),
            stderr(&output)
        );
    }
    if let Some(clock) = clock {
        clock.connect();
    }
    stop(caller.id());
    drop(caller.stdout.take());
    drop(caller.stderr.take());
    assert_eq!(caller.wait().unwrap().code(), None);
    assert!(
        common::locked(&run),
        "stopping the command killed the merge's run"
    );
    let deadline = Instant::now() + Duration::from_secs(120);
    Waiter::start_until(
        &mut detached(repo, env!("CARGO_BIN_EXE_xtask")),
        &["merge", "9"],
        JOINS,
        deadline,
    )
}

fn assert_goes_on_when_stopped(name: &str, stop: fn(u32)) {
    let repo = Repo::new(name);
    let go = repo.bin.join("go");
    // Bounded, so that a failed test leaves nothing waiting for good.
    let wait = format!(
        "n=0; until [ -f '{}' ] || [ $n -ge 1200 ]; do sleep 0.1; n=$((n+1)); done",
        go.display()
    );
    let next =
        stopped_during_the_proof(&repo, &[], &format!("{}; {wait}", stray(&repo)), stop, None);
    fs::write(&go, "").unwrap();
    let output = next.end(&repo);
    assert_merged(&repo, &output);
    assert!(
        stdout(&output).contains("merge: PR 9 merged at"),
        "{}",
        stdout(&output)
    );
    let calls = repo.calls();
    assert_eq!(calls.matches("cargo fmt --all").count(), 1, "{calls}");
    assert_eq!(
        fs::read_to_string(repo.bin.join("merges")).unwrap(),
        "merged\n"
    );
    // No worker is left to remove it.
    assert!(calls.contains(&unlabels(7, "in-progress")), "{calls}");
    assert_stray_stopped(&repo);
}

/// A merge whose command is stopped during its proof goes on to its verdict,
/// and stops what it started as it ends. The next merge of the PR waits for it,
/// and ends as it ended, with no proof of its own.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_whose_command_is_stopped_during_its_proof_goes_on_to_its_verdict() {
    assert_goes_on_when_stopped("command-stopped", stop_session);
}

/// A merge whose command and every process descending from it by parent are
/// killed during its proof still goes on to its verdict, and the next merge
/// of the PR waits for it and ends as it ended.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_whose_command_tree_is_stopped_during_its_proof_goes_on_to_its_verdict() {
    assert_goes_on_when_stopped("command-tree-stopped", common::stop_tree);
}

/// A merge that goes on without its command still stops at the timeout, and
/// the next merge of the PR ends as it did.
#[cfg(target_os = "linux")]
#[test]
fn a_merge_that_goes_on_without_its_command_stops_at_the_timeout() {
    let repo = Repo::new("command-stopped-timeout");
    let mut clock = Clock::new(&repo);
    let clock_path = clock.path().to_str().unwrap().to_string();
    let env = [
        ("HANG_ON", "cargo fmt --all"),
        ("HANG_FOR", "600"),
        ("XTASK_MERGE_TIMEOUT_CLOCK", clock_path.as_str()),
    ];
    let next = stopped_during_the_proof(&repo, &env, "true", stop_session, Some(&mut clock));
    expire_on_clock(&mut clock, None);
    let output = next.end(&repo);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("second timeout"),
        "{}",
        stderr(&output)
    );
    assert!(!repo.bin.join("merged").exists());
    assert_eq!(
        posts(&repo).pop(),
        Some((repo.head(), "failure Stopped at the timeout".to_string()))
    );
}

/// A clock that moves a merge supervisor's timeout in place of real seconds.
/// The supervisor reads lines of seconds from `tick`, orders each tick through
/// its own report pipe after prior worker reports, applies it to the timeout,
/// and writes `<state> <left>\n` back on `ack` (`s`, `w`, `g`, `0` before any
/// report, or `t` when the timeout stops the merge). Dropping the clock closes
/// `tick`, which stops the merge so a failed test leaves no merge running.
struct Clock {
    dir: std::path::PathBuf,
    io: Option<(fs::File, mpsc::Receiver<String>)>,
}

impl Clock {
    fn new(repo: &Repo) -> Clock {
        let dir = repo.temp.join("timeout-clock");
        fs::create_dir_all(&dir).unwrap();
        common::fifo(&dir.join("tick"));
        common::fifo(&dir.join("ack"));
        Clock { dir, io: None }
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn connect(&mut self) {
        if self.io.is_some() {
            return;
        }
        let tick_path = self.dir.join("tick");
        let ack_path = self.dir.join("ack");
        let (opened_tx, opened_rx) = mpsc::channel();
        thread::spawn(move || {
            let tick = fs::OpenOptions::new().write(true).open(&tick_path).unwrap();
            let ack = fs::File::open(&ack_path).unwrap();
            let (ack_tx, ack_rx) = mpsc::channel();
            if opened_tx.send((tick, ack_rx)).is_err() {
                return;
            }
            let mut lines = BufReader::new(ack);
            let mut line = String::new();
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if ack_tx.send(line.clone()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let io = opened_rx
            .recv_timeout(common::LIMIT)
            .expect("the supervisor never opened the timeout clock");
        self.io = Some(io);
    }

    /// Moves the clock forward by `seconds` and returns the supervisor's
    /// state and remaining timeout seconds, or `None` if the supervisor ended.
    fn advance(&mut self, seconds: u64) -> Option<(char, u64)> {
        use std::io::Write;

        self.connect();
        let (tick, ack) = self.io.as_mut().unwrap();
        if let Err(e) = writeln!(tick, "{seconds}").and_then(|()| tick.flush()) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
            return None;
        }
        match ack.recv_timeout(common::LIMIT) {
            Ok(line) => {
                let (state, left) = line
                    .trim()
                    .split_once(' ')
                    .unwrap_or_else(|| panic!("bad clock reply: {line:?}"));
                let state = state.chars().next().unwrap();
                let left = left.parse().unwrap();
                Some((state, left))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("the supervisor never answered the timeout clock")
            }
        }
    }
}

/// A merge of the PR whose supervisor counts its timeout on `clock` instead of
/// real seconds, whose proof stands in for cargo's work, and whose cargo has a
/// home of its own.
fn clocked_merge(repo: &Repo, clock: &Clock) -> Command {
    let mut command = standing_in(repo);
    command
        .args(["merge", "9"])
        .env("XTASK_MERGE_TIMEOUT_CLOCK", clock.path())
        .env("CARGO_HOME", own_cargo_home(repo));
    command
}

/// Moving the supervisor's clock past the timeout while the proof works stops
/// the merge at the timeout, without waiting for real seconds.
#[test]
fn a_merge_stops_when_the_clock_moves_past_its_timeout() {
    let repo = Repo::new("clock-timeout");
    let mut clock = Clock::new(&repo);
    let (ready, _go, wait) = fifo_pause(&repo);
    let mut merge = Running::spawn(
        &repo,
        clocked_merge(&repo, &clock)
            .env("RUN_ON", "cargo fmt")
            .env("RUN_COMMAND", wait),
    );
    clock.connect();
    common::meet(&ready, false);
    let whole = expire_on_clock(&mut clock, Some(&mut merge));
    let output = merge.end(&repo);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stderr(&output).contains(&format!("{whole} second timeout")),
        "{}",
        stderr(&output)
    );
    assert!(!repo.bin.join("merged").exists());
    assert_eq!(
        posts(&repo).pop(),
        Some((repo.head(), "failure Stopped at the timeout".to_string()))
    );
}

/// Moving the supervisor's clock past the timeout while the merge waits for a
/// place counts nothing, so the merge goes on and merges once the place frees.
#[test]
fn a_merge_waits_for_a_place_off_the_clock() {
    let repo = Repo::new("clock-place-wait");
    let mut clock = Clock::new(&repo);
    let place = repo.hold("place-0.lock");
    let mut merge = Running::spawn(&repo, clocked_merge(&repo, &clock).env("XTASK_PLACES", "1"));
    clock.connect();
    let ahead = repo.root.join(".git/xtask/ahead.lock");
    merge.wait_until("the merge never waited for a place", |_| {
        common::locked(&ahead) && latest_post(&repo).as_deref() == Some("pending Waiting: a place")
    });
    assert_waits_off_the_clock(
        &mut clock,
        &mut merge,
        "the merge didn't wait for the place",
    );
    place.unlock().unwrap();
    assert_merged(&repo, &merge.end(&repo));
    let said: Vec<String> = posts(&repo).into_iter().map(|(_, said)| said).collect();
    assert_eq!(
        said,
        [
            "pending Proving: lint",
            "pending Waiting: a place",
            "pending Proving: lint",
            "pending Proving: tests",
            "pending Proving: journey",
            "success spec 0 of 2, journey 1 of 1",
        ]
    );
}
