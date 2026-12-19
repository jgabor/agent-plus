//! Builds each package's tests, runs their test programs a few at a time, and
//! keeps the result of every test by name, and the seconds of each test
//! program and its tests.

use crate::gate::T2_PACKAGE;
use crate::ledger::{Program, Tests};
use crate::lock::{self, Hold};
use crate::workspace::{self, Package};
use crate::{Problem, limit};
use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::iter::Peekable;
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::slice::Iter;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Instant;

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
/// The shell script that runs each job's `cargo test`, which are its
/// arguments, under umask 002. Ubuntu and Fedora give their users that umask,
/// and others 022, so every host runs the tests under 002, and a test that
/// assumes 022 fails on every host, not just on some.
const UNDER_UMASK: &str = "umask 002 && exec \"$@\"";
/// What cargo's run of the doc tests is called among a package's programs.
const DOC_TESTS: &str = "doc-tests";
/// What libtest adds to a test's name in its line for some tests.
const MODES: [&str; 3] = [" - should panic", " - compile fail", " - compile"];

/// Every test program that this process's runs ran, for the ledger.
static PROGRAMS: Mutex<Vec<Program>> = Mutex::new(Vec::new());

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
            all_passed: true,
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
    run_selected(root, hold, &|_| true, &|_| false)
}

/// Runs the tests of each package that `runs` takes, and lists those of each
/// other package that `lists` takes, as `list` says.
pub fn run_selected(
    root: &Path,
    hold: &mut Hold,
    runs: &dyn Fn(&str) -> bool,
    lists: &dyn Fn(&str) -> bool,
) -> Result<Results, Problem> {
    let mut results = Results {
        by_test: HashMap::new(),
        all_passed: true,
    };
    let (ran, rest): (Vec<Package>, Vec<Package>) = workspace::packages(root)?
        .into_iter()
        .partition(|package| runs(&package.name));
    let listed: Vec<Package> = (rest.into_iter())
        .filter(|package| lists(&package.name))
        .collect();
    run_packages(root, &ran, &listed, hold, &mut results)?;
    Ok(results)
}

/// Runs the package's programs, and says whether its tests passed.
pub fn run_package(
    root: &Path,
    package: Package,
    hold: &mut Hold,
    results: &mut Results,
) -> Result<bool, Problem> {
    run_packages(root, &[package], &[], hold, results)
}

/// One `cargo test` of a run: a package's build, or one part of its tests.
struct Job<'a> {
    package: &'a str,
    selects: &'a [String],
}

/// Builds each package's tests, one package after another, and then runs the
/// parts of their tests, up to `at_once` at a time (scaled to the available
/// CPUs, up to `AT_ONCE`), except `t2`, which runs after the other packages,
/// one program at a time, with `RUST_TEST_THREADS` capped to the memory budget
/// (`t2_threads`). Each is a `cargo test --package` of its own, so that no
/// package is built with another's features. Says whether they all passed. A
/// part that fails leaves the others to finish, and a package that doesn't
/// build runs no part.
///
/// Each package of `listed` is built too, and runs no test, as `list` says.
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
    let build = [BUILD.to_string()];
    let mut passed = true;
    let mut jobs = Vec::new();
    let mut t2_jobs = Vec::new();
    for package in packages {
        hold.between()?;
        let job = Job {
            package: &package.name,
            selects: &build,
        };
        let built = watch(spawn(root, &job, hold, threads)?, threads)?.passed;
        if built {
            let target = if package.name == T2_PACKAGE {
                &mut t2_jobs
            } else {
                &mut jobs
            };
            target.extend(package.programs.iter().map(|selects| Job {
                package: &package.name,
                selects,
            }));
        } else {
            passed = false;
            results.all_passed = false;
        }
    }
    for package in listed {
        hold.between()?;
        let job = Job {
            package: &package.name,
            selects: &build,
        };
        let built = watch(spawn(root, &job, hold, threads)?, threads)?.passed;
        let tests = if built {
            list(root, &package.name, hold)?
        } else {
            None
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
/// recording outcomes into `results`, `passed`, `ran`, and `problem`.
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
    let (sender, receiver) = channel();
    let mut waiting = jobs.iter().peekable();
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
            )
        {
            *problem = Some(e);
        }
        if running == 0 {
            break;
        }
        let (package, ended) = receiver.recv().expect("each job sends once");
        running -= 1;
        match ended {
            Ok(ended) => {
                *passed &= ended.passed;
                ran.extend(results.record(&package, ended));
            }
            Err(e) => {
                *passed = false;
                results.all_passed = false;
                problem.get_or_insert(e);
            }
        }
    }
}

/// Starts waiting jobs until `at_once` run, or until work waits for the
/// hold while a job runs. Each runs `threads` tests at once.
fn start(
    root: &Path,
    hold: &mut Hold,
    (at_once, threads): (usize, Option<usize>),
    waiting: &mut Peekable<Iter<Job>>,
    running: &mut usize,
    sender: &Sender<(String, Result<Ended, Problem>)>,
) -> Result<(), Problem> {
    while *running < at_once && waiting.peek().is_some() {
        if *running == 0 {
            hold.between()?;
        } else if hold.waits()? {
            return Ok(());
        }
        let job = waiting.next().expect("a job waits");
        let child = spawn(root, job, hold, threads)?;
        let package = job.package.to_string();
        let sender = sender.clone();
        thread::spawn(move || {
            let ended = watch(child, threads);
            let _ = sender.send((package, ended));
        });
        *running += 1;
    }
    Ok(())
}

/// Starts the job's `cargo test`, under `UNDER_UMASK`. `CC` and `CXX` point
/// at a program that fails, as in the gate, and the job has a scratch home.
/// The job's build and tests share one memory limit, and a test that goes
/// over it is killed, which fails the run. In a merge, our input is the pipe
/// to the supervisor, which the tests mustn't reach. Each test program runs
/// `threads` tests at once.
fn spawn(root: &Path, job: &Job, hold: &Hold, threads: Option<usize>) -> Result<Child, Problem> {
    let mut arguments = vec![
        "-c",
        UNDER_UMASK,
        "sh",
        "cargo",
        "test",
        "--package",
        job.package,
        "--locked",
        "--no-fail-fast",
    ];
    arguments.extend(job.selects.iter().map(String::as_str));
    let mut command = limit::scope("sh", &arguments, None)?;
    command
        .current_dir(root)
        .env("CC", "false")
        .env("CXX", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(threads) = threads {
        command.env(THREADS, threads.to_string());
    }
    hold.pass_to(&mut command);
    scratch_home(root, &mut command)?;
    command
        .spawn()
        .map_err(|e| limit::couldnt_start(&command, e))
}

/// The function of each test of `package` that a run would run: each that
/// `cargo test -- --list` lists, but those that `--ignored` lists too. A run
/// runs the tests of a package only when it, or something it reads, differs
/// from the base, whose proof ran them and passed. So a package that didn't
/// run counts each of these as passed, and its spec count is a run's. Says
/// nothing if a listing failed.
fn list(root: &Path, package: &str, hold: &Hold) -> Result<Option<Vec<String>>, Problem> {
    let mut listings = Vec::new();
    for selects in [&["--", "--list"][..], &["--", "--list", "--ignored"]] {
        let selects: Vec<String> = selects.iter().map(|word| word.to_string()).collect();
        let job = Job {
            package,
            selects: &selects,
        };
        let output = spawn(root, &job, hold, None)?
            .wait_with_output()
            .map_err(|e| Problem(format!("couldn't wait for `cargo test`: {e}")))?;
        let _ = io::stderr().lock().write_all(&output.stderr);
        if !output.status.success() {
            return Ok(None);
        }
        listings.push(listed(&String::from_utf8_lossy(&output.stdout)));
    }
    let ignored = listings.pop().expect("two listings");
    let mut tests = listings.pop().expect("two listings");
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
        AT_ONCE_OVERRIDE, Clock, Outcome, Program, THREADS, TUNED_CPUS, Tests, UNDER_UMASK, assign,
        concurrency, default_at_once, function_of, listed, parse_result, program_of, show,
        t2_threads, threads,
    };
    use std::env;
    use std::ffi::OsStr;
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
}
