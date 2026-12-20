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

/// The timeout of a merge whose proof stands in for cargo's work. That work
/// takes about 2 seconds a proof. With the other merge tests running beside
/// it, it took at most 4.2 in 20 runs, and 12.2 once, when the machine was
/// swapping.
const TIMEOUT: u64 = 45;

/// A wait that outlasts the timeout.
const PAST_THE_TIMEOUT: Duration = Duration::from_secs(TIMEOUT + 2);

/// A cargo home for the merge in `repo` alone. Other tests share
/// `common::cargo_home`, and their cargo can hold the package cache there for
/// longer than `TIMEOUT`, while the proof's `cargo metadata` and `cargo tree`
/// wait for it.
fn own_cargo_home(repo: &Repo) -> std::path::PathBuf {
    repo.temp.join("cargo-home")
}

/// A merge of the PR with `TIMEOUT`, whose proof stands in for cargo's work,
/// and whose cargo has a home of its own.
fn timed_merge(repo: &Repo) -> Command {
    let mut command = standing_in(repo);
    command
        .args(["merge", "9"])
        .env("XTASK_MERGE_TIMEOUT_SECONDS", TIMEOUT.to_string())
        .env("CARGO_HOME", own_cargo_home(repo));
    command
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
/// would stop it until the hang ends. The hang is at the proof's last cargo
/// call, and outlasts the timeout by far.
#[test]
fn a_command_the_proof_runs_cannot_pause_the_timeout() {
    let repo = Repo::new("timeout-paused");
    let output = repo.output(
        timed_merge(&repo)
            .env("PAUSE_ON", "cargo ")
            .env("HANG_ON", "cargo build --release")
            .env("HANG_FOR", "120"),
    );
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
/// timeout, so the two together may take longer. Each proof's doc tests end 24
/// seconds after its `cargo fmt --version`, give or take a second, because the
/// fake counts whole seconds. That call comes after the proof's timeout starts,
/// so the two proofs take more than 46 seconds, and a timeout that both shared
/// would stop the merge. A proof's work between that call and its doc tests
/// adds nothing unless it takes most of those 24 seconds. That leaves each
/// proof 20 seconds for what comes before the call and after its doc tests,
/// the rest of the merge included. The PR changes files that no budget reads,
/// so no bench runs then. Only a stall of about 20 seconds there, or a proof
/// whose work alone takes most of the timeout, stops the merge.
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
    let hang = "--no-fail-fast --doc";
    let output = repo.output(
        timed_merge(&repo)
            .env("HANG_FROM", "cargo fmt --version")
            .env("HANG_ON", hang)
            .env("HANG_UNTIL", (TIMEOUT / 2 + 2).to_string()),
    );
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

/// The timeout starts again once the merge has a place, so a merge that waits
/// for one longer than the timeout still merges.
#[test]
fn the_wait_for_a_place_does_not_count_against_the_timeout() {
    let repo = Repo::new("place-wait");
    let place = repo.hold("place-0.lock");
    let mut merge = timed_merge(&repo)
        .env("XTASK_PLACES", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "a wait past the merge's timeout is what this test is about"
    )]
    thread::sleep(PAST_THE_TIMEOUT);
    if merge.try_wait().unwrap().is_some() {
        let output = repo.ended(merge);
        panic!(
            "the merge didn't wait for the place:\n{}\n{}",
            stdout(&output),
            stderr(&output)
        );
    }
    assert_eq!(last_post(&repo), "pending Waiting: a place");
    place.unlock().unwrap();
    assert_merged(&repo, &repo.ended(merge));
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
    let place = repo.hold("place-0.lock");
    // To files, because nothing reads a pipe while this waits.
    let said = |name: &str| fs::File::create(repo.temp.join(name)).unwrap();
    let mut merge = timed_merge(&repo)
        .env("XTASK_PLACES", "1")
        .stdout(said("merge.out"))
        .stderr(said("merge.err"))
        .spawn()
        .unwrap();
    let ahead = repo.root.join(".git/xtask/ahead.lock");
    common::wait_until("the merge never waited for a place", || {
        common::locked(&ahead)
    });
    let turnstile = repo.hold("turnstile.lock");
    place.unlock().unwrap();
    common::wait_until("the merge never took the place", || !common::locked(&ahead));
    // The wait alone now outlasts the timeout.
    #[expect(
        clippy::disallowed_methods,
        reason = "a wait past the merge's timeout is what this test is about"
    )]
    thread::sleep(PAST_THE_TIMEOUT);
    if let Some(status) = merge.try_wait().unwrap() {
        panic!(
            "the merge didn't wait for the activity lock: {status}\n{}\n{}",
            fs::read_to_string(repo.temp.join("merge.out")).unwrap(),
            fs::read_to_string(repo.temp.join("merge.err")).unwrap()
        );
    }
    assert_eq!(last_post(&repo), "pending Waiting: the activity lock");
    turnstile.unlock().unwrap();
    let status = repo.ended(merge).status;
    let output = Output {
        status,
        stdout: fs::read(repo.temp.join("merge.out")).unwrap(),
        stderr: fs::read(repo.temp.join("merge.err")).unwrap(),
    };
    assert_merged(&repo, &output);
    let said: Vec<String> = posts(&repo).into_iter().map(|(_, said)| said).collect();
    assert_eq!(
        said[..6],
        [
            "pending Proving: lint",
            "pending Waiting: a place",
            "pending Proving: lint",
            "pending Waiting: the activity lock",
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
    // To files, because nothing reads a pipe while this waits.
    let said = |name: &str| fs::File::create(repo.temp.join(name)).unwrap();
    let mut merge = timed_merge(&repo)
        .stdout(said("merge.out"))
        .stderr(said("merge.err"))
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
    activity.lock().unwrap();
    // The wait alone now outlasts the timeout.
    #[expect(
        clippy::disallowed_methods,
        reason = "a wait past the merge's timeout is what this test is about"
    )]
    thread::sleep(PAST_THE_TIMEOUT);
    if let Some(status) = merge.try_wait().unwrap() {
        panic!(
            "the merge didn't wait for the activity lock: {status}\n{}\n{}",
            fs::read_to_string(repo.temp.join("merge.out")).unwrap(),
            fs::read_to_string(repo.temp.join("merge.err")).unwrap()
        );
    }
    drop((activity, turnstile));
    let status = repo.ended(merge).status;
    let output = Output {
        status,
        stdout: fs::read(repo.temp.join("merge.out")).unwrap(),
        stderr: fs::read(repo.temp.join("merge.err")).unwrap(),
    };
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
    let (ready, go) = (repo.temp.join("ready"), repo.temp.join("go"));
    common::fifo(&ready);
    common::fifo(&go);
    let merge = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args(["merge", "9"])
        .env("XTASK_PLACES", "1")
        .env("RUN_ON", "cargo fmt --all")
        .env(
            "RUN_COMMAND",
            format!("echo > '{}'; read _ < '{}'", ready.display(), go.display()),
        )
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
    let past = PAST_THE_TIMEOUT.as_secs();
    let output = repo.output(
        timed_merge(&repo)
            .env("RUN_ON", "cargo build --quiet --package xtask")
            .env("RUN_COMMAND", format!("sleep {past}")),
    );
    assert_merged(&repo, &output);
}

/// The merge removes its proof's tree once it has its verdict, which takes
/// seconds, and can end past the timeout. That doesn't stop a merge that
/// passed.
#[cfg(target_os = "linux")]
#[test]
fn the_removal_after_the_verdict_does_not_count_against_the_timeout() {
    let repo = Repo::new("removal-after-verdict");
    let past = PAST_THE_TIMEOUT.as_secs();
    let removed = format!(
        "worktree remove --force --force {}/xtask-merge-",
        repo.temp.display()
    );
    // The first removal clears what an earlier attempt left, and the second
    // removes the proof's tree.
    let slow = format!(
        "if [ $(grep -c -- '{removed}' '{}') -ge 2 ]; then sleep {past}; else rm '{}'; fi",
        repo.bin.join("calls").display(),
        repo.bin.join("ran").display()
    );
    let output = repo.output(
        timed_merge(&repo)
            .env("RUN_ON", &removed)
            .env("RUN_COMMAND", slow),
    );
    assert_merged(&repo, &output);
    assert!(!last_post(&repo).starts_with("failure"), "{}", repo.calls());
}

/// The merge runs again in the xtask of `main`, which takes the slot again,
/// and another merge can take it in between. That wait doesn't count against
/// the timeout either. The merge lets the slot go before it runs the xtask of
/// `main`. That xtask waits to try the slot until this test holds it.
#[test]
fn the_wait_for_the_slot_in_the_xtask_of_main_does_not_count_against_the_timeout() {
    let repo = Repo::new("slot-wait-again");
    let before = repo.temp.join("before-the-slot");
    let held = repo.temp.join("held");
    // To files, because nothing reads a pipe while this waits.
    let said = |name: &str| fs::File::create(repo.temp.join(name)).unwrap();
    // Each xtask first asks cargo where the workspace is. Only the xtask of
    // `main` names itself in `XTASK_MERGE_WORKER_OF`, so the hook arms itself
    // again after every other call, and holds only that xtask.
    let mut merge = timed_merge(&repo)
        .env("RUN_ON", "cargo locate-project")
        .env(
            "RUN_COMMAND",
            format!(
                "if [ \"$XTASK_MERGE_WORKER_OF\" = \"$PPID\" ]; then {}; else rm '{}'; fi",
                pause(&before, &held),
                repo.bin.join("ran").display()
            ),
        )
        .stdout(said("merge.out"))
        .stderr(said("merge.err"))
        .spawn()
        .unwrap();
    let ended = |merge: &mut std::process::Child, why: &str| -> ! {
        let _ = merge.kill();
        let status = merge.wait().unwrap();
        panic!(
            "{why}: {status}\n{}\n{}",
            fs::read_to_string(repo.temp.join("merge.out")).unwrap(),
            fs::read_to_string(repo.temp.join("merge.err")).unwrap()
        );
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    while !before.exists() {
        if merge.try_wait().unwrap().is_some() || Instant::now() > deadline {
            ended(&mut merge, "the merge never ran the xtask of `main`");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
    // The merge reads `main` under the slot before it runs the xtask of `main`.
    if !repo.calls().contains(MAIN_UNDER_THE_SLOT) {
        ended(
            &mut merge,
            "the hook held the merge, not the xtask of `main`",
        );
    }
    let slot = fs::OpenOptions::new()
        .write(true)
        .open(repo.root.join(".git/xtask/merge.lock"))
        .unwrap();
    if slot.try_lock().is_err() {
        ended(
            &mut merge,
            "the merge kept the slot as it ran the xtask of `main`",
        );
    }
    fs::write(&held, "").unwrap();
    // The wait alone now outlasts the timeout.
    #[expect(
        clippy::disallowed_methods,
        reason = "a wait past the merge's timeout is what this test is about"
    )]
    thread::sleep(PAST_THE_TIMEOUT);
    if merge.try_wait().unwrap().is_some() {
        ended(&mut merge, "the merge didn't wait for the slot");
    }
    slot.unlock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = merge.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            ended(&mut merge, "the merge didn't end once it had the slot");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    };
    let output = Output {
        status,
        stdout: fs::read(repo.temp.join("merge.out")).unwrap(),
        stderr: fs::read(repo.temp.join("merge.err")).unwrap(),
    };
    assert_merged(&repo, &output);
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
    let repo = changing(
        "own-bench-wait",
        &[],
        &[
            ("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n"),
            ("xtask/src/bench.rs", "// a better measurer\n"),
        ],
    );
    let own = "Proving: its own xtask";
    let output = outwait_the_timeout(&repo, Some(own), own);
    assert_merged(&repo, &output);
    assert_eq!(
        stdout(&output).matches("bench: pass").count(),
        2,
        "{output:?}"
    );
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
    let output = repo.output(timed_merge(&repo).env("LIED", repo.bin.join("lied")));
    assert!(
        repo.bin.join("lied").exists(),
        "its own bench never said it waits:\n{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stderr(&output).contains("timeout"), "{}", stderr(&output));
    assert!(!repo.bin.join("merged").exists());
}

/// Runs a merge with `TIMEOUT`, and holds the activity lock shared
/// from when the calls hold `holding_from`, or from before the merge, until a
/// bench that starts after `bench_from` has waited for it longer than that.
/// Returns how the merge ended.
fn outwait_the_timeout(repo: &Repo, holding_from: Option<&str>, bench_from: &str) -> Output {
    let directory = repo.root.join(".git/xtask");
    fs::create_dir_all(&directory).unwrap();
    let lock = |name: &str| {
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join(name))
            .unwrap()
    };
    let activity = lock("activity.lock");
    if holding_from.is_none() {
        activity.lock_shared().unwrap();
    }
    // To files, because nothing reads a pipe while this waits.
    let said = |name: &str| fs::File::create(repo.temp.join(name)).unwrap();
    let mut merge = timed_merge(repo)
        .stdout(said("merge.out"))
        .stderr(said("merge.err"))
        .spawn()
        .unwrap();
    let ended = |merge: &mut std::process::Child, why: &str| -> ! {
        let _ = merge.kill();
        let status = merge.wait().unwrap();
        panic!(
            "{why}: {status}\n{}\n{}",
            fs::read_to_string(repo.temp.join("merge.out")).unwrap(),
            fs::read_to_string(repo.temp.join("merge.err")).unwrap()
        );
    };
    // A proof's bench keeps the turnstile from its ask, through its builds
    // and its wait for the lock, so once the bench has started and the
    // turnstile is held twice in a row, the bench builds or waits.
    let turnstile = lock("turnstile.lock");
    let held = || match turnstile.try_lock() {
        Ok(()) => turnstile.unlock().is_err(),
        Err(_) => true,
    };
    let deadline = Instant::now() + Duration::from_secs(240);
    let mut holding = holding_from.is_none();
    loop {
        if merge.try_wait().unwrap().is_some() || Instant::now() > deadline {
            ended(&mut merge, "the merge's bench never waited for the lock");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
        if !holding && holding_from.is_some_and(|from| repo.calls().contains(from)) {
            activity.lock_shared().unwrap();
            holding = true;
        }
        if holding && repo.calls().contains(bench_from) && held() {
            #[expect(
                clippy::disallowed_methods,
                reason = "waits for a set time, until #2281 replaces it"
            )]
            thread::sleep(Duration::from_millis(200));
            if held() {
                break;
            }
        }
    }
    // The wait alone now outlasts the timeout.
    #[expect(
        clippy::disallowed_methods,
        reason = "a wait past the merge's timeout is what this test is about"
    )]
    thread::sleep(PAST_THE_TIMEOUT);
    if merge.try_wait().unwrap().is_some() {
        ended(&mut merge, "the merge didn't wait for the activity lock");
    }
    let waiting = "pending Waiting: the activity lock";
    assert_eq!(last_post(repo), waiting);
    activity.unlock().unwrap();
    // The timeout goes on with what the proof left of it, so the bench ends
    // within it, one way or the other.
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = merge.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            ended(&mut merge, "the merge didn't end once it had the lock");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    };
    // Once the wait ends, the proof says again what it does.
    let said: Vec<String> = posts(repo).into_iter().map(|(_, said)| said).collect();
    let after = said
        .iter()
        .position(|said| said == waiting)
        .and_then(|at| said.get(at + 1));
    assert_eq!(after, Some(&format!("pending {bench_from}")), "{said:?}");
    Output {
        status,
        stdout: fs::read(repo.temp.join("merge.out")).unwrap(),
        stderr: fs::read(repo.temp.join("merge.err")).unwrap(),
    }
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
    let next = stopped_during_the_proof(&repo, &[], &format!("{}; {wait}", stray(&repo)), stop);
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
    let timeout = TIMEOUT.to_string();
    let env = [
        ("HANG_ON", "cargo fmt --all"),
        ("HANG_FOR", "600"),
        ("XTASK_MERGE_TIMEOUT_SECONDS", timeout.as_str()),
    ];
    let output = stopped_during_the_proof(&repo, &env, "true", stop_session).end(&repo);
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
/// The supervisor reads lines of seconds from `tick`, applies them to the
/// timeout, and writes `<state> <left>\n` back on `ack` (`s`, `w`, `g`, `0`
/// before any report, or `t` when the timeout stops the merge).
struct Clock {
    dir: std::path::PathBuf,
    io: Option<(fs::File, BufReader<fs::File>)>,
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
        let tick_path = self.dir.join("tick");
        let ack_path = self.dir.join("ack");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let tick = fs::OpenOptions::new().write(true).open(&tick_path).unwrap();
            let ack = fs::File::open(&ack_path).unwrap();
            let _ = tx.send((tick, BufReader::new(ack)));
        });
        let io = rx
            .recv_timeout(common::LIMIT)
            .expect("the supervisor never opened the timeout clock");
        self.io = Some(io);
    }

    /// Moves the clock forward by `seconds` and returns the supervisor's
    /// state and remaining timeout seconds, or `None` if the supervisor ended.
    fn advance(&mut self, seconds: u64) -> Option<(char, u64)> {
        use std::io::Write;

        if self.io.is_none() {
            self.connect();
        }
        let (tick, ack) = self.io.as_mut().unwrap();
        if let Err(e) = writeln!(tick, "{seconds}").and_then(|()| tick.flush()) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
            return None;
        }
        let mut line = String::new();
        match ack.read_line(&mut line).unwrap() {
            0 => None,
            _ => {
                let (state, left) = line
                    .trim()
                    .split_once(' ')
                    .unwrap_or_else(|| panic!("bad clock reply: {line:?}"));
                let state = state.chars().next().unwrap();
                let left = left.parse().unwrap();
                Some((state, left))
            }
        }
    }

    /// Polls the clock with zero-second ticks until the supervisor reports
    /// `expected`, and returns the remaining timeout seconds.
    fn wait_for(&mut self, expected: char) -> u64 {
        let mut remaining = None;
        common::wait_until(
            &format!("the supervisor never reached state {expected:?}"),
            || match self.advance(0) {
                Some((state, left)) if state == expected => {
                    remaining = Some(left);
                    true
                }
                Some(_) => false,
                None => panic!("the supervisor ended before reaching state {expected:?}"),
            },
        );
        remaining.unwrap()
    }
}

/// Kills a spawned merge on drop if the test panics before waiting for it.
struct Running(Option<Child>);

impl Running {
    fn child(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }

    fn end(mut self, repo: &Repo) -> Output {
        repo.ended(self.0.take().unwrap())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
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
    let (ready, go) = (repo.temp.join("ready"), repo.temp.join("go"));
    common::fifo(&ready);
    common::fifo(&go);
    let mut merge = Running(Some(
        clocked_merge(&repo, &clock)
            .env("RUN_ON", "cargo fmt")
            .env(
                "RUN_COMMAND",
                format!(
                    "echo > '{}'; read -r _ < '{}'",
                    ready.display(),
                    go.display()
                ),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    common::meet(&ready, false);
    let whole = clock.wait_for('s');
    assert_eq!(clock.advance(whole - 1), Some(('s', 1)));
    assert!(merge.child().try_wait().unwrap().is_none());
    let timed_out = clock.advance(1);
    assert!(
        matches!(timed_out, Some(('t', 0)) | None),
        "unexpected clock reply at timeout: {timed_out:?}"
    );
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
    let mut merge = Running(Some(
        clocked_merge(&repo, &clock)
            .env("XTASK_PLACES", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let ahead = repo.root.join(".git/xtask/ahead.lock");
    common::wait_until("the merge never waited for a place", || {
        assert!(
            merge.child().try_wait().unwrap().is_none(),
            "the merge ended before waiting for a place"
        );
        common::locked(&ahead) && last_post(&repo) == "pending Waiting: a place"
    });
    let whole = clock.wait_for('w');
    assert_eq!(clock.advance(whole + 2), Some(('w', whole)));
    assert!(merge.child().try_wait().unwrap().is_none());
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
