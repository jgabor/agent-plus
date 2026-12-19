//! `cargo xtask bench`: interleaved runs of the base and candidate builds.
//! A budget's target and band, whether a value is over its band, and whether
//! the bench passes, are for `accepts.rs` to say.

use crate::accepts::Budget;
use crate::ledger::{self, Measured};
use crate::toml::{self, Value};
use crate::{Problem, Verdict, accepts, base, journey, limit, lock, merge, score, workspace};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Instant;

pub const BUDGETS_FILE: &str = "harness/budgets.toml";
const PAIRS: usize = 15;
/// The most pairs a comparison runs, when the machine is too noisy for fewer
/// to resolve its band.
const MOST_PAIRS: usize = 3 * PAIRS;
const BOOT_TIMEOUT_SECONDS: &str = "30";
/// What every build of `ap` exits with when it doesn't know its arguments. A
/// boot that fails exits with 124 or 125.
const USAGE_STATUS: i32 = 2;
/// The harness that the no-op build's lockfile pins, and its SHA-256. Any
/// fixed bytes will do, since `ap build` only stores them.
const NOOP_HARNESS: &str = "fake harness\n";
const NOOP_HARNESS_SHA256: &str =
    "1a00fe01e85b2882b602d46ed2ad4531bf806b3ba5b2a5a194219587c398606c";
/// The fixed directory that `noop_build_ms` rebuilds: the Agentfile of
/// journey step 5, with its files, and a lockfile that pins `NOOP_HARNESS`.
const NOOP_FILES: &[(&str, &str)] = &[
    (
        "Agentfile",
        "AGENT claude\nOS minimal\nSYSTEM ./system.md\nPROMPT Review the notes.\nMODEL opus\nADD ./data\nADD ./src /work\nSHARE ./out\n",
    ),
    (
        "Agentfile.lock",
        "HARNESS claude 0.0.0 1a00fe01e85b2882b602d46ed2ad4531bf806b3ba5b2a5a194219587c398606c\n",
    ),
    ("system.md", "Be careful.\n"),
    ("data", "one\n"),
    ("src/main.rs", "fn main() {}\n"),
    ("out/.keep", ""),
];
/// The agent that `run_ms` runs: the fake harness, as journey step 7 builds
/// it, with no network, so nothing outside the machine is timed.
const RUN_AGENTFILE: &str = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\n";
/// What `ap build` prints before the grants a first build asks for, when it
/// has no terminal to ask on. Each grant follows on a line of its own,
/// indented by two spaces.
const ASKS_FOR: &str = " asks for these grants:\n";
const RUN_PROMPT: &str = "Say what you can see.";
/// The agent that `idle_mib` runs: `run_ms`'s, with a harness that waits
/// after it reports, longer than `RUN_TIMEOUT` lets a run last.
const IDLE_AGENTFILE: &str =
    "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n";
/// The agents that `desktop_idle_mib` runs: `idle_mib`'s with `OS minimal`,
/// and with `OS desktop`. Each starts in an empty directory, because the fake
/// harness lists every file under its working directory, and the desktop
/// tier's `/home/agent` holds the standard tier's toolchains.
const DESKTOP_IDLE_AGENTFILES: [&str; 2] = [
    "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nWORKDIR /tmp\nENV FAKE_HARNESS_SLEEP 300\n",
    "AGENT claude:0.0.0\nOS desktop\nNETWORK -\nWORKDIR /tmp\nENV FAKE_HARNESS_SLEEP 300\n",
];
/// `timeout`'s arguments for every `ap run`. It stops a run that hangs, and
/// with it the VM that its `ap run` holds.
const RUN_TIMEOUT: [&str; 3] = ["-k", "10", "120"];

#[derive(Clone, Copy)]
enum Measure {
    Time,
    Size,
    Boot,
    Build,
    Run,
    Idle,
    /// `Idle` of an `OS desktop` agent, less `Idle` of the same agent with
    /// `OS minimal`.
    DesktopIdle,
    /// The size of a guest file that `guest/` pins. The file is the same on
    /// every machine, so every record reads it, and the bench doesn't.
    Pinned(Guest),
    /// A count of the spec score of a record's commit, which `score.rs` names
    /// and every record reads. The bench doesn't.
    Spec,
}

impl Measure {
    /// Whether it runs an agent, whose harness is the fake one.
    fn runs(self) -> bool {
        matches!(self, Measure::Run | Measure::Idle | Measure::DesktopIdle)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Guest {
    Os,
    Kernel,
}

impl Guest {
    fn pin(self) -> &'static str {
        match self {
            Guest::Os => "guest/os/pin.toml",
            Guest::Kernel => "guest/kernel/pin.toml",
        }
    }

    /// The digests of the files that the pin, which holds `text`, names: the
    /// kernel's, or the `OS minimal` layer's, then each layer's above it. A
    /// pin with no digest names none.
    fn digests(self, text: &str) -> Vec<String> {
        let digests = os_layers(text).into_iter().map(|(_, digest)| digest);
        match self {
            Guest::Os => digests.collect(),
            // The kernel's pin names one file, at its top level.
            Guest::Kernel => digests.take(1).collect(),
        }
    }

    /// Where the T1 tests keep the file with this digest.
    fn copy(self, digest: &str) -> String {
        match self {
            Guest::Os => format!("target/guest/os-{digest}/plain-layers/{digest}"),
            Guest::Kernel => "target/guest/vmlinux".to_string(),
        }
    }

    /// The files a store keeps for the file with this digest, each as where
    /// the T1 tests keep it and where a store does. A store keeps an OS layer
    /// compressed and uncompressed, as the T1 tests do.
    fn stored(self, digest: &str) -> Vec<(String, String)> {
        match self {
            Guest::Os => vec![
                (self.copy(digest), format!("plain-layers/{digest}")),
                (
                    format!("target/guest/os-{digest}/zstd-layers/{digest}"),
                    format!("zstd-layers/{digest}"),
                ),
            ],
            Guest::Kernel => vec![(self.copy(digest), format!("layers/{digest}"))],
        }
    }
}

/// The OS layers that `guest/os/pin.toml`, which holds `text`, names, each
/// as its name and its digest: `minimal` at the top level, then each layer
/// above it, in a table of its name. A pin with no digest at its top level
/// names none.
pub fn os_layers(text: &str) -> Vec<(String, String)> {
    let Ok(document) = toml::document(text) else {
        return Vec::new();
    };
    let Some(minimal) = document.str("sha256") else {
        return Vec::new();
    };
    let above = document.entries().filter_map(|(name, value)| match value {
        Value::Table(table) => Some((name, table.str("sha256")?)),
        _ => None,
    });
    std::iter::once(("minimal", minimal))
        .chain(above)
        .map(|(name, digest)| (name.to_string(), digest.to_string()))
        .collect()
}

/// The guest files that the tree holds copies of, as paths in the tree and in
/// a store. Every store of the bench starts with them, so no command it runs
/// downloads one, and so does every journey step's but one.
pub struct Copies {
    copies: Vec<(PathBuf, String)>,
    /// The files a store keeps of each guest file that the tree pins, and
    /// whether it is an OS layer.
    pinned: Vec<(bool, Vec<String>)>,
    /// Each home whose store this watches, with the pinned OS layers and other
    /// guest files that it held as the watch began.
    watched: Mutex<Vec<(PathBuf, (usize, usize))>>,
}

/// The pinned OS layers and other guest files that this process's bench
/// fetched, for the ledger.
static FETCHED: Mutex<(usize, usize)> = Mutex::new((0, 0));

/// The pinned OS layers and other guest files that this process's bench
/// fetched.
pub fn fetched() -> (usize, usize) {
    *FETCHED.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Copies {
    /// The copies of the guest files that the tree's pins name. A copy whose
    /// digest isn't its pin's is left out, and that file is downloaded, as
    /// it is when the tree holds no copy or names no digest. The T1 tests
    /// move an OS layer's directory into place only once both of its files
    /// are checked. Of the OS layers, only `OS minimal`'s copy is found.
    pub fn find(root: &Path) -> Result<Copies, Problem> {
        Copies::find_layers(root, false)
    }

    /// `find`, with the copy of each OS layer above `OS minimal` too, when
    /// `upper`. Those take seconds to check, so only a bench or journey that
    /// runs them finds them.
    pub fn find_layers(root: &Path, upper: bool) -> Result<Copies, Problem> {
        let mut copies = Vec::new();
        let mut pinned = Vec::new();
        for guest in [Guest::Os, Guest::Kernel] {
            let text = fs::read_to_string(root.join(guest.pin())).unwrap_or_default();
            for (index, digest) in guest.digests(&text).into_iter().enumerate() {
                let stored = guest.stored(&digest);
                let in_store = stored.iter().map(|(_, store)| store.clone()).collect();
                pinned.push((guest == Guest::Os, in_store));
                if (index == 0 || upper)
                    && stored.iter().all(|(tree, _)| root.join(tree).is_file())
                    && is_copy(&root.join(guest.copy(&digest)), &digest)?
                {
                    copies.extend(
                        stored
                            .into_iter()
                            .map(|(tree, store)| (root.join(tree), store)),
                    );
                }
            }
        }
        Ok(Copies {
            copies,
            pinned,
            watched: Mutex::default(),
        })
    }

    /// Counts the guest files that `commit` pins as well, which a build of
    /// `commit` fetches where the tree pins others.
    pub fn count_pins_of(&mut self, root: &Path, commit: &str) {
        for guest in [Guest::Os, Guest::Kernel] {
            let at = format!("{commit}:{}", guest.pin());
            let Ok(text) = base::git_text(root, &["show", &at]) else {
                continue;
            };
            for digest in guest.digests(&text) {
                let stored = guest.stored(&digest).into_iter();
                let in_store: Vec<String> = stored.map(|(_, store)| store).collect();
                if !self.pinned.iter().any(|(_, files)| *files == in_store) {
                    self.pinned.push((guest == Guest::Os, in_store));
                }
            }
        }
    }

    /// Watches the store under `home`, so that `fetched` counts the pinned
    /// guest files it gains from now on.
    pub fn watch(&self, home: &Path) {
        let held = self.held(home);
        let mut watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        watched.push((home.to_path_buf(), held));
    }

    /// The pinned OS layers, and the other pinned guest files, that the
    /// stores this watches have gained.
    pub fn fetched(&self) -> (usize, usize) {
        let watched = self.watched.lock().unwrap_or_else(PoisonError::into_inner);
        watched.iter().fold(
            (0, 0),
            |(layers, files), (home, (had_layers, had_files))| {
                let (now_layers, now_files) = self.held(home);
                (
                    layers + now_layers.saturating_sub(*had_layers),
                    files + now_files.saturating_sub(*had_files),
                )
            },
        )
    }

    /// How many of the pinned OS layers, and of the other pinned guest
    /// files, the store that `ap` keeps under `home` holds.
    fn held(&self, home: &Path) -> (usize, usize) {
        let store = home.join(".local/share/ap");
        let held = self
            .pinned
            .iter()
            .filter(|(_, files)| files.iter().any(|file| store.join(file).is_file()));
        held.fold((0, 0), |(layers, files), (layer, _)| match layer {
            true => (layers + 1, files),
            false => (layers, files + 1),
        })
    }

    /// Puts the copies in the store that `ap` keeps under `home`, where a
    /// download leaves them, and watches it. A file the store holds already
    /// stays.
    pub fn put(&self, home: &Path) -> Result<(), Problem> {
        let store = home.join(".local/share/ap");
        for (from, to) in &self.copies {
            let to = store.join(to);
            let problem = |e: io::Error| {
                Problem(format!(
                    "couldn't put {} in {}: {e}",
                    from.display(),
                    to.display()
                ))
            };
            fs::create_dir_all(to.parent().expect("a file has a parent")).map_err(problem)?;
            // A store replaces or removes its files, and never writes into
            // one, so it can share the tree's. A copy works across
            // filesystems.
            match fs::hard_link(from, &to) {
                Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
                    fs::copy(from, &to).map(drop).map_err(problem)?
                }
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(problem(e)),
                _ => {}
            }
        }
        self.watch(home);
        Ok(())
    }
}

/// How a budget is measured. A key that isn't listed is a mistake in the
/// budget file, which would otherwise switch that budget off without a word.
fn measure_of(key: &str) -> Option<Measure> {
    match key {
        "version_ms" => Some(Measure::Time),
        "binary_bytes" => Some(Measure::Size),
        "boot_ms" => Some(Measure::Boot),
        "noop_build_ms" => Some(Measure::Build),
        "run_ms" => Some(Measure::Run),
        "idle_mib" => Some(Measure::Idle),
        "desktop_idle_mib" => Some(Measure::DesktopIdle),
        "os_bytes" => Some(Measure::Pinned(Guest::Os)),
        "kernel_bytes" => Some(Measure::Pinned(Guest::Kernel)),
        _ if score::count_of(key).is_some() => Some(Measure::Spec),
        _ => None,
    }
}

pub fn read_budgets(root: &Path) -> Result<Vec<Budget>, Problem> {
    let text = fs::read_to_string(root.join(BUDGETS_FILE))
        .map_err(|e| Problem(format!("couldn't read {BUDGETS_FILE}: {e}")))?;
    parse_budgets(&text)
}

/// The budgets as a commit had them. A commit with no budget file has none.
pub fn budgets_at(root: &Path, commit: &str) -> Result<Vec<Budget>, Problem> {
    let object = format!("{commit}:{BUDGETS_FILE}");
    if !base::git(root, &["cat-file", "-e", &object])?
        .status
        .success()
    {
        return Ok(Vec::new());
    }
    parse_budgets(&base::git_text(root, &["show", &object])?)
}

/// The budgets that `accepts.rs` reads from `text`, each with a key this
/// program can measure.
fn parse_budgets(text: &str) -> Result<Vec<Budget>, Problem> {
    let bad = |e: String| Problem(format!("{BUDGETS_FILE}: {e}"));
    let budgets = accepts::budgets_in(text).map_err(bad)?;
    for budget in &budgets {
        let key = &budget.key;
        let Some(measure) = measure_of(key) else {
            return Err(bad(format!(
                "`{key}` isn't a budget this program can measure"
            )));
        };
        // No bench compares a pinned size, so a band or a target would do nothing.
        if matches!(measure, Measure::Pinned(_))
            && (budget.target.is_some() || budget.band.is_some())
        {
            return Err(bad(format!(
                "`{key}` is only recorded, so it can't have a target or a band"
            )));
        }
    }
    Ok(budgets)
}

/// Whether `key` is the size of a guest file that `guest/` pins, which a
/// record reads from its tree on any machine.
pub fn is_pinned(key: &str) -> bool {
    matches!(measure_of(key), Some(Measure::Pinned(_)))
}

/// The sizes of the guest files that `commit` pins, for its budgets that
/// record them. They come from the copies that the T1 tests fetch, which a
/// record follows, and each must have the digest its pin names.
pub fn pinned_sizes(root: &Path, commit: &str) -> Result<BTreeMap<String, f64>, Problem> {
    let mut sizes = BTreeMap::new();
    for budget in budgets_at(root, commit)? {
        let Some(Measure::Pinned(guest)) = measure_of(&budget.key) else {
            continue;
        };
        let pin = guest.pin();
        let text = base::git_text(root, &["show", &format!("{commit}:{pin}")]).map_err(|_| {
            Problem(format!(
                "`{}` needs {pin}, which {commit} lacks",
                budget.key
            ))
        })?;
        let digest = pinned_digest(pin, &text)?;
        let copy = root.join(guest.copy(&digest));
        if !is_copy(&copy, &digest)? {
            return Err(Problem(format!(
                "`{}` is the size of the file that {pin} pins, and {} isn't that file. The T1 tests fetch it",
                budget.key,
                copy.display()
            )));
        }
        sizes.insert(budget.key, size(&copy)?);
    }
    Ok(sizes)
}

/// The digest that the pin file `pin`, which holds `text`, names.
pub fn pinned_digest(pin: &str, text: &str) -> Result<String, Problem> {
    match toml::document(text)
        .map_err(|e| Problem(format!("{pin}: {e}")))?
        .get("sha256")
    {
        Some(Value::Str(digest)) => Ok(digest.clone()),
        _ => Err(Problem(format!("{pin} has no `sha256`"))),
    }
}

/// Whether `copy` is a file with this digest.
pub fn is_copy(copy: &Path, digest: &str) -> Result<bool, Problem> {
    Ok(copy.is_file() && sha256(copy)? == digest)
}

pub fn run() -> Result<Verdict, Problem> {
    compare(&workspace::root()?, None, &|_| Ok(()))
}

/// Measures HEAD against its base. A merge passes the PR body it read, which
/// says why any slowdown is worth it. Otherwise that comes from this branch's
/// open PR. `waiting` hears when the wait to hold the activity lock alone
/// starts, and when it ends, whether or not the bench then holds the lock,
/// because other work holds that lock for as long as it runs.
pub fn compare(
    root: &Path,
    pr_body: Option<&str>,
    waiting: &dyn Fn(bool) -> Result<(), Problem>,
) -> Result<Verdict, Problem> {
    compare_with(root, pr_body, lock::bench(root)?, waiting)
}

/// `compare`, with a `bench` that may have asked for the lock already.
pub fn compare_with(
    root: &Path,
    pr_body: Option<&str>,
    mut bench: lock::Bench,
    waiting: &dyn Fn(bool) -> Result<(), Problem>,
) -> Result<Verdict, Problem> {
    let budgets = read_budgets(root)?;
    let Some(commit) = base::find(root)? else {
        return Err(Problem(
            "there is no origin/main to compare with. Run `git fetch origin main`".to_string(),
        ));
    };
    ledger::clear_measured(root)?;
    let head = clean_head(root)?;

    let directory = root.join("target/bench");
    let hold = bench.builds()?;
    let candidate = build_candidate(root, &directory)?;
    let baseline = build_base(root, &directory, &commit)?;
    let harness =
        if (budgets.iter()).any(|budget| measure_of(&budget.key).is_some_and(Measure::runs)) {
            Some(build_harness(root)?)
        } else {
            None
        };
    drop(hold);
    let desktop = (budgets.iter())
        .any(|budget| matches!(measure_of(&budget.key), Some(Measure::DesktopIdle)));
    let mut copies = Copies::find_layers(root, desktop)?;
    // The base's `ap` fetches what the base pins.
    copies.count_pins_of(root, &commit);

    waiting(true)?;
    let measuring = bench.measuring();
    waiting(false)?;
    let measuring = measuring?;
    let rows = measure(
        &budgets,
        &baseline,
        &candidate,
        harness.as_deref(),
        &directory,
        &copies,
    )?;
    drop(measuring);
    let (layers, files) = copies.fetched();
    let mut fetched = FETCHED.lock().unwrap_or_else(PoisonError::into_inner);
    *fetched = (fetched.0 + layers, fetched.1 + files);
    drop(fetched);

    let judged = accepts::judge(root, pr_body, &rows)?;
    let mut values = BTreeMap::new();
    let mut base_values = BTreeMap::new();
    for (row, standing) in rows.iter().zip(&judged.standings) {
        let (key, candidate) = (&row.budget.key, row.candidate);
        if *standing == accepts::Standing::Fail {
            eprintln!(
                "bench: {} worsened past its band. Undo the slowdown, or add a `Budget reason: <text>` line to the PR body",
                row.budget.name
            );
        }
        match row.base {
            Some(base) => println!(
                "{} {key} base {base} candidate {candidate}",
                standing.word()
            ),
            None => println!("no-comparison {key} candidate {candidate}"),
        }
        values.insert(key.clone(), candidate);
        if let Some(base) = row.base {
            base_values.insert(key.clone(), base);
        }
    }
    if judged.verdict == Verdict::Pass {
        if let Some(head) = head
            && clean_head(root)?.as_ref() == Some(&head)
        {
            ledger::write_measured(
                root,
                &Measured {
                    commit: head,
                    base: commit,
                    reason: judged.reason.unwrap_or_default(),
                    budgets: values,
                    base_budgets: base_values,
                },
            )?;
        }
        println!("bench: pass");
    } else {
        println!("bench: fail");
    }
    Ok(judged.verdict)
}

/// HEAD, if the tree is what HEAD holds. Otherwise what was built says nothing
/// about any commit.
fn clean_head(root: &Path) -> Result<Option<String>, Problem> {
    if !ledger::changes(root)?.is_empty() {
        return Ok(None);
    }
    let head = base::git_text(root, &["rev-parse", "HEAD"])?;
    Ok(Some(head.trim().to_string()))
}

/// The candidate's fake harness, which both builds of `ap` run for the
/// budgets that run an agent.
fn build_harness(root: &Path) -> Result<PathBuf, Problem> {
    journey::build_fake_harness(root, &root.join("target"))
        .map_err(|Problem(e)| Problem(format!("the fake harness build: {e}")))?
        .ok_or_else(|| {
            Problem(
                "`run_ms`, `idle_mib`, and `desktop_idle_mib` run the fake harness, and the workspace has no `fake-harness` package"
                    .to_string(),
            )
        })
}

fn build_candidate(root: &Path, directory: &Path) -> Result<PathBuf, Problem> {
    let built = journey::build_ap(root, &root.join("target"))
        .map_err(|Problem(e)| Problem(format!("the candidate build: {e}")))?;
    keep(&built, &directory.join("candidate"))
}

/// Builds `ap` from a copy of the base commit's tree. Cargo reads
/// `.cargo/config.toml` from every parent directory, so the copy sits outside
/// the checkout, or the candidate's settings would apply to the base too. The
/// output has one directory per commit, because git dates an exported file by
/// its commit, and a base committed before an earlier build looks unchanged.
fn build_base(root: &Path, directory: &Path, commit: &str) -> Result<PathBuf, Problem> {
    let directory = directory.join("base").join(commit);
    let proven = kept_aps(root).and_then(|kept| Ok(kept.join(tree_of(root, commit)?)));
    if let Ok(proven) = proven
        && let Ok(built) = keep(&proven, &directory)
    {
        eprintln!("bench: a proof built the base's `ap` from its tree, so it isn't built again");
        return Ok(built);
    }
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    let tree = temp_outside(root)?.join(format!("xtask-base-{:016x}-{commit}", hasher.finish()));
    export(root, commit, &tree)?;
    let built = journey::build_ap(&tree, &directory.join("target"));
    let removed = fs::remove_dir_all(&tree);
    let built = built.map_err(|Problem(e)| Problem(format!("the base build: {e}")))?;
    removed.map_err(|e| Problem(format!("couldn't remove {}: {e}", tree.display())))?;
    keep(&built, &directory)
}

/// How many `ap`s that proofs built are kept, the newest. A bench needs the
/// one of `main`, which can be a few proofs old when the owner merges it.
const KEPT_APS: usize = 8;

/// Where the `ap`s that proofs built are kept, each named by the tree it was
/// built from.
fn kept_aps(root: &Path) -> Result<PathBuf, Problem> {
    let name = format!("xtask-ap-{}", merge::repository(root)?);
    Ok(temp_outside(root)?.join(name))
}

pub fn tree_of(root: &Path, commit: &str) -> Result<String, Problem> {
    let tree = base::git_text(root, &["rev-parse", &format!("{commit}^{{tree}}")])?;
    Ok(tree.trim().to_string())
}

/// Keeps the candidate that the bench in `tree` built of `gated`, on `base`,
/// as the `ap` of `recorded`, which adds only a ledger record. No package
/// holds `harness/`, so the record builds the same `ap`. A bench that didn't
/// pass, or that measured another commit, keeps none.
pub fn keep_candidate(tree: &Path, gated: &str, base: &str, recorded: &str) {
    let kept = || -> Result<(), Problem> {
        if ledger::measured_base(tree, gated, base)?.is_none() {
            return Ok(());
        }
        let kept = kept_aps(tree)?;
        let name = tree_of(tree, recorded)?;
        let problem = |e: io::Error| Problem(format!("couldn't keep the candidate: {e}"));
        fs::create_dir_all(&kept).map_err(problem)?;
        // A copy that is killed stays in the tree, which goes.
        let copy = tree.join("target/bench/kept-ap");
        fs::copy(tree.join("target/bench/candidate/ap"), &copy).map_err(problem)?;
        fs::rename(&copy, kept.join(name)).map_err(problem)?;
        let mut aps: Vec<_> = fs::read_dir(&kept)
            .map_err(problem)?
            .flatten()
            .map(|entry| {
                let modified = entry.metadata().and_then(|m| m.modified()).ok();
                (modified, entry.path())
            })
            .collect();
        aps.sort();
        for (_, old) in aps.iter().rev().skip(KEPT_APS) {
            let _ = fs::remove_file(old);
        }
        Ok(())
    };
    if let Err(Problem(message)) = kept() {
        eprintln!("bench: {message}, so the next bench builds its base");
    }
}

/// Where the merge, checks, and base trees are built: the system's temp
/// directory, or `/var/tmp` when only that one is on a disk. A tree's
/// `target/` takes gigabytes, which a tmpfs would hold in memory. The temp
/// directory must be outside the checkout.
pub fn temp_outside(root: &Path) -> Result<PathBuf, Problem> {
    let resolve = |path: &Path| {
        fs::canonicalize(path)
            .map_err(|e| Problem(format!("couldn't resolve {}: {e}", path.display())))
    };
    let temp = resolve(&env::temp_dir())?;
    let spare = fs::canonicalize("/var/tmp").ok();
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    choose_temp(&resolve(root)?, &temp, spare.as_deref(), &mounts).ok_or_else(|| {
        Problem(format!(
            "TMPDIR is {}, inside the checkout, so Cargo would apply the candidate's settings to the base build. Point it outside the checkout",
            temp.display()
        ))
    })
}

/// `temp` unless it is in memory and `spare` isn't, or `None` if `temp` is
/// inside `root`.
fn choose_temp(root: &Path, temp: &Path, spare: Option<&Path>, mounts: &str) -> Option<PathBuf> {
    if temp.starts_with(root) {
        return None;
    }
    let spare = spare.filter(|s| !s.starts_with(root) && !in_memory(s, mounts));
    match spare {
        Some(spare) if in_memory(temp, mounts) => Some(spare.to_path_buf()),
        _ => Some(temp.to_path_buf()),
    }
}

/// Whether the mount that holds `path`, as `/proc/self/mountinfo` lists it,
/// keeps its files in memory. A mount point the kernel had to escape, for a
/// space in it, matches nothing.
fn in_memory(path: &Path, mounts: &str) -> bool {
    let mut best: Option<(&Path, &str)> = None;
    for line in mounts.lines() {
        let Some((fields, after)) = line.split_once(" - ") else {
            continue;
        };
        let (Some(point), Some(kind)) = (fields.split(' ').nth(4), after.split(' ').next()) else {
            continue;
        };
        let point = Path::new(point);
        // A later mount on the same point hides the earlier one.
        if path.starts_with(point)
            && best
                .as_ref()
                .is_none_or(|(b, _)| point.as_os_str().len() >= b.as_os_str().len())
        {
            best = Some((point, kind));
        }
    }
    best.is_some_and(|(_, kind)| matches!(kind, "tmpfs" | "ramfs"))
}

fn keep(built: &Path, directory: &Path) -> Result<PathBuf, Problem> {
    let problem = |e: std::io::Error| Problem(format!("couldn't keep {}: {e}", built.display()));
    fs::create_dir_all(directory).map_err(problem)?;
    let kept = directory.join("ap");
    fs::copy(built, &kept).map_err(problem)?;
    Ok(kept)
}

/// Writes `commit`'s files into `tree`, which it empties first.
pub fn export(root: &Path, commit: &str, tree: &Path) -> Result<(), Problem> {
    let problem = |e: std::io::Error| Problem(format!("couldn't export {commit}: {e}"));
    if tree.exists() {
        fs::remove_dir_all(tree).map_err(problem)?;
    }
    fs::create_dir_all(tree).map_err(problem)?;
    let mut archive = Command::new("git")
        .args(["archive", "--format=tar", commit])
        .current_dir(root)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(problem)?;
    let stream = archive.stdout.take().expect("stdout is piped");
    let unpacked = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(tree)
        .stdin(stream)
        .status()
        .map_err(problem)?;
    let archived = archive.wait().map_err(problem)?;
    if !archived.success() || !unpacked.success() {
        return Err(Problem(format!(
            "couldn't export {commit}: {archived}, {unpacked}"
        )));
    }
    Ok(())
}

/// A budget's value for the base and the candidate, as the bench measured
/// it, or as two records read it from their spec scores.
pub struct Row<'a> {
    pub budget: &'a Budget,
    /// `None` when the base can't be measured this way at all.
    pub base: Option<f64>,
    pub candidate: f64,
}

fn measure<'a>(
    budgets: &'a [Budget],
    base: &Path,
    candidate: &Path,
    harness: Option<&Path>,
    directory: &Path,
    copies: &Copies,
) -> Result<Vec<Row<'a>>, Problem> {
    let mut rows = Vec::new();
    for budget in budgets {
        let (before, after) = match measure_of(&budget.key) {
            Some(Measure::Time) => {
                let (before, after) = interleaved(base, candidate, budget, run_once)?;
                (Some(before), after)
            }
            Some(Measure::Size) => (Some(size(base)?), size(candidate)?),
            Some(Measure::Boot) => boots(base, candidate, budget, &directory.join("home"), copies)?,
            Some(Measure::Build) => {
                noop_builds(base, candidate, budget, &directory.join("noop"), copies)?
            }
            Some(Measure::Run | Measure::Idle | Measure::DesktopIdle) => {
                let harness = harness.expect("the fake harness is built for the runs");
                runs(base, candidate, budget, harness, directory, copies)?
            }
            Some(Measure::Pinned(_) | Measure::Spec) | None => continue,
        };
        rows.push(Row {
            budget,
            base: before,
            candidate: after,
        });
    }
    Ok(rows)
}

/// The base's value and the candidate's median, in milliseconds. Each pair
/// swaps which build goes first, so that neither build always runs on a
/// machine the other just warmed. The base's value is the candidate's median
/// less the median difference within a pair. The two runs of a pair are
/// moments apart, so a machine that speeds up or slows down partway through
/// moves no difference but the one pair's it changed in. Compared median to
/// median, it could leave one more run of a build on each side of the change,
/// and put the two medians either side of it.
///
/// A budget with a band runs 15 more pairs at a time, up to `MOST_PAIRS`,
/// until `interval` lies within the band, past it, or is no wider than it.
/// Work outside the activity lock can load the machine so unevenly that no
/// number of pairs gets there, and then the machine is too busy to measure the
/// budget, which is a problem and not a fail.
fn interleaved(
    base: &Path,
    candidate: &Path,
    budget: &Budget,
    run: impl Fn(&Path) -> Result<f64, Problem>,
) -> Result<(f64, f64), Problem> {
    let mut before = Vec::with_capacity(MOST_PAIRS);
    let mut after = Vec::with_capacity(MOST_PAIRS);
    loop {
        for pair in before.len()..before.len() + PAIRS {
            if pair % 2 == 0 {
                before.push(run(base)?);
                after.push(run(candidate)?);
            } else {
                after.push(run(candidate)?);
                before.push(run(base)?);
            }
        }
        let differences: Vec<f64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
        let candidate_value = median(after.clone());
        let base_value = median(differences.iter().map(|d| candidate_value - d).collect());
        let Some(band) = budget.band else {
            return Ok((base_value, candidate_value));
        };
        let allowance = band.allowance(base_value);
        let (low, high) = interval(differences);
        if high <= allowance || low > allowance || high - low <= allowance {
            return Ok((base_value, candidate_value));
        }
        let (key, pairs) = (&budget.key, before.len());
        let between = format!(
            "over {pairs} pairs, the median difference lies between {low:.2} and {high:.2} 99 times in 100, either side of its band of {allowance:.2}, and wider than it"
        );
        if pairs >= MOST_PAIRS {
            return Err(Problem(format!(
                "the machine was too busy to measure `{key}`: {between}. Try again when work outside the activity lock has eased"
            )));
        }
        eprintln!("bench: {key} {between}, so {PAIRS} more pairs run");
    }
}

/// The range that holds the median difference of the two builds 99 times in
/// 100, as the order statistics either side of the middle that a count of
/// heads in as many fair coin flips puts it between.
fn interval(mut differences: Vec<f64>) -> (f64, f64) {
    differences.sort_by(f64::total_cmp);
    let n = differences.len() as f64;
    let low = ((n - 2.576 * n.sqrt()) / 2.0).floor().max(0.0) as usize;
    (differences[low], differences[differences.len() - 1 - low])
}

fn run_once(binary: &Path) -> Result<f64, Problem> {
    let start = Instant::now();
    let status = Command::new(binary)
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| Problem(format!("couldn't run {}: {e}", binary.display())))?;
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    if !status.success() {
        return Err(Problem(format!(
            "`{} --version` failed: {status}",
            binary.display()
        )));
    }
    Ok(elapsed)
}

/// The boot times of both builds, as `interleaved` compares them, or the
/// candidate's median alone when the base has no `ap boot`. One warm-up run
/// each comes first, and every run shares `home`, so no download is timed.
fn boots(
    base: &Path,
    candidate: &Path,
    budget: &Budget,
    home: &Path,
    copies: &Copies,
) -> Result<(Option<f64>, f64), Problem> {
    fs::create_dir_all(home)
        .map_err(|e| Problem(format!("couldn't create {}: {e}", home.display())))?;
    copies.put(home)?;
    let timed = |binary: &Path| boot_once(binary, home)?.ok_or_else(|| no_boot(binary));
    let base_boots = boot_once(base, home)?.is_some();
    if !base_boots && has_boot(base, home)? {
        return Err(Problem(format!(
            "`{} boot` rejects `--timeout {BOOT_TIMEOUT_SECONDS}`",
            base.display()
        )));
    }
    timed(candidate)?;
    if base_boots {
        let (before, after) = interleaved(base, candidate, budget, timed)?;
        return Ok((Some(before), after));
    }
    let after = (0..PAIRS)
        .map(|_| timed(candidate))
        .collect::<Result<_, _>>()?;
    Ok((None, median(after)))
}

/// Whether `ap boot` with no arguments is a command. Every build that has
/// `ap boot` also has `--timeout`, so a build that rejects it changed the flag,
/// and its comparison isn't lost without a word. The bare boot stops at its
/// own default timeout.
fn has_boot(binary: &Path, home: &Path) -> Result<bool, Problem> {
    let status = Command::new(binary)
        .arg("boot")
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| Problem(format!("couldn't run `{} boot`: {e}", binary.display())))?;
    Ok(status.code() != Some(USAGE_STATUS))
}

fn no_boot(binary: &Path) -> Problem {
    Problem(format!("`{} boot` isn't a command", binary.display()))
}

/// The times of rebuilding the fixed directory with nothing changed, for both
/// builds as `interleaved` compares them, or the candidate's median alone when
/// the base has no `ap build`.
/// Each build has a `HOME` of its own, so neither reads the other's store,
/// and its download cache holds the harness the lockfile pins. Each builds
/// its own copy of the directory, so neither reads a lockfile the other
/// wrote. Each builds its copy once to warm up, so every timed run is a
/// rebuild.
fn noop_builds(
    base: &Path,
    candidate: &Path,
    budget: &Budget,
    directory: &Path,
    copies: &Copies,
) -> Result<(Option<f64>, f64), Problem> {
    let problem =
        |e: std::io::Error| Problem(format!("couldn't write {}: {e}", directory.display()));
    if directory.exists() {
        fs::remove_dir_all(directory).map_err(problem)?;
    }
    let homes = SIDES.map(|name| directory.join("home").join(name));
    let grants = SIDES.map(|name| directory.join("grants").join(name));
    let agents = SIDES.map(|name| directory.join("agent").join(name));
    for (home, agent) in homes.iter().zip(&agents) {
        let cache = home.join(".cache/ap");
        fs::create_dir_all(&cache).map_err(problem)?;
        fs::write(cache.join(NOOP_HARNESS_SHA256), NOOP_HARNESS).map_err(problem)?;
        copies.put(home)?;
        for (path, content) in NOOP_FILES {
            let path = agent.join(path);
            fs::create_dir_all(path.parent().expect("a file has a parent")).map_err(problem)?;
            fs::write(&path, content).map_err(problem)?;
        }
    }
    let asks = |binary: &Path| {
        let i = side(binary, base);
        ask(binary, &agents[i], &homes[i], &grants[i])
    };
    let builds = |binary: &Path| {
        let i = side(binary, base);
        build_once(binary, &grants[i], &agents[i], &homes[i])
    };
    let timed = |binary: &Path| builds(binary)?.ok_or_else(|| no_build(binary));
    let base_builds = asks(base)? && builds(base)?.is_some();
    if !asks(candidate)? {
        return Err(no_build(candidate));
    }
    timed(candidate)?;
    if base_builds {
        let (before, after) = interleaved(base, candidate, budget, timed)?;
        return Ok((Some(before), after));
    }
    let after = (0..PAIRS)
        .map(|_| timed(candidate))
        .collect::<Result<_, _>>()?;
    Ok((None, median(after)))
}

/// The names of the two builds that the bench compares, in the order that
/// `side` indexes.
const SIDES: [&str; 2] = ["base", "candidate"];

/// Which of `SIDES` `binary` is.
fn side(binary: &Path, base: &Path) -> usize {
    usize::from(binary != base)
}

fn no_build(binary: &Path) -> Problem {
    Problem(format!(
        "`{} build --approve=<file> <dir>` isn't a command",
        binary.display()
    ))
}

/// Writes to `grants` what `binary` asks for to build the directory `agent`
/// for the first time, so each build of `ap` approves its own grants. It
/// builds with no terminal, so the build lists them and stops. It returns
/// false if this build exits with its usage status, because it has no `ap
/// build`.
fn ask(binary: &Path, agent: &Path, home: &Path, grants: &Path) -> Result<bool, Problem> {
    let shown = binary.display();
    let output = Command::new(binary)
        .arg("build")
        .arg(agent)
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| Problem(format!("couldn't run `{shown} build`: {e}")))?;
    if output.status.code() == Some(USAGE_STATUS) {
        return Ok(false);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A build from before grants builds without asking, and needs none.
    let listed = match output.status.success() {
        true => String::new(),
        false => asked(&stderr).ok_or_else(|| {
            Problem(format!(
                "`{shown} build` didn't list the grants it asks for: {}: {}",
                output.status,
                stderr.trim()
            ))
        })?,
    };
    let problem = |e: std::io::Error| Problem(format!("couldn't write {}: {e}", grants.display()));
    fs::create_dir_all(grants.parent().expect("a file has a parent")).map_err(problem)?;
    fs::write(grants, listed).map_err(problem)?;
    Ok(true)
}

/// The grants that `stderr`, from a first build with no terminal, lists, in
/// the form that `--approve=<file>` reads, or `None` if it lists none.
fn asked(stderr: &str) -> Option<String> {
    let (_, after) = stderr.split_once(ASKS_FOR)?;
    let listed: String = after
        .lines()
        .map_while(|line| line.strip_prefix("  "))
        .flat_map(|grant| [grant, "\n"])
        .collect();
    (!listed.is_empty()).then_some(listed)
}

/// Milliseconds that `ap build` takes on the directory `agent`, with the
/// grants in `grants` approved, or `None` if this build exits with its usage status, because it
/// has no such command, or has no `--approve`. `--approve` came after `ap
/// build`, so a base without it is an old build, as one without `ap build` is,
/// and it can't do the work the candidate is timed on.
fn build_once(
    binary: &Path,
    grants: &Path,
    agent: &Path,
    home: &Path,
) -> Result<Option<f64>, Problem> {
    let shown = binary.display();
    let mut approve = std::ffi::OsString::from("--approve=");
    approve.push(grants);
    let start = Instant::now();
    let output = Command::new(binary)
        .arg("build")
        .arg(approve)
        .arg(agent)
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| Problem(format!("couldn't run `{shown} build`: {e}")))?;
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    if output.status.code() == Some(USAGE_STATUS) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(Problem(format!(
            "`{shown} build` failed: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(Some(elapsed))
}

/// What `once` measures of running the agents `agentfiles` headless, for
/// both builds as `interleaved` compares them, or the candidate's median alone
/// when the base has no `ap run`. Each build of `ap` builds agents of its own,
/// named for it, so each runs what it built. All of them share one `HOME`, so
/// they share one store, and the download cache holds the fake harness that
/// the lockfiles pin. Each builds its agents and measures them once first, so
/// no build or download is measured.
fn runs(
    base: &Path,
    candidate: &Path,
    budget: &Budget,
    harness: &Path,
    directory: &Path,
    copies: &Copies,
) -> Result<(Option<f64>, f64), Problem> {
    type Once = fn(&Path, &str, &Path) -> Result<Option<f64>, Problem>;
    let (directory, agentfiles, once): (_, &[&str], Once) = match measure_of(&budget.key) {
        Some(Measure::Idle) => (directory.join("idle"), &[IDLE_AGENTFILE], idle_once),
        Some(Measure::Run) => (directory.join("run"), &[RUN_AGENTFILE], run_once_headless),
        Some(Measure::DesktopIdle) => (
            directory.join("desktop-idle"),
            &DESKTOP_IDLE_AGENTFILES,
            desktop_idle_once,
        ),
        _ => unreachable!("`runs` measures runs, not `{}`", budget.key),
    };
    let directory = directory.as_path();
    let problem =
        |e: std::io::Error| Problem(format!("couldn't write {}: {e}", directory.display()));
    if directory.exists() {
        fs::remove_dir_all(directory).map_err(problem)?;
    }
    let digest = sha256(harness)?;
    let home = directory.join("home");
    let cache = home.join(".cache/ap");
    fs::create_dir_all(&cache).map_err(problem)?;
    fs::copy(harness, cache.join(&digest)).map_err(problem)?;
    copies.put(&home)?;
    // The agents of each side: the first is named for the side, and each
    // after it adds `-desktop`, which `desktop_idle_once` runs.
    let agents = SIDES.map(|name| {
        let names = [name.to_string(), format!("{name}-desktop")];
        names
            .into_iter()
            .zip(agentfiles)
            .map(|(name, agentfile)| (directory.join(name), *agentfile))
            .collect::<Vec<_>>()
    });
    for (agent, agentfile) in agents.iter().flatten() {
        fs::create_dir_all(agent).map_err(problem)?;
        fs::write(agent.join("Agentfile"), agentfile).map_err(problem)?;
        let lock = format!("HARNESS claude 0.0.0 {digest}\n");
        fs::write(agent.join("Agentfile.lock"), lock).map_err(problem)?;
    }
    let name_of = |binary: &Path| SIDES[side(binary, base)];
    let timed = |binary: &Path| once(binary, name_of(binary), &home)?.ok_or_else(|| no_run(binary));
    let warm = |binary: &Path| {
        for (agent, _) in &agents[side(binary, base)] {
            let name = agent.file_name().expect("an agent's directory has a name");
            let grants = directory.join("grants").join(name);
            if !ask(binary, agent, &home, &grants)? {
                return Err(no_build(binary));
            }
            build_once(binary, &grants, agent, &home)?.ok_or_else(|| no_build(binary))?;
        }
        timed(binary)
    };
    let base_runs = has_run(base, name_of(base), &home)?;
    if base_runs {
        warm(base)?;
    }
    warm(candidate)?;
    if base_runs {
        let (before, after) = interleaved(base, candidate, budget, timed)?;
        return Ok((Some(before), after));
    }
    let after = (0..PAIRS)
        .map(|_| timed(candidate))
        .collect::<Result<_, _>>()?;
    Ok((None, median(after)))
}

/// `ap run <name> -p <prompt>`, under `timeout`.
fn run_command(binary: &Path, name: &str, home: &Path) -> Command {
    let mut command = Command::new("timeout");
    command
        .args(RUN_TIMEOUT)
        .arg(binary)
        .args(["run", name, "-p", RUN_PROMPT])
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null());
    command
}

/// Whether `ap run` is a command, asked before the agent `name` is built. A
/// build that has it fails that run, but not with its usage status, and a
/// build from before `ap run` isn't asked to build an Agentfile it may not
/// read.
fn has_run(binary: &Path, name: &str, home: &Path) -> Result<bool, Problem> {
    let status = run_command(binary, name, home)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| Problem(format!("couldn't run `{} run`: {e}", binary.display())))?;
    Ok(status.code() != Some(USAGE_STATUS))
}

fn no_run(binary: &Path) -> Problem {
    Problem(format!(
        "`{} run <agent> -p <prompt>` isn't a command",
        binary.display()
    ))
}

/// Milliseconds from spawning `ap run` until the first byte of its output,
/// or `None` if this build exits with its usage status. The rest of the
/// output is read to its end, and the run waited for, so the VM has stopped
/// before the next run starts.
fn run_once_headless(binary: &Path, name: &str, home: &Path) -> Result<Option<f64>, Problem> {
    let shown = binary.display();
    let problem = |e: std::io::Error| Problem(format!("couldn't run `{shown} run`: {e}"));
    let start = Instant::now();
    let mut child = run_command(binary, name, home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(problem)?;
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let draining = thread::spawn(move || {
        let mut errors = Vec::new();
        stderr.read_to_end(&mut errors).map(|_| errors)
    });
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut first = [0; 1];
    let read = stdout.read(&mut first);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let rest = io::copy(&mut stdout, &mut io::sink());
    let status = child.wait().map_err(problem)?;
    let printed = read.map_err(problem)?;
    rest.map_err(problem)?;
    let errors = draining.join().expect("draining stderr can't panic");
    let errors = errors.map_err(problem)?;
    if status.code() == Some(USAGE_STATUS) {
        return Ok(None);
    }
    if !status.success() {
        return Err(Problem(format!(
            "`{shown} run` failed: {status}: {}",
            String::from_utf8_lossy(&errors).trim()
        )));
    }
    if printed == 0 {
        return Err(Problem(format!("`{shown} run` printed nothing")));
    }
    Ok(Some(elapsed))
}

/// MiB of host memory that a run holds once its harness has reported and
/// waits: the proportional set size of `ap run` and of every process under
/// it, the run process that holds the VM among them. `None` if this build
/// exits with its usage status. The run is then ended, and this waits until
/// every process it measured has stopped.
fn idle_once(binary: &Path, name: &str, home: &Path) -> Result<Option<f64>, Problem> {
    let shown = binary.display();
    let problem = |e: std::io::Error| Problem(format!("couldn't run `{shown} run`: {e}"));
    let mut child = run_command(binary, name, home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(problem)?;
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let draining = thread::spawn(move || {
        let mut errors = Vec::new();
        stderr.read_to_end(&mut errors).map(|_| errors)
    });
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut report = String::new();
    let read = stdout.read_line(&mut report);
    let reported = matches!(read, Ok(count) if count > 0);
    let measured = if reported {
        let processes = limit::descendants(child.id());
        let held = held_mib(&processes);
        // `timeout` passes the signal on to `ap run`, and the run's other
        // processes end with it.
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        Some((processes, held))
    } else {
        None
    };
    let rest = io::copy(&mut stdout, &mut io::sink());
    let status = child.wait().map_err(problem)?;
    let errors = draining.join().expect("draining stderr can't panic");
    if let Some((processes, held)) = measured {
        stopped(&processes, binary)?;
        return held.map(Some);
    }
    read.map_err(problem)?;
    rest.map_err(problem)?;
    let errors = errors.map_err(problem)?;
    if status.code() == Some(USAGE_STATUS) {
        return Ok(None);
    }
    if !status.success() {
        return Err(Problem(format!(
            "`{shown} run` failed: {status}: {}",
            String::from_utf8_lossy(&errors).trim()
        )));
    }
    Err(Problem(format!("`{shown} run` printed nothing")))
}

/// MiB that the `OS desktop` agent `<name>-desktop` holds idle past the `OS
/// minimal` agent `name`, or `None` if this build exits with its usage
/// status. Each is the lesser of two runs, as `idle_once` measures them,
/// because the guest of a run now and then touches 2 to 3 MiB more, whatever
/// its OS image, which is as much as the budget's target.
fn desktop_idle_once(binary: &Path, name: &str, home: &Path) -> Result<Option<f64>, Problem> {
    let lesser = |name: &str| -> Result<Option<f64>, Problem> {
        let Some(first) = idle_once(binary, name, home)? else {
            return Ok(None);
        };
        Ok(idle_once(binary, name, home)?.map(|second| first.min(second)))
    };
    let Some(desktop) = lesser(&format!("{name}-desktop"))? else {
        return Ok(None);
    };
    Ok(lesser(name)?.map(|minimal| desktop - minimal))
}

/// The sum of the proportional set sizes of `processes`, in MiB.
fn held_mib(processes: &[u32]) -> Result<f64, Problem> {
    if processes.is_empty() {
        return Err(Problem(
            "the idle run had ended before it was measured".to_string(),
        ));
    }
    let mut kib = 0;
    for pid in processes {
        let path = format!("/proc/{pid}/smaps_rollup");
        let ended = |_| Problem(format!("the idle run had ended before {path} was read"));
        let rollup = fs::read_to_string(&path).map_err(ended)?;
        let pss = rollup
            .lines()
            .find_map(|line| line.strip_prefix("Pss:"))
            .and_then(|rest| rest.trim().strip_suffix(" kB"))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .ok_or_else(|| Problem(format!("{path} has no `Pss:` line")))?;
        kib += pss;
    }
    Ok(kib as f64 / 1024.0)
}

/// Waits until none of `processes` runs, so that no VM outlives its
/// measurement. `timeout` kills a run that doesn't end within its own grace,
/// so this waits a little longer than that.
fn stopped(processes: &[u32], binary: &Path) -> Result<(), Problem> {
    let deadline = Instant::now() + std::time::Duration::from_secs(15);
    while processes.iter().any(|pid| running(*pid)) {
        if Instant::now() > deadline {
            return Err(Problem(format!(
                "a run of `{}` outlived its measurement",
                binary.display()
            )));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "a run's processes aren't this one's children, so nothing tells when they end, and this looks again"
        )]
        thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

/// Whether the process `pid` exists and isn't a zombie waiting to be reaped.
fn running(pid: u32) -> bool {
    limit::state(pid).is_some_and(|state| state != 'Z')
}

/// The SHA-256 digest of the file at `path`, in hex. macOS has `shasum`, and
/// may lack `sha256sum`.
pub fn sha256(path: &Path) -> Result<String, Problem> {
    let shown = path.display();
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .or_else(|_| {
            Command::new("shasum")
                .args(["-a", "256"])
                .arg(path)
                .output()
        })
        .map_err(|e| Problem(format!("couldn't hash {shown}: {e}")))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let digest = text.split(' ').next().unwrap_or_default();
    if !output.status.success() || digest.len() != 64 {
        return Err(Problem(format!("couldn't hash {shown}: {}", output.status)));
    }
    Ok(digest.to_string())
}

/// Milliseconds from spawning `ap boot` until its ready line appears, or
/// `None` if this build exits with its usage status, because it has no such
/// command. `ap` itself stops the VM at the timeout.
fn boot_once(binary: &Path, home: &Path) -> Result<Option<f64>, Problem> {
    let shown = binary.display();
    let problem = |e: std::io::Error| Problem(format!("couldn't run `{shown} boot`: {e}"));
    let start = Instant::now();
    let mut child = Command::new(binary)
        .args(["boot", "--timeout", BOOT_TIMEOUT_SECONDS])
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(problem)?;
    // Drained apart from stdout, so that a failing boot with a lot to say can't
    // block on a full pipe while this waits for its ready line.
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let draining = thread::spawn(move || {
        let mut errors = Vec::new();
        stderr.read_to_end(&mut errors).map(|_| errors)
    });
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let mut ready = String::new();
    let read = stdout.read_line(&mut ready);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    child.stdout = Some(stdout.into_inner());
    let output = child.wait_with_output().map_err(problem)?;
    read.map_err(problem)?;
    let errors = draining.join().expect("draining stderr can't panic");
    let errors = errors.map_err(problem)?;
    let errors = String::from_utf8_lossy(&errors);
    if output.status.code() == Some(USAGE_STATUS) {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(Problem(format!(
            "`{shown} boot` failed: {}: {}",
            output.status,
            errors.trim()
        )));
    }
    if ready.trim().is_empty() {
        return Err(Problem(format!("`{shown} boot` printed no ready line")));
    }
    Ok(Some(elapsed))
}

fn size(binary: &Path) -> Result<f64, Problem> {
    let metadata = fs::metadata(binary)
        .map_err(|e| Problem(format!("couldn't read {}: {e}", binary.display())))?;
    Ok(metadata.len() as f64)
}

/// The middle value, to the hundredth.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    (values[values.len() / 2] * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::{
        Copies, NOOP_FILES, NOOP_HARNESS, NOOP_HARNESS_SHA256, PAIRS, asked, choose_temp,
        interleaved, interval, median, parse_budgets,
    };
    use crate::Problem;
    use crate::accepts::{Band, Budget};
    use std::cell::Cell;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    /// The spec counts come from the score, so any of them can have a
    /// target, a band, both, or neither, unlike a pinned size.
    #[test]
    fn a_spec_count_can_have_a_target_a_band_both_or_neither() {
        let text = "[[budget]]\nkey = \"spec_promises\"\nname = \"p\"\n\n[[budget]]\nkey = \"spec_general\"\nname = \"g\"\ntarget = 2000.0\n\n[[budget]]\nkey = \"spec_unproven\"\nname = \"u\"\ntarget = 500.0\nband_abs = 20.0\n";
        let budgets = parse_budgets(text).unwrap_or_else(|Problem(e)| panic!("{e}"));
        assert_eq!(budgets.len(), 3);
        let banded = "[[budget]]\nkey = \"spec_general\"\nname = \"g\"\nband_pct = 5.0\n";
        assert!(parse_budgets(banded).is_ok());
        let unknown = "[[budget]]\nkey = \"spec_other\"\nname = \"o\"\n";
        assert!(parse_budgets(unknown).is_err());
    }

    #[test]
    fn a_store_fetched_only_the_pinned_files_it_gained_after_its_copies() {
        // The digest of `OS`, and one for a kernel the tree holds no copy of.
        const OS: &str = "an OS layer\n";
        const OS_SHA256: &str = "572930e188290325e9b80a82a61d0e0b57c5ef392bed9d14f5fc5665eeec0e5c";
        const KERNEL_SHA256: &str = "0ea0";
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/unit/copies-fetched");
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        let write = |path: PathBuf, content: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        for (guest, digest) in [("os", OS_SHA256), ("kernel", KERNEL_SHA256)] {
            let pin = format!("url = \"https://example.com\"\nsha256 = \"{digest}\"\n");
            write(root.join(format!("guest/{guest}/pin.toml")), &pin);
        }
        for kind in ["plain-layers", "zstd-layers"] {
            let copy = format!("target/guest/os-{OS_SHA256}/{kind}/{OS_SHA256}");
            write(root.join(copy), OS);
        }
        // A base that pins another kernel.
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        let base_pin = "url = \"https://example.com\"\nsha256 = \"0b0b\"\n";
        write(root.join("guest/kernel/pin.toml"), base_pin);
        git(&["init", "-q"]);
        git(&["add", "guest"]);
        git(&["commit", "-q", "-m", "base"]);
        let pin = format!("url = \"https://example.com\"\nsha256 = \"{KERNEL_SHA256}\"\n");
        write(root.join("guest/kernel/pin.toml"), &pin);

        let mut copies = Copies::find(&root).unwrap();
        copies.count_pins_of(&root, "HEAD");
        let (put, watched) = (root.join("put"), root.join("watched"));
        copies.put(&put).unwrap();
        copies.watch(&watched);
        assert_eq!(copies.fetched(), (0, 0));
        let store = |home: &Path, file: &str| home.join(".local/share/ap").join(file);
        write(
            store(&put, &format!("layers/{KERNEL_SHA256}")),
            "a kernel\n",
        );
        write(store(&watched, &format!("zstd-layers/{OS_SHA256}")), OS);
        assert_eq!(copies.fetched(), (1, 1));
        write(store(&put, "layers/0b0b"), "the base's kernel\n");
        assert_eq!(copies.fetched(), (1, 2));
    }

    #[test]
    fn a_store_starts_with_the_copy_of_each_pinned_os_layer_above_the_first() {
        // A layer above `OS minimal` that the tree holds a copy of, and one it
        // holds none of.
        const DESKTOP: &str = "a desktop layer\n";
        const DESKTOP_SHA256: &str =
            "9d4bf7a1b9a948c89fb28a970842173fde2d9cef0df8cdb15c0a3399fd023b8e";
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/unit/copies-layers");
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        let write = |path: PathBuf, content: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        let pin = format!(
            "sha256 = \"0a0a\"\n\n[desktop]\nsha256 = \"{DESKTOP_SHA256}\"\n\n[compositor]\nsha256 = \"0c0c\"\n"
        );
        write(root.join("guest/os/pin.toml"), &pin);
        for kind in ["plain-layers", "zstd-layers"] {
            let copy = format!("target/guest/os-{DESKTOP_SHA256}/{kind}/{DESKTOP_SHA256}");
            write(root.join(copy), DESKTOP);
        }

        let copies = Copies::find_layers(&root, true).unwrap();
        let home = root.join("home");
        copies.put(&home).unwrap();
        let store = |file: &str| home.join(".local/share/ap").join(file);
        for kind in ["plain-layers", "zstd-layers"] {
            let file = store(&format!("{kind}/{DESKTOP_SHA256}"));
            assert_eq!(fs::read_to_string(file).unwrap(), DESKTOP);
        }
        assert_eq!(copies.fetched(), (0, 0));
        write(store("plain-layers/0c0c"), "a compositor layer\n");
        assert_eq!(copies.fetched(), (1, 0));

        // `find` leaves the layers above out of the store, and counts one
        // that a store gains.
        let copies = Copies::find(&root).unwrap();
        let home = root.join("only-minimal");
        copies.put(&home).unwrap();
        let file = home.join(format!(".local/share/ap/plain-layers/{DESKTOP_SHA256}"));
        assert!(!file.exists());
        write(file, DESKTOP);
        assert_eq!(copies.fetched(), (1, 0));
    }

    #[test]
    fn watched_empty_and_seeded_stores_count_only_unseeded_layers_fetched() {
        const MINIMAL: &str = "minimal layer\n";
        const MINIMAL_SHA256: &str =
            "1ca87cd55f9d2c8b16a1cadaffd49b5930778acb07be26328866630018912877";
        const STANDARD: &str = "standard layer\n";
        const STANDARD_SHA256: &str =
            "ac589738b22af5b063b25d4995586eda08447bb04d66eaaf0be9e5345ced03ba";
        const DESKTOP_SHA256: &str =
            "9d4bf7a1b9a948c89fb28a970842173fde2d9cef0df8cdb15c0a3399fd023b8e";
        const COMPOSITOR_SHA256: &str = "0c0c";
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/unit/copies-upper-watch");
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        let write = |path: PathBuf, content: &str| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        let pin = format!(
            "sha256 = \"{MINIMAL_SHA256}\"\n\n\
             [standard]\nsha256 = \"{STANDARD_SHA256}\"\n\n\
             [desktop]\nsha256 = \"{DESKTOP_SHA256}\"\n\n\
             [compositor]\nsha256 = \"{COMPOSITOR_SHA256}\"\n"
        );
        write(root.join("guest/os/pin.toml"), &pin);
        for (digest, body) in [(MINIMAL_SHA256, MINIMAL), (STANDARD_SHA256, STANDARD)] {
            for kind in ["plain-layers", "zstd-layers"] {
                let copy = format!("target/guest/os-{digest}/{kind}/{digest}");
                write(root.join(copy), body);
            }
        }
        // Corrupt desktop copy (digest mismatch) and partial compositor copy
        // (missing zstd-layers) are both omitted from seeding.
        for kind in ["plain-layers", "zstd-layers"] {
            let copy = format!("target/guest/os-{DESKTOP_SHA256}/{kind}/{DESKTOP_SHA256}");
            write(root.join(copy), "corrupt\n");
        }
        write(
            root.join(format!(
                "target/guest/os-{COMPOSITOR_SHA256}/plain-layers/{COMPOSITOR_SHA256}"
            )),
            "partial\n",
        );

        let copies = Copies::find_layers(&root, true).unwrap();
        let (step5, step16) = (root.join("step-5"), root.join("step-16"));
        // Step 5 starts with an empty store and watches for what it downloads.
        copies.watch(&step5);
        copies.put(&step16).unwrap();
        let store = |home: &Path, file: &str| home.join(".local/share/ap").join(file);
        assert!(!store(&step5, &format!("plain-layers/{MINIMAL_SHA256}")).exists());
        assert!(store(&step16, &format!("plain-layers/{MINIMAL_SHA256}")).is_file());
        assert!(store(&step16, &format!("plain-layers/{STANDARD_SHA256}")).is_file());
        assert!(!store(&step16, &format!("plain-layers/{DESKTOP_SHA256}")).exists());
        assert!(!store(&step16, &format!("plain-layers/{COMPOSITOR_SHA256}")).exists());
        assert_eq!(copies.fetched(), (0, 0));

        // Step 5 downloads minimal; step 16 downloads the two unseeded upper
        // layers. Seeded minimal and standard in step 16 are not counted.
        write(
            store(&step5, &format!("zstd-layers/{MINIMAL_SHA256}")),
            MINIMAL,
        );
        assert_eq!(copies.fetched(), (1, 0));
        write(
            store(&step16, &format!("plain-layers/{DESKTOP_SHA256}")),
            "a desktop layer\n",
        );
        write(
            store(&step16, &format!("zstd-layers/{COMPOSITOR_SHA256}")),
            "compositor\n",
        );
        assert_eq!(copies.fetched(), (3, 0));
    }

    #[test]
    fn the_noop_lockfile_pins_the_harness_by_its_digest() {
        // macOS has `shasum`, and may lack `sha256sum`, as the journey's
        // step 5 allows.
        let mut hasher = Command::new("sha256sum")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .or_else(|_| {
                Command::new("shasum")
                    .args(["-a", "256"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
            })
            .expect("sha256sum or shasum runs");
        hasher
            .stdin
            .take()
            .unwrap()
            .write_all(NOOP_HARNESS.as_bytes())
            .unwrap();
        let output = hasher.wait_with_output().unwrap();
        let digest = String::from_utf8(output.stdout).unwrap();
        assert_eq!(digest.split(' ').next(), Some(NOOP_HARNESS_SHA256));
        let lock = NOOP_FILES
            .iter()
            .find(|(path, _)| *path == "Agentfile.lock")
            .map(|(_, content)| *content);
        assert_eq!(
            lock,
            Some(format!("HARNESS claude 0.0.0 {NOOP_HARNESS_SHA256}\n").as_str())
        );
    }

    #[test]
    fn the_grants_a_build_asks_for_are_what_it_lists() {
        let stderr = "ap: Agentfile asks for these grants:\n  NETWORK -\n  AGENT claude\n  POLICY +\n\
                      ap: approve them on a terminal, or with `--approve=<file>`\n";
        assert_eq!(
            asked(stderr).as_deref(),
            Some("NETWORK -\nAGENT claude\nPOLICY +\n")
        );
        assert_eq!(asked("ap: Agentfile: no such file\n"), None);
        assert_eq!(asked("ap: Agentfile asks for these grants:\n"), None);
    }

    #[test]
    fn the_median_is_the_middle_value() {
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![1.234, 9.0, 0.5]), 1.23);
    }

    #[test]
    fn a_machine_that_speeds_up_partway_moves_no_comparison() {
        // The machine runs either build in 135 ms, until it speeds up to
        // 100 ms between the two runs of a pair. That leaves the base one
        // more fast run than the candidate, 8 of 15, so each build's own
        // median falls on a different side of the change.
        let (base, candidate) = (Path::new("base"), Path::new("candidate"));
        let runs = Cell::new(0);
        let run = |_: &Path| {
            runs.set(runs.get() + 1);
            Ok(if runs.get() <= PAIRS { 135.0 } else { 100.0 })
        };
        let (before, after) = interleaved(base, candidate, &boot_ms(), run).unwrap();
        assert_eq!(after - before, 0.0, "base {before}, candidate {after}");
    }

    /// The budget that `boot_ms` has in `harness/budgets.toml`.
    fn boot_ms() -> Budget {
        Budget {
            key: "boot_ms".to_string(),
            name: "Boot to guest init".to_string(),
            target: None,
            band: Some(Band {
                pct: 10.0,
                abs: 5.0,
            }),
        }
    }

    /// Runs of one build, as either side, timed by a clock that runs as they
    /// do. Work outside the activity lock loads the machine for 3 seconds,
    /// then leaves it alone for 3, over and over. A run takes 170 to 230 ms
    /// between the loads, and 170 to 600 ms under them, as boots did on
    /// 2026-12-02.
    /// `seed` picks the times, the same ones each time.
    fn switching_load(seed: u64) -> impl Fn(&Path) -> Result<f64, Problem> {
        let (clock, state) = (Cell::new(0.0), Cell::new(seed));
        move |_| {
            let mut x = state.get();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            state.set(x);
            let unit = (x >> 11) as f64 / (1u64 << 53) as f64;
            let loaded = ((clock.get() / 3000.0) as u64).is_multiple_of(2);
            let ms = 170.0 + unit * if loaded { 430.0 } else { 60.0 };
            clock.set(clock.get() + ms + 50.0);
            Ok(ms)
        }
    }

    #[test]
    fn one_build_under_switching_load_agrees_with_itself_or_is_too_busy() {
        let (base, candidate) = (Path::new("base"), Path::new("candidate"));
        let budget = boot_ms();
        let band = budget.band.unwrap();
        let mut agreed = 0;
        for seed in 1..=40 {
            match interleaved(base, candidate, &budget, switching_load(seed)) {
                Ok((before, after)) => {
                    let allowed = band.abs.max(before * band.pct / 100.0);
                    assert!(
                        after - before <= allowed,
                        "seed {seed}: base {before}, candidate {after}"
                    );
                    agreed += 1;
                }
                Err(Problem(message)) => {
                    assert!(message.contains("too busy"), "seed {seed}: {message}")
                }
            }
        }
        assert!(agreed > 0, "every seed was too busy");
    }

    #[test]
    fn a_slowdown_under_switching_load_is_measured_and_not_too_busy() {
        let (base, candidate) = (Path::new("base"), Path::new("candidate"));
        for seed in 1..=40 {
            let load = switching_load(seed);
            // The candidate takes 100 ms longer, five times the band.
            let run =
                |binary: &Path| load(binary).map(|ms| ms + 100.0 * f64::from(binary == candidate));
            let (before, after) = interleaved(base, candidate, &boot_ms(), run)
                .unwrap_or_else(|Problem(message)| panic!("seed {seed}: {message}"));
            assert!(
                after - before > 50.0,
                "seed {seed}: base {before}, candidate {after}"
            );
        }
    }

    #[test]
    fn the_interval_leaves_out_the_values_a_99_percent_range_does() {
        for (n, low) in [(15, 2), (30, 7), (45, 13)] {
            let values: Vec<f64> = (0..n).map(f64::from).collect();
            assert_eq!(
                interval(values),
                (f64::from(low), f64::from(n - 1 - low)),
                "{n} values"
            );
        }
    }

    #[test]
    fn a_quiet_machine_compares_in_one_set_of_pairs() {
        let (base, candidate) = (Path::new("base"), Path::new("candidate"));
        let runs = Cell::new(0);
        let quiet = switching_load(7);
        let run = |binary: &Path| {
            runs.set(runs.get() + 1);
            // The machine as it is alone, 170 to 180 ms a run.
            quiet(binary).map(|ms| 170.0 + (ms - 170.0) % 10.0)
        };
        interleaved(base, candidate, &boot_ms(), run).unwrap();
        assert_eq!(runs.get(), 2 * PAIRS);
    }

    const DISK_TMP: &str = "\
22 1 0:21 / / rw - btrfs /dev/nvme0n1p2 rw
23 22 0:22 / /tmp rw - btrfs /dev/nvme0n1p2 rw
";

    const TMPFS_TMP: &str = "\
22 1 0:21 / / rw - ext4 /dev/sda1 rw
23 22 0:22 / /tmp rw,nosuid - tmpfs tmpfs rw
24 22 0:23 / /home rw - ext4 /dev/sda2 rw
";

    #[test]
    fn trees_go_in_the_temp_directory_on_a_disk() {
        let root = Path::new("/home/u/repo");
        let tmp = Path::new("/tmp");
        assert_eq!(
            choose_temp(root, tmp, Some(Path::new("/var/tmp")), DISK_TMP),
            Some(tmp.into())
        );
    }

    #[test]
    fn trees_leave_a_temp_directory_in_memory_for_var_tmp() {
        let root = Path::new("/home/u/repo");
        let tmp = Path::new("/tmp");
        let var = Some(PathBuf::from("/var/tmp"));
        assert_eq!(
            choose_temp(root, tmp, Some(Path::new("/var/tmp")), TMPFS_TMP),
            var
        );
        let later = format!("{DISK_TMP}25 23 0:24 / /tmp rw - tmpfs tmpfs rw\n");
        assert_eq!(
            choose_temp(root, tmp, Some(Path::new("/var/tmp")), &later),
            var
        );
        let all = "22 1 0:21 / / rw - tmpfs tmpfs rw\n";
        assert_eq!(
            choose_temp(root, tmp, Some(Path::new("/var/tmp")), all),
            Some(tmp.into())
        );
    }

    #[test]
    fn trees_stay_outside_the_checkout() {
        let root = Path::new("/var/tmp/repo");
        let inside = Path::new("/var/tmp/repo/tmp");
        assert_eq!(choose_temp(root, inside, None, DISK_TMP), None);
        let tmp = Path::new("/tmp");
        let spare = Some(Path::new("/var/tmp/repo/spare"));
        assert_eq!(choose_temp(root, tmp, spare, TMPFS_TMP), Some(tmp.into()));
    }
}
