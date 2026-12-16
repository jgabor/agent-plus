//! `cargo xtask nightly`: the slow checks on `main`, then the report.

use crate::forge::{Forge, Gh};
use crate::journey::Outcome;
use crate::report::ISSUE_TITLE;
use crate::{
    Problem, Verdict, base, bench, bisect, fuzz, gate, journey, ledger, limit, lock, mutation,
    report, roadmap, sandbox, work, workspace,
};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;
use std::{env, fs, io, thread};

const ISSUE_BODY: &str = "Each night's report is a comment on this issue.";
const STATUS: &str = "xtask/nightly";
const PASS: &str = "pass";
const FAIL: &str = "fail";
const SKIP: &str = "skip";
/// Where the owner puts each provider's key for the paid checks, under `HOME`,
/// as `<provider>-api-key`. Each belongs to a workspace or project whose spend
/// limit the provider enforces.
const PAID_KEYS: &str = ".config/agent-plus/paid-checks";
/// The limit for the whole run, inside the scheduled task's timeout of 2 hours,
/// which also covers building `xtask`. A step with a limit of its own stops
/// there, or once only the report's share of this is left.
const SECONDS: u64 = 6600;
const SECONDS_OVERRIDE: &str = "XTASK_NIGHTLY_SECONDS";
/// The report's share: building and posting it, the status, and the roadmap.
const REPORT_SECONDS: u64 = 600;
/// Journey steps that build each harness at its pin. Given `channel`, each
/// builds its harnesses from their channels instead, which is this job's check
/// of the newest releases.
const HARNESSES_SCRIPTS: [&str; 3] = [
    "harness/journey/08-harnesses.sh",
    "harness/journey/19-antigravity.sh",
    "harness/journey/22-opencode.sh",
];
/// Where that check runs, apart from the journey.
const HARNESSES_DIRECTORY: &str = "target/harnesses";
/// The lockfile line of each harness that a proof tests.
pub const PINS: &str = "crates/t2/harnesses.lock";
/// Each harness, and the channel the check builds it from.
const CHANNELS: [(&str, &str); 4] = [
    ("claude", "claude:stable"),
    ("codex", "codex:latest"),
    ("antigravity", "antigravity:latest"),
    ("opencode", "opencode:latest"),
];
/// The `action-needed` issue filed when the nightly `sandbox` check fails on
/// two nights in a row.
const SANDBOX_ACTION_TITLE: &str =
    "Sign boat in again or turn sandbox checks off, on the Linux machine";
const SANDBOX_ACTION_BODY: &str = "\
## Do this
Sign `boat` in again, or stop using boat.dev:
```sh
boat login
# or, to stop using boat.dev:
boat logout
```

## Until you do
The nightly `sandbox` check keeps failing, and `--sandbox` commands fall back to running locally on the Linux machine.

## How to check
Run `boat status --check`. It exits 0 when `boat` is signed in, and exits 1 after `boat logout`.
";

pub fn run() -> Result<Verdict, Problem> {
    let seconds = limit::seconds(SECONDS_OVERRIDE, SECONDS)?;
    let deadline = limit::Deadline::after(seconds, REPORT_SECONDS);
    let root = workspace::root()?;
    let commit = tested_commit(&root)?;
    gate::require_tools(&root)?;
    mutation::require_tool(&root)?;

    // A nightly has no PR, so nothing can give a reason for a slowdown. Comparing
    // `main` with itself only measures it, which is why the bench comes first,
    // on the quietest machine.
    let mut checks = vec![("bench", state(bench::compare(&root, Some(""), &|_| Ok(()))))];
    // The warm sandbox is built in a sandbox of its own, while the checks
    // below run here, so it takes nothing here. It waits for the bench, which
    // measures on the quietest machine. Its sandbox lives as long as the run.
    let (built, building) = mpsc::channel();
    {
        let (root, commit) = (root.clone(), commit.clone());
        thread::spawn(move || built.send(sandbox::build(&root, &commit, seconds, deadline)));
    }
    // Between its checks, the job lets waiting work go first, as each run of
    // the tests does between packages. A check that a bench waits for too
    // long, such as fuzzing, pauses for it.
    let mut hold = lock::testing(&root)?;
    let giving_way = hold.give_way()?;
    let (gated, t2, score) = match gate::check(&root, &mut hold, None) {
        // A gate that stopped before the tests ran no `t2` and earned no score.
        Ok((failed, tested)) => (
            state(Ok(gate::verdict(&failed))),
            t2(&root, tested.as_ref().map(|_| &failed)),
            tested.map(|tested| tested.score),
        ),
        Err(problem) => (state(Err(problem)), t2(&root, None), None),
    };
    checks.push(("gate", gated));
    checks.push(("t2", t2));
    hold.between()?;
    checks.push(("release", release(&root)));
    hold.between()?;
    let (harnessed, channels) = channels(&root);
    checks.push(("harnesses", harnessed));
    // T3 has no tests yet. The journey's spend steps are its first checks.
    checks.push(("t3", SKIP));
    hold.between()?;
    let walked = paid_keys().and_then(|keys| journey::outcomes(&root, &keys));
    checks.push(("journey", state(journey_holds(&root, &walked))));
    hold.between()?;
    checks.push((
        "fuzz",
        fuzz::run(&root, &hold, deadline)
            .transpose()
            .map_or(SKIP, state),
    ));
    hold.between()?;
    let mutated = mutation::run(&root, &hold, deadline).transpose();
    checks.push(("mutation", mutated.map_or(SKIP, state)));
    drop((giving_way, hold));
    // The build stops at the night's limit, and then gets the time a step gets
    // to wind down. A call to `boat` that holds it longer, which nothing
    // stops, leaves it behind, as a kill does.
    let left = deadline.limit(u64::MAX).unwrap_or(0) + limit::STOP_SECONDS;
    let warmed = match building.recv_timeout(Duration::from_secs(left)) {
        Ok(warmed) => warmed,
        // What it left behind may still finish before the job ends.
        Err(RecvTimeoutError::Timeout) => Err(Problem(
            "the warm sandbox's build ran into the night's limit".to_string(),
        )),
        Err(RecvTimeoutError::Disconnected) => {
            Err(Problem("the warm sandbox's build panicked".to_string()))
        }
    };
    let sandbox_gate_failed = matches!(warmed, Ok(Some(Verdict::Fail)));
    let sandboxed = warmed.transpose().map_or(SKIP, state);
    checks.push(("sandbox", sandboxed));
    // Check before posting tonight's report whether last night's `sandbox`
    // check failed too, skipping the case where both `gate` and `sandbox`
    // failed only because the gate on main failed.
    let two_sandbox_failures = if sandboxed == FAIL && !(gated == FAIL && sandbox_gate_failed) {
        sandbox_failed_last_night(&root)
    } else {
        Ok(false)
    };

    // A report that can't be built still leaves its result on the commit.
    let built = report::build(&root)
        .map(|report| match &walked {
            Ok(outcomes) => report.with_left_out(
                outcomes
                    .iter()
                    .filter(|o| o.spends && o.state == SKIP)
                    .count(),
            ),
            Err(_) => report,
        })
        .map(|report| report.with_channels(channels));
    let failed = built.is_err() || checks.iter().any(|(_, state)| *state == FAIL);
    let posted = built.and_then(|report| post(&root, &report.markdown(&checks)));
    let (verdict, status, word) = if failed {
        (Verdict::Fail, "failure", FAIL)
    } else {
        (Verdict::Pass, "success", PASS)
    };
    Gh::new(&root).post_status(&commit, STATUS, status, None, None)?;
    let responded = if gated == FAIL {
        bisect::respond(&root, &commit, STATUS)
    } else {
        Ok(())
    };
    let acted = match two_sandbox_failures {
        Ok(true) => file_sandbox_action(&root),
        Ok(false) => Ok(()),
        Err(problem) => Err(problem),
    };
    // The roadmap shows the journey and the checks this night ran. One that
    // couldn't run has already failed its check.
    let written = match (&walked, &score) {
        (Ok(outcomes), Some(score)) => roadmap::write(&root, outcomes, score),
        _ => Ok(()),
    };
    posted?;
    responded?;
    acted?;
    written?;
    for (name, state) in &checks {
        println!("{state} {name}");
    }
    println!("nightly: {word}");
    Ok(verdict)
}

/// The keys for the paid checks that the owner has put in place. A key is
/// never printed, so no message here quotes a file.
fn paid_keys() -> Result<journey::Keys, Problem> {
    let mut keys = journey::Keys::new();
    let Some(home) = env::var_os("HOME") else {
        return Ok(keys);
    };
    for (provider, _) in journey::PROVIDERS {
        let path = PathBuf::from(&home)
            .join(PAID_KEYS)
            .join(format!("{provider}-api-key"));
        match fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => {
                keys.insert(provider, text.trim().to_string());
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Problem(format!("couldn't read {}: {e}", path.display()))),
        }
    }
    Ok(keys)
}

/// HEAD, which has to be `main` as everyone else sees it, or the report and the
/// status would describe something else.
fn tested_commit(root: &Path) -> Result<String, Problem> {
    let name = |name: &str| {
        let text = base::git_text(root, &["rev-parse", name])?;
        Ok::<String, Problem>(text.trim().to_string())
    };
    let (head, main) = (name("HEAD")?, name(base::MAIN)?);
    if head != main {
        return Err(Problem(format!(
            "`nightly` tests `main`, but HEAD is {head} and origin/main is {main}. Fetch and check out origin/main"
        )));
    }
    let changed = ledger::changes(root)?;
    if !changed.is_empty() {
        return Err(Problem(format!(
            "`nightly` tests a commit, but the tree differs from it. Commit or discard these first:\n{}",
            changed.trim_end()
        )));
    }
    Ok(head)
}

/// A step that couldn't run hasn't passed, and the report should still go out.
fn state(result: Result<Verdict, Problem>) -> &'static str {
    match result {
        Ok(Verdict::Pass) => PASS,
        Ok(Verdict::Fail) => FAIL,
        Err(Problem(message)) => {
            eprintln!("nightly: {message}");
            FAIL
        }
    }
}

/// The gate runs T2 on `main` as it is, so this is that run, which a gate that
/// couldn't run didn't make.
fn t2(root: &Path, failed: Option<&gate::Failed>) -> &'static str {
    match workspace::packages(root) {
        Err(problem) => state(Err(problem)),
        Ok(packages) if !packages.iter().any(|p| p.name == gate::T2_PACKAGE) => SKIP,
        Ok(_) => match failed {
            Some(failed) if !failed.contains(&"t2") => PASS,
            _ => FAIL,
        },
    }
}

/// The tests in `t1` that the gate leaves out, because they download from a
/// real release.
fn release(root: &Path) -> &'static str {
    tests(root, "t1", &["--", "--ignored"])
}

/// Runs a package's tests, or skips them when the workspace has no such
/// package.
fn tests(root: &Path, package: &str, extra: &[&str]) -> &'static str {
    let packages = match workspace::packages(root) {
        Ok(packages) => packages,
        Err(problem) => return state(Err(problem)),
    };
    if !packages.iter().any(|found| found.name == package) {
        return SKIP;
    }
    let args = [&["test", "--locked", "--package", package], extra].concat();
    let passed = gate::cargo_passes(root, &args);
    state(passed.map(|passed| if passed { Verdict::Pass } else { Verdict::Fail }))
}

/// Builds each harness from its channel, with the real download, and checks
/// what the harness journey steps check of their pins. Returns the check's
/// state, and a line for each channel that names the version it gave, against
/// the pin.
fn channels(root: &Path) -> (&'static str, Vec<String>) {
    let scripts: Vec<(&str, PathBuf)> = HARNESSES_SCRIPTS
        .iter()
        .map(|relative| (*relative, root.join(relative)))
        .filter(|(_, path)| path.exists())
        .collect();
    if scripts.is_empty() {
        return (SKIP, Vec::new());
    }
    let mut ran = run_channels(root, &scripts);
    let pins = fs::read_to_string(root.join(PINS)).unwrap_or_default();
    let work = root.join(HARNESSES_DIRECTORY).join("work");
    let mut lines = Vec::new();
    for (harness, channel) in CHANNELS {
        let lock =
            fs::read_to_string(work.join(harness).join("Agentfile.lock")).unwrap_or_default();
        lines.push(match (locked(&lock, harness), locked(&pins, harness)) {
            (None, _) => {
                if let Ok(Verdict::Pass) = ran {
                    ran = Err(Problem(format!("channel check locked no {harness}")));
                }
                format!("`{channel}` gave no version")
            }
            (Some(gave), None) => {
                ran = Err(Problem(format!("{PINS} pins no {harness}")));
                format!("`{channel}` gave {gave}, and nothing pins it")
            }
            (Some(gave), Some(pin)) => match compare(gave, pin) {
                Some(Ordering::Equal) => format!("`{channel}` gave {gave}, the pinned version"),
                Some(Ordering::Greater) => {
                    format!("`{channel}` gave {gave}, ahead of the pin at {pin}")
                }
                Some(Ordering::Less) => {
                    format!("`{channel}` gave {gave}, behind the pin at {pin}")
                }
                None => format!("`{channel}` gave {gave}, which isn't the pin, {pin}"),
            },
        });
    }
    (state(ran), lines)
}

/// Runs each script in `scripts` with `channel`, as the journey runs a step:
/// with a release `ap` on `PATH`, in a home and a download cache of its own,
/// and with no other variable.
fn run_channels(root: &Path, scripts: &[(&str, PathBuf)]) -> Result<Verdict, Problem> {
    // A night's lockfiles are its own, even when `ap` doesn't build.
    let at = root.join(HARNESSES_DIRECTORY);
    let problem = |e: io::Error| Problem(format!("couldn't prepare {}: {e}", at.display()));
    if at.exists() {
        fs::remove_dir_all(&at).map_err(problem)?;
    }
    let built = journey::build_ap(root, &root.join("target"))?;
    let [bin, home, work, cache] = ["bin", "home", "work", "cache"].map(|name| at.join(name));
    for path in [&bin, &home, &work, &cache] {
        fs::create_dir_all(path).map_err(problem)?;
    }
    fs::copy(built, bin.join("ap")).map_err(problem)?;
    let mut passed = true;
    for (relative, script) in scripts {
        let status = Command::new("/bin/sh")
            .arg(script)
            .arg("channel")
            .current_dir(&work)
            .env_clear()
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", &cache)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|e| Problem(format!("couldn't run {relative}: {e}")))?;
        passed &= status.success();
    }
    Ok(match passed {
        true => Verdict::Pass,
        false => Verdict::Fail,
    })
}

/// The version that a lockfile line in `text` gives `harness`.
fn locked<'a>(text: &'a str, harness: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| {
            line.strip_prefix("HARNESS ")?
                .strip_prefix(harness)?
                .strip_prefix(' ')
        })
        .and_then(|rest| rest.split(' ').next())
}

/// How the version `gave` compares with `pin`, part by part, or nothing when
/// they differ and either isn't numbers between dots.
fn compare(gave: &str, pin: &str) -> Option<Ordering> {
    if gave == pin {
        return Some(Ordering::Equal);
    }
    let parts = |version: &str| {
        version
            .split('.')
            .map(|part| part.parse::<u64>().ok())
            .collect::<Option<Vec<u64>>>()
    };
    Some(parts(gave)?.cmp(&parts(pin)?))
}

/// A step that isn't built yet fails today, so what counts is a count lower
/// than the ledger's. The ledger leaves out the steps that spend, so the
/// comparison does too.
fn journey_holds(root: &Path, walked: &Result<Vec<Outcome>, Problem>) -> Result<Verdict, Problem> {
    let outcomes = walked
        .as_ref()
        .map_err(|Problem(message)| Problem(message.clone()))?;
    let (all, steps) = journey::tally(outcomes);
    println!("journey {all} of {steps}");
    let passing = outcomes
        .iter()
        .filter(|o| !o.spends && o.state == PASS)
        .count();
    let floor = ledger::at_head(root)?.map_or(0, |record| record.passing);
    if passing < floor {
        eprintln!("journey: {passing} steps pass, but the ledger says {floor}");
        return Ok(Verdict::Fail);
    }
    Ok(Verdict::Pass)
}

/// Comments on the one pinned report issue. Pinning is separate from finding
/// it, so that a run that stopped between the two is put right by the next.
fn post(root: &Path, report: &str) -> Result<(), Problem> {
    let gh = Gh::new(root);
    let found = gh
        .open_issues()?
        .into_iter()
        .find(|issue| issue.title == ISSUE_TITLE);
    let (number, pinned) = match found {
        Some(issue) => (issue.number, issue.pinned),
        None => (gh.create_issue(ISSUE_TITLE, ISSUE_BODY)?, false),
    };
    if !pinned {
        gh.pin_issue(number)?;
    }
    gh.post_comment(number, report)?;
    Ok(())
}

/// Whether the newest posted nightly report failed its `sandbox` check.
fn sandbox_failed_last_night(root: &Path) -> Result<bool, Problem> {
    let gh = Gh::new(root);
    let issues = gh.open_issues()?;
    Ok(report::latest_report(&gh, &issues)?
        .is_some_and(|body| report::check_failed(&body, "sandbox")))
}

/// Files an `action-needed` issue when the nightly `sandbox` check has failed
/// on two nights in a row, unless one is already open.
fn file_sandbox_action(root: &Path) -> Result<(), Problem> {
    let gh = Gh::new(root);
    if let Some(open) = gh
        .open_issues()?
        .into_iter()
        .find(|issue| issue.title == SANDBOX_ACTION_TITLE)
    {
        println!(
            "nightly: #{} already covers the failing sandbox",
            open.number
        );
        return Ok(());
    }
    let number = gh.create_issue(SANDBOX_ACTION_TITLE, SANDBOX_ACTION_BODY)?;
    gh.apply_label(number, work::ACTION_NEEDED)?;
    println!("nightly: filed action-needed #{number} for the failing sandbox");
    Ok(())
}
