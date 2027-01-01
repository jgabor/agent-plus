//! `cargo xtask nightly`: the slow checks on `main`, then the report.

use crate::forge::{Forge, Gh};
use crate::journey::{Given, Keys, Outcome};
use crate::report::ISSUE_TITLE;
use crate::score::Score;
use crate::{
    Problem, Verdict, base, bench, bisect, fuzz, gate, journey, ledger, limit, lock, mac, mutation,
    report, roadmap, sandbox, work, workspace,
};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;
use std::{env, fs, io, thread};

const ISSUE_BODY: &str = "Each night's report is a comment on this issue.";
const STATUS: &str = "xtask/nightly";
pub const PASS: &str = "pass";
pub const FAIL: &str = "fail";
pub const SKIP: &str = "skip";
/// Where the owner puts each provider's key for the paid checks, under `HOME`,
/// as `<provider>-api-key`. Each belongs to a workspace or project whose spend
/// limit the provider enforces.
const PAID_KEYS: &str = ".config/agent-plus/paid-checks";
/// The limit for the whole run, inside the scheduled task's timeout of 2 hours,
/// which also covers building `xtask`. A step with a limit of its own stops
/// there, or once only the report's share of this is left.
pub const SECONDS: u64 = 6600;
pub const SECONDS_OVERRIDE: &str = "XTASK_NIGHTLY_SECONDS";
/// The report's share: building and posting it, the status, and the roadmap.
const REPORT_SECONDS: u64 = 600;
/// How long the job waits for a place, at most. The checks before fuzzing take
/// about 30 minutes, so a night that waited this long still ends in its limit.
const PLACE_SECONDS: u64 = 1800;
const PLACE_SECONDS_OVERRIDE: &str = "XTASK_NIGHTLY_PLACE_SECONDS";
/// What fuzzing leaves mutation testing, or half of the time left when that is
/// less. Its first build and test run, without a mutant, take about 4 minutes,
/// and it fails without them.
const MUTATION_SECONDS: u64 = 900;
/// Runs the README's `cargo install` command, and boots a guest with the `ap`
/// that it installs.
const CARGO_INSTALL_SCRIPT: &str = "harness/cargo-install.sh";
/// The limit for that script, which downloads and builds `ap` from nothing.
const CARGO_INSTALL_SECONDS: u64 = 900;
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
/// The check of the MCP project's versions, which says nothing about a commit.
const MCP: &str = "mcp";
/// The checks that run in the job's place after the gate, in order.
const AFTER_GATE: [&str; 9] = [
    "t2",
    "release",
    "cargo-install",
    "harnesses",
    MCP,
    "t3",
    "journey",
    "fuzz",
    "mutation",
];
/// The MCP project's repository, as GitHub's API names it.
const MCP_REPOSITORY: &str = "repos/modelcontextprotocol/modelcontextprotocol";
/// Where the MCP project publishes each version, and the draft of the next.
const MCP_SPECIFICATION: &str = "https://modelcontextprotocol.io/specification";
/// The source of the MCP protocol, whose `VERSIONS` lists what it speaks.
const MCP_SERVER: &str = "crates/mcp/src/lib.rs";
/// The `action-needed` issue filed when the nightly `sandbox` check fails on
/// two nights in a row while boat is signed out.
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
    // The warm sandbox is built in a sandbox of its own, and the second
    // machine's warm disk in its VM, while the checks below run here, so they
    // take nothing here. They wait for the bench, which measures on the
    // quietest machine. The sandbox lives as long as the run.
    let building = in_background(&root, &commit, move |root, commit| {
        sandbox::build(root, commit, seconds, deadline)
    });
    let building_vm = in_background(&root, &commit, move |root, commit| {
        sandbox::vm::build(root, commit, deadline)
    });
    // With no time left, the job still takes a place that is free.
    let seconds = limit::seconds(PLACE_SECONDS_OVERRIDE, PLACE_SECONDS)?;
    let seconds = deadline.limit(seconds).unwrap_or(0);
    let ran = match lock::nightly(&root, seconds)? {
        Some(hold) => in_place(&root, &commit, hold, deadline, &mut checks)?,
        // Nothing here says anything about the commit, so nothing bisects it.
        None => {
            let problem = format!("no place was free for {seconds} seconds");
            checks.push(("gate", state(Err(Problem(problem)))));
            checks.extend(AFTER_GATE.map(|name| (name, SKIP)));
            Ran {
                gated: FAIL,
                score: None,
                channels: Vec::new(),
                walked: None,
                responded: Ok(()),
            }
        }
    };
    let warmed = built(&building, "the warm sandbox's build", deadline);
    let vm_warmed = built(&building_vm, "the build of the VM's warm disk", deadline);
    let sandbox_gate_failed = matches!(warmed, Ok(Some(Verdict::Fail)));
    let sandboxed = warmed.transpose().map_or(SKIP, state);
    checks.push(("sandbox", sandboxed));
    checks.push(("vm", vm_warmed.transpose().map_or(SKIP, state)));
    // Check before posting tonight's report whether last night's `sandbox`
    // check failed too, skipping the case where both `gate` and `sandbox`
    // failed only because the gate on main failed.
    let two_sandbox_failures = if sandboxed == FAIL && !(ran.gated == FAIL && sandbox_gate_failed) {
        sandbox_failed_last_night(&root)
    } else {
        Ok(false)
    };

    // A report that can't be built still leaves its result on the commit.
    let built = report::build(&root)
        .map(|report| match &ran.walked {
            Some(outcomes) => report.with_left_out(
                outcomes
                    .iter()
                    .filter(|o| o.spends && o.state == SKIP)
                    .count(),
            ),
            None => report,
        })
        .map(|report| report.with_channels(ran.channels));
    let mut failures = checks.iter().filter(|(_, state)| *state == FAIL);
    // No commit caused a new MCP version, so it leaves the commit's status
    // alone. A bisect starts from the newest commit whose status passed, and a
    // version can stay unsupported for weeks.
    let blamed = built.is_err() || failures.clone().any(|(name, _)| *name != MCP);
    let failed = built.is_err() || failures.next().is_some();
    let posted = built.and_then(|report| post(&root, &report.markdown(&checks)));
    let status = if blamed { "failure" } else { "success" };
    let (verdict, word) = if failed {
        (Verdict::Fail, FAIL)
    } else {
        (Verdict::Pass, PASS)
    };
    let status_posted = Gh::new(&root).post_status(&commit, STATUS, status, None, None);
    let acted = match two_sandbox_failures {
        Ok(true) => file_sandbox_action(&root),
        Ok(false) => Ok(()),
        Err(problem) => Err(problem),
    };
    // The roadmap shows the journey and the checks this night ran. One that
    // couldn't run has already failed its check.
    let written = match (&ran.walked, &ran.score) {
        (Some(outcomes), Some(score)) => roadmap::write(&root, outcomes, score),
        _ => Ok(()),
    };
    // Print every check's state before propagating reporting errors, so a
    // failed GitHub call never hides a failed check from the log.
    for (name, state) in &checks {
        println!("{state} {name}");
    }
    status_posted?;
    posted?;
    ran.responded?;
    acted?;
    written?;
    println!("nightly: {word}");
    Ok(verdict)
}

/// What the checks that ran in the job's place leave for the report.
struct Ran {
    gated: &'static str,
    score: Option<Score>,
    channels: Vec<String>,
    walked: Option<Vec<Outcome>>,
    responded: Result<(), Problem>,
}

/// Runs the checks from the gate to mutation testing in the place that `hold`
/// has, and adds each one's state to `checks`. Between them, a waiting bench
/// goes first, as it does between packages in each run of the tests. A check
/// that a bench waits for too long, such as fuzzing, pauses for it.
fn in_place(
    root: &Path,
    commit: &str,
    mut hold: lock::Hold,
    deadline: limit::Deadline,
    checks: &mut Vec<(&'static str, &'static str)>,
) -> Result<Ran, Problem> {
    let giving_way = hold.give_way()?;
    let (gated, t2, score) = match gate::check(root, &mut hold, None) {
        // A gate that stopped before the tests ran no `t2` and earned no score.
        Ok((failed, tested)) => (
            state(Ok(gate::verdict(&failed))),
            t2(root, tested.as_ref().map(|_| &failed)),
            tested.map(|tested| tested.score),
        ),
        Err(problem) => (state(Err(problem)), t2(root, None), None),
    };
    checks.push(("gate", gated));
    checks.push(("t2", t2));
    hold.between()?;
    checks.push(("release", release(root)));
    hold.between()?;
    let installed = cargo_install(root, &hold, deadline).transpose();
    checks.push(("cargo-install", installed.map_or(SKIP, state)));
    hold.between()?;
    let (harnessed, channels) = channels(root);
    checks.push(("harnesses", harnessed));
    checks.push((MCP, mcp(root)));
    // T3 has no tests yet. The journey's spend steps are its first checks.
    checks.push(("t3", SKIP));
    hold.between()?;
    let walked = paid_keys().and_then(|keys| {
        let mac = mac_record(root, commit);
        journey::outcomes(root, &Given { keys, mac })
    });
    checks.push(("journey", state(journey_holds(root, &walked))));
    // Fuzzing and mutation testing use up the night, so a night that bisects a
    // failing gate keeps what is left for that, and skips them.
    let response = if gated == FAIL {
        bisect::respond(root, commit, STATUS)
    } else {
        Ok(None)
    };
    let responded = match response {
        Ok(Some(response)) => {
            checks.extend([("fuzz", SKIP), ("mutation", SKIP)]);
            drop((giving_way, hold));
            response.run(root, commit, deadline)
        }
        other => {
            hold.between()?;
            let fuzzed = fuzz::run(root, &hold, deadline.leaving(MUTATION_SECONDS)).transpose();
            checks.push(("fuzz", fuzzed.map_or(SKIP, state)));
            hold.between()?;
            let mutated = mutation::run(root, &hold, deadline).transpose();
            checks.push(("mutation", mutated.map_or(SKIP, state)));
            drop((giving_way, hold));
            other.map(|_| ())
        }
    };
    Ok(Ran {
        gated,
        score,
        channels,
        walked: walked.ok(),
        responded,
    })
}

/// What a build that [`in_background`] started sends once it ends.
type Building = mpsc::Receiver<Result<Option<Verdict>, Problem>>;

/// Runs `build` at `commit` while the job goes on.
fn in_background(
    root: &Path,
    commit: &str,
    build: impl FnOnce(&Path, &str) -> Result<Option<Verdict>, Problem> + Send + 'static,
) -> Building {
    let (built, building) = mpsc::channel();
    let (root, commit) = (root.to_path_buf(), commit.to_string());
    thread::spawn(move || built.send(build(&root, &commit)));
    building
}

/// How `build`, which `what` names, ended. It stops at the night's limit, and
/// then gets the time a step gets to wind down. A call that holds it longer,
/// which nothing stops, leaves it behind, as a kill does.
fn built(
    build: &Building,
    what: &str,
    deadline: limit::Deadline,
) -> Result<Option<Verdict>, Problem> {
    let left = deadline.limit(u64::MAX).unwrap_or(0) + limit::STOP_SECONDS;
    match build.recv_timeout(Duration::from_secs(left)) {
        Ok(built) => built,
        // What it left behind may still finish before the job ends.
        Err(RecvTimeoutError::Timeout) => {
            Err(Problem(format!("{what} ran into the night's limit")))
        }
        Err(RecvTimeoutError::Disconnected) => Err(Problem(format!("{what} panicked"))),
    }
}

/// The keys for the paid checks that the owner has put in place. A key is
/// never printed, so no message here quotes a file.
fn paid_keys() -> Result<Keys, Problem> {
    let mut keys = Keys::new();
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

/// The newest record of a Mac's run on `main`, as the journey gives it to its
/// step: empty when there is none, and nothing when it couldn't be read.
fn mac_record(root: &Path, commit: &str) -> Option<String> {
    match mac::newest(root, commit) {
        Ok(record) => Some(record.map_or(String::new(), |record| record.render())),
        Err(Problem(message)) => {
            eprintln!("nightly: couldn't read the Mac's record: {message}");
            None
        }
    }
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

/// Whether the README's `cargo install` command builds an `ap` that boots a
/// guest, or `None` when the workspace has no script for it.
fn cargo_install(
    root: &Path,
    hold: &lock::Hold,
    deadline: limit::Deadline,
) -> Result<Option<Verdict>, Problem> {
    if !root.join(CARGO_INSTALL_SCRIPT).exists() {
        return Ok(None);
    }
    let seconds = deadline.limit(CARGO_INSTALL_SECONDS)?;
    let script = [CARGO_INSTALL_SCRIPT.to_string()];
    let finished = limit::run(hold, root, Path::new("/bin/sh"), &script, &[], seconds)?;
    if finished.timed_out {
        eprintln!("cargo-install: the script ran past its {seconds} second limit");
    }
    Ok(Some(match finished.status.success() {
        true => Verdict::Pass,
        false => Verdict::Fail,
    }))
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

/// Whether the guest's MCP server lists the newest version that the MCP project
/// has published, release candidates included. A repository that can't be
/// reached says nothing about the guest, so the check is skipped. One that
/// answers without what the check reads fails it, or the check would stay
/// quiet from then on.
fn mcp(root: &Path) -> &'static str {
    let gh = Gh::new(root);
    let names = |path: &str, name: &str| {
        let path = format!("{MCP_REPOSITORY}/{path}");
        gh.api(&[&path, "--jq", name])
    };
    let (tags, folders) = match names("releases?per_page=100", ".[].tag_name")
        .and_then(|tags| Ok((tags, names("contents/schema", ".[].name")?)))
    {
        Ok(published) => published,
        Err(problem) if problem.0.contains("(HTTP 404)") => return state(Err(problem)),
        Err(Problem(message)) => {
            eprintln!(
                "nightly: couldn't reach the MCP project's repository, so its versions weren't checked: {message}"
            );
            return SKIP;
        }
    };
    let path = root.join(MCP_SERVER);
    state(
        fs::read_to_string(&path)
            .map_err(|e| Problem(format!("couldn't read {}: {e}", path.display())))
            .and_then(|server| newer_versions(&tags, &folders, &server))
            .map(|newer| {
                for (version, changelog) in &newer {
                    eprintln!(
                        "mcp: MCP published {version}, newer than any version in `{MCP_SERVER}`. What changed: {changelog}"
                    );
                }
                match newer.is_empty() {
                    true => Verdict::Pass,
                    false => Verdict::Fail,
                }
            }),
    )
}

/// Each version newer than every one that `server`, the source of the guest's
/// MCP server, lists, with its changelog. `tags` and `folders` are the MCP
/// project's releases and the folders under `schema/`, a name to a line. A
/// release candidate has a tag, such as `2026-07-28-RC`, before its version has
/// a folder, and until then the draft's changelog is its own.
fn newer_versions(
    tags: &str,
    folders: &str,
    server: &str,
) -> Result<Vec<(String, String)>, Problem> {
    let listed = server
        .split_once("const VERSIONS: ")
        .and_then(|(_, rest)| rest.split_once("= [")?.1.split_once(']'))
        .and_then(|(versions, _)| versions.split('"').filter_map(date).max())
        .ok_or_else(|| {
            Problem(format!(
                "found no MCP version in `VERSIONS` in {MCP_SERVER}"
            ))
        })?;
    // The newest tag comes first, so it is the one that names its version.
    let mut published: BTreeMap<&str, (&str, &str)> = (tags.lines().rev())
        .filter_map(|tag| Some((date(tag)?, (tag, "draft"))))
        .collect();
    let dated: Vec<&str> = folders.lines().filter_map(date).collect();
    if published.is_empty() || dated.is_empty() {
        return Err(Problem(
            "the MCP project's repository gave no dated release, or no dated folder under `schema/`"
                .to_string(),
        ));
    }
    published.extend(dated.iter().map(|version| (*version, (*version, *version))));
    Ok(published
        .into_iter()
        .filter(|(version, _)| *version > listed)
        .map(|(_, (name, page))| {
            let changelog = format!("{MCP_SPECIFICATION}/{page}/changelog");
            (name.to_string(), changelog)
        })
        .collect())
}

/// The date that an MCP version's name starts with, such as `2026-07-28`.
fn date(name: &str) -> Option<&str> {
    let date = name.get(..10)?;
    date.bytes()
        .enumerate()
        .all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
        .then_some(date)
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
/// on two nights in a row and `boat status --check` says boat is signed out,
/// unless one is already open. Signing in fixes nothing for any other failure.
fn file_sandbox_action(root: &Path) -> Result<(), Problem> {
    match sandbox::signed_out() {
        Ok(true) => {}
        Ok(false) => {
            println!("nightly: boat is signed in, so the failing sandbox files no issue");
            return Ok(());
        }
        Err(Problem(why)) => {
            println!("nightly: the failing sandbox files no issue, because {why}");
            return Ok(());
        }
    }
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

#[cfg(test)]
mod tests {
    use super::{MCP_SERVER, newer_versions};
    use crate::workspace;
    use std::fs;

    const SERVER: &str = "const VERSIONS: [&str; 2] = [\"2025-11-25\", \"2025-06-18\"];\n";

    fn newer(tags: &str, folders: &str) -> Vec<(String, String)> {
        newer_versions(tags, folders, SERVER).unwrap_or_else(|problem| panic!("{}", problem.0))
    }

    fn found(version: &str, page: &str) -> (String, String) {
        (
            version.to_string(),
            format!("https://modelcontextprotocol.io/specification/{page}/changelog"),
        )
    }

    /// What GitHub gave at the tag `2026-07-28-RC`, when its version had no
    /// folder yet.
    #[test]
    fn a_release_candidate_is_new_before_it_has_a_folder() {
        assert_eq!(
            newer(
                "2026-07-28-RC\n2025-11-25\n2025-11-25-RC\n2025-06-18\n",
                "2024-11-05\n2025-03-26\n2025-06-18\n2025-11-25\ndraft\n"
            ),
            [found("2026-07-28-RC", "draft")]
        );
    }

    #[test]
    fn a_folder_is_new_before_it_has_a_release_and_each_version_is_named_once() {
        assert_eq!(
            newer(
                "2026-07-28\n2026-07-28-RC\n2025-11-25\n",
                "2025-11-25\n2026-07-28\n2027-03-30\ndraft\n"
            ),
            [
                found("2026-07-28", "2026-07-28"),
                found("2027-03-30", "2027-03-30")
            ]
        );
    }

    #[test]
    fn an_older_version_that_the_guest_leaves_out_is_not_new() {
        assert_eq!(newer("2025-11-25\n2024-11-05-final\n", "2024-11-05\n"), []);
    }

    /// An answer with no versions isn't one that has none newer.
    #[test]
    fn an_answer_or_a_server_with_no_version_is_an_error() {
        for (tags, folders, server) in [
            ("", "2025-11-25\n", SERVER),
            ("2025-11-25\n", "draft\n", SERVER),
            ("2025-11-25\n", "2025-11-25\n", "const OTHER: u8 = 1;\n"),
        ] {
            assert!(newer_versions(tags, folders, server).is_err(), "{server}");
        }
    }

    /// The check reads the list from the guest's source, so a change that
    /// moves or renames the list has to move this too.
    #[test]
    fn the_guest_s_mcp_server_lists_its_versions_where_the_check_reads_them() {
        let server = fs::read_to_string(workspace::root().unwrap().join(MCP_SERVER)).unwrap();
        let newer = newer_versions("9999-01-01\n", "2024-11-05\n", &server);
        assert_eq!(newer.map_or(0, |newer| newer.len()), 1);
    }
}
