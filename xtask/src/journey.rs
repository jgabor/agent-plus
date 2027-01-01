//! `cargo xtask journey`: real use of `ap`, step by step, from a release build.

use crate::bench::{self, Copies};
use crate::ledger::Downloads;
use crate::toml::{self, Value};
use crate::workspace::{self, no_cargo};
use crate::{Problem, Verdict, gate, group, guest, limit, lock, score};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub const JOURNEY_FILE: &str = "harness/journey.toml";

/// What the journey reads: its definition and steps, the files a step names,
/// this runner, and what `ap` and the fakes that the steps run are built
/// from. Each is a path, or a directory that ends in `/`. A directory under
/// `crates/` doesn't cover its package's `tests/`, which none of them is built
/// from, except for [`FLOORS`], whose checks a step names. Tests fail while a
/// package they are built from, or a file that one includes or that a step
/// names, is missing.
const READS: [&str; 33] = [
    ".cargo/",
    "Cargo.lock",
    "Cargo.toml",
    "crates/acp/",
    "crates/agentfile/",
    "crates/ap/",
    "crates/av1/",
    "crates/control/",
    "crates/desktop/",
    "crates/erofs/",
    "crates/extensions/",
    "crates/fake-client/",
    "crates/fake-harness/",
    "crates/fake-upstream/",
    "crates/git/",
    "crates/guest/",
    "crates/landlock/",
    "crates/lint/",
    "crates/mcp/",
    "crates/net/",
    "crates/netstack/",
    "crates/seal/",
    "crates/share/",
    "crates/store/",
    "crates/t1/",
    "crates/t2/harnesses.lock",
    "crates/vmm/",
    "guest/kernel/pin.toml",
    "guest/os/pin.toml",
    "harness/journey/",
    "harness/journey.toml",
    "rust-toolchain.toml",
    "xtask/src/journey.rs",
];
/// The package that holds the floors' checks, which a step can name.
const FLOORS: &str = "t1";

/// Whether the journey reads `path`, a path from the root.
pub fn reads(path: &str) -> bool {
    let floors = format!("crates/{FLOORS}/");
    READS.iter().any(|entry| match path.strip_prefix(entry) {
        Some("") => true,
        Some(rest) => {
            let built = entry.starts_with("crates/") && *entry != floors;
            entry.ends_with('/') && !(built && rest.starts_with("tests/"))
        }
        None => false,
    })
}

pub const STATIC_TARGET: &str = "x86_64-unknown-linux-musl";
/// The target of a guest binary on this host: `aarch64-unknown-linux-musl` on
/// macOS on Apple Silicon, and [`STATIC_TARGET`] on Linux.
const GUEST_TARGET: &str = if cfg!(target_os = "macos") {
    guest::TARGET
} else {
    STATIC_TARGET
};
/// Entitlements signed onto the Mac's `ap` so it can start a VM.
const MACOS_ENTITLEMENTS: &str = "crates/ap/ap.entitlements";
const FAKE_HARNESS: &str = "fake-harness";
/// The server on your host that step 10 reaches from the guest.
const FAKE_UPSTREAM: &str = "fake-upstream";
/// The client of the control API that stands in for a tool of yours.
const FAKE_CLIENT: &str = "fake-client";
/// The fakes that the steps run, built beside `ap`.
const FAKES: [&str; 3] = [FAKE_HARNESS, FAKE_UPSTREAM, FAKE_CLIENT];
/// The step that proves `ap build` fetches the OS layer, so its store starts
/// empty.
const FETCHES_OS: i64 = 5;
/// Steps whose agents use an OS tier above `OS minimal`, so a walk that
/// includes one also checks and hard-links the tree's copies of the upper OS
/// layers.
const UPPER_OS: [i64; 3] = [16, 28, 29];
/// The step that runs `cargo` on your host, on what an agent changed. It gets
/// the path of the one that runs `xtask` as `CARGO`, because rustup would find
/// no toolchain in the step's new home.
const HOST_CARGO: i64 = 29;
/// The step that judges the Mac's record. It gets the path of a file with the
/// record as `MAC_RECORD`.
const HOSTS: i64 = 30;
/// How long a step may run before it is stopped, and fails. The slowest step
/// that spends no money takes about a minute, and the longest `timeout` that a
/// step gives one command is 15 minutes, which this leaves to report its own
/// failure.
const STEP_SECONDS: u64 = 20 * 60;
/// Replaces `STEP_SECONDS`, so that a test needn't wait for it.
const STEP_SECONDS_OVERRIDE: &str = "XTASK_JOURNEY_STEP_SECONDS";

/// The model providers a step can spend on, each with the variable that
/// carries its paid-check key into the step, as a user's `AUTH key` run gets
/// it. The first is the one a step spends on when it names none.
pub const PROVIDERS: [(&str, &str); 3] = [
    ("anthropic", "ANTHROPIC_API_KEY"),
    ("openai", "CODEX_API_KEY"),
    ("google", "GEMINI_API_KEY"),
];

/// Each provider's paid-check key, by the provider's name.
pub type Keys = BTreeMap<&'static str, String>;

/// What the nightly job gives the steps, and no other walk has.
#[derive(Default)]
pub struct Given {
    pub keys: Keys,
    /// The newest record of a Mac's run, for step [`HOSTS`]. It is empty when
    /// there is none, and `None` when nothing looked or the look failed.
    pub mac: Option<String>,
}

struct Step {
    id: i64,
    name: String,
    milestone: String,
    needs: Vec<i64>,
    script: String,
    floor: Option<String>,
    /// The provider whose key the step needs, and the variable it comes in.
    spend: Option<(&'static str, &'static str)>,
}

impl Step {
    /// The key that the step gets, if it spends and there is one, with the
    /// variable it comes in.
    fn key<'a>(&self, given: &'a Given) -> Option<(&'static str, &'a str)> {
        let (provider, name) = self.spend?;
        Some((name, given.keys.get(provider)?))
    }
}

/// A named group of steps, and the `ap` commands it delivers.
pub struct Milestone {
    pub name: String,
    /// What a user can do when it is done, in plain words.
    pub summary: String,
    pub commands: Vec<String>,
}

/// What happened to one step: `pass`, `fail`, or `skip`.
pub struct Outcome {
    pub id: i64,
    pub name: String,
    pub milestone: String,
    pub state: &'static str,
    /// The step spends money, or needs a step that does, so the merge sequence
    /// leaves it out.
    pub spends: bool,
}

/// What a journey timed and fetched: each step that ran, by its id, with its
/// seconds, and what its stores and its download cache gained.
pub type Walked = (Vec<(i64, f64)>, Downloads);

/// What this process's last journey timed and fetched, for the ledger.
static WALKED: Mutex<Option<Walked>> = Mutex::new(None);

/// What the last journey that this process walked timed and fetched.
pub fn walked() -> Option<Walked> {
    WALKED.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Prints each step and the count. It exits 0 whenever it could run, because
/// what fails a merge is a count lower than the base's. Given a step, it runs
/// only that step and the steps it needs, prints no count, and fails unless
/// that step passes.
pub fn run(named: Option<&str>) -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let only = named
        .map(|step| {
            step.parse::<i64>()
                .map_err(|_| Problem(format!("`journey` takes a step id, but got `{step}`")))
        })
        .transpose()?;
    let _hold = lock::shared(&root)?;
    let outcomes = walk(&root, &Given::default(), only, |line| println!("{line}"))?;
    if let Some(id) = only {
        let passed = outcomes.iter().any(|o| o.id == id && o.state == "pass");
        return Ok(if passed { Verdict::Pass } else { Verdict::Fail });
    }
    let (passing, steps) = tally(&outcomes);
    println!("journey {passing} of {steps}");
    Ok(Verdict::Pass)
}

/// How many steps pass, and how many there are, for a caller whose stdout is
/// its result. The caller holds the activity lock.
pub fn count(root: &Path) -> Result<(usize, usize), Problem> {
    Ok(tally(&outcomes(root, &Given::default())?))
}

/// Each step's result in journey order, for a caller whose stdout is its
/// result. The caller holds the activity lock. A step that spends money runs
/// only with its provider's key in `given`, and only it sees that key, under
/// the provider's variable in [`PROVIDERS`].
pub fn outcomes(root: &Path, given: &Given) -> Result<Vec<Outcome>, Problem> {
    walk(root, given, None, |line| eprintln!("{line}"))
}

/// The milestones, in roadmap order.
pub fn milestones(root: &Path) -> Result<Vec<Milestone>, Problem> {
    Ok(read(root)?.0)
}

/// How many steps spend money, or need a step that does. None of them run.
pub fn left_out(root: &Path) -> Result<usize, Problem> {
    let mut out = HashSet::new();
    for step in read_steps(root)? {
        if step.spend.is_some() || step.needs.iter().any(|need| out.contains(need)) {
            out.insert(step.id);
        }
    }
    Ok(out.len())
}

/// How many of these steps pass, and how many there are.
pub fn tally(outcomes: &[Outcome]) -> (usize, usize) {
    let passing = outcomes.iter().filter(|o| o.state == "pass").count();
    (passing, outcomes.len())
}

/// Runs every step, or with `only`, that step and the steps it needs.
fn walk(
    root: &Path,
    given: &Given,
    only: Option<i64>,
    report: impl Fn(&str),
) -> Result<Vec<Outcome>, Problem> {
    let mut steps = read_steps(root)?;
    if let Some(id) = only {
        steps = needed(steps, id)?;
    }
    let limit = limit::seconds(STEP_SECONDS_OVERRIDE, STEP_SECONDS)?;
    let journey = root.join("target/journey");
    let bin = install(root, &journey)?;
    // Checked once, because each step's store shares the tree's copies. Upper
    // OS layers hold gigabytes, so only a walk with a step that uses them
    // hashes and seeds them.
    let copies = if steps.iter().any(|step| UPPER_OS.contains(&step.id)) {
        Copies::find_layers(root, true)?
    } else {
        Copies::find(root)?
    };

    let cache = journey.join("cache");
    let cached = prepare_cache(root, &cache, &bin)?;
    let mut timed = Vec::new();
    let mut passed = HashSet::new();
    let mut spending = HashSet::new();
    let mut outcomes = Vec::new();
    for step in &steps {
        let spends = step.spend.is_some() || step.needs.iter().any(|need| spending.contains(need));
        if spends {
            spending.insert(step.id);
        }
        let word = if (step.spend.is_some() && step.key(given).is_none())
            || !step.needs.iter().all(|need| passed.contains(need))
        {
            "skip"
        } else {
            let start = Instant::now();
            let ran = run_step(root, &journey, &bin, &copies, step, given, limit)?;
            timed.push((step.id, start.elapsed().as_secs_f64()));
            if ran {
                passed.insert(step.id);
                "pass"
            } else {
                "fail"
            }
        };
        report(&format!("{word} step {}", step.id));
        outcomes.push(Outcome {
            id: step.id,
            name: step.name.clone(),
            milestone: step.milestone.clone(),
            state: word,
            spends,
        });
    }
    let (layers, files) = copies.fetched();
    let fetched = Downloads {
        layers,
        files: files + fetched_cache_files(&cache, &cached)?,
    };
    *WALKED.lock().unwrap_or_else(PoisonError::into_inner) = Some((timed, fetched));
    Ok(outcomes)
}

/// The step `id`, and each step it needs, directly or through another step,
/// in journey order.
fn needed(steps: Vec<Step>, id: i64) -> Result<Vec<Step>, Problem> {
    if !steps.iter().any(|step| step.id == id) {
        return Err(Problem(format!("{JOURNEY_FILE} has no step {id}")));
    }
    let mut wanted = HashSet::from([id]);
    // A step needs only earlier steps, so one pass from the last step finds
    // them all.
    for step in steps.iter().rev() {
        if wanted.contains(&step.id) {
            wanted.extend(&step.needs);
        }
    }
    Ok(steps
        .into_iter()
        .filter(|step| wanted.contains(&step.id))
        .collect())
}

/// Seeds `cache/ap` with verified copies of pinned harness artifacts from the
/// shared git directory, then captures the cache baseline (including the fake
/// harness path, if built) for [`Downloads`] accounting.
fn prepare_cache(root: &Path, cache: &Path, bin: &Path) -> Result<HashSet<PathBuf>, Problem> {
    gate::seed_harnesses(root, &cache.join("ap"))?;
    let mut cached = files_under(cache)?;
    // The steps put the fake harness in the cache by its digest, so that no
    // build downloads it.
    let fake = bin.join(FAKE_HARNESS);
    if fake.is_file() {
        cached.insert(cache.join("ap").join(bench::sha256(&fake)?));
    }
    Ok(cached)
}

/// Files added under `cache` after `baseline` was captured.
fn fetched_cache_files(cache: &Path, baseline: &HashSet<PathBuf>) -> Result<usize, Problem> {
    Ok(files_under(cache)?.difference(baseline).count())
}

/// Every file under `directory`, which may not exist.
fn files_under(directory: &Path) -> Result<HashSet<PathBuf>, Problem> {
    let mut files = HashSet::new();
    let mut left = vec![directory.to_path_buf()];
    while let Some(directory) = left.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(Problem(format!(
                    "couldn't read {}: {e}",
                    directory.display()
                )));
            }
        };
        for entry in entries {
            let entry = entry
                .map_err(|e| Problem(format!("couldn't read {}: {e}", directory.display())))?;
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => left.push(entry.path()),
                Ok(kind) if kind.is_file() => {
                    files.insert(entry.path());
                }
                _ => {}
            }
        }
    }
    Ok(files)
}

fn read_steps(root: &Path) -> Result<Vec<Step>, Problem> {
    Ok(read(root)?.1)
}

/// The milestones in the file's order, and the steps in the order of their ids.
fn read(root: &Path) -> Result<(Vec<Milestone>, Vec<Step>), Problem> {
    let text = fs::read_to_string(root.join(JOURNEY_FILE))
        .map_err(|e| Problem(format!("couldn't read {JOURNEY_FILE}: {e}")))?;
    let tables = toml::arrays_of_tables(&text, &["milestone", "step"])
        .map_err(|e| Problem(format!("{JOURNEY_FILE}: {e}")))?;
    let mut milestones: Vec<Milestone> = Vec::new();
    let mut commands = HashSet::new();
    let mut steps = BTreeMap::new();
    for (kind, table) in tables {
        if kind == "milestone" {
            milestones.push(read_milestone(&table, &milestones, &mut commands)?);
            continue;
        }
        let bad = |what: &str| Problem(format!("{JOURNEY_FILE}: a step {what}"));
        let id = table.int("id").ok_or_else(|| bad("has no integer `id`"))?;
        let step = Step {
            id,
            name: table
                .str("name")
                .ok_or_else(|| bad("has no `name`"))?
                .to_string(),
            milestone: table
                .str("milestone")
                .ok_or_else(|| Problem(format!("{JOURNEY_FILE}: step {id} has no `milestone`")))?
                .to_string(),
            needs: table
                .ints("needs")
                .ok_or_else(|| bad("has no integer array `needs`"))?,
            script: table
                .str("script")
                .ok_or_else(|| bad("has no `script`"))?
                .to_string(),
            floor: match table.get("floor") {
                None => None,
                Some(Value::Str(floor)) => Some(floor.clone()),
                Some(_) => return Err(bad("has a `floor` that isn't a string")),
            },
            spend: read_spend(&table).map_err(bad)?,
        };
        if steps.insert(id, step).is_some() {
            return Err(Problem(format!("{JOURNEY_FILE}: step {id} appears twice")));
        }
    }
    for step in steps.values() {
        for need in &step.needs {
            if *need >= step.id || !steps.contains_key(need) {
                return Err(Problem(format!(
                    "{JOURNEY_FILE}: step {} needs step {need}, which isn't an earlier step",
                    step.id
                )));
            }
        }
        if !milestones.iter().any(|known| known.name == step.milestone) {
            return Err(Problem(format!(
                "{JOURNEY_FILE}: step {} is in the milestone `{}`, which has no `[[milestone]]` table",
                step.id, step.milestone
            )));
        }
    }
    for Milestone { name, .. } in &milestones {
        if !steps.values().any(|step| step.milestone == *name) {
            return Err(Problem(format!(
                "{JOURNEY_FILE}: the milestone `{name}` has no step"
            )));
        }
    }
    Ok((milestones, steps.into_values().collect()))
}

/// The provider whose key a step that spends gets, and its variable. A step
/// that sets `spend = true` spends on Anthropic unless its `provider` names
/// another, so a journey file written before `provider` reads the same.
fn read_spend(table: &toml::Table) -> Result<Option<(&'static str, &'static str)>, &'static str> {
    let spends = match table.get("spend") {
        None => false,
        Some(Value::Bool(spend)) => *spend,
        Some(_) => return Err("has a `spend` that isn't true or false"),
    };
    let provider = match table.get("provider") {
        None => PROVIDERS[0].0,
        Some(_) if !spends => return Err("has a `provider` but doesn't spend"),
        Some(Value::Str(provider)) => provider,
        Some(_) => return Err("has a `provider` that isn't a string"),
    };
    if !spends {
        return Ok(None);
    }
    PROVIDERS
        .into_iter()
        .find(|(known, _)| *known == provider)
        .map(Some)
        .ok_or("has a `provider` that isn't \"anthropic\", \"openai\", or \"google\"")
}

/// No milestone repeats a name, no command is listed twice in the file, and
/// every milestone says what it is for.
fn read_milestone(
    table: &toml::Table,
    milestones: &[Milestone],
    commands: &mut HashSet<String>,
) -> Result<Milestone, Problem> {
    let bad = |what: String| Problem(format!("{JOURNEY_FILE}: {what}"));
    let name = table
        .str("name")
        .ok_or_else(|| bad("a milestone has no `name`".to_string()))?;
    if milestones.iter().any(|known| known.name == name) {
        return Err(bad(format!("the milestone `{name}` appears twice")));
    }
    let listed = table.strs("commands").ok_or_else(|| {
        bad(format!(
            "the milestone `{name}` has no string array `commands`"
        ))
    })?;
    for command in &listed {
        if !commands.insert(command.to_string()) {
            return Err(bad(format!("the command `{command}` is listed twice")));
        }
    }
    let summary = table
        .str("summary")
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
        .ok_or_else(|| bad(format!("the milestone `{name}` has no `summary`")))?;
    Ok(Milestone {
        name: name.to_string(),
        summary: summary.to_string(),
        commands: listed.into_iter().map(str::to_string).collect(),
    })
}

/// Builds `ap` for release from `root`, and returns where the binary is.
/// On Linux, it is statically linked for [`STATIC_TARGET`] so the same file
/// can run as the guest's `/init`. On macOS, it builds and packs the guest's
/// `ap` for [`guest::TARGET`], builds the host `ap` with `AP_GUEST` pointing
/// to it, and signs the host binary ad hoc when [`MACOS_ENTITLEMENTS`] exists
/// in `root`.
pub fn build_ap(root: &Path, target: &Path) -> Result<PathBuf, Problem> {
    build_ap_with_guest(root, target).map(|(binary, _)| binary)
}

/// Builds `ap` for release on this host, returning the host binary and (on
/// macOS) the packed guest binary passed to it in `AP_GUEST`.
fn build_ap_with_guest(root: &Path, target: &Path) -> Result<(PathBuf, Option<PathBuf>), Problem> {
    if !cfg!(target_os = "macos") {
        let binary = build_release(root, target, "ap", Some(STATIC_TARGET), None, None)?;
        return Ok((binary, None));
    }
    let packed =
        guest::build_packed(root, target, &["--release", "--locked"], true)?.ok_or_else(|| {
            Problem(format!(
                "`cargo build --release --package ap --target {}` failed",
                guest::TARGET
            ))
        })?;
    let binary = build_release(root, target, "ap", None, Some("ap"), Some(&packed))?;
    let entitlements = root.join(MACOS_ENTITLEMENTS);
    if entitlements.is_file() {
        sign_macos(&binary, &entitlements)?;
    }
    Ok((binary, Some(packed)))
}

/// Builds the release binary of `package` with `CC=false` and `CXX=false`.
/// When `triple` is `Some`, builds for that target; otherwise builds for the
/// host. When `bin` is `Some`, passes `--bin <bin>`. When `guest` is `Some`,
/// sets [`guest::VARIABLE`] to it.
fn build_release(
    root: &Path,
    target: &Path,
    package: &str,
    triple: Option<&str>,
    bin: Option<&str>,
    guest: Option<&Path>,
) -> Result<PathBuf, Problem> {
    let mut cargo = Command::new("cargo");
    cargo
        .args(["build", "--release", "--locked", "--package", package])
        .arg("--target-dir")
        .arg(target)
        .current_dir(root)
        .env("CC", "false")
        .env("CXX", "false")
        // In a merge, our input is the pipe to the supervisor.
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()));
    if let Some(triple) = triple {
        cargo.args(["--target", triple]);
    }
    if let Some(bin) = bin {
        cargo.args(["--bin", bin]);
    }
    if let Some(guest) = guest {
        cargo.env(guest::VARIABLE, guest);
    }
    let status = cargo.status().map_err(no_cargo)?;
    if !status.success() {
        return Err(Problem(format!(
            "`cargo build --release --package {package}` failed"
        )));
    }
    let profile = match triple {
        Some(triple) => target.join(triple).join("release"),
        None => target.join("release"),
    };
    Ok(profile.join(package))
}

/// Signs `binary` ad hoc with `entitlements` on macOS, replacing it in one
/// step so nothing sees a half-signed file.
fn sign_macos(binary: &Path, entitlements: &Path) -> Result<(), Problem> {
    let name = binary
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("ap");
    let mut copy = binary.as_os_str().to_os_string();
    copy.push(format!(".signing.{}", std::process::id()));
    let copy = PathBuf::from(copy);
    fs::copy(binary, &copy).map_err(|e| {
        Problem(format!(
            "couldn't copy {} for signing: {e}",
            binary.display()
        ))
    })?;
    let output = Command::new("codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--identifier",
            name,
            "--entitlements",
        ])
        .arg(entitlements)
        .arg(&copy)
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(e) => {
            let _ = fs::remove_file(&copy);
            return Err(Problem(format!("couldn't run `codesign`: {e}")));
        }
    };
    if !output.status.success() {
        let _ = fs::remove_file(&copy);
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(Problem(format!(
            "couldn't sign {}: {}",
            binary.display(),
            said.trim()
        )));
    }
    if let Err(e) = fs::rename(&copy, binary) {
        let _ = fs::remove_file(&copy);
        return Err(Problem(format!(
            "couldn't replace {} with its signed copy: {e}",
            binary.display()
        )));
    }
    Ok(())
}

/// Builds the fake harness for release, statically linked for this host's
/// guest architecture, or `None` if the workspace has no such package.
pub fn build_fake_harness(root: &Path, target: &Path) -> Result<Option<PathBuf>, Problem> {
    build_if_present(root, target, FAKE_HARNESS, Some(GUEST_TARGET), None)
}

/// Builds `package` as [`build_release`] does, or `None` if the workspace has
/// no such package.
fn build_if_present(
    root: &Path,
    target: &Path,
    package: &str,
    triple: Option<&str>,
    guest: Option<&Path>,
) -> Result<Option<PathBuf>, Problem> {
    if !workspace::packages(root)?
        .iter()
        .any(|known| known.name == package)
    {
        return Ok(None);
    }
    build_release(root, target, package, triple, None, guest).map(Some)
}

/// Builds `ap` for release, and each of [`FAKES`] that the workspace has,
/// and copies them where the steps will find them. A step puts the fake
/// harness in an agent itself, and starts the fake upstream and the fake
/// client on your host.
fn install(root: &Path, journey: &Path) -> Result<PathBuf, Problem> {
    let target = root.join("target");
    let (built, guest) = build_ap_with_guest(root, &target)?;
    let mut fakes = Vec::new();
    for package in FAKES {
        let (triple, guest_env) = if package == FAKE_HARNESS {
            (Some(GUEST_TARGET), None)
        } else if cfg!(target_os = "macos") {
            (None, guest.as_deref())
        } else {
            (Some(STATIC_TARGET), None)
        };
        if let Some(fake) = build_if_present(root, &target, package, triple, guest_env)? {
            fakes.push((fake, package));
        }
    }
    let problem = |e: io::Error| Problem(format!("couldn't prepare {}: {e}", journey.display()));
    if journey.exists() {
        fs::remove_dir_all(journey).map_err(problem)?;
    }
    let bin = journey.join("bin");
    fs::create_dir_all(&bin).map_err(problem)?;
    fs::copy(built, bin.join("ap")).map_err(problem)?;
    for (fake, package) in fakes {
        fs::copy(fake, bin.join(package)).map_err(problem)?;
    }
    Ok(bin)
}

/// Runs the step in a process group of its own, and stops the group once the
/// step ends. A step that runs past `limit` seconds is stopped, and fails, and
/// what it was running is named.
fn run_step(
    root: &Path,
    journey: &Path,
    bin: &Path,
    copies: &Copies,
    step: &Step,
    given: &Given,
    limit: u64,
) -> Result<bool, Problem> {
    if let Some(floor) = &step.floor
        && !floor_check_exists(root, floor)?
    {
        eprintln!("step {}: the check `{floor}` doesn't exist yet", step.id);
        return Ok(false);
    }
    let script = root.join(&step.script);
    if !script.exists() {
        eprintln!("step {}: no script at {}", step.id, step.script);
        return Ok(false);
    }
    let directory = journey.join(format!("step-{}", step.id));
    let home = directory.join("home");
    let work = directory.join("work");
    // Downloads outlast a step, so a harness is downloaded once per journey.
    // The store lives under each step's own home, so it starts empty, but for
    // the tree's copies of the guest files.
    let cache = journey.join("cache");
    for path in [&home, &work, &cache] {
        fs::create_dir_all(path)
            .map_err(|e| Problem(format!("couldn't create {}: {e}", path.display())))?;
    }
    if step.id == FETCHES_OS {
        copies.watch(&home);
    } else {
        copies.put(&home)?;
    }
    let mut command = Command::new("/bin/sh");
    command
        .arg(&script)
        .current_dir(&work)
        .env_clear()
        .env("HOME", &home)
        .env("XDG_CACHE_HOME", &cache)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    if let Some((name, key)) = step.key(given) {
        command.env(name, key);
    }
    if step.id == HOSTS
        && let Some(record) = &given.mac
    {
        let path = directory.join("mac.toml");
        fs::write(&path, record)
            .map_err(|e| Problem(format!("couldn't write {}: {e}", path.display())))?;
        command.env("MAC_RECORD", path);
    }
    if step.id == HOST_CARGO
        && let Some(cargo) = env::var_os("CARGO")
    {
        command.env("CARGO", cargo);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()));
    let couldnt = |e: io::Error| Problem(format!("couldn't run {}: {e}", step.script));
    let (mut child, watcher) = group::start(&mut command).map_err(couldnt)?;
    let (pid, group) = (child.id(), watcher.group());
    let (ended, end) = mpsc::channel::<()>();
    let timer = thread::spawn(move || {
        if end.recv_timeout(Duration::from_secs(limit)) != Err(mpsc::RecvTimeoutError::Timeout) {
            return None;
        }
        Some(stop_late(pid, group))
    });
    // Only the step's end says that it ended, so it is reaped before its group
    // is stopped, as a merge's worker is.
    let status = child.wait().map_err(couldnt);
    drop(ended);
    let stopped = timer.join().unwrap_or(None);
    // What the step left running.
    watcher.stop();
    let status = status?;
    // A step that passed just as the timer fired did pass.
    if !status.success()
        && let Some(running) = stopped
    {
        eprintln!(
            "step {}: stopped at its {limit} second limit, {running}",
            step.id
        );
    }
    Ok(status.success())
}

/// Stops a step that ran past its limit, and says what it was running: each
/// process in its group but the group's watcher, and each below it. The group
/// is held still while `ps` lists them. Each other group that the step
/// started, as GNU `timeout` starts one, is asked to end with `SIGTERM`, so
/// that it stops what it runs.
fn stop_late(pid: u32, group: u32) -> String {
    group::signal(group, "-STOP");
    let listed = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,etime=,args="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let listing = match listed {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let step = step_processes(&text, &pid.to_string(), &group.to_string());
            let mut others: Vec<u32> = (step.iter())
                .filter_map(|(_, other, _)| other.parse().ok())
                .filter(|other| *other != group)
                .collect();
            others.sort_unstable();
            others.dedup();
            for other in others {
                group::signal(other, "-TERM");
            }
            let mut listing = "while these ran:".to_string();
            for (pid, _, rest) in step {
                listing.push_str(&format!("\n  {pid} {rest}"));
            }
            listing
        }
        Ok(output) => format!("and `ps` couldn't list what ran: {}", output.status),
        Err(e) => format!("and `ps` couldn't list what ran: {e}"),
    };
    group::stop(group);
    listing
}

/// The step's processes in `ps`'s `text`, each as its id, its group's, and
/// what follows them: the step's `pid` first, then each process below it, and
/// each other process in its `group`, whose parent may have ended, with each
/// process below that. The group's watcher leads it, and isn't the step's.
fn step_processes<'a>(text: &'a str, pid: &str, group: &str) -> Vec<(&'a str, &'a str, &'a str)> {
    let processes: Vec<(&str, &str, &str, &str)> = text
        .lines()
        .filter_map(|line| {
            let mut rest = line.trim_start();
            let mut field = || {
                let (word, after) = rest.split_once(char::is_whitespace)?;
                rest = after.trim_start();
                Some(word)
            };
            let (pid, ppid, group) = (field()?, field()?, field()?);
            Some((pid, ppid, group, rest))
        })
        .collect();
    let mut left: Vec<&str> = (processes.iter())
        .filter(|(id, _, of, _)| *of == group && *id != group && *id != pid)
        .map(|(id, _, _, _)| *id)
        .collect();
    left.push(pid);
    let mut seen = HashSet::new();
    let mut step = Vec::new();
    while let Some(id) = left.pop() {
        if !seen.insert(id) {
            continue;
        }
        for &(process, parent, of, rest) in &processes {
            if process == id {
                step.push((process, of, rest));
            }
            if parent == id {
                left.push(process);
            }
        }
    }
    step
}

/// Escape checks are tests in the package `t1`.
fn floor_check_exists(root: &Path, floor: &str) -> Result<bool, Problem> {
    for package in workspace::packages(root)? {
        if package.name != FLOORS {
            continue;
        }
        for file in score::rust_files(&package.directory)? {
            let source = fs::read_to_string(&file)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
            if score::test_functions(&source)
                .iter()
                .any(|name| name == floor)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        FAKES, FLOORS, HOSTS, READS, UPPER_OS, fetched_cache_files, needed, prepare_cache,
        read_steps, reads, step_processes,
    };
    use crate::{base, gate, score, workspace};
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    #[test]
    fn a_package_s_tests_are_read_only_for_the_floors() {
        for path in [
            "Cargo.toml",
            "crates/ap/src/main.rs",
            "crates/ap/Cargo.toml",
            "crates/fake-upstream/src/main.rs",
            "crates/t1/src/lib.rs",
            "crates/t1/tests/floor_guest_host.rs",
            "crates/t2/harnesses.lock",
            "guest/os/pin.toml",
            "harness/journey/01-version.sh",
            "harness/journey.toml",
            "xtask/src/journey.rs",
        ] {
            assert!(reads(path), "{path}");
        }
        for path in [
            "Cargo.toml.orig",
            "crates/ap/tests/run.rs",
            "crates/vmm/tests/boot.rs",
            "crates/t2/src/lib.rs",
            "crates/fuzz/src/main.rs",
            "guest/os/build.sh",
            "harness/journey.toml.orig",
            "xtask/src/merge.rs",
            "xtask/tests/journey.rs",
            "docs.txt",
        ] {
            assert!(!reads(path), "{path}");
        }
    }

    /// A new dependency of one of them adds a package that the journey reads.
    #[test]
    fn the_packages_read_are_what_ap_and_the_fakes_are_built_from_and_the_floors() {
        let mut packages = vec!["ap"];
        packages.extend(FAKES);
        let mut built = built_from(&packages);
        built.push(FLOORS.to_string());
        built.sort();
        let listed: Vec<&str> = READS
            .iter()
            .filter_map(|entry| entry.strip_prefix("crates/")?.strip_suffix('/'))
            .collect();
        assert_eq!(
            listed, built,
            "`READS` must name each package that `ap` and the fakes are built from, and `{FLOORS}`"
        );
    }

    /// The definition, each step, each file in the tree that a step names,
    /// and each file that a package a step runs is built from includes.
    #[test]
    fn the_journey_reads_each_file_a_step_names_or_its_binaries_include() {
        let root = workspace::root().unwrap();
        let tree = Tree::new(&root);
        let mut named = vec![super::JOURNEY_FILE.to_string()];
        for step in read_steps(&root).unwrap() {
            // A step whose script isn't written yet names nothing.
            let text = fs::read_to_string(root.join(&step.script)).unwrap_or_default();
            let directory = Path::new(&step.script).parent().unwrap();
            named.extend(tree.named(&words(&text), directory));
            named.push(step.script);
        }
        named.extend(included_by(&root, reads));
        assert!(
            named.contains(&"guest/os/pin.toml".to_string()),
            "{named:?}"
        );
        assert!(
            named.contains(&"crates/t2/harnesses.lock".to_string()),
            "{named:?}"
        );
        for path in named {
            assert!(reads(&path), "`READS` must cover `{path}`");
        }
    }

    #[test]
    fn the_scanners_find_a_wrapped_include_and_a_file_at_the_root() {
        let text = "x\n    include_str!(\n        \"../a/b.toml\"\n    );\ninclude_bytes!(r\"c/d\");include_str!(r#\"e/f\"#);";
        assert_eq!(included(text), ["../a/b.toml", "e/f", "c/d"]);
        let root = workspace::root().unwrap();
        let script =
            "cat \"$root/README.md\" SPEC.md \"$(dirname \"$0\")/../../crates/t2/harnesses.lock\"";
        assert_eq!(
            Tree::new(&root).named(&words(script), Path::new("harness/journey")),
            ["README.md", "crates/t2/harnesses.lock"]
        );
        // Step 25 makes a `docs/readme.md` of its own, and APFS finds the
        // tree's `docs/README.md` by that name.
        assert!(
            Tree::new(&root)
                .named(&["docs/readme.md"], Path::new("harness/journey"))
                .is_empty()
        );
    }

    /// The directory of each workspace package under `crates/` that a build
    /// of any of `packages` compiles, in name order.
    pub(crate) fn built_from(packages: &[&str]) -> Vec<String> {
        let root = workspace::root().unwrap();
        let crates = root.join("crates");
        let all = workspace::packages(&root).unwrap();
        let mut built: Vec<String> = all
            .iter()
            .filter(|package| packages.contains(&&*package.name))
            .flat_map(|package| package.built_from.iter())
            .map(|name| {
                let package = all.iter().find(|p| p.name == *name).unwrap();
                let directory = package.directory.strip_prefix(&crates).unwrap_or_else(|_| {
                    panic!("`{name}` is built into a binary from outside `crates/`")
                });
                directory.to_string_lossy().into_owned()
            })
            .collect();
        built.sort();
        built.dedup();
        built
    }

    /// The tracked files that `include_str!` and `include_bytes!` name in each
    /// Rust file that `counts` accepts, in the packages whose manifest it
    /// accepts.
    pub(crate) fn included_by(root: &Path, counts: fn(&str) -> bool) -> Vec<String> {
        let tree = Tree::new(root);
        let mut named = Vec::new();
        for package in workspace::packages(root).unwrap() {
            let directory = package.directory.strip_prefix(root).unwrap();
            if !counts(&directory.join("Cargo.toml").to_string_lossy()) {
                continue;
            }
            for file in score::rust_files(&package.directory).unwrap() {
                let from = file.strip_prefix(root).unwrap();
                if counts(&from.to_string_lossy()) {
                    let text = fs::read_to_string(&file).unwrap();
                    named.extend(tree.named(&included(&text), from.parent().unwrap()));
                }
            }
        }
        named
    }

    /// What each `include_str!` and `include_bytes!` in `text` names.
    fn included(text: &str) -> Vec<&str> {
        let mut names = Vec::new();
        for call in ["include_str!(", "include_bytes!("] {
            for (start, _) in text.match_indices(call) {
                let rest = text[start + call.len()..].trim_start();
                let rest = rest
                    .strip_prefix('r')
                    .map_or(rest, |raw| raw.trim_start_matches('#'));
                if let Some(rest) = rest.strip_prefix('"') {
                    names.push(&rest[..rest.find('"').unwrap()]);
                }
            }
        }
        names
    }

    /// Each word of a script that has a `/` in it, which can name a file.
    fn words(text: &str) -> Vec<&str> {
        let path_like = |c: char| c.is_ascii_alphanumeric() || "_.-/".contains(c);
        text.split(|c: char| !path_like(c))
            .filter(|word| word.contains('/'))
            .map(|word| word.trim_start_matches('/'))
            .filter(|word| !word.is_empty())
            .collect()
    }

    /// The files that git tracks.
    struct Tree {
        tracked: HashSet<String>,
    }

    impl Tree {
        fn new(root: &Path) -> Tree {
            let listing = base::git_text(root, &["ls-files", "-z"]).unwrap();
            Tree {
                tracked: listing
                    .split('\0')
                    .filter(|path| !path.is_empty())
                    .map(str::to_string)
                    .collect(),
            }
        }

        /// Each of `paths` that names a tracked file, as a path from the
        /// root. A path names it from `directory`, as a script's
        /// `"$(dirname "$0")/../../x"` does, or from the root, as `x/y` does,
        /// or its end does, as `"$root/x/y"` does. It compares names and asks
        /// no filesystem, because APFS finds a file by a name in another case.
        fn named(&self, paths: &[&str], directory: &Path) -> Vec<String> {
            paths
                .iter()
                .filter_map(|path| {
                    let ends = path.match_indices('/').map(|(at, _)| &path[at + 1..]);
                    std::iter::once(directory.join(path))
                        .chain(std::iter::once(*path).chain(ends).map(PathBuf::from))
                        .find_map(|candidate| {
                            let path = gate::from_root(Path::new(""), &candidate)?;
                            self.tracked.contains(&path).then_some(path)
                        })
                })
                .collect()
        }
    }

    #[test]
    fn a_late_step_lists_its_group_and_each_process_below_it() {
        // As `ps -A -o pid=,ppid=,pgid=,etime=,args=` prints them. The step
        // is 10, in group 9, which its watcher leads. 12 is a `timeout` it
        // started, 14 is in its group but its parent ended, and 1, 2, and 20
        // aren't the step's.
        let text = "    1     0     1    05:00 init
    2     1     2    00:11 xtask journey
    9     2     9    00:10 sh -c read _
   10     2     9    00:10 /bin/sh step.sh
   11    10     9    00:10 sleep 121
   12    10    12    00:10 timeout 130 sh -c x
   13    12    12    00:10 sh -c x
   14     1     9    00:09 sleep 123
   15    14    15    00:09 timeout 900 y
   20     1    20    05:00 other
";
        let listed = step_processes(text, "10", "9");
        assert_eq!(listed[0], ("10", "9", "00:10 /bin/sh step.sh"));
        let mut ids: Vec<&str> = listed.iter().map(|(pid, _, _)| *pid).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["10", "11", "12", "13", "14", "15"]);
        assert!(listed.contains(&("15", "15", "00:09 timeout 900 y")));
    }

    /// A merge can't read the Mac's record, so its walk has to leave the step
    /// out, as it does each step that needs one that spends.
    #[test]
    fn the_step_that_judges_the_mac_s_record_spends() {
        let steps = read_steps(&workspace::root().unwrap()).unwrap();
        let needed = needed(steps, HOSTS).unwrap();
        let hosts = needed.last().unwrap();
        assert_eq!(hosts.script, "harness/journey/30-hosts.sh");
        assert!(needed.iter().any(|step| step.spend.is_some()));
    }

    #[test]
    fn upper_os_steps_match_the_journey_scripts() {
        let root = workspace::root().unwrap();
        let steps = read_steps(&root).unwrap();
        for id in UPPER_OS {
            assert!(
                steps.iter().any(|step| step.id == id),
                "`UPPER_OS` names step {id}, which isn't in {}",
                super::JOURNEY_FILE
            );
        }
        for step in &steps {
            let Ok(text) = fs::read_to_string(root.join(&step.script)) else {
                continue;
            };
            let builds = text.contains("ap build") || text.contains("/paid.sh");
            let uses_upper = text.lines().any(|line| {
                !line.trim_start().starts_with('#')
                    && (line.contains("OS standard") || line.contains("OS desktop"))
            });
            if builds && uses_upper {
                assert!(
                    UPPER_OS.contains(&step.id),
                    "step {} ({}) builds an upper OS tier and must be listed in `UPPER_OS`",
                    step.id,
                    step.script
                );
            }
        }
    }

    #[test]
    fn prepare_cache_seeds_verified_harnesses_into_the_downloads_baseline() {
        const CLAUDE: &str = "claude\n";
        const CLAUDE_DIGEST: &str =
            "98038b25280788a45a2f06c209513024c99adee81c6416b691b4b5872db7e027";
        const CODEX: &str = "codex\n";
        const CODEX_DIGEST: &str =
            "243b0dc9b847e66c440dca985e10fe0ce9e29c379b018ddd5747ba8948f84cc8";
        const MISSING_DIGEST: &str =
            "0b5cce476d907a33fc1edf79523f93e89cf2f4e3a98b4735cd37242384da37b7";
        const STALE_DIGEST: &str =
            "44ea8ede9025c26663124ceeefca2a35e40e5021cd116e436d368e2deae3355e";
        const FAKE: &str = "fake-harness\n";
        const FAKE_DIGEST: &str =
            "5fbb6d8801366486280ffdaab09a7bc8cf37b9ca6b903a6f4aa99f4a396907f6";

        let root = workspace::root()
            .unwrap()
            .join("target/unit/journey-harness-cache");
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        fs::create_dir_all(&root).unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(init.success());

        let write = |path: std::path::PathBuf, content: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            root.join("crates/t2/harnesses.lock"),
            &format!(
                "HARNESS claude 2.0.0 {CLAUDE_DIGEST}\n\
                 HARNESS codex 0.1.0 {CODEX_DIGEST} {MISSING_DIGEST} -\n"
            ),
        );
        // Valid, corrupt, and unpinned entries in the shared store;
        // `MISSING_DIGEST` is absent.
        let store = root.join(".git/xtask/harnesses");
        write(store.join(CLAUDE_DIGEST), CLAUDE);
        write(store.join(CODEX_DIGEST), "corrupt\n");
        write(store.join(STALE_DIGEST), "stale\n");

        let bin = root.join("target/journey/bin");
        write(bin.join(super::FAKE_HARNESS), FAKE);
        let cache = root.join("target/journey/cache");
        let ap_cache = cache.join("ap");

        let baseline = prepare_cache(&root, &cache, &bin).unwrap();
        assert_eq!(
            fs::read_to_string(ap_cache.join(CLAUDE_DIGEST)).unwrap(),
            CLAUDE
        );
        assert!(!ap_cache.join(CODEX_DIGEST).exists());
        assert!(!ap_cache.join(MISSING_DIGEST).exists());
        assert!(!ap_cache.join(STALE_DIGEST).exists());
        assert!(baseline.contains(&ap_cache.join(CLAUDE_DIGEST)));
        assert!(baseline.contains(&ap_cache.join(FAKE_DIGEST)));
        assert_eq!(baseline.len(), 2, "{baseline:?}");

        // Seeded harnesses are in the baseline, so they count as 0 downloads.
        assert_eq!(fetched_cache_files(&cache, &baseline).unwrap(), 0);

        // Placing the fake harness in the cache by its digest still counts as 0.
        write(ap_cache.join(FAKE_DIGEST), FAKE);
        assert_eq!(fetched_cache_files(&cache, &baseline).unwrap(), 0);

        // Downloading a missing or rejected harness counts each new file.
        write(ap_cache.join(MISSING_DIGEST), "codex-host\n");
        assert_eq!(fetched_cache_files(&cache, &baseline).unwrap(), 1);
        write(ap_cache.join(CODEX_DIGEST), CODEX);
        assert_eq!(fetched_cache_files(&cache, &baseline).unwrap(), 2);
    }
}
