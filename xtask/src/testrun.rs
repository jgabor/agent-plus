//! Builds each package's tests, runs their test programs a few at a time, and
//! keeps the result of every test by name, and the seconds of each test
//! program and its tests.

use crate::gate::T2_PACKAGE;
use crate::json::{self, Json};
use crate::ledger::{Binary, Program, Tests};
use crate::lock::{self, Hold};
use crate::workspace::{self, GuestPrograms, Package, Part};
use crate::{Problem, base, gate, limit, toml};
use std::collections::{BTreeSet, HashMap};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::iter::Enumerate;
use std::iter::Peekable;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::slice::Iter;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How many parts of the tests run at once on a host with at least
/// `TUNED_CPUS` CPUs. On 16 CPUs shared with other runs, four packages at a
/// time took a run of every package but t2 270 to 280 seconds, because one
/// package ran its programs one after another. Six parts at a time took it
/// 170 to 210, bound by the CPUs.
const AT_ONCE: usize = 6;
/// The CPU count `AT_ONCE` was tuned for. Smaller hosts run fewer parts at
/// once and fewer tests per part so they don't oversubscribe.
const TUNED_CPUS: usize = 16;
/// Replaces the default parts at once, so that a test or caller can set its
/// own.
const AT_ONCE_OVERRIDE: &str = "XTASK_PACKAGES_AT_ONCE";
/// How many tests libtest runs at once in a test program. A run sets it for
/// each job, so that it knows when each test starts, and scales it on small
/// hosts so active tests stay within the available CPUs.
const THREADS: &str = "RUST_TEST_THREADS";
/// Memory budgeted for each concurrent T2 test: one 512 MiB VM plus 256 MiB for
/// `ap`, the test binary, and host overhead.
const T2_VM_ALLOWANCE: u64 = 768 << 20;
/// What a job selects to build a package's tests and run none.
const BUILD: &str = "--no-run";
/// Has cargo say what a build made, as `Artifacts::hear` reads it.
const MESSAGES: &str = "--message-format=json-render-diagnostics";
/// Gives a package's tests the path of each guest program that was built for
/// them, joined as `PATH` is. `crates/t1/src/guest_binary.rs` reads it.
const GUEST_PROGRAMS: &str = "XTASK_GUEST_PROGRAMS";
/// The shell script that runs each job's `cargo`, which are its arguments,
/// under umask 002. Ubuntu and Fedora give their users that umask,
/// and others 022, so every host runs the tests under 002, and a test that
/// assumes 022 fails on every host, not just on some.
const UNDER_UMASK: &str = "umask 002 && exec \"$@\"";
/// What cargo's run of the doc tests is called among a package's programs.
const DOC_TESTS: &str = "doc-tests";
/// What libtest adds to a test's name in its line for some tests.
const MODES: [&str; 3] = [" - should panic", " - compile fail", " - compile"];

/// Every test program that this process's runs ran, for the ledger.
static PROGRAMS: Mutex<Vec<Program>> = Mutex::new(Vec::new());

/// Wall times spent compiling (`--no-run`) and executing tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Phases {
    pub compile: Duration,
    pub run: Duration,
}

impl Phases {
    pub fn saturating_sub(self, earlier: Phases) -> Phases {
        Phases {
            compile: self.compile.saturating_sub(earlier.compile),
            run: self.run.saturating_sub(earlier.run),
        }
    }
}

static PHASES: Mutex<Phases> = Mutex::new(Phases {
    compile: Duration::ZERO,
    run: Duration::ZERO,
});

/// Cumulative wall times spent compiling (`--no-run`) and executing tests in
/// this process's runs, excluding waits in `Hold::between`.
pub fn phases() -> Phases {
    *PHASES.lock().unwrap_or_else(PoisonError::into_inner)
}

fn record_phases(compile: Duration, run: Duration) {
    let mut phases = PHASES.lock().unwrap_or_else(PoisonError::into_inner);
    phases.compile += compile;
    phases.run += run;
}

/// The `count` test programs that took longest in this process's runs,
/// longest first.
pub fn slowest(count: usize) -> Vec<Program> {
    let mut programs: Vec<Program> = PROGRAMS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    programs.sort_by(|a, b| b.seconds.total_cmp(&a.seconds));
    programs.truncate(count);
    programs
}

/// Says what the program and its tests took, for stderr.
fn show(program: &Program) -> String {
    let Program {
        package,
        name,
        seconds,
        tests,
    } = program;
    let tests = match tests {
        None => String::new(),
        Some(Tests { longest: None, .. }) => ": 0 tests".to_string(),
        Some(Tests {
            count,
            longest: Some((longest, most)),
            seconds,
        }) => format!(
            ": {count} {}, the longest {most:.1} s ({longest}), {seconds:.1} s in all",
            if *count == 1 { "test" } else { "tests" }
        ),
    };
    format!("tests: {package} {name} took {seconds:.1} s{tests}")
}

impl Tests {
    fn one(name: &str, seconds: f64) -> Tests {
        Tests {
            count: 1,
            longest: Some((name.to_string(), seconds)),
            seconds,
        }
    }

    fn add(self, other: Tests) -> Tests {
        let longest = match (self.longest, other.longest) {
            (Some(a), Some(b)) => Some(if b.1 > a.1 { b } else { a }),
            (a, b) => a.or(b),
        };
        Tests {
            count: self.count + other.count,
            longest,
            seconds: self.seconds + other.seconds,
        }
    }
}

pub struct Results {
    by_test: HashMap<(String, String), bool>,
    all_passed: bool,
    /// Each test program that passed, or kept its result from the base's
    /// proof, with its digests, when the run hashed them.
    pub binaries: Vec<Binary>,
    /// Those of `binaries` that kept their result from the base's proof.
    pub reused: Vec<Binary>,
}

impl Results {
    /// Results in which each test named by its package and function passed,
    /// and no other ran.
    #[cfg(test)]
    pub fn of_passing(passed: &[(&str, &str)]) -> Results {
        let by_test = passed
            .iter()
            .map(|(package, function)| ((package.to_string(), function.to_string()), true));
        Results {
            by_test: by_test.collect(),
            ..Results::none()
        }
    }

    pub fn none() -> Results {
        Results {
            by_test: HashMap::new(),
            all_passed: true,
            binaries: Vec::new(),
            reused: Vec::new(),
        }
    }

    pub fn all_passed(&self) -> bool {
        self.all_passed
    }

    /// True when every test with this function name in the package passed.
    pub fn passed(&self, package: &str, function: &str) -> bool {
        let key = (package.to_string(), function.to_string());
        self.by_test.get(&key).copied().unwrap_or(false)
    }

    /// Keeps what the package's tests reported, and gives its programs.
    fn record(&mut self, package: &str, ended: Ended) -> Vec<Program> {
        let programs: Vec<Program> = ended
            .programs
            .into_iter()
            .map(|(name, seconds, tests)| Program {
                package: package.to_string(),
                name,
                seconds,
                tests,
            })
            .collect();
        PROGRAMS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(programs.iter().cloned());
        for (function, passed) in ended.tests {
            self.by_test
                .entry((package.to_string(), function))
                .and_modify(|all| *all &= passed)
                .or_insert(passed);
        }
        self.all_passed &= ended.passed;
        programs
    }
}

/// What one job's `cargo test` reported: each test's function name and
/// whether it passed, each test program's seconds and what its tests took,
/// and whether the whole run passed.
struct Ended {
    tests: Vec<(String, bool)>,
    programs: Vec<(String, f64, Option<Tests>)>,
    passed: bool,
}

/// Times each test program from the lines in which cargo says it runs one.
/// One program runs at a time, so each ends as the next starts, or as cargo
/// ends.
#[derive(Default)]
struct Timing {
    running: Option<(String, Instant)>,
    ended: Vec<(String, f64)>,
}

impl Timing {
    fn hear(&mut self, line: &str, now: Instant) {
        if let Some(name) = program_of(line) {
            self.end();
            self.running = Some((name.to_string(), now));
        }
    }

    fn end(&mut self) {
        if let Some((name, start)) = self.running.take() {
            self.ended.push((name, start.elapsed().as_secs_f64()));
        }
    }
}

/// Times each test from the lines of libtest on a job's stdout. Each run
/// of libtest is a block, from its `running 3 tests` line to its `test
/// result:` line. It starts its tests in the order of their names, `threads`
/// at a time, and starts the next as it prints a test's line. So in name
/// order, the first `threads` tests start with the block, and each other test
/// starts as the line comes that is `threads` lines before its own place.
struct Clock {
    threads: Option<usize>,
    block: Option<Block>,
    blocks: Vec<Option<Tests>>,
}

/// The tests that a block runs, and the names of those that have ended, with
/// when their lines came and how they ended.
struct Block {
    start: Instant,
    count: usize,
    ended: Vec<(String, Instant, Outcome)>,
}

/// How a test ended, as its line says.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Passed,
    Failed,
    Ignored,
}

impl Clock {
    fn new(threads: Option<usize>) -> Clock {
        Clock {
            threads,
            block: None,
            blocks: Vec::new(),
        }
    }

    /// Once every test of a block has ended, libtest prints what the tests
    /// that failed printed, which can hold any line, and then the block's
    /// `test result:` line. So while that output can come, only a `test
    /// result:` line with the block's counts ends the block. A block whose
    /// tests haven't all ended when another starts lost its program.
    fn hear(&mut self, line: &str, now: Instant) {
        let whole = self.block.as_ref().is_some_and(Block::whole);
        let output = whole && self.block.as_ref().is_some_and(|block| block.failed() > 0);
        if let Some(count) = tests_of(line) {
            if !output {
                self.end();
                self.block = Some(Block {
                    start: now,
                    count,
                    ended: Vec::new(),
                });
            }
        } else if line.starts_with("test result: ") {
            if !output || self.block.as_ref().is_some_and(|block| block.ends(line)) {
                self.end();
            }
        } else if let Some(block) = &mut self.block
            && !whole
            && let Some((name, outcome)) = parse_result(line)
        {
            block.ended.push((name.to_string(), now, outcome));
        }
    }

    fn end(&mut self) {
        if let Some(block) = self.block.take() {
            self.blocks
                .push(self.threads.and_then(|threads| block.tests(threads)));
        }
    }
}

impl Block {
    fn whole(&self) -> bool {
        self.ended.len() == self.count
    }

    fn with(&self, outcome: Outcome) -> usize {
        self.ended.iter().filter(|(.., o)| *o == outcome).count()
    }

    fn failed(&self) -> usize {
        self.with(Outcome::Failed)
    }

    /// Whether `line` is the `test result:` line that libtest prints for this
    /// block.
    fn ends(&self, line: &str) -> bool {
        let counts = format!(
            " {} passed; {} failed; {} ignored; ",
            self.with(Outcome::Passed),
            self.failed(),
            self.with(Outcome::Ignored)
        );
        line.starts_with("test result: ") && line.contains(&counts)
    }

    /// What the block's tests took, if they all ended. An ignored test takes
    /// its place in the order, but didn't run.
    fn tests(&self, threads: usize) -> Option<Tests> {
        if !self.whole() {
            return None;
        }
        let mut by_name: Vec<&(String, Instant, Outcome)> = self.ended.iter().collect();
        by_name.sort_by(|a, b| a.0.cmp(&b.0));
        let mut tests = Tests::default();
        for (place, (name, end, outcome)) in by_name.into_iter().enumerate() {
            if *outcome == Outcome::Ignored {
                continue;
            }
            let start = place
                .checked_sub(threads)
                .map_or(self.start, |before| self.ended[before].1);
            let seconds = end.saturating_duration_since(start).as_secs_f64();
            tests = tests.add(Tests::one(name, seconds));
        }
        Some(tests)
    }
}

/// Gives each of a job's programs what its tests took. Each program but
/// the doc tests prints one block. Cargo runs the doc tests last, and they
/// print one block or more. When the blocks don't fit that, no program gets
/// any.
fn assign(programs: &[(String, f64)], blocks: Vec<Option<Tests>>) -> Vec<Option<Tests>> {
    let doc = programs.last().is_some_and(|(name, _)| name == DOC_TESTS);
    let others = programs.len() - usize::from(doc);
    let fits = if doc {
        blocks.len() > others
    } else {
        blocks.len() == others
    };
    if !fits {
        return vec![None; programs.len()];
    }
    let mut blocks = blocks.into_iter();
    let mut assigned: Vec<Option<Tests>> = blocks.by_ref().take(others).collect();
    if doc {
        assigned.push(blocks.try_fold(Tests::default(), |all, block| Some(all.add(block?))));
    }
    assigned
}

/// How many parts of the tests run at once for `cpus` available CPUs: scaled
/// from `AT_ONCE` at `TUNED_CPUS`, and at least 2 on 2 or more CPUs so two
/// test programs still run side by side.
fn default_at_once(cpus: Option<usize>) -> usize {
    let Some(cpus) = cpus else {
        return 1;
    };
    let scaled = (cpus.saturating_mul(AT_ONCE) / TUNED_CPUS).clamp(1, AT_ONCE);
    scaled.max(cpus.min(2))
}

/// How many tests libtest runs at once in each part when `THREADS` isn't set.
/// Hosts with at least `TUNED_CPUS` CPUs keep libtest's `cpus` default so
/// large test suites keep their 16-CPU throughput; smaller hosts split `cpus`
/// across `at_once` so active tests stay within `cpus`.
fn default_threads(cpus: usize, at_once: usize) -> usize {
    if cpus >= TUNED_CPUS {
        cpus
    } else {
        (cpus / at_once.max(1)).max(1)
    }
}

/// Resolves `(at_once, threads)` for a run from `cpus`, honoring
/// `AT_ONCE_OVERRIDE` and `THREADS`.
fn concurrency(cpus: Option<usize>) -> Result<(usize, Option<usize>), Problem> {
    let at_once = lock::count(AT_ONCE_OVERRIDE, default_at_once(cpus))?;
    let threads = threads(cpus, at_once, env::var_os(THREADS).as_deref());
    Ok((at_once, threads))
}

/// Parses a positive thread count from `RUST_TEST_THREADS`.
fn parse_threads(override_value: &OsStr) -> Option<usize> {
    override_value
        .to_str()?
        .parse::<NonZero<usize>>()
        .ok()
        .map(NonZero::get)
}

/// How many tests libtest runs at once in each program: what `THREADS` says,
/// or else `default_threads(cpus, at_once)`.
fn threads(cpus: Option<usize>, at_once: usize, override_value: Option<&OsStr>) -> Option<usize> {
    match override_value {
        Some(value) => parse_threads(value),
        None => cpus.map(|cpus| default_threads(cpus, at_once)),
    }
}

/// How many tests libtest runs at once in a `t2` program so that concurrent
/// test places together stay within half the effective memory ceiling and each
/// job stays within its own limit. Each `t2` test boots a 512 MiB VM, so `t2`
/// runs one program at a time and caps `RUST_TEST_THREADS` by this budget.
fn t2_threads(
    cpus: Option<usize>,
    ceiling: Option<u64>,
    job_limit: u64,
    places: usize,
    override_value: Option<&OsStr>,
) -> usize {
    let budget = match ceiling {
        Some(ceiling) => (ceiling / 2 / places.max(1) as u64).min(job_limit),
        None => job_limit,
    };
    let by_memory = (budget / T2_VM_ALLOWANCE).max(1) as usize;
    let cap = cpus.map_or(by_memory, |cpus| by_memory.min(cpus.max(1)));
    override_value
        .and_then(parse_threads)
        .map_or(cap, |requested| requested.min(cap))
}

pub fn run(root: &Path, hold: &mut Hold) -> Result<Results, Problem> {
    run_selected(root, hold, &|_| true, &|_| false, None)
}

/// What a run of the gate's tests knows of the base's proof, and whether it
/// checks what each test program reads.
pub struct Plan<'a> {
    /// Each test program that passed in the base's proof, with its digests.
    /// One whose digests are the same here keeps that result, and doesn't run.
    pub base: &'a [Binary],
    /// The `confine` that the run holds each test program to what it
    /// declares with, as `confine` says. Without it, a program that declares
    /// paths keeps the base's result, but records none of its own.
    pub confine: Option<Confine>,
}

/// Runs the tests of each package that `runs` takes, and lists those of each
/// other package that `lists` takes, as `list` says. With a plan, it hashes
/// each test program and what it reads, keeps the base's result of each
/// whose digests are the same, and holds the rest to what they declare.
pub fn run_selected(
    root: &Path,
    hold: &mut Hold,
    runs: &dyn Fn(&str) -> bool,
    lists: &dyn Fn(&str) -> bool,
    plan: Option<&Plan>,
) -> Result<Results, Problem> {
    let mut results = Results::none();
    let (ran, rest): (Vec<Package>, Vec<Package>) = workspace::packages(root)?
        .into_iter()
        .partition(|package| runs(&package.name));
    let listed: Vec<Package> = (rest.into_iter())
        .filter(|package| lists(&package.name))
        .collect();
    run_packages(
        root,
        &ran,
        &listed,
        hold,
        &mut results,
        plan,
        BuildScope::Package,
    )?;
    Ok(results)
}

/// Runs the package's programs, and says whether its tests passed.
pub fn run_package(
    root: &Path,
    package: Package,
    hold: &mut Hold,
    results: &mut Results,
) -> Result<bool, Problem> {
    run_packages(
        root,
        &[package],
        &[],
        hold,
        results,
        None,
        BuildScope::Package,
    )
}

/// Builds (`--no-run`) and runs only the selected non-doc targets in each
/// package's `programs`, skipping any package with no runnable targets.
/// Score-directed callers (`gaps`, `score`, `roadmap --details`) use this so
/// doc-tests and 0-spec targets are neither built nor run.
pub fn run_targets(
    root: &Path,
    packages: &[Package],
    hold: &mut Hold,
    results: &mut Results,
) -> Result<bool, Problem> {
    run_packages(
        root,
        packages,
        &[],
        hold,
        results,
        None,
        BuildScope::Targets,
    )
}

/// Whether `build` compiles all test targets of each package or only the
/// selected non-doc targets in `Package::programs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildScope {
    Package,
    Targets,
}

/// The non-doc targets in `package.programs`.
fn runnable_parts(package: &Package) -> impl Iterator<Item = &Part> {
    package.programs.iter().filter(|part| part.source.is_some())
}

/// The target flags to pass to `cargo test --no-run` for `package` when
/// building only selected targets. Doc-tests (`source: None`) are skipped.
fn target_build_selects(package: &Package) -> Vec<String> {
    runnable_parts(package)
        .flat_map(|part| part.selects.iter().cloned())
        .collect()
}

/// One `cargo test` of a run: one part of a package's tests.
struct Job<'a> {
    package: &'a str,
    selects: &'a [String],
    /// Its test program's entry, when the run hashed it.
    binary: Option<Binary>,
    /// The `--config` that runs its test program under `confine`, when the
    /// run holds it to what it declares.
    runner: Option<String>,
    /// A directory for `TMPDIR` in the caller's temporary directory, outside
    /// the tree, when `runner` is set and the tree is beneath that temporary
    /// directory.
    temp: Option<&'a Path>,
    /// The guest programs that were built for its package's tests.
    guest: &'a [PathBuf],
}

/// A directory in the caller's temporary directory, outside the tree, for
/// confined test programs' `TMPDIR` when the tree is beneath that temporary
/// directory. `confine` can't allow an ancestor of the tree itself, only the
/// existing entries beside the tree and each directory above it, so a new file
/// written directly in that ancestor would be unreadable. Created before any
/// confined job starts, and removed when the run ends.
struct ScratchTemp(PathBuf);

impl ScratchTemp {
    fn for_tree(root: &Path) -> Result<Option<ScratchTemp>, Problem> {
        let Ok(root) = fs::canonicalize(root) else {
            return Ok(None);
        };
        let Ok(temp) = fs::canonicalize(env::temp_dir()) else {
            return Ok(None);
        };
        if !root.starts_with(&temp) || root == temp {
            return Ok(None);
        }
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = temp.join(format!("xt-{}-{n}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Some(ScratchTemp(dir))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(Problem(format!("couldn't create {}: {e}", dir.display())));
                }
            }
        }
    }
}

impl Drop for ScratchTemp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Builds each package's tests, with the guest programs that they run, one
/// package after another, and then runs the parts of their tests, up to
/// `at_once` at a time (scaled to the available CPUs, up to `AT_ONCE`), except
/// `t2`, which runs after the other packages, one program at a time, with
/// `RUST_TEST_THREADS` capped to the memory budget (`t2_threads`). Each is a
/// `cargo test --package` of its own, so that no package is built with
/// another's features. Says whether they all passed. A part that fails leaves
/// the others to finish, and a package that doesn't build runs no part.
///
/// Each package of `listed` is built too, and runs no test, as `list` says.
/// With a plan, each test program is hashed, and planned, as `plan` says.
///
/// Before each `cargo test`, waiting work goes first, as `Hold::between`
/// says. It can let go of the place and the activity lock, which every part
/// that runs shares, so it runs only while none does. While some run and work
/// waits, the run starts no more until they have ended.
fn run_packages(
    root: &Path,
    packages: &[Package],
    listed: &[Package],
    hold: &mut Hold,
    results: &mut Results,
    plan: Option<&Plan>,
    scope: BuildScope,
) -> Result<bool, Problem> {
    if !hold.has_place() {
        return Err(Problem(
            "a run of the tests needs a place. Take its hold with `lock::testing`".to_string(),
        ));
    }
    let cpus = thread::available_parallelism().ok().map(NonZero::get);
    let (at_once, threads) = concurrency(cpus)?;
    let t2_limit = if packages.iter().any(|package| package.name == T2_PACKAGE) {
        Some(t2_threads(
            cpus,
            limit::memory_ceiling(),
            limit::job_memory_bytes()?,
            lock::places()?,
            env::var_os(THREADS).as_deref(),
        ))
    } else {
        None
    };
    let mut passed = true;
    let mut built = Vec::new();
    for package in packages {
        let targets = match scope {
            BuildScope::Package => Vec::new(),
            BuildScope::Targets => {
                let targets = target_build_selects(package);
                if targets.is_empty() {
                    continue;
                }
                targets
            }
        };
        hold.between()?;
        let artifacts = match build(root, &package.name, &targets, hold, threads)? {
            Some(artifacts) => build_guest_programs(root, package, artifacts, hold)?,
            None => None,
        };
        match artifacts {
            Some(artifacts) => built.push((package, artifacts)),
            None => {
                passed = false;
                results.all_passed = false;
            }
        }
    }
    for package in listed {
        hold.between()?;
        let tests = match build(root, &package.name, &[], hold, threads)? {
            Some(_) => list(root, &package.name, hold)?,
            None => None,
        };
        match tests {
            Some(tests) => results.by_test.extend(
                (tests.into_iter()).map(|function| ((package.name.clone(), function), true)),
            ),
            None => {
                passed = false;
                results.all_passed = false;
            }
        }
    }
    let temp = match plan {
        Some(plan) if plan.confine.is_some() => ScratchTemp::for_tree(root)?,
        _ => None,
    };
    let temp_dir = temp.as_ref().map(|temp| temp.0.as_path());
    let jobs = match plan {
        Some(plan) => self::plan(root, &built, plan, temp_dir, results)?,
        None => (built.iter())
            .flat_map(|(package, artifacts)| {
                let parts: Box<dyn Iterator<Item = &Part>> = match scope {
                    BuildScope::Package => Box::new(package.programs.iter()),
                    BuildScope::Targets => Box::new(runnable_parts(package)),
                };
                parts.map(|part| Job {
                    package: &package.name,
                    selects: &part.selects,
                    binary: None,
                    runner: None,
                    temp: None,
                    guest: &artifacts.guest,
                })
            })
            .collect(),
    };
    let (t2_jobs, jobs): (Vec<Job>, Vec<Job>) =
        jobs.into_iter().partition(|job| job.package == T2_PACKAGE);
    let mut ran = Vec::new();
    let mut problem = None;
    run_jobs(
        root,
        hold,
        &jobs,
        (at_once, threads),
        results,
        &mut passed,
        &mut ran,
        &mut problem,
    );
    if problem.is_none()
        && !t2_jobs.is_empty()
        && let Some(t2_threads) = t2_limit
    {
        run_jobs(
            root,
            hold,
            &t2_jobs,
            (1, Some(t2_threads)),
            results,
            &mut passed,
            &mut ran,
            &mut problem,
        );
    }
    if let Some(slowest) = ran
        .iter()
        .max_by(|a: &&Program, b| a.seconds.total_cmp(&b.seconds))
    {
        eprintln!("{}", show(slowest));
    }
    match problem {
        Some(problem) => Err(problem),
        None => Ok(passed),
    }
}

/// Runs `jobs` up to `at_once` at a time, each with `threads` test threads,
/// recording outcomes into `results`, `passed`, `ran`, and `problem`, and
/// adding active execution wall time (excluding waits in `Hold::between`) to
/// `PHASES`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper sharing run_packages state across regular and T2 passes"
)]
fn run_jobs(
    root: &Path,
    hold: &mut Hold,
    jobs: &[Job],
    (at_once, threads): (usize, Option<usize>),
    results: &mut Results,
    passed: &mut bool,
    ran: &mut Vec<Program>,
    problem: &mut Option<Problem>,
) {
    if jobs.is_empty() {
        return;
    }
    let started = Instant::now();
    let mut paused = Duration::ZERO;
    let (sender, receiver) = channel();
    let mut waiting = jobs.iter().enumerate().peekable();
    let mut running = 0;
    loop {
        if problem.is_none()
            && let Err(e) = start(
                root,
                hold,
                (at_once, threads),
                &mut waiting,
                &mut running,
                &sender,
                &mut paused,
            )
        {
            *problem = Some(e);
        }
        if running == 0 {
            break;
        }
        let (at, ended) = receiver.recv().expect("each job sends once");
        running -= 1;
        let job: &Job = &jobs[at];
        match ended {
            Ok(ended) => {
                *passed &= ended.passed;
                if ended.passed
                    && let Some(binary) = &job.binary
                {
                    results.binaries.push(binary.clone());
                }
                ran.extend(results.record(job.package, ended));
            }
            Err(e) => {
                *passed = false;
                results.all_passed = false;
                problem.get_or_insert(e);
            }
        }
    }
    record_phases(Duration::ZERO, started.elapsed().saturating_sub(paused));
}

/// Starts waiting jobs until `at_once` run, or until work waits for the
/// hold while a job runs. Each runs `threads` tests at once, and sends its
/// place among the jobs with how it ended.
fn start(
    root: &Path,
    hold: &mut Hold,
    (at_once, threads): (usize, Option<usize>),
    waiting: &mut Peekable<Enumerate<Iter<Job>>>,
    running: &mut usize,
    sender: &Sender<(usize, Result<Ended, Problem>)>,
    paused: &mut Duration,
) -> Result<(), Problem> {
    while *running < at_once && waiting.peek().is_some() {
        if *running == 0 {
            let wait_start = Instant::now();
            let between = hold.between();
            *paused += wait_start.elapsed();
            between?;
        } else if hold.waits()? {
            return Ok(());
        }
        let (at, job) = waiting.next().expect("a job waits");
        let child = spawn(root, job, hold, threads)?;
        let sender = sender.clone();
        thread::spawn(move || {
            let _ = sender.send((at, watch(child, threads)));
        });
        *running += 1;
    }
    Ok(())
}

/// Starts the job's `cargo test`, as `cargo` says. A confined job gets
/// `TMPDIR` from `job.temp` when the tree is beneath the caller's temporary
/// directory. The job's build and tests share one memory limit, and a test
/// that goes over it is killed, which fails the run. Each test program runs
/// `threads` tests at once.
fn spawn(root: &Path, job: &Job, hold: &Hold, threads: Option<usize>) -> Result<Child, Problem> {
    let mut arguments = Vec::new();
    if let Some(runner) = &job.runner {
        arguments.extend(["--config", runner]);
    }
    arguments.extend([
        "test",
        "--package",
        job.package,
        "--locked",
        "--no-fail-fast",
    ]);
    arguments.extend(job.selects.iter().map(String::as_str));
    let mut command = cargo(root, &arguments, hold)?;
    if let Some(threads) = threads {
        command.env(THREADS, threads.to_string());
    }
    if let Some(temp) = job.temp {
        command.env("TMPDIR", temp);
    }
    // Empty when there are none, so that a test that asks for one fails, and
    // doesn't take this for a run by hand.
    let programs = env::join_paths(job.guest)
        .map_err(|e| Problem(format!("couldn't name the guest programs: {e}")))?;
    command.env(GUEST_PROGRAMS, programs);
    command
        .spawn()
        .map_err(|e| limit::couldnt_start(&command, e))
}

/// A `cargo` of a run, with `arguments`, under `UNDER_UMASK` and one memory
/// limit. `CC` and `CXX` point at a program that fails, as in the gate, and it
/// has a scratch home. In a merge, our input is the pipe to the supervisor,
/// which nothing that it runs may reach.
fn cargo(root: &Path, arguments: &[&str], hold: &Hold) -> Result<Command, Problem> {
    let script = ["-c", UNDER_UMASK, "sh", "cargo"];
    let mut command = limit::scope("sh", &[&script, arguments].concat(), None)?;
    command
        .current_dir(root)
        .env("CC", "false")
        .env("CXX", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hold.pass_to(&mut command);
    scratch_home(root, &mut command)?;
    Ok(command)
}

/// The function of each test of `package` that a run would run: each that
/// `cargo test -- --list` lists, but those that `--ignored` lists too. A run
/// runs the tests of a package only when it, or something it reads, differs
/// from the base, whose proof ran them and passed. So a package that didn't
/// run counts each of these as passed, and its spec count is a run's. Says
/// nothing if a listing failed.
fn list(root: &Path, package: &str, hold: &Hold) -> Result<Option<Vec<String>>, Problem> {
    not_ignored(|words| {
        let selects: Vec<String> = (["--"].iter().chain(words))
            .map(|word| word.to_string())
            .collect();
        let job = Job {
            package,
            selects: &selects,
            binary: None,
            runner: None,
            temp: None,
            guest: &[],
        };
        let output = spawn(root, &job, hold, None)?
            .wait_with_output()
            .map_err(|e| Problem(format!("couldn't wait for `cargo test`: {e}")))?;
        let _ = io::stderr().lock().write_all(&output.stderr);
        Ok((output.status.success()).then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    })
}

/// The function of each test that `listing` lists with `--list`, but not
/// with `--list --ignored`, or nothing if a listing failed. `listing` runs
/// libtest with the words it takes, and gives what it printed if it passed.
fn not_ignored(
    mut listing: impl FnMut(&[&str]) -> Result<Option<String>, Problem>,
) -> Result<Option<Vec<String>>, Problem> {
    let Some(all) = listing(&["--list"])? else {
        return Ok(None);
    };
    let Some(ignored) = listing(&["--list", "--ignored"])? else {
        return Ok(None);
    };
    let ignored = listed(&ignored);
    let mut tests = listed(&all);
    tests.retain(|test| !ignored.contains(test));
    Ok(Some(tests))
}

/// The function of each test in the output of libtest's `--list`, which
/// gives a test as `path::to::name: test`.
fn listed(output: &str) -> Vec<String> {
    (output.lines())
        .filter_map(|line| line.strip_suffix(": test"))
        .filter_map(function_of)
        .map(str::to_string)
        .collect()
}

/// What a package's build made: each test program, by the file that it is
/// built from, and each of the package's binaries, by its name, which its
/// integration tests can run. With them are the guest programs that its tests
/// run, from builds of their own.
#[derive(Default)]
struct Artifacts {
    tests: HashMap<PathBuf, PathBuf>,
    binaries: Vec<(String, PathBuf)>,
    guest: Vec<PathBuf>,
}

impl Artifacts {
    /// Keeps what one of cargo's JSON messages says that the build made.
    fn hear(&mut self, message: &Json) -> Option<()> {
        if message.get("reason")?.as_str()? != "compiler-artifact" {
            return None;
        }
        let executable = PathBuf::from(message.get("executable")?.as_str()?);
        let target = message.get("target")?;
        if message.get("profile")?.get("test")?.as_bool()? {
            let source = PathBuf::from(target.get("src_path")?.as_str()?);
            self.tests.insert(source, executable);
        } else if (target.get("kind")?.as_arr()?)
            .iter()
            .any(|kind| kind.as_str() == Some("bin"))
        {
            let name = target.get("name")?.as_str()?.to_string();
            self.binaries.push((name, executable));
        }
        Some(())
    }
}

/// Builds the package's tests (or only `targets` when non-empty), and gives
/// what the build made, or nothing if it failed, as `made` says.
fn build(
    root: &Path,
    package: &str,
    targets: &[String],
    hold: &Hold,
    threads: Option<usize>,
) -> Result<Option<Artifacts>, Problem> {
    let started = Instant::now();
    let mut selects = vec![BUILD.to_string(), MESSAGES.to_string()];
    selects.extend(targets.iter().cloned());
    let job = Job {
        package,
        selects: &selects,
        binary: None,
        runner: None,
        temp: None,
        guest: &[],
    };
    made(spawn(root, &job, hold, threads)?, started)
}

/// Builds the guest programs that the package's tests run, each package's on
/// its own, in the directory where `crates/t1/src/guest_binary.rs` builds
/// them for a test run by hand. Gives `artifacts` with them, or nothing if one
/// didn't build. Waiting work goes first, as before each `cargo test`. A Mac
/// has no glibc to link, so it builds none for `gnu`, which only tests on Linux
/// run.
fn build_guest_programs(
    root: &Path,
    package: &Package,
    mut artifacts: Artifacts,
    hold: &mut Hold,
) -> Result<Option<Artifacts>, Problem> {
    let directory = lock::target(root).join("t1-guest");
    let directory = directory.to_string_lossy();
    let built_here =
        |programs: &&GuestPrograms| cfg!(target_os = "linux") || programs.links != "gnu";
    for programs in package.guest_programs.iter().filter(built_here) {
        hold.between()?;
        let started = Instant::now();
        let target = format!("{}-unknown-linux-{}", env::consts::ARCH, programs.links);
        let arguments = [
            "build",
            "--package",
            &programs.package,
            "--bins",
            "--locked",
            "--target",
            &target,
            "--target-dir",
            &directory,
            MESSAGES,
        ];
        let mut command = cargo(root, &arguments, hold)?;
        let child = (command.spawn()).map_err(|e| limit::couldnt_start(&command, e))?;
        let Some(built) = made(child, started)? else {
            return Ok(None);
        };
        artifacts
            .guest
            .extend(built.binaries.into_iter().map(|(_, program)| program));
    }
    artifacts.guest.sort();
    Ok(Some(artifacts))
}

/// Waits for a build that says what it makes, as `MESSAGES` has it do, with
/// cargo's own lines on our stderr. Records the wall time since `started` in
/// `PHASES`, and gives what the build made, or nothing if it failed.
fn made(mut child: Child, started: Instant) -> Result<Option<Artifacts>, Problem> {
    let stderr = child.stderr.take().expect("stderr was piped");
    let errors = thread::spawn(move || forward(stderr, |_, _| {}));
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut artifacts = Artifacts::default();
    for line in BufReader::new(stdout).lines() {
        let line = line.map_err(|e| Problem(format!("couldn't read cargo's messages: {e}")))?;
        if let Ok(message) = json::parse(&line) {
            artifacts.hear(&message);
        }
    }
    errors.join().expect("forwarding stderr doesn't panic")?;
    let status = child
        .wait()
        .map_err(|e| Problem(format!("couldn't wait for cargo: {e}")))?;
    record_phases(started.elapsed(), Duration::ZERO);
    Ok(status.success().then_some(artifacts))
}

/// A line of a test program's root file that starts with this says what the
/// program reads of the tree while it runs, each path from the root in
/// backticks, as in ``//! Its tests read `SPEC.md` and `harness/journey/`.``
/// A path that ends in `/` is a directory, and names each path under it. The
/// sentence can go on over the `//!` lines after it, and ends with a `.`.
const DECLARES: &str = "//! Its tests read ";

/// What follows `DECLARES` in a program that reads the whole tree, then a
/// `.`, or a `,` and the reason. Nothing it reads can be undeclared, so it
/// doesn't run under `confine`, and its digest changes with any file in the
/// tree.
const WHOLE_TREE: &str = "the whole tree";

/// What a test program declares that it reads of the tree.
#[derive(Debug, PartialEq)]
pub enum Declared {
    Tree,
    Paths(Vec<String>),
}

/// What the program whose root file is `source` declares that it reads, as
/// `DECLARES` says. A program that says nothing reads nothing. Each path must
/// be in the tree: a directory ends in `/`, and a file doesn't.
pub fn declaration(root: &Path, source: &Path) -> Result<Declared, String> {
    let declared = declared(source)?;
    if let Declared::Paths(paths) = &declared {
        for path in paths {
            let named = path.strip_suffix('/').unwrap_or(path);
            let whole = root.join(named);
            let found = if path.ends_with('/') {
                whole.is_dir()
            } else {
                whole.is_file()
            };
            // `confine` allows what a symlink names, which the digest doesn't
            // take.
            let mut through = root.to_path_buf();
            let linked = named.split('/').any(|part| {
                through.push(part);
                through.is_symlink()
            });
            if !found || linked {
                return Err(format!(
                    "it declares `{path}`, which isn't a file, or a directory with a `/` after it, in the tree, through no symlink"
                ));
            }
        }
    }
    Ok(declared)
}

/// What the program at `source` declares, as it spells it, whether the tree
/// has each path or not.
pub fn declared(source: &Path) -> Result<Declared, String> {
    let text = fs::read_to_string(source).map_err(|e| format!("couldn't read it: {e}"))?;
    let mut lines = text.lines().map(str::trim);
    let mut sentence = String::new();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix(DECLARES) else {
            continue;
        };
        if !sentence.is_empty() {
            return Err(format!("it has two `{}` lines", DECLARES.trim_end()));
        }
        sentence.push_str(rest);
        while !sentence.ends_with('.') {
            let Some(more) = lines.next().and_then(|line| line.strip_prefix("//!")) else {
                return Err(format!(
                    "its `{}` sentence never ends with a `.`",
                    DECLARES.trim_end()
                ));
            };
            sentence.push(' ');
            sentence.push_str(more.trim());
        }
    }
    if sentence.is_empty() {
        return Ok(Declared::Paths(Vec::new()));
    }
    if (sentence.strip_prefix(WHOLE_TREE)).is_some_and(|rest| rest == "." || rest.starts_with(','))
    {
        return Ok(Declared::Tree);
    }
    let paths: Vec<String> = (sentence.split('`').skip(1).step_by(2))
        .map(str::to_string)
        .collect();
    if paths.is_empty() {
        return Err(format!(
            "its `{}` sentence names no path in backticks",
            DECLARES.trim_end()
        ));
    }
    for path in &paths {
        let named = path.strip_suffix('/').unwrap_or(path);
        // Spelled as git spells it, so the digest takes each file it names.
        if (named.split('/')).any(|part| matches!(part, "" | "." | "..")) {
            return Err(format!(
                "it declares `{path}`, which has a `.`, `..`, or empty part"
            ));
        }
    }
    Ok(Declared::Paths(paths))
}

/// The workspace's `confine`, and the target it runs the tests of.
pub struct Confine {
    program: PathBuf,
    host: String,
}

/// The package, and its binary, that holds a test program to what it
/// declares: it lets the program read what existed outside the tree when it
/// started, and in the tree only the paths it is given.
const CONFINE: [&str; 2] = ["landlock", "confine"];

/// The exit status of `confine` on a machine with no Landlock that it can
/// use.
const NO_LANDLOCK: i32 = 2;

/// Builds the workspace's `confine`, as `CONFINE` names it, and gives where
/// it is. Gives nothing if the workspace has no such package, or if this
/// machine has no Landlock that it can use, and then says so on stderr.
pub fn confine(root: &Path, packages: &[Package]) -> Result<Option<Confine>, Problem> {
    let [package, binary] = CONFINE;
    let unheld = "so a test program that declares what it reads keeps no result of its own";
    if !packages.iter().any(|each| each.name == package) {
        eprintln!("tests: the workspace has no `{package}` package, {unheld}");
        return Ok(None);
    }
    let output = Command::new("cargo")
        .args(["build", "--locked", "--package", package, "--bin", binary])
        .arg(MESSAGES)
        .current_dir(root)
        .env("CC", "false")
        .env("CXX", "false")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| Problem(format!("couldn't run cargo: {e}")))?;
    let built = |message: Json| {
        let target = message.get("target")?.get("name")?.as_str()?;
        let executable = message.get("executable")?.as_str()?;
        (target == binary).then(|| PathBuf::from(executable))
    };
    let executable = (String::from_utf8_lossy(&output.stdout).lines())
        .filter_map(|line| json::parse(line).ok())
        .find_map(built);
    let Some(executable) = executable.filter(|_| output.status.success()) else {
        return Err(Problem(format!(
            "couldn't build `{binary}`, which holds each test program to what it declares"
        )));
    };
    let held = Command::new(&executable)
        .arg(root)
        .args(["--", "true"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Problem(format!("couldn't run {}: {e}", executable.display())))?;
    let said = String::from_utf8_lossy(&held.stderr);
    match held.status.code() {
        Some(0) => {}
        Some(NO_LANDLOCK) => {
            eprintln!(
                "tests: `{binary}` can't hold a program here, {unheld}: {}",
                said.trim()
            );
            return Ok(None);
        }
        _ => return Err(Problem(format!("`{binary}` failed: {}", said.trim()))),
    }
    let version = Command::new("rustc")
        .arg("-vV")
        .output()
        .map_err(|e| Problem(format!("couldn't run rustc: {e}")))?;
    let host = (String::from_utf8_lossy(&version.stdout).lines())
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_string)
        .ok_or_else(|| Problem("`rustc -vV` names no host".to_string()))?;
    Ok(Some(Confine {
        program: executable,
        host,
    }))
}

/// The `--config` that runs each test program under `confine`, which lets it
/// read, in the tree at `root`, only `paths`. It names the host's target, as
/// a runner that the user's own configuration may name does, because cargo
/// takes that one over one for `cfg(all())`, and this one over that.
fn runner(confine: &Confine, root: &Path, paths: &[PathBuf]) -> String {
    let words: Vec<String> = ([confine.program.as_path(), root].into_iter())
        .chain(paths.iter().map(PathBuf::as_path))
        .map(|word| toml::quoted(&word.to_string_lossy()))
        .chain([toml::quoted("--")])
        .collect();
    format!(
        "target.{}.runner = [{}]",
        toml::quoted(&confine.host),
        words.join(", ")
    )
}

/// A test program that a plan hashes: its package and part, the name that
/// cargo gives it, where its build put it, what it declares, and the guest
/// programs that were built for its package's tests.
struct Candidate<'a> {
    package: &'a Package,
    part: &'a Part,
    name: String,
    executable: Option<&'a PathBuf>,
    declared: Option<Declared>,
    guest: &'a [PathBuf],
}

/// Cargo configuration written by `scripts/setup-worktree.sh` in a Linux
/// worker worktree, and the wrapper script it points Cargo at.
const WORKTREE_CONFIG: &str = ".cargo/worktree.toml";
const WORKTREE_CARGO: &str = "scripts/worktree-cargo.sh";

/// Extra tree path a confined test program may read in a Linux worker
/// worktree: `.cargo/worktree.toml` (readable via `.cargo/` in `EVERY_TEST`)
/// points Cargo's `rustc-wrapper` and target `runner` at
/// `scripts/worktree-cargo.sh`, so confined tests running Cargo inside
/// `target/` execute that script. Absent outside worker worktrees, so proofs
/// keep blocking it unless declared. No digest covers either file for it, as
/// `hash` says.
fn worktree_readable(root: &Path) -> Option<&'static str> {
    root.join(WORKTREE_CONFIG)
        .is_file()
        .then_some(WORKTREE_CARGO)
}

/// The jobs of the built packages, as the plan says. Each test program but
/// the doc tests is hashed, when the tree is in git: its bytes, with those of
/// the package's binaries that its integration tests can run, and of the guest
/// programs that its tests run, and what it declares that it reads, with
/// what every test reads, as `gate::EVERY_TEST` says. One whose digests are
/// those of a test program in the base's proof keeps that proof's result: each
/// test that it lists, and doesn't list as ignored, counts as passed, and it
/// runs no job. Each other runs. One that declares paths runs under the plan's
/// `confine`, which lets it read, in the tree, only those, what every test
/// reads, `scripts/worktree-cargo.sh` when `.cargo/worktree.toml` is present,
/// the target, and git's files. It keeps no result without one, because nothing
/// held it to them.
fn plan<'a>(
    root: &Path,
    built: &'a [(&'a Package, Artifacts)],
    plan: &Plan,
    temp: Option<&'a Path>,
    results: &mut Results,
) -> Result<Vec<Job<'a>>, Problem> {
    let mut candidates = Vec::new();
    for (package, artifacts) in built {
        for part in &package.programs {
            let Some(source) = &part.source else {
                candidates.push(Candidate {
                    package,
                    part,
                    name: DOC_TESTS.to_string(),
                    executable: None,
                    declared: None,
                    guest: &artifacts.guest,
                });
                continue;
            };
            let name = (source.strip_prefix(&package.directory))
                .unwrap_or(source)
                .to_string_lossy()
                .into_owned();
            let declared = match declaration(root, source) {
                Ok(declared) => Some(declared),
                Err(e) => {
                    eprintln!("tests: {} {name}: {e}", package.name);
                    results.all_passed = false;
                    None
                }
            };
            candidates.push(Candidate {
                package,
                part,
                name,
                executable: artifacts.tests.get(source),
                declared,
                guest: &artifacts.guest,
            });
        }
    }
    let binaries = match tree_files(root)? {
        Some(tree) => hash(root, built, &candidates, &tree)?,
        None => (candidates.iter()).map(|_| None).collect(),
    };
    let mut jobs = Vec::new();
    for (candidate, binary) in candidates.into_iter().zip(binaries) {
        if let Some(binary) = &binary
            && plan.base.contains(binary)
            && let Some(executable) = candidate.executable
            && let Some(tests) = listed_by(executable, &candidate.package.directory)?
        {
            let package = &candidate.package.name;
            results
                .by_test
                .extend((tests.into_iter()).map(|function| ((package.clone(), function), true)));
            results.reused.push(binary.clone());
            results.binaries.push(binary.clone());
            continue;
        }
        let (binary, runner) = match (&candidate.declared, &plan.confine) {
            (Some(Declared::Paths(paths)), Some(confine)) => {
                let mut readable: Vec<PathBuf> = (paths.iter())
                    .map(String::as_str)
                    .chain(gate::EVERY_TEST)
                    .chain(worktree_readable(root))
                    .map(|path| root.join(path))
                    .collect();
                readable.extend([lock::target(root), root.join(".git")]);
                (binary, Some(runner(confine, root, &readable)))
            }
            (Some(Declared::Paths(_)), None) => (None, None),
            _ => (binary, None),
        };
        let job_temp = runner.as_ref().and(temp);
        jobs.push(Job {
            package: &candidate.package.name,
            selects: &candidate.part.selects,
            binary,
            runner,
            temp: job_temp,
            guest: candidate.guest,
        });
    }
    Ok(jobs)
}

/// Each candidate's entry: its digests, or none for the doc tests, or for a
/// program whose build or declaration is missing. What a worker's worktree adds
/// for Cargo is in none, because a proof's tree has no `WORKTREE_CONFIG`, and
/// under `xtask` the script that it names only runs what Cargo gives it.
fn hash(
    root: &Path,
    built: &[(&Package, Artifacts)],
    candidates: &[Candidate],
    tree: &[String],
) -> Result<Vec<Option<Binary>>, Problem> {
    let mut inputs: Vec<Vec<String>> = Vec::new();
    for candidate in candidates {
        inputs.push(match &candidate.declared {
            Some(Declared::Tree) => tree.to_vec(),
            Some(Declared::Paths(paths)) => {
                let mut covered: Vec<&str> = paths.iter().map(String::as_str).collect();
                covered.extend(gate::EVERY_TEST);
                let mut files = files_under(root, &covered)?;
                files.retain(|path| path != WORKTREE_CONFIG);
                files
            }
            None => Vec::new(),
        });
    }
    let mut files: BTreeSet<PathBuf> = BTreeSet::new();
    for (candidate, inputs) in candidates.iter().zip(&inputs) {
        if let (Some(executable), Some(_)) = (candidate.executable, &candidate.declared) {
            files.insert(executable.clone());
            files.extend(inputs.iter().map(|path| root.join(path)));
        }
    }
    for (_, artifacts) in built {
        files.extend(artifacts.binaries.iter().map(|(_, binary)| binary.clone()));
        files.extend(artifacts.guest.iter().cloned());
    }
    let files: Vec<PathBuf> = files.into_iter().collect();
    let digested: HashMap<&PathBuf, String> = files.iter().zip(digests(&files)?).collect();
    let lists = lock::target(root).join("digests");
    fs::create_dir_all(&lists)
        .map_err(|e| Problem(format!("couldn't create {}: {e}", lists.display())))?;
    let mut texts = Vec::new();
    for (candidate, inputs) in candidates.iter().zip(&inputs) {
        let (Some(executable), Some(declared)) = (candidate.executable, &candidate.declared) else {
            continue;
        };
        let mut bytes = format!("test {}\n", digested[executable]);
        let artifacts = (built.iter())
            .find(|(package, _)| package.name == candidate.package.name)
            .map(|(_, artifacts)| artifacts);
        let mut binaries: Vec<&(String, PathBuf)> =
            artifacts.into_iter().flat_map(|a| &a.binaries).collect();
        binaries.sort();
        for (name, binary) in binaries {
            bytes.push_str(&format!("bin {name} {}\n", digested[binary]));
        }
        for program in candidate.guest {
            let name = program.file_name().unwrap_or_default().display();
            bytes.push_str(&format!("guest {name} {}\n", digested[program]));
        }
        let mut read = match declared {
            Declared::Tree => "reads the whole tree\n".to_string(),
            Declared::Paths(paths) => {
                let mut paths = paths.clone();
                paths.sort();
                (paths.iter())
                    .map(|path| format!("reads {path}\n"))
                    .collect()
            }
        };
        for path in inputs {
            read.push_str(&format!("{path} {}\n", digested[&root.join(path)]));
        }
        texts.push(bytes);
        texts.push(read);
    }
    let mut written = Vec::new();
    for (at, text) in texts.iter().enumerate() {
        let path = lists.join(at.to_string());
        fs::write(&path, text)
            .map_err(|e| Problem(format!("couldn't write {}: {e}", path.display())))?;
        written.push(path);
    }
    let mut lists = digests(&written)?.into_iter();
    let mut short = || -> Option<String> { Some(lists.next()?.chars().take(DIGEST).collect()) };
    let mut binaries = Vec::new();
    for candidate in candidates {
        let binary = match (candidate.executable, &candidate.declared) {
            (Some(_), Some(_)) => Some(Binary {
                package: candidate.package.name.clone(),
                name: candidate.name.clone(),
                bytes: short().expect("each candidate has two digests"),
                inputs: short().expect("each candidate has two digests"),
            }),
            _ => None,
        };
        binaries.push(binary);
    }
    Ok(binaries)
}

/// How many hexadecimal digits of a digest a record keeps, which is plenty to
/// tell two builds or two trees apart.
const DIGEST: usize = 16;

/// Each file at or under each of `paths`, each from the root, that is on the
/// disk, whether git ignores it or not, because `confine` lets a test read
/// it. A directory ends in `/`. A symlink to a directory isn't followed,
/// because a read through it meets the rules of what it names.
fn files_under(root: &Path, paths: &[&str]) -> Result<Vec<String>, Problem> {
    let mut files = Vec::new();
    let mut pending: Vec<String> = (paths.iter())
        .map(|path| path.trim_end_matches('/').to_string())
        .collect();
    while let Some(path) = pending.pop() {
        let full = root.join(&path);
        let Ok(kind) = fs::symlink_metadata(&full) else {
            continue;
        };
        if kind.is_dir() {
            let entries = fs::read_dir(&full)
                .map_err(|e| Problem(format!("couldn't list {}: {e}", full.display())))?;
            for entry in entries {
                let entry =
                    entry.map_err(|e| Problem(format!("couldn't list {}: {e}", full.display())))?;
                pending.push(format!("{path}/{}", entry.file_name().to_string_lossy()));
            }
        } else if full.is_file() {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// The files of the tree, each from the root: those that git tracks and still
/// has, and those that it doesn't ignore. Nothing outside git.
fn tree_files(root: &Path) -> Result<Option<Vec<String>>, Problem> {
    if !root.join(".git").exists() {
        return Ok(None);
    }
    let listing = base::git_text(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    let mut files: Vec<String> = (listing.split('\0'))
        .filter(|path| !path.is_empty() && root.join(path).is_file())
        .map(str::to_string)
        .collect();
    files.sort();
    files.dedup();
    Ok(Some(files))
}

/// The digest of each file, in order, as `git hash-object` gives it.
fn digests(files: &[PathBuf]) -> Result<Vec<String>, Problem> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .args(["hash-object", "--no-filters", "--stdin-paths"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Problem(format!("couldn't run `git hash-object`: {e}")))?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let paths: String = (files.iter())
        .map(|file| format!("{}\n", file.display()))
        .collect();
    let writer = thread::spawn(move || stdin.write_all(paths.as_bytes()));
    let output = child
        .wait_with_output()
        .map_err(|e| Problem(format!("couldn't wait for `git hash-object`: {e}")))?;
    let written = writer.join().expect("writing paths doesn't panic");
    let text = String::from_utf8_lossy(&output.stdout);
    let digests: Vec<String> = text.lines().map(str::to_string).collect();
    if !output.status.success() || written.is_err() || digests.len() != files.len() {
        return Err(Problem(format!(
            "`git hash-object` couldn't hash the test programs and what they read: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(digests)
}

/// The function of each test that a test program would run, by its own
/// `--list`, as `list` says. Says nothing if a listing failed.
fn listed_by(executable: &Path, directory: &Path) -> Result<Option<Vec<String>>, Problem> {
    not_ignored(|words| {
        let output = Command::new(executable)
            .args(words)
            .current_dir(directory)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Problem(format!("couldn't run {}: {e}", executable.display())))?;
        Ok((output.status.success()).then(|| String::from_utf8_lossy(&output.stdout).into_owned()))
    })
}

/// Gives `command` a home of its own in the target directory of `root`, so
/// that no test it runs reads or writes the caller's. Cargo and rustup find
/// their homes through `HOME`, so they keep the ones they would find for the
/// caller. Each XDG base directory defaults to a place in `HOME`, so none of
/// the caller's is passed on. The home is kept from one run to the next, as
/// `CARGO_TARGET_TMPDIR` is. `cargo xtask run` gives its command one too.
pub fn scratch_home(root: &Path, command: &mut Command) -> Result<(), Problem> {
    let home = lock::target(root).join("home");
    fs::create_dir_all(&home)
        .map_err(|e| Problem(format!("couldn't create {}: {e}", home.display())))?;
    let caller = env::home_dir();
    for (name, default) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let found = env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(caller.as_ref()?.join(default)));
        if let Some(found) = found {
            command.env(name, found);
        }
    }
    command.env("HOME", home);
    for name in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        command.env_remove(name);
    }
    Ok(())
}

/// Reads a job's results from its stdout as its tests run. Both of its
/// streams go to our stderr a whole line at a time, so that stdout carries
/// only the result, and a line from one job is never broken by another's.
fn watch(mut child: Child, threads: Option<usize>) -> Result<Ended, Problem> {
    let stderr = child.stderr.take().expect("stderr was piped");
    let errors = thread::spawn(move || {
        let mut timing = Timing::default();
        let read = forward(stderr, |line, now| timing.hear(line, now));
        timing.end();
        read.map(|()| timing.ended)
    });
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut tests = Vec::new();
    let mut clock = Clock::new(threads);
    let read = forward(stdout, |line, now| {
        clock.hear(line, now);
        if let Some((name, outcome)) = parse_result(line)
            && let Some(function) = function_of(name)
        {
            tests.push((function.to_string(), outcome == Outcome::Passed));
        }
    });
    clock.end();
    let errors = errors.join().expect("forwarding stderr doesn't panic");
    let status = child
        .wait()
        .map_err(|e| Problem(format!("couldn't wait for `cargo test`: {e}")))?;
    let programs = read.and(errors)?;
    let timed = assign(&programs, clock.blocks);
    Ok(Ended {
        tests,
        programs: programs
            .into_iter()
            .zip(timed)
            .map(|((name, seconds), tests)| (name, seconds, tests))
            .collect(),
        passed: status.success(),
    })
}

/// Copies `stream` to our stderr a line at a time, and hands each line to
/// `each`, with when it came. A last line without a newline gets one, so that
/// the next line on stderr, which can be another job's, starts a line of
/// its own.
fn forward(stream: impl Read, mut each: impl FnMut(&str, Instant)) -> Result<(), Problem> {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let read = reader
            .read_until(b'\n', &mut bytes)
            .map_err(|e| Problem(format!("couldn't read test output: {e}")))?;
        if read == 0 {
            return Ok(());
        }
        let now = Instant::now();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let _ = io::stderr().lock().write_all(&bytes);
        each(&String::from_utf8_lossy(&bytes), now);
    }
}

/// Reads a `test path::to::name ... ok` line into the test's name, as
/// libtest orders them, and how it ended. A line that a program left with no
/// outcome, because it died during the test, isn't a result.
fn parse_result(line: &str) -> Option<(&str, Outcome)> {
    let rest = line.strip_prefix("test ")?;
    let (name, status) = rest.split_once(" ... ")?;
    let status = status.trim_end();
    let outcome = if status == "ok" {
        Outcome::Passed
    } else if status.starts_with("FAILED") {
        Outcome::Failed
    } else if status == "ignored" || status.starts_with("ignored, ") {
        Outcome::Ignored
    } else {
        return None;
    };
    let name = MODES
        .iter()
        .find_map(|mode| name.strip_suffix(mode))
        .unwrap_or(name);
    Some((name, outcome))
}

/// The function that a test's name ends with: `name` for `path::to::name`.
fn function_of(name: &str) -> Option<&str> {
    name.split_whitespace().next()?.rsplit("::").next()
}

/// How many tests a `running 3 tests` line says that libtest runs.
fn tests_of(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("running ")?.trim_end();
    let count = rest
        .strip_suffix(" tests")
        .or_else(|| rest.strip_suffix(" test"))?;
    count.parse().ok()
}

/// The test program that a line of cargo's says it runs: `tests/ledger.rs`
/// for `Running tests/ledger.rs (target/debug/deps/ledger-1f)`, and
/// `doc-tests` for `Doc-tests ap`. Cargo right-aligns its verb in 12
/// columns, which a test's own output rarely does.
fn program_of(line: &str) -> Option<&str> {
    if line.starts_with("   Doc-tests ") {
        return Some(DOC_TESTS);
    }
    let rest = line.strip_prefix("     Running ")?.trim_end();
    Some(rest.rsplit_once(" (").map_or(rest, |(name, _)| name))
}

#[cfg(test)]
mod tests {
    use super::{
        AT_ONCE_OVERRIDE, Clock, Declared, Outcome, Phases, Program, ScratchTemp, THREADS,
        TUNED_CPUS, Tests, UNDER_UMASK, WORKTREE_CARGO, WORKTREE_CONFIG, assign, concurrency,
        declaration, default_at_once, function_of, listed, parse_result, program_of, show,
        t2_threads, target_build_selects, threads, worktree_readable,
    };
    use crate::workspace::{Package, Part};
    use std::env;
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Hears `lines` on stdout, each with its second after `start`, and gives
    /// what the blocks' tests took.
    fn clock(threads: usize, lines: &[(f64, &str)]) -> Vec<Option<Tests>> {
        let start = Instant::now();
        let mut clock = Clock::new(Some(threads));
        for (second, line) in lines {
            clock.hear(line, start + Duration::from_secs_f64(*second));
        }
        clock.end();
        clock.blocks
    }

    fn tests(count: usize, longest: &str, most: f64, seconds: f64) -> Option<Tests> {
        Some(Tests {
            count,
            longest: Some((longest.to_string(), most)),
            seconds,
        })
    }

    /// `c` starts as `a` ends, and its line comes after `b`'s.
    const TWO_AT_ONCE: [(f64, &str); 5] = [
        (0.0, "running 3 tests\n"),
        (0.5, "test a ... ok\n"),
        (1.0, "test b ... ok\n"),
        (2.5, "test c ... ok\n"),
        (2.5, "test result: ok. 3 passed\n"),
    ];

    #[test]
    fn a_job_runs_under_umask_002_whatever_umask_it_starts_with() {
        let output = Command::new("sh")
            .args(["-c", "umask 077 && exec \"$@\"", "sh"])
            .args(["sh", "-c", UNDER_UMASK, "sh", "sh", "-c", "umask"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "0002\n");
    }

    #[test]
    fn a_test_starts_as_the_test_threads_places_before_it_ends() {
        assert_eq!(clock(2, &TWO_AT_ONCE), [tests(3, "c", 2.0, 3.5)]);
    }

    #[test]
    fn on_one_thread_a_test_starts_as_the_one_before_it_ends() {
        assert_eq!(clock(1, &TWO_AT_ONCE), [tests(3, "c", 1.5, 2.5)]);
    }

    /// `c` starts as `a` ends, and `d` as `b` ends, though `d`'s line comes
    /// first.
    #[test]
    fn tests_start_in_the_order_of_their_names() {
        let lines = [
            (0.0, "running 4 tests\n"),
            (1.0, "test a ... ok\n"),
            (2.0, "test b ... ok\n"),
            (3.0, "test d ... ok\n"),
            (6.0, "test c - should panic ... ok\n"),
        ];
        assert_eq!(clock(2, &lines), [tests(4, "c", 5.0, 9.0)]);
    }

    #[test]
    fn a_block_cut_short_has_no_times() {
        let lines = [
            (0.0, "running 2 tests\n"),
            (1.0, "test a ... ok\n"),
            (1.0, "running 1 test\n"),
            (2.0, "test b ... ok\n"),
        ];
        assert_eq!(clock(1, &lines), [None, tests(1, "b", 1.0, 1.0)]);
    }

    /// The test that failed printed another run of libtest.
    #[test]
    fn a_failed_tests_output_neither_starts_nor_ends_a_block() {
        let lines = [
            (0.0, "running 1 test\n"),
            (1.0, "test a ... FAILED\n"),
            (1.0, "running 1 test\n"),
            (1.0, "test b ... ok\n"),
            (
                1.0,
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured\n",
            ),
            (1.0, "running 0 tests\n"),
            (
                1.0,
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured\n",
            ),
            (
                5.0,
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured\n",
            ),
            (5.0, "running 1 test\n"),
            (7.0, "test c ... ok\n"),
        ];
        assert_eq!(
            clock(1, &lines),
            [tests(1, "a", 1.0, 1.0), tests(1, "c", 2.0, 2.0)]
        );
    }

    /// `b` is ignored, so `c` starts as `b`'s line comes, at once.
    #[test]
    fn an_ignored_test_takes_its_place_but_did_not_run() {
        let lines = [
            (0.0, "running 3 tests\n"),
            (0.0, "test b ... ignored\n"),
            (2.0, "test a ... ok\n"),
            (3.0, "test c ... ok\n"),
        ];
        assert_eq!(clock(2, &lines), [tests(2, "c", 3.0, 5.0)]);
        let lines = [(0.0, "running 1 test\n"), (0.0, "test a ... ignored\n")];
        assert_eq!(clock(2, &lines), [Some(Tests::default())]);
    }

    #[test]
    fn a_block_with_no_tests_took_nothing() {
        let lines = [(0.0, "running 0 tests\n"), (0.0, "test result: ok.\n")];
        assert_eq!(clock(4, &lines), [Some(Tests::default())]);
    }

    fn programs(names: &[&str]) -> Vec<(String, f64)> {
        names.iter().map(|name| (name.to_string(), 1.0)).collect()
    }

    #[test]
    fn the_doc_tests_get_every_block_after_the_other_programs() {
        let blocks = vec![
            tests(1, "a", 1.0, 1.0),
            tests(2, "b", 2.0, 3.0),
            tests(1, "c", 4.0, 4.0),
        ];
        assert_eq!(
            assign(&programs(&["unittests src/lib.rs", "doc-tests"]), blocks),
            [tests(1, "a", 1.0, 1.0), tests(3, "c", 4.0, 7.0)]
        );
    }

    #[test]
    fn blocks_that_dont_fit_the_programs_time_none() {
        let blocks = vec![tests(1, "a", 1.0, 1.0)];
        assert_eq!(
            assign(&programs(&["tests/a.rs", "tests/b.rs"]), blocks.clone()),
            [None, None]
        );
        assert_eq!(
            assign(&programs(&["tests/a.rs", "doc-tests"]), blocks),
            [None, None]
        );
    }

    #[test]
    fn shows_a_program_and_its_tests() {
        let shown = |tests| {
            show(&Program {
                package: "xtask".to_string(),
                name: "tests/merge/main.rs".to_string(),
                seconds: 140.42,
                tests,
            })
        };
        assert_eq!(
            shown(tests(204, "timeout::a", 46.2, 913.46)),
            "tests: xtask tests/merge/main.rs took 140.4 s: 204 tests, the longest 46.2 s (timeout::a), 913.5 s in all"
        );
        assert_eq!(
            shown(tests(1, "a", 1.0, 1.0)),
            "tests: xtask tests/merge/main.rs took 140.4 s: 1 test, the longest 1.0 s (a), 1.0 s in all"
        );
        assert_eq!(
            shown(Some(Tests::default())),
            "tests: xtask tests/merge/main.rs took 140.4 s: 0 tests"
        );
        assert_eq!(shown(None), "tests: xtask tests/merge/main.rs took 140.4 s");
    }

    #[test]
    fn names_each_program_that_cargo_runs() {
        for (line, name) in [
            (
                "     Running unittests src/lib.rs (target/debug/deps/ap-0f3a)\n",
                Some("unittests src/lib.rs"),
            ),
            (
                "     Running tests/ledger.rs (target/debug/deps/ledger-9c1e)\n",
                Some("tests/ledger.rs"),
            ),
            ("   Doc-tests ap\n", Some("doc-tests")),
            ("   Compiling ap v0.0.0\n", None),
            ("Running tests/ledger.rs\n", None),
        ] {
            assert_eq!(program_of(line), name, "{line:?}");
        }
    }

    #[test]
    fn reads_a_passing_test() {
        assert_eq!(
            parse_result("test a::b::c ... ok\n"),
            Some(("a::b::c", Outcome::Passed))
        );
        assert_eq!(function_of("a::b::c"), Some("c"));
    }

    #[test]
    fn reads_a_failing_test() {
        assert_eq!(
            parse_result("test c ... FAILED\n"),
            Some(("c", Outcome::Failed))
        );
    }

    #[test]
    fn reads_an_ignored_test() {
        assert_eq!(
            parse_result("test c ... ignored\n"),
            Some(("c", Outcome::Ignored))
        );
        assert_eq!(
            parse_result("test c ... ignored, flaky ... #12\n"),
            Some(("c", Outcome::Ignored))
        );
    }

    #[test]
    fn reads_a_should_panic_test() {
        assert_eq!(
            parse_result("test a::c - should panic ... ok\n"),
            Some(("a::c", Outcome::Passed))
        );
    }

    #[test]
    fn reads_a_doc_test() {
        let line = "test src/lib.rs - f (line 5) - compile fail ... ok\n";
        assert_eq!(
            parse_result(line),
            Some(("src/lib.rs - f (line 5)", Outcome::Passed))
        );
        assert_eq!(function_of("src/lib.rs - f (line 5)"), Some("src/lib.rs"));
    }

    #[test]
    fn other_lines_are_not_results() {
        assert_eq!(parse_result("running 1 test\n"), None);
        assert_eq!(parse_result("test result: ok. 1 passed\n"), None);
    }

    /// On one thread, libtest prints a test's name before it runs it.
    #[test]
    fn a_test_whose_program_died_has_no_result() {
        assert_eq!(parse_result("test a ... \n"), None);
    }

    const CONCURRENCY_CHILD: &str = "XTASK_TESTRUN_CONCURRENCY_CHILD";

    fn run_concurrency_child(
        env_vars: &[(&str, Option<&str>)],
    ) -> Result<(usize, Option<usize>), String> {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "testrun::tests::concurrency_respects_environment_overrides",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CONCURRENCY_CHILD, "1");
        for (name, value) in env_vars {
            match value {
                Some(value) => {
                    command.env(name, value);
                }
                None => {
                    command.env_remove(name);
                }
            }
        }
        let output = command.output().unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "child failed: {err}");
        if let Some(problem) = err.lines().find_map(|line| line.strip_prefix("error=")) {
            return Err(problem.to_string());
        }
        let line = err
            .lines()
            .find_map(|line| line.strip_prefix("concurrency="))
            .unwrap_or_else(|| panic!("missing concurrency line in {err}"));
        let (at_once, threads) = line.split_once(',').unwrap();
        let threads = match threads {
            "none" => None,
            value => Some(value.parse().unwrap()),
        };
        Ok((at_once.parse().unwrap(), threads))
    }

    #[test]
    fn concurrency_scales_for_low_and_high_cpu_counts() {
        for (cpus, expected_at_once, expected_threads) in [
            (Some(1), 1, Some(1)),
            (Some(2), 2, Some(1)),
            (Some(4), 2, Some(2)),
            (Some(8), 3, Some(2)),
            (Some(12), 4, Some(3)),
            (Some(16), 6, Some(16)),
            (Some(32), 6, Some(32)),
            (None, 1, None),
        ] {
            let at_once = default_at_once(cpus);
            let test_threads = threads(cpus, at_once, None);
            assert_eq!(
                (at_once, test_threads),
                (expected_at_once, expected_threads),
                "cpus={cpus:?}"
            );
            if let (Some(cpus), Some(test_threads)) = (cpus, test_threads)
                && cpus < TUNED_CPUS
            {
                assert!(
                    at_once * test_threads <= cpus,
                    "cpus={cpus}: {at_once} * {test_threads} oversubscribes"
                );
            }
        }
    }

    #[test]
    fn concurrency_respects_environment_overrides() {
        if env::var_os(CONCURRENCY_CHILD).is_some() {
            let cpus = env::var("XTASK_TESTRUN_CPUS")
                .ok()
                .and_then(|value| value.parse().ok());
            match concurrency(cpus) {
                Ok((at_once, threads)) => {
                    let threads = threads.map_or_else(|| "none".to_string(), |n| n.to_string());
                    eprintln!("concurrency={at_once},{threads}");
                }
                Err(problem) => eprintln!("error={}", problem.0),
            }
            return;
        }
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("4")),
                (AT_ONCE_OVERRIDE, Some("5")),
                (THREADS, None),
            ]),
            Ok((5, Some(1)))
        );
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("4")),
                (AT_ONCE_OVERRIDE, Some("1")),
                (THREADS, None),
            ]),
            Ok((1, Some(4)))
        );
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("4")),
                (AT_ONCE_OVERRIDE, None),
                (THREADS, Some("7")),
            ]),
            Ok((2, Some(7)))
        );
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("4")),
                (AT_ONCE_OVERRIDE, Some("3")),
                (THREADS, Some("5")),
            ]),
            Ok((3, Some(5)))
        );
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("16")),
                (AT_ONCE_OVERRIDE, Some("2")),
                (THREADS, Some("3")),
            ]),
            Ok((2, Some(3)))
        );
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("4")),
                (AT_ONCE_OVERRIDE, None),
                (THREADS, Some("0")),
            ]),
            Ok((2, None))
        );
        assert_eq!(
            run_concurrency_child(&[
                ("XTASK_TESTRUN_CPUS", Some("4")),
                (AT_ONCE_OVERRIDE, Some("0")),
                (THREADS, None),
            ]),
            Err(format!("{AT_ONCE_OVERRIDE} must be a number above 0"))
        );
    }

    #[test]
    fn a_listing_gives_the_function_of_each_test() {
        let output = "one: test\nmodule::two: test\nbench: benchmark\n\n2 tests, 1 benchmark\n";
        assert_eq!(listed(output), ["one", "two"]);
    }

    /// A directory of its own for a test, empty, in the system's temporary
    /// directory, with `files` in it.
    fn tree(name: &str, files: &[&str]) -> PathBuf {
        let root = env::temp_dir().join(format!("xtask-testrun-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        root
    }

    #[test]
    fn a_declaration_names_paths_in_the_tree_over_its_lines() {
        let root = tree("declares", &["SPEC.md", "harness/journey/1.sh"]);
        let source = root.join("test.rs");
        let declared = |text: &str| {
            fs::write(&source, text).unwrap();
            declaration(&root, &source)
        };
        assert_eq!(
            declared(
                "//! Tests.\n//!\n//! Its tests read `SPEC.md` and\n//! `harness/journey/`.\n\nfn main() {}\n"
            ),
            Ok(Declared::Paths(vec![
                "SPEC.md".to_string(),
                "harness/journey/".to_string()
            ]))
        );
        assert_eq!(declared("fn main() {}\n"), Ok(Declared::Paths(Vec::new())));
        assert_eq!(
            declared("//! Reads `nothing` that a declaration says.\n"),
            Ok(Declared::Paths(Vec::new()))
        );
        assert_eq!(
            declared("//! Its tests read the whole tree.\n"),
            Ok(Declared::Tree)
        );
        assert_eq!(
            declared("//! Its tests read the whole tree, because they run\n//! `cargo`.\n"),
            Ok(Declared::Tree)
        );
        for wrong in [
            "//! Its tests read `harness/journey`.\n",
            "//! Its tests read `SPEC.md/`.\n",
            "//! Its tests read `../SPEC.md`.\n",
            "//! Its tests read `missing.md`.\n",
            "//! Its tests read `SPEC.md`\nfn main() {}\n",
            "//! Its tests read nothing named.\n",
            "//! Its tests read `SPEC.md`.\n//! Its tests read `SPEC.md`.\n",
        ] {
            assert!(declared(wrong).is_err(), "{wrong}");
        }
        // `confine` would allow what the link names, which the digest skips.
        std::os::unix::fs::symlink(root.join("harness"), root.join("linked")).unwrap();
        for through in ["linked/", "linked/journey/1.sh"] {
            let text = format!("//! Its tests read `{through}`.\n");
            assert!(declared(&text).is_err(), "{through}");
        }
    }

    #[test]
    fn scratch_temp_is_created_beside_a_tree_under_temp_dir_and_removed_on_drop() {
        let inside = tree("scratch-temp", &["Cargo.toml"]);
        let created = ScratchTemp::for_tree(&inside).unwrap();
        let path = created.as_ref().expect("tree is under temp_dir").0.clone();
        assert!(path.is_dir());
        assert_ne!(path, fs::canonicalize(&inside).unwrap());
        assert_eq!(
            path.parent(),
            fs::canonicalize(env::temp_dir()).ok().as_deref()
        );
        drop(created);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&inside);
        // Outside temp_dir, no scratch directory is needed.
        assert!(ScratchTemp::for_tree(Path::new("/")).unwrap().is_none());
    }

    #[test]
    fn target_build_selects_skips_doc_tests_and_keeps_selected_targets() {
        let package = Package {
            name: "demo".to_string(),
            directory: PathBuf::from("/p"),
            fake: false,
            built_from: Vec::new(),
            tested_with: Vec::new(),
            guest_programs: Vec::new(),
            programs: vec![
                Part {
                    selects: vec!["--lib".to_string()],
                    source: Some(PathBuf::from("/p/src/lib.rs")),
                    needs_feature: false,
                },
                Part {
                    selects: vec!["--test".to_string(), "spec".to_string()],
                    source: Some(PathBuf::from("/p/tests/spec.rs")),
                    needs_feature: false,
                },
                Part {
                    selects: vec!["--doc".to_string()],
                    source: None,
                    needs_feature: false,
                },
            ],
        };
        assert_eq!(target_build_selects(&package), ["--lib", "--test", "spec"]);

        let doc_only = Package {
            programs: vec![Part {
                selects: vec!["--doc".to_string()],
                source: None,
                needs_feature: false,
            }],
            ..package
        };
        assert!(target_build_selects(&doc_only).is_empty());
    }

    #[test]
    fn t2_threads_scales_to_memory_ceiling_and_places() {
        const GIB: u64 = 1 << 30;
        let job = 8 * GIB;
        // 30 GiB Linux machine inside app-t3code-agents.slice (MemoryHigh 26.26 GB).
        assert_eq!(t2_threads(Some(16), Some(26_263_302_144), job, 2, None), 8);
        // 30.46 GiB Linux machine outside the slice.
        assert_eq!(
            t2_threads(Some(16), Some(31_939_212 * 1024), job, 2, None),
            10
        );
        // 16 GiB 4-CPU GitHub runner is CPU-bound at 4.
        assert_eq!(t2_threads(Some(4), Some(16 * GIB), job, 2, None), 4);
        // 8 GiB (~7.7 GiB usable) 4-CPU boat.dev sandbox.
        assert_eq!(t2_threads(Some(4), Some(7_900 << 20), job, 2, None), 2);
        // Large host is still capped by the 8 GiB per-job limit.
        assert_eq!(t2_threads(Some(32), Some(128 * GIB), job, 2, None), 10);
        // Tight test slice scales down to 1 thread for 2 places and 2 for 1 place.
        assert_eq!(t2_threads(Some(16), Some(3 * GIB), job, 2, None), 1);
        assert_eq!(t2_threads(Some(16), Some(3 * GIB), job, 1, None), 2);
        // Unknown ceiling (e.g., macOS) uses the per-job limit capped by CPUs.
        assert_eq!(t2_threads(Some(12), None, job, 2, None), 10);
        assert_eq!(t2_threads(Some(4), None, job, 2, None), 4);
        // Explicit lower RUST_TEST_THREADS is honored; higher values stay capped.
        assert_eq!(
            t2_threads(
                Some(16),
                Some(26_263_302_144),
                job,
                2,
                Some(OsStr::new("3"))
            ),
            3
        );
        assert_eq!(
            t2_threads(
                Some(16),
                Some(26_263_302_144),
                job,
                2,
                Some(OsStr::new("16"))
            ),
            8
        );
        assert_eq!(
            t2_threads(
                Some(16),
                Some(26_263_302_144),
                job,
                2,
                Some(OsStr::new("0"))
            ),
            8
        );
    }

    #[test]
    fn phases_saturating_sub_computes_compile_and_run_deltas() {
        let earlier = Phases {
            compile: Duration::from_millis(120),
            run: Duration::from_millis(250),
        };
        let later = Phases {
            compile: Duration::from_millis(400),
            run: Duration::from_millis(900),
        };
        assert_eq!(
            later.saturating_sub(earlier),
            Phases {
                compile: Duration::from_millis(280),
                run: Duration::from_millis(650),
            }
        );
        assert_eq!(earlier.saturating_sub(later), Phases::default());
    }

    #[test]
    fn worktree_readable_allows_wrapper_only_when_worktree_config_exists() {
        let root = tree("worktree-readable", &["Cargo.toml"]);
        assert_eq!(worktree_readable(&root), None);
        let config = root.join(WORKTREE_CONFIG);
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "[build]\n").unwrap();
        assert_eq!(worktree_readable(&root), Some(WORKTREE_CARGO));
        let _ = fs::remove_dir_all(&root);
    }
}
