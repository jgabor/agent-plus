//! A proof whose bench will run asks the runs that share the activity lock to
//! let it go as its journey starts, as the Activity lock in HARNESS.md says.

use super::timeout::standing_in;
use super::*;

/// A change that the bench measures, and that the journey reads.
const BENCHED: (&str, &str) = ("crates/ap/src/main.rs", "fn main() {\n    println!();\n}\n");

/// A journey step that writes `walking` in the temporary directory of the
/// test `name`, and waits there until the test writes `walk-on`.
fn walking(name: &str) -> String {
    let temp = tmp().join("merge").join(name).join("tmp");
    format!(
        "#!/bin/sh\n: > '{0}/walking'\nwhile [ ! -e '{0}/walk-on' ]; do sleep 0.1; done\n",
        temp.display()
    )
}

/// A repository whose PR changes the journey's step to `walking`, and
/// `changes` too.
fn walked(name: &str, changes: &[(&str, &str)]) -> Repo {
    let base = record(0, 1, "");
    let step = walking(name);
    let mut on_branch = vec![("harness/journey/one.sh", step.as_str())];
    on_branch.extend_from_slice(changes);
    Repo::with(
        name,
        &[("harness/ledger/3.toml", base.as_str())],
        &on_branch,
    )
}

/// Runs `command`, and once it has written the marker `at` in the temporary
/// directory, says whether anything keeps the turnstile. Then it writes the
/// marker `then` there, and returns that with how the command ended.
fn turnstile_at(repo: &Repo, command: &mut Command, at: &str, then: &str) -> (bool, Output) {
    // To files, because nothing reads a pipe while this waits.
    let said = |name: &str| fs::File::create(repo.temp.join(name)).unwrap();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(said("merge.out"))
        .stderr(said("merge.err"))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + HUNG;
    // A command that hangs past `HUNG` is killed, and fails the test.
    let ended = |child: &mut Child| {
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        Output {
            status: child.wait().unwrap(),
            stdout: fs::read(repo.temp.join("merge.out")).unwrap(),
            stderr: fs::read(repo.temp.join("merge.err")).unwrap(),
        }
    };
    while !repo.temp.join(at).exists() {
        if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
            let output = ended(&mut child);
            panic!(
                "it never wrote `{at}`\nstdout: {}\nstderr: {}",
                stdout(&output),
                stderr(&output)
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
    let kept = common::locked(&repo.root.join(".git/xtask/turnstile.lock"));
    let running = child.try_wait().unwrap().is_none();
    fs::write(repo.temp.join(then), "").unwrap();
    let output = ended(&mut child);
    assert!(
        running,
        "it ended before the turnstile was read: {output:?}"
    );
    (kept, output)
}

/// The ask doesn't hold up the proof's own journey, or its bench's builds.
#[cfg(target_os = "linux")]
#[test]
fn a_proof_whose_bench_will_run_asks_for_the_lock_as_its_journey_starts() {
    let repo = walked("asks", &[BENCHED]);
    let mut merge = standing_in(&repo);
    merge.args(["merge", "9"]);
    let (kept, output) = turnstile_at(&repo, &mut merge, "walking", "walk-on");
    assert!(kept, "nothing asked for the lock while the journey walked");
    assert_merged(&repo, &output);
    assert!(stdout(&output).contains("bench: pass"), "{output:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_proof_that_runs_no_bench_asks_for_nothing() {
    let repo = walked("asks-nothing", &[]);
    let mut merge = standing_in(&repo);
    merge.args(["merge", "9"]);
    let (kept, output) = turnstile_at(&repo, &mut merge, "walking", "walk-on");
    assert!(!kept, "a proof with no bench asked for the lock");
    assert_merged(&repo, &output);
    assert!(!stdout(&output).contains("bench:"), "{output:?}");
}

/// The journey stops after the proof asked, as the first test shows. The
/// merge goes on to post its failure, which waits here until the turnstile
/// has been read.
#[cfg(target_os = "linux")]
#[test]
fn a_proof_that_stops_before_its_bench_lets_the_other_runs_go_on_at_once() {
    let repo = walked("asks-then-stops", &[BENCHED]);
    let temp = repo.temp.display();
    let mut merge = standing_in(&repo);
    merge
        .args(["merge", "9"])
        .env("XTASK_JOURNEY_STEP_SECONDS", "never")
        .env("RUN_ON", "state=failure")
        .env(
            "RUN_COMMAND",
            format!(": > '{temp}/failing'; while [ ! -e '{temp}/fail-on' ]; do sleep 0.1; done"),
        );
    let (kept, output) = turnstile_at(&repo, &mut merge, "failing", "fail-on");
    assert!(!kept, "the proof kept asking after it stopped");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        stderr(&output).contains("XTASK_JOURNEY_STEP_SECONDS"),
        "{}",
        stderr(&output)
    );
    assert!(!repo.bin.join("merged").exists());
}
