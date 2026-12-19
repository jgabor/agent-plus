//! `cargo xtask gate`: the checks a change must pass.

use crate::lock::Hold;
use crate::workspace::{self, Package, no_cargo};
use crate::{
    Problem, Verdict, accepts, base, bench, floors, ledger, lock, mutation, nightly, score, spec,
    testrun,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::{env, fs, io};

struct Check {
    name: &'static str,
    args: &'static [&'static str],
}

const CHECKS: &[Check] = &[
    Check {
        name: "lint",
        args: &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--locked",
            "--",
            "-D",
            "warnings",
        ],
    },
    // Lints the code that only macOS builds, which needn't link, so Linux
    // can check it.
    Check {
        name: "lint-macos",
        args: &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--locked",
            "--target",
            MACOS,
            "--",
            "-D",
            "warnings",
        ],
    },
];

/// The target that `lint-macos` checks.
const MACOS: &str = "aarch64-apple-darwin";

/// The package that holds the T1 checks.
const T1_PACKAGE: &str = "t1";

/// The package that holds the T2 checks.
pub const T2_PACKAGE: &str = "t2";

/// What an adapter change touches, as HARNESS.md lists it: the adapters, how
/// a harness release is fetched and locked, the T2 checks and the fake model
/// they talk to, and the guest that a harness runs on.
const ADAPTER_PATHS: [&str; 6] = [
    "crates/ap/src/adapter/",
    "crates/ap/src/lock.rs",
    "crates/t2/",
    "crates/fake-upstream/",
    "guest/os/",
    "guest/kernel/",
];

/// The guest's code. Its own files for one harness are adapter paths too, and
/// T1 tests the rest with the fake harness.
const GUEST_CODE: &str = "crates/guest/src/";

/// The checks that a published layer's pin holds what this tree builds, each
/// as its package, its test program, and its name. A PR's pin can go stale
/// in its rebase, when another PR changed what the layer is built from, so
/// the tests start with these, and stop if one fails. The rest of the tests
/// run them again.
const PINS: [[&str; 3]; 1] = [[
    "erofs",
    "round_trip",
    "the_pinned_compositor_layer_holds_the_compositor_built_here",
]];

/// The documents that the `docs` check reads, beside the task briefs.
const DOCUMENTS: [&str; 4] = ["SPEC.md", "README.md", "HARNESS.md", "AGENTS.md"];

/// The directory of the task briefs, whose Markdown files the `docs` check
/// reads too.
const BRIEFS: &str = "harness/tasks";

/// The directory of standalone Rust test fixtures, checked by `rustfmt`
/// during `format`, except for those under `UNFORMATTED_FIXTURES`.
const FIXTURES: &str = "xtask/tests/fixtures";
const UNFORMATTED_FIXTURES: &str = "unformatted";

/// The most columns that a line of prose in a document may take.
const WIDTH: usize = 80;

/// Workspace packages whose tests run only on Linux, so `macos-tests` skips
/// them.
const LINUX_ONLY_PACKAGES: [&str; 4] = ["t1", "t2", "compositor", "guest"];

/// Helpers in `xtask/tests/merge/` that run a full proof, which builds `ap`
/// for musl unless the test uses `standing_in` or `STAND_IN_PROOF`.
const MERGE_FULL_PROOF_HELPERS: [&str; 11] = [
    "assert_merged",
    "assert_prepared",
    "assert_left_prepared",
    "assert_merged_after",
    "merge_running",
    "land_running",
    "merge_killed",
    "prepare_held",
    "merge_ten_during",
    "during",
    "during_with",
];

/// Musl target triples whose builds or artifacts only work on Linux hosts.
const MUSL_TRIPLES: [&str; 2] = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"];

/// What a merge already knows, which changes how the tests run. A merge
/// compares each level of its stack with the level below it itself, so the
/// gate leaves that, and saying how it ended, to the merge.
pub struct Merging<'a> {
    /// Hears the name of a slow check as it starts.
    pub starting: &'a dyn Fn(&str),
    /// The base's record, when nothing that a test reads changed since it, so
    /// that no test runs and its spec counts stand.
    pub untested: Option<&'a ledger::Record>,
    /// The commit that holds the base's record, which the change runs from, as
    /// the tests see it. With none, every package's tests run.
    pub since: Option<&'a str>,
}

/// What the tests earned: the tree's spec score, and the results that earned
/// it, which a merge scores each level below the top of its stack with. A
/// gate that ran no test has no results.
pub struct Tested {
    pub score: score::Score,
    pub results: Option<testrun::Results>,
    /// The packages whose tests ran, in the workspace's order and `t2` last,
    /// when some didn't.
    pub ran: Option<Vec<String>>,
    /// Each test program that passed, or kept its result from the base's
    /// proof, with its digests, for the record.
    pub binaries: Vec<ledger::Binary>,
}

/// The checks that failed, in the order they ran.
pub type Failed = Vec<&'static str>;

pub fn verdict(failed: &Failed) -> Verdict {
    if failed.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail
    }
}

/// Says how the gate ended.
pub fn conclude(failed: &Failed) {
    let word = match verdict(failed) {
        Verdict::Pass => "pass",
        Verdict::Fail => "fail",
    };
    println!("gate: {word}");
}

pub fn run() -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let mut hold = lock::testing(&root)?;
    let (failed, _) = check(&root, &mut hold, None)?;
    Ok(verdict(&failed))
}

/// Runs every check, and returns those that failed and what the tests
/// earned. A T2 check that didn't run earns nothing. A spec finding that needs
/// no test result, or a stale pin, stops it before the tests, with no score.
pub fn check(
    root: &Path,
    hold: &mut Hold,
    merging: Option<&Merging>,
) -> Result<(Failed, Option<Tested>), Problem> {
    require_tools(root)?;
    let mut failed = Failed::new();
    let findings = floors::check(root)?;
    for finding in &findings {
        eprintln!("floor: {finding}");
    }
    record("floors", findings.is_empty(), &mut failed);
    let findings = documents(root)?;
    for finding in &findings {
        eprintln!("docs: {finding}");
    }
    record("docs", findings.is_empty(), &mut failed);
    let findings = macos_tests(root)?;
    for finding in &findings {
        eprintln!("macos-tests: {finding}");
    }
    record("macos-tests", findings.is_empty(), &mut failed);
    let passed = shell(root)?;
    record("shell", passed, &mut failed);
    let workspace_formatted = cargo_passes(root, &["fmt", "--all", "--check"])?;
    let fixtures_ok = fixtures_formatted(root)?;
    record("format", workspace_formatted && fixtures_ok, &mut failed);
    for check in CHECKS {
        let passed = cargo_passes(root, check.args)?;
        record(check.name, passed, &mut failed);
    }
    // No test result can change these findings, so the tests don't start.
    let early = score::before_tests(root)?;
    let tested = if !early.findings.is_empty() {
        score::report_findings(&early);
        record("spec", false, &mut failed);
        None
    } else if let Some(base) = merging.and_then(|merging| merging.untested) {
        println!("skip tests");
        eprintln!(
            "tests: nothing a test reads changed since the base's record, so no test ran, and the record keeps that record's spec counts. HARNESS.md says what no test reads"
        );
        let score = score::Score {
            proven: base.proven,
            ..early
        };
        Some(Tested {
            score,
            results: None,
            ran: None,
            binaries: base.binaries.clone(),
        })
    } else {
        test(root, hold, merging, &mut failed)?
    };
    if let Some(tested) = &tested {
        score::report_findings(&tested.score);
        record("spec", tested.score.findings.is_empty(), &mut failed);
    }
    if merging.is_none() {
        if let Some(tested) = &tested {
            compare_with_base(root, &tested.score, &mut failed)?;
        }
        conclude(&failed);
    }
    Ok((failed, tested))
}

/// Runs the tests, and returns what they earn, or nothing if a check of a pin
/// failed.
fn test(
    root: &Path,
    hold: &mut Hold,
    merging: Option<&Merging>,
    failed: &mut Failed,
) -> Result<Option<Tested>, Problem> {
    if let Some(merging) = merging {
        (merging.starting)("tests");
    }
    let packages = workspace::packages(root)?;
    if !pins_hold(root, hold, &packages, failed)? {
        eprintln!("pins: a check of a published layer's pin failed, so no other test ran");
        return Ok(None);
    }
    let base = match merging {
        Some(merging) => merging.since.map(str::to_string),
        None => base::find(root)?,
    };
    // T2 runs by a rule of its own, for an adapter change.
    let (ran, skipped) = selected(root, &packages, base.as_deref())?;
    let ran: Vec<&Package> = (ran.into_iter())
        .filter(|package| package.name != T2_PACKAGE)
        .collect();
    let skipped: Vec<&Package> = (skipped.into_iter())
        .filter(|package| package.name != T2_PACKAGE)
        .collect();
    for package in &skipped {
        println!("skip tests {}", package.name);
        eprintln!(
            "tests: neither {} nor what its tests read differs from the base, so its tests didn't run. HARNESS.md says what they read",
            package.name
        );
    }
    let runs: HashSet<&str> = ran.iter().map(|package| package.name.as_str()).collect();
    let mut lists = HashSet::new();
    for package in &skipped {
        // xtask's checks and a fake's earn no score.
        if package.name != XTASK && !package.fake && has_checks(package)? {
            lists.insert(package.name.as_str());
        }
    }
    let proof = match &base {
        Some(commit) if !outside_the_ledger(root, commit)?.is_empty() => {
            ledger::newest(root, commit)?
        }
        _ => None,
    };
    hold.between()?;
    let plan = testrun::Plan {
        base: proof.as_ref().map_or(&[], |record| &record.binaries),
        confine: testrun::confine(root, &packages)?,
    };
    let kept = Kept::guest(root)?;
    for kept in &kept {
        kept.copy(Side::Tree);
    }
    let mut results = testrun::run_selected(
        root,
        hold,
        &|name| runs.contains(name),
        &|name| lists.contains(name),
        Some(&plan),
    )?;
    for kept in &kept {
        kept.copy(Side::Store);
    }
    if let Some(record) = &proof {
        for binary in &results.reused {
            println!("reuse tests {} {}", binary.package, binary.name);
            eprintln!(
                "tests: {} {} and what it reads are as they were in the proof of {}, so it didn't run, and keeps the result it had there",
                binary.package, binary.name, record.commit
            );
        }
    }
    record("tests", results.all_passed(), failed);
    // A package whose tests didn't run keeps its entries from the base's
    // record, because nothing that its tests read changed.
    let mut binaries = std::mem::take(&mut results.binaries);
    if let Some(record) = &proof {
        binaries.extend(
            (record.binaries.iter())
                .filter(|binary| !runs.contains(binary.package.as_str()))
                .cloned(),
        );
    }
    let left_some_out = !skipped.is_empty();
    let mut ran: Vec<String> = (ran.into_iter())
        .map(|package| package.name.clone())
        .collect();
    if let Some(t2) = (packages.into_iter()).find(|package| package.name == T2_PACKAGE)
        && test_t2(root, t2, hold, merging, &mut results, failed)?
    {
        ran.push(T2_PACKAGE.to_string());
    }
    let score = score::compute(root, &results)?;
    Ok(Some(Tested {
        score,
        results: Some(results),
        ran: left_some_out.then_some(ran),
        binaries,
    }))
}

/// Runs the test programs of `t2` that the change can affect, records `t2`,
/// and says whether it ran. A program for a harness that the change can't
/// affect is left out, and the rest of `t2` runs.
fn test_t2(
    root: &Path,
    mut t2: Package,
    hold: &mut Hold,
    merging: Option<&Merging>,
    results: &mut testrun::Results,
    failed: &mut Failed,
) -> Result<bool, Problem> {
    let harnesses: Vec<&str> = t2
        .programs
        .iter()
        .filter_map(|p| harness_of(&p.selects))
        .collect();
    let Some(affected) = affected_harnesses(root, &harnesses)? else {
        println!("skip t2");
        eprintln!("t2: no change touches an adapter path, so T2 didn't run. HARNESS.md lists them");
        return Ok(false);
    };
    let left_out: Vec<String> = harnesses
        .iter()
        .filter(|harness| !affected.contains(*harness))
        .map(|harness| harness.to_string())
        .collect();
    if !left_out.is_empty() {
        eprintln!(
            "t2: left out {}, because the change touches no adapter path that the harnesses share, and none of {} own files",
            series(&left_out),
            if left_out.len() == 1 { "its" } else { "their" },
        );
        t2.programs.retain(|program| {
            harness_of(&program.selects)
                .is_none_or(|harness| !left_out.iter().any(|each| each == harness))
        });
    }
    if let Some(merging) = merging {
        (merging.starting)(T2_PACKAGE);
    }
    let kept = Kept::harnesses(root)?;
    for kept in &kept {
        kept.copy(Side::Tree);
    }
    let passed = testrun::run_package(root, t2, hold, results)?;
    for kept in &kept {
        kept.copy(Side::Store);
    }
    record("t2", passed, failed);
    Ok(true)
}

/// The harness that a test program of `t2` checks: the name of an
/// integration test, such as `claude` for `crates/t2/tests/claude.rs`.
fn harness_of(program: &[String]) -> Option<&str> {
    match program {
        [select, name] if select == "--test" => Some(name),
        _ => None,
    }
}

/// Names as a list in a sentence, such as `a, b, and c`.
fn series(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// Whether a package has a check, which a spec comment quotes.
fn has_checks(package: &Package) -> Result<bool, Problem> {
    for file in score::rust_files(&package.directory)? {
        let source = fs::read_to_string(&file)
            .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
        if !score::quotes_in(&source).is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Runs each check in `PINS` whose package the workspace has, and records
/// `pins` if one ran. Says whether none failed. Waiting work goes first, as
/// before each `cargo test` of a run of the tests.
fn pins_hold(
    root: &Path,
    hold: &mut Hold,
    packages: &[Package],
    failed: &mut Failed,
) -> Result<bool, Problem> {
    let mut held = None;
    for [package, program, test] in PINS {
        if packages.iter().any(|each| each.name == package) {
            hold.between()?;
            let args = [
                "test",
                "--package",
                package,
                "--locked",
                "--test",
                program,
                "--",
                "--exact",
                test,
            ];
            let passed = cargo_passes(root, &args)?;
            held = Some(held.unwrap_or(true) && passed);
        }
    }
    if let Some(held) = held {
        record("pins", held, failed);
    }
    Ok(held != Some(false))
}

/// Every path that differs from `commit` in the working tree, plus untracked
/// non-ignored paths, alongside the set of those that are untracked.
fn changed_paths(root: &Path, commit: &str) -> Result<(Vec<String>, HashSet<String>), Problem> {
    let diffed = base::git_text(
        root,
        &["diff", "--name-only", "--no-renames", "-z", commit, "--"],
    )?;
    let untracked = base::git_text(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut untracked_set = HashSet::new();
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for path in diffed.split('\0').filter(|p| !p.is_empty()) {
        if seen.insert(path) {
            paths.push(path.to_string());
        }
    }
    for path in untracked.split('\0').filter(|p| !p.is_empty()) {
        untracked_set.insert(path.to_string());
        if seen.insert(path) {
            paths.push(path.to_string());
        }
    }
    Ok((paths, untracked_set))
}

/// Which of `harnesses` the change can affect, or none if the tree, with its
/// untracked files, differs from its base on no adapter path. An adapter path
/// is one under `ADAPTER_PATHS`, each a file or a directory that ends in `/`,
/// or a harness's own file under `GUEST_CODE`. A harness's own file is one
/// whose name without its extension, or a directory it is in, is named for
/// the harness. It affects only that harness, and any other adapter path
/// affects them all. A tree with no base, or one that differs from it only in
/// the ledger, where an earlier attempt at a record may be, is `main` as it
/// is, which T2 checks too.
fn affected_harnesses<'a>(
    root: &Path,
    harnesses: &[&'a str],
) -> Result<Option<HashSet<&'a str>>, Problem> {
    let every = || Some(harnesses.iter().copied().collect());
    let paths = match base::find(root)? {
        Some(commit) => outside_the_ledger(root, &commit)?,
        None => Vec::new(),
    };
    if paths.is_empty() {
        return Ok(every());
    }
    let mut affected = HashSet::new();
    for path in &paths {
        let named = Path::new(path).with_extension("");
        let own: Vec<&str> = harnesses
            .iter()
            .copied()
            .filter(|harness| named.iter().any(|part| part == *harness))
            .collect();
        let adapter = accepts::covers(&ADAPTER_PATHS, path);
        if adapter && own.is_empty() {
            return Ok(every());
        }
        if adapter || path.starts_with(GUEST_CODE) {
            affected.extend(own);
        }
    }
    Ok((!affected.is_empty()).then_some(affected))
}

/// What differs from `commit`, as `changed_paths` says, but in the ledger,
/// where an earlier attempt at a record may be.
fn outside_the_ledger(root: &Path, commit: &str) -> Result<Vec<String>, Problem> {
    let ledger_prefix = format!("{}/", ledger::DIRECTORY);
    let (paths, _) = changed_paths(root, commit)?;
    Ok((paths.into_iter())
        .filter(|path| !path.starts_with(&ledger_prefix))
        .collect())
}

/// What every package's tests read, each a path or a directory that ends in
/// `/`: what every build reads, and the code that runs the tests and gives
/// them their environment. A change to one runs every package's tests.
pub const EVERY_TEST: [&str; 7] = [
    ".cargo/",
    "Cargo.lock",
    "Cargo.toml",
    "rust-toolchain.toml",
    "xtask/src/limit.rs",
    "xtask/src/testrun.rs",
    "xtask/src/workspace.rs",
];

/// The package whose code names every other package, and paths in each, as
/// what its checks read. So only Cargo's dependencies count as what its tests
/// read of the other packages, and a change to them alone doesn't run its
/// tests.
const XTASK: &str = "xtask";

/// The packages whose tests run, and those whose tests don't, because neither
/// they nor anything their tests read differ from `base`. With no base, or
/// no change from it but in the ledger, the tree is `main` as it is, and every
/// package runs.
fn selected<'a>(
    root: &Path,
    packages: &'a [Package],
    base: Option<&str>,
) -> Result<(Vec<&'a Package>, Vec<&'a Package>), Problem> {
    let changed = match base {
        Some(commit) => outside_the_ledger(root, commit)?,
        None => Vec::new(),
    };
    if changed.is_empty() {
        return Ok((packages.iter().collect(), Vec::new()));
    }
    let reads = (packages.iter())
        .map(|package| package_reads(root, packages, package))
        .collect::<Result<Vec<_>, _>>()?;
    let (mut ran, mut skipped) = (Vec::new(), Vec::new());
    for (package, tested) in packages
        .iter()
        .zip(tested(root, packages, &reads, &changed))
    {
        if tested {
            ran.push(package);
        } else {
            skipped.push(package);
        }
    }
    Ok((ran, skipped))
}

/// What a package's code names beyond itself: packages, by their place in the
/// workspace, and paths from the root that no package holds.
#[derive(Default)]
struct Named {
    packages: BTreeSet<usize>,
    paths: BTreeSet<String>,
}

/// What a package's code names: in every file, and in the files that its
/// library and binaries are built from, which are those outside its `tests/`,
/// `benches/`, and `examples/`.
#[derive(Default)]
struct Reads {
    all: Named,
    built: Named,
}

/// Finds what a package's code names, from each string in its Rust files: a
/// workspace package's name, as a test passes to `cargo build`, or a path. A
/// string is a path from the root, from the package, and from its file's
/// directory, after any leading `/`, as `concat!` puts one after a directory,
/// and after each `..`, if it has a `/` or a `.`. A path in the package
/// itself names nothing, and nor does the root, where every test starts.
/// xtask names no package, as `XTASK` says.
fn package_reads(root: &Path, packages: &[Package], package: &Package) -> Result<Reads, Problem> {
    let mut reads = Reads::default();
    let own = packages.iter().position(|each| each.name == package.name);
    for file in score::rust_files(&package.directory)? {
        let source = fs::read_to_string(&file)
            .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
        let first = file
            .strip_prefix(&package.directory)
            .ok()
            .and_then(|path| path.components().next());
        let built = !first.is_some_and(|first| {
            ["tests", "benches", "examples"]
                .iter()
                .any(|directory| first.as_os_str() == *directory)
        });
        let directories = [root, &package.directory, file.parent().unwrap_or(root)];
        for token in tokenize(&source) {
            let TokenKind::String(string) = token.kind else {
                continue;
            };
            if string.is_empty() || string.contains(char::is_whitespace) {
                continue;
            }
            let mut named = Named::default();
            if let Some(index) = packages.iter().position(|each| each.name == string) {
                named.packages.insert(index);
            }
            let string = string.trim_start_matches('/');
            // Code names many things with a word, so one with no `/` or `.`
            // names no path.
            let directories = if string.contains(['/', '.']) {
                &directories[..]
            } else {
                &[]
            };
            for directory in directories {
                let Some(path) = from_root(root, &directory.join(string)) else {
                    continue;
                };
                // A package's own directory is in it.
                match owner_package(packages, root, &format!("{path}/")) {
                    Some((index, _)) => named.packages.insert(index),
                    None => named.paths.insert(path),
                };
            }
            if let Some(own) = own {
                named.packages.remove(&own);
            }
            if package.name == XTASK {
                named.packages.clear();
            }
            let into = [Some(&mut reads.all), built.then_some(&mut reads.built)];
            for into in into.into_iter().flatten() {
                into.packages.extend(named.packages.iter().copied());
                into.paths.extend(named.paths.iter().cloned());
            }
        }
    }
    // What its test programs declare that they read, which no string names,
    // even a path that the tree no longer has. A declaration that can't be
    // read is in a file that changed since a base that passed, and that file
    // is the package's own.
    for part in &package.programs {
        let Some(Ok(testrun::Declared::Paths(paths))) =
            (part.source.as_ref()).map(|source| testrun::declared(source))
        else {
            continue;
        };
        for path in paths {
            let path = path.trim_end_matches('/');
            let owner = owner_package(packages, root, &format!("{path}/")).map(|(index, _)| index);
            let under = (packages.iter().enumerate())
                .filter(|(_, each)| {
                    (each.directory.strip_prefix(root)).is_ok_and(|place| place.starts_with(path))
                })
                .map(|(index, _)| index);
            for index in under.chain(owner) {
                if Some(index) != own {
                    reads.all.packages.insert(index);
                }
            }
            if owner.is_none() {
                reads.all.paths.insert(path.to_string());
            }
        }
    }
    Ok(reads)
}

/// `path` from `root`, with each `.` and `..` taken, when it is inside the
/// root and isn't the root.
fn from_root(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts: Vec<&str> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether each package's tests read a changed path, each from the root.
/// They read what every build reads; the packages that they are built with,
/// as Cargo's dependencies say; what the package's own code names; and what
/// the code that each package they read is built from names, with what that
/// package is built from. A path names itself, and each path under it.
fn tested(root: &Path, packages: &[Package], reads: &[Reads], changed: &[String]) -> Vec<bool> {
    let place = |name: &String| packages.iter().position(|each| &each.name == name);
    let owners: Vec<Option<usize>> = (changed.iter())
        .map(|path| owner_package(packages, root, path).map(|(index, _)| index))
        .collect();
    let every = changed
        .iter()
        .any(|path| accepts::covers(&EVERY_TEST, path));
    (0..packages.len())
        .map(|at| {
            let mut reached = BTreeSet::from([at]);
            reached.extend(packages[at].tested_with.iter().filter_map(place));
            reached.extend(reads[at].all.packages.iter().copied());
            let mut paths: BTreeSet<&String> = reads[at].all.paths.iter().collect();
            let mut pending: Vec<usize> = reached.iter().copied().filter(|&q| q != at).collect();
            while let Some(next) = pending.pop() {
                paths.extend(&reads[next].built.paths);
                let more = (packages[next].built_from.iter().filter_map(place))
                    .chain(reads[next].built.packages.iter().copied());
                for package in more {
                    if reached.insert(package) {
                        pending.push(package);
                    }
                }
            }
            let read = |path: &String| {
                paths.iter().any(|read| {
                    path.strip_prefix(read.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
                })
            };
            every
                || (changed.iter().zip(&owners)).any(|(path, owner)| match owner {
                    Some(owner) => reached.contains(owner),
                    None => read(path),
                })
        })
        .collect()
}

fn compare_with_base(
    root: &Path,
    score: &score::Score,
    failed: &mut Failed,
) -> Result<(), Problem> {
    let Some(commit) = base::find(root)? else {
        println!("skip base");
        eprintln!("base: no origin/main in this repository, so nothing was compared");
        return Ok(());
    };
    let floor = ledger::newest(root, &commit)?.map_or(0, |base| base.proven);
    compare_with(root, score, &commit, floor, false, failed)?;
    if score.proven == floor {
        eprintln!(
            "hills: the spec count is level with the base's at {floor}, so the PR body needs a `Hill: none, <reason>` line unless the journey or a budget rises"
        );
    }
    for warning in mutated_without_local_tests(root, &commit)? {
        eprintln!("mutation: {warning}");
    }
    Ok(())
}

/// Warnings for mutated product crates whose non-test `src/` code changed
/// relative to `commit` while tests changed in `t1` or `t2` with no test
/// change in the crate itself.
fn mutated_without_local_tests(root: &Path, commit: &str) -> Result<Vec<String>, Problem> {
    let (paths, untracked) = changed_paths(root, commit)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let packages = workspace::packages(root)?;
    let mut by_package: BTreeMap<usize, Vec<(&str, &str)>> = BTreeMap::new();
    for path in &paths {
        let Some((index, rel)) = owner_package(&packages, root, path) else {
            continue;
        };
        let name = packages[index].name.as_str();
        if name != T1_PACKAGE && name != T2_PACKAGE && !mutation::is_product(name) {
            continue;
        }
        if (rel.starts_with("src/") || rel.starts_with("tests/")) && rel.ends_with(".rs") {
            by_package
                .entry(index)
                .or_default()
                .push((path.as_str(), rel));
        }
    }
    let mut t1_changed = false;
    let mut t2_changed = false;
    for (&index, changed) in &by_package {
        let package = &packages[index];
        if matches!(package.name.as_str(), T1_PACKAGE | T2_PACKAGE) {
            let (_, test_changed) =
                inspect_package_changes(root, commit, package, changed, &untracked, false)?;
            if package.name == T1_PACKAGE {
                t1_changed = test_changed;
            } else {
                t2_changed = test_changed;
            }
        }
    }
    if !t1_changed && !t2_changed {
        return Ok(Vec::new());
    }
    let mut warned = Vec::new();
    for (index, changed) in by_package {
        let package = &packages[index];
        if package.name == T1_PACKAGE || package.name == T2_PACKAGE {
            continue;
        }
        let (src_code_changed, test_changed) =
            inspect_package_changes(root, commit, package, &changed, &untracked, true)?;
        if src_code_changed && !test_changed {
            warned.push(package.name.as_str());
        }
    }
    if warned.is_empty() {
        return Ok(Vec::new());
    }
    warned.sort();
    let tier = match (t1_changed, t2_changed) {
        (true, true) => "`t1` and `t2`",
        (true, false) => "`t1`",
        (false, true) => "`t2`",
        (false, false) => unreachable!(),
    };
    Ok(warned
        .into_iter()
        .map(|name| {
            format!(
                "warning: `{name}` changes `src/` with tests changed in {tier} and none in `{name}`; add a local test so nightly `cargo mutants -p {name}` covers it"
            )
        })
        .collect())
}

/// The most specific workspace package owning `path`, with `path` relative to
/// that package's directory.
fn owner_package<'a>(packages: &[Package], root: &Path, path: &'a str) -> Option<(usize, &'a str)> {
    packages
        .iter()
        .enumerate()
        .filter_map(|(index, package)| path_in_package(package, root, path).map(|rel| (index, rel)))
        .min_by_key(|(_, rel)| rel.len())
}

fn path_in_package<'a>(package: &Package, root: &Path, path: &'a str) -> Option<&'a str> {
    let dir = package.directory.strip_prefix(root).ok()?;
    let dir = dir.to_string_lossy();
    if dir.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(dir.as_ref())?.strip_prefix('/')
    }
}

/// Returns `(src_code_changed, test_changed)` for `package` given its changed
/// `.rs` paths under `src/` and `tests/`. When `check_code` is false, only
/// `test_changed` is computed.
fn inspect_package_changes(
    root: &Path,
    commit: &str,
    package: &Package,
    changed: &[(&str, &str)],
    untracked: &HashSet<String>,
    check_code: bool,
) -> Result<(bool, bool), Problem> {
    let mut src_code_changed = false;
    let mut test_changed = false;
    for &(path, rel) in changed {
        if rel.starts_with("tests/") && root.join(path).is_file() {
            test_changed = true;
            break;
        }
    }
    if test_changed {
        return Ok((false, true));
    }
    let src_changed: Vec<&str> = changed
        .iter()
        .filter(|&&(_, rel)| rel.starts_with("src/"))
        .map(|&(path, _)| path)
        .collect();
    if src_changed.is_empty() {
        return Ok((false, false));
    }
    let src_dir = package.directory.join("src");
    let mut tokenized = Vec::new();
    if src_dir.is_dir() {
        for file in score::rust_files(&src_dir)? {
            let source = fs::read_to_string(&file)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
            tokenized.push((file, tokenize(&source)));
        }
    }
    let (_, test_files) = classify_files(&package.directory, &tokenized);
    let spans_by_path: HashMap<PathBuf, LineSpans> = tokenized
        .into_iter()
        .map(|(file, tokens)| {
            let is_test_file = test_files.contains(&file);
            let spans = file_line_spans(&tokens, is_test_file);
            (file, spans)
        })
        .collect();

    for path in src_changed {
        let full = root.join(path);
        let new_spans = spans_by_path.get(&full);
        if untracked.contains(path) {
            if let Some(spans) = new_spans {
                if check_code && !spans.code.is_empty() {
                    src_code_changed = true;
                }
                if !spans.test.is_empty() {
                    test_changed = true;
                }
            }
            if test_changed {
                return Ok((src_code_changed, true));
            }
            continue;
        }
        let diff = base::git_text(
            root,
            &[
                "diff",
                "-U0",
                "--no-color",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                commit,
                "--",
                path,
            ],
        )?;
        let hunks = parse_diff_hunks(&diff);
        if let Some(spans) = new_spans {
            for &(start, end) in &hunks.new {
                if check_code && spans.overlaps_code(start, end) {
                    src_code_changed = true;
                }
                if spans.overlaps_test(start, end) {
                    test_changed = true;
                }
            }
        }
        if check_code && !src_code_changed && !hunks.old.is_empty() {
            let base_source = base::git_text(root, &["show", &format!("{commit}:{path}")])?;
            let old_spans = file_line_spans(&tokenize(&base_source), test_files.contains(&full));
            if hunks
                .old
                .iter()
                .any(|&(start, end)| old_spans.overlaps_code(start, end))
            {
                src_code_changed = true;
            }
        }
        if test_changed {
            return Ok((src_code_changed, true));
        }
    }
    Ok((src_code_changed, test_changed))
}

type LineRange = (usize, usize);

#[derive(Default)]
struct LineSpans {
    code: Vec<LineRange>,
    test: Vec<LineRange>,
}

impl LineSpans {
    fn overlaps_code(&self, start: usize, end: usize) -> bool {
        overlaps(&self.code, start, end)
    }

    fn overlaps_test(&self, start: usize, end: usize) -> bool {
        overlaps(&self.test, start, end)
    }
}

fn overlaps(ranges: &[LineRange], start: usize, end: usize) -> bool {
    ranges.iter().any(|&(a, b)| a <= end && start <= b)
}

fn file_line_spans(tokens: &[Token], is_test_file: bool) -> LineSpans {
    if is_test_file || has_file_test_cfg(tokens) {
        return if tokens.is_empty() {
            LineSpans::default()
        } else {
            LineSpans {
                code: Vec::new(),
                test: vec![(1, usize::MAX)],
            }
        };
    }
    let mut out = LineSpans::default();
    collect_line_spans(tokens, &mut out);
    out
}

/// Partition top-level and inline-module items into non-test `code` line spans
/// and `test` (`#[test]` / `#[cfg(test)]`) line spans.
fn collect_line_spans(tokens: &[Token], out: &mut LineSpans) {
    if has_file_test_cfg(tokens) {
        if let (Some(first), Some(last)) = (tokens.first(), tokens.last()) {
            out.test.push((first.line, last.line));
        }
        return;
    }
    let mut at = 0;
    while at < tokens.len() {
        if let Some((true, _, next)) = parse_attr(tokens, at) {
            at = next;
            continue;
        }
        let (flags, item_start) = collect_outer_attrs(tokens, at);
        let item_test = flags.is_test || flags.is_test_cfg;
        let after_vis = skip_visibility(tokens, item_start);
        if !item_test
            && tokens.get(after_vis).is_some_and(|t| t.is_ident("mod"))
            && matches!(
                tokens.get(after_vis + 1).map(|t| &t.kind),
                Some(TokenKind::Ident(_))
            )
            && tokens.get(after_vis + 2).is_some_and(|t| t.is_punct('{'))
        {
            let close = matching_delim(tokens, after_vis + 2, '{', '}');
            let body = &tokens[after_vis + 3..close.min(tokens.len())];
            collect_line_spans(body, out);
            at = (close + 1).min(tokens.len()).max(at + 1);
            continue;
        }
        let end = skip_item_or_stmt(tokens, item_start)
            .min(tokens.len())
            .max(at + 1);
        let span = (tokens[at].line, tokens[end - 1].line);
        if item_test {
            out.test.push(span);
        } else {
            out.code.push(span);
        }
        at = end;
    }
}

struct DiffHunks {
    old: Vec<LineRange>,
    new: Vec<LineRange>,
}

/// Parses unified diff hunk headers (`@@ -a[,b] +c[,d] @@`) into 1-based
/// inclusive `(start, end)` line ranges on the old and new sides.
fn parse_diff_hunks(diff: &str) -> DiffHunks {
    let mut old = Vec::new();
    let mut new = Vec::new();
    for line in diff.lines() {
        let Some(rest) = line.strip_prefix("@@ -") else {
            continue;
        };
        let Some((header, _)) = rest.split_once(" @@") else {
            continue;
        };
        let Some((old_part, new_part)) = header.split_once(" +") else {
            continue;
        };
        if let Some(range) = parse_hunk_range(old_part) {
            old.push(range);
        }
        if let Some(range) = parse_hunk_range(new_part) {
            new.push(range);
        }
    }
    DiffHunks { old, new }
}

fn parse_hunk_range(part: &str) -> Option<LineRange> {
    let (start, count) = match part.split_once(',') {
        Some((start, count)) => (start.parse::<usize>().ok()?, count.parse::<usize>().ok()?),
        None => (part.parse::<usize>().ok()?, 1),
    };
    if count == 0 || start == 0 {
        return None;
    }
    Some((start, start.saturating_add(count - 1)))
}

/// Compares a tree's `score` with the commit `below` it, whose spec count is
/// `floor`: no check that `below` has may go, and the count may not fall.
/// `prepare` leaves the fall to the owner, who decides by merging, and lets
/// an exact revert of HEAD remove checks.
pub fn compare_with(
    root: &Path,
    score: &score::Score,
    below: &str,
    floor: usize,
    prepare: bool,
    failed: &mut Failed,
) -> Result<(), Problem> {
    let findings = if prepare && base::is_exact_revert(root, below)? {
        Vec::new()
    } else {
        base::removed_checks(root, below, score)?
    };
    for finding in &findings {
        eprintln!("floor: {finding}");
    }
    record("checks-kept", findings.is_empty(), failed);
    if score.proven < floor {
        eprintln!(
            "hills: proven promises fell from {floor} to {}. Restore what proved them, or hand the PR to the owner",
            score.proven
        );
    }
    record("hills", score.proven >= floor || prepare, failed);
    Ok(())
}

/// A `shellcheck` command in `root`, with `SHELLCHECK_OPTS` cleared so caller
/// settings can't hide findings or break the version probe.
fn shellcheck(root: &Path) -> Command {
    let mut command = Command::new("shellcheck");
    command
        .current_dir(root)
        .env_remove("SHELLCHECK_OPTS")
        .stdin(Stdio::null());
    command
}

/// Checks every tracked `.sh` script in the repository at `root` with
/// `shellcheck --norc`, printing each finding to stderr. A workspace with no
/// `.git` or no tracked `.sh` scripts passes without linting any file.
fn shell(root: &Path) -> Result<bool, Problem> {
    if !root.join(".git").exists() {
        return Ok(true);
    }
    let listed = base::git_text(root, &["ls-files", "-z", "--", "*.sh"])?;
    let scripts: Vec<&str> = listed.split('\0').filter(|path| !path.is_empty()).collect();
    if scripts.is_empty() {
        return Ok(true);
    }
    let status = shellcheck(root)
        .args(["--norc", "--"])
        .args(&scripts)
        .stdout(Stdio::from(io::stderr()))
        .status()
        .map_err(|error| Problem(format!("couldn't run `shellcheck`: {error}")))?;
    Ok(status.success())
}

/// What breaks the rules that AGENTS.md sets for the documents, as HARNESS.md
/// says, each as `<file>:<line>: <what>`. A document that the tree lacks is
/// left out.
fn documents(root: &Path) -> Result<Vec<String>, Problem> {
    let unreadable = |path: &str, e: io::Error| Problem(format!("couldn't read {path}: {e}"));
    let mut files: Vec<String> = DOCUMENTS.map(str::to_string).into();
    let mut briefs = Vec::new();
    match fs::read_dir(root.join(BRIEFS)) {
        Ok(entries) => {
            for entry in entries {
                let name = entry.map_err(|e| unreadable(BRIEFS, e))?.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".md") {
                    briefs.push(format!("{BRIEFS}/{name}"));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(unreadable(BRIEFS, e)),
    }
    briefs.sort();
    files.extend(briefs);
    let mut findings = Vec::new();
    for file in &files {
        let text = match fs::read_to_string(root.join(file)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(file, e)),
        };
        findings.extend(document(root, file, &text)?);
    }
    Ok(findings)
}

/// What breaks the rules in `file`, whose text is `text`: a line of prose
/// over `WIDTH` columns that can be broken, an em dash anywhere, and a link
/// from prose that `broken` finds broken.
fn document(root: &Path, file: &str, text: &str) -> Result<Vec<String>, Problem> {
    let lines: Vec<&str> = text.lines().collect();
    let code = code(&lines);
    let own = anchors(text);
    let mut findings = Vec::new();
    for (index, prose) in prose(&lines, &code).iter().enumerate() {
        let line = lines[index];
        let at = format!("{file}:{}", index + 1);
        let columns = line.chars().count();
        let row = line.trim_start().starts_with('|');
        if columns > WIDTH && !code[index] && !row && !unbreakable(line) {
            findings.push(format!("{at}: a line of {columns} columns, over {WIDTH}"));
        }
        if line.contains('\u{2014}') {
            findings.push(format!("{at}: an em dash"));
        }
        for target in destinations(prose) {
            if let Some(why) = broken(root, file, &own, target)? {
                findings.push(format!("{at}: a link to `{target}`, {why}"));
            }
        }
    }
    Ok(findings)
}

/// Whether each line is code: in a fence, or indented. An indented line is
/// code after a blank line or more code, four columns or more right of where
/// the text of the list item it's in starts. After a blank line, a line left
/// of where an item's text starts ends that item.
fn code(lines: &[&str]) -> Vec<bool> {
    let mut items: Vec<usize> = Vec::new();
    let mut after_blank = true;
    let mut code = Vec::with_capacity(lines.len());
    for (line, fenced) in lines.iter().zip(spec::fenced(lines)) {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let column = items.last().copied().unwrap_or(0);
        let indented = !fenced && !trimmed.is_empty() && after_blank && indent >= column + 4;
        code.push(fenced || indented);
        if indented || (trimmed.is_empty() && !fenced) {
            after_blank = true;
            continue;
        }
        if after_blank {
            items.retain(|start| *start <= indent);
        }
        if let Some((text, _)) = spec::list_item(trimmed).filter(|_| !fenced) {
            items.retain(|start| *start <= indent);
            items.push(indent + trimmed.len() - text.len());
        }
        after_blank = false;
    }
    code
}

/// Each line as links are read from it: empty in code, and with each code
/// span blanked. A code span can run across the lines of a paragraph.
fn prose(lines: &[&str], code: &[bool]) -> Vec<String> {
    let mut prose = Vec::with_capacity(lines.len());
    let mut paragraph: Vec<&str> = Vec::new();
    for (line, code) in lines.iter().zip(code) {
        if *code || line.trim().is_empty() {
            prose.extend(without_code_spans(&paragraph));
            paragraph.clear();
            prose.push(String::new());
        } else {
            paragraph.push(line);
        }
    }
    prose.extend(without_code_spans(&paragraph));
    prose
}

/// The lines of a paragraph, with each code span's backticks and text made
/// spaces. A backslash escapes the character after it, so an escaped
/// backtick opens no span.
fn without_code_spans(lines: &[&str]) -> Vec<String> {
    if lines.is_empty() {
        return Vec::new();
    }
    let text = lines.join("\n");
    let bytes = text.as_bytes();
    let mut kept = bytes.to_vec();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at += 2;
            continue;
        }
        if bytes[at] != b'`' {
            at += 1;
            continue;
        }
        let run = spec::backticks(&bytes[at..]);
        let Some(end) = spec::closing_run(bytes, at + run, run) else {
            at += run;
            continue;
        };
        for byte in &mut kept[at..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
        at = end;
    }
    let kept = String::from_utf8_lossy(&kept);
    kept.split('\n').map(str::to_string).collect()
}

/// Whether a line is one link or URL, which can't be broken: past its
/// indentation and any list marker, it has no space but in a link's text.
fn unbreakable(line: &str) -> bool {
    let trimmed = line.trim_start();
    let mut rest = spec::list_item(trimmed).map_or(trimmed, |(text, _)| text);
    while let Some(close) = rest.find("](") {
        let open = rest[..close].rfind('[').unwrap_or(close);
        if rest[..open].contains(' ') {
            return false;
        }
        rest = &rest[close + 1..];
    }
    !rest.contains(' ')
}

/// The destination of each inline link or image on a line of prose.
fn destinations(line: &str) -> Vec<&str> {
    line.match_indices("](")
        .map(|(at, _)| {
            let rest = line[at + 2..].trim_start();
            match rest.strip_prefix('<') {
                Some(inside) => inside.split('>').next().unwrap_or(""),
                None => rest
                    .split(|c: char| c == ')' || c.is_whitespace())
                    .next()
                    .unwrap_or(""),
            }
        })
        .filter(|target| !target.is_empty())
        .collect()
}

/// Why a link from `file`, whose anchors are `own`, to `target` is broken, if
/// it is: its path isn't in the repository, or no heading in the Markdown file
/// it names makes its anchor. A path is relative to `file`'s directory, or to
/// the root when it starts with `/`, as on GitHub. A link with a scheme, such
/// as `https:`, leaves the repository, so it isn't checked.
fn broken(
    root: &Path,
    file: &str,
    own: &HashSet<String>,
    target: &str,
) -> Result<Option<String>, Problem> {
    let has_scheme = target.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    if has_scheme {
        return Ok(None);
    }
    let (path, anchor) = target.split_once('#').unwrap_or((target, ""));
    let unmade = |anchors: &HashSet<String>, named: &str| {
        (!anchor.is_empty() && !anchors.contains(anchor))
            .then(|| format!("which no heading in {named} makes"))
    };
    if path.is_empty() {
        return Ok(unmade(own, file));
    }
    let linked = match path.strip_prefix('/') {
        Some(from_root) => root.join(from_root),
        None => root.join(file).parent().unwrap_or(root).join(path),
    };
    if !in_repository(root, &linked)? {
        return Ok(Some("which isn't in the repository".to_string()));
    }
    if anchor.is_empty() || !path.ends_with(".md") {
        return Ok(None);
    }
    let text = fs::read_to_string(&linked)
        .map_err(|e| Problem(format!("couldn't read {}: {e}", linked.display())))?;
    Ok(unmade(&anchors(&text), path))
}

/// Whether `path` is in the repository at `root`, as GitHub would have it: it
/// exists, it is under the root once symlinks are followed, and git doesn't
/// ignore it, as it ignores `notes/`, when the root is a repository.
fn in_repository(root: &Path, path: &Path) -> Result<bool, Problem> {
    let (Ok(path), Ok(root)) = (path.canonicalize(), root.canonicalize()) else {
        return Ok(false);
    };
    let Ok(inside) = path.strip_prefix(&root) else {
        return Ok(false);
    };
    if inside.as_os_str().is_empty() || !root.join(".git").exists() {
        return Ok(true);
    }
    let inside = inside.to_string_lossy();
    Ok(base::exit_code(&root, &["check-ignore", "--quiet", "--", &inside])? == 1)
}

/// The anchor that GitHub makes for each heading of a Markdown document, from
/// the heading's text less any closing `#`s. Other markup than code reads as
/// text, so a heading with a link or with emphasis by `_` gets an anchor
/// other than GitHub's. No document has one.
fn anchors(text: &str) -> HashSet<String> {
    let lines: Vec<&str> = text.lines().collect();
    let headings = spec::headings_of(&lines, &spec::fenced(&lines));
    let titles = headings
        .into_iter()
        .map(|(_, title, _)| title.trim_end_matches('#').trim_end());
    anchors_of(titles).into_iter().collect()
}

/// The anchors that GitHub makes for headings with these texts, in order, as
/// github-slugger makes them: the text in lower case, less what isn't a
/// letter, a digit, `-`, `_`, or a space, with each space made `-`. An anchor
/// that an earlier heading took gets `-<n>` after it, with `n` counted from 1
/// for each anchor, until one is free.
fn anchors_of<'a>(titles: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut made = HashSet::new();
    let mut repeats: HashMap<String, usize> = HashMap::new();
    let mut anchors = Vec::new();
    for title in titles {
        let slug: String = title
            .to_lowercase()
            .chars()
            .filter_map(|c| match c {
                ' ' => Some('-'),
                '-' | '_' => Some(c),
                _ => c.is_alphanumeric().then_some(c),
            })
            .collect();
        let mut anchor = slug.clone();
        while made.contains(&anchor) {
            let repeat = repeats.entry(slug.clone()).or_default();
            *repeat += 1;
            anchor = format!("{slug}-{repeat}");
        }
        made.insert(anchor.clone());
        anchors.push(anchor);
    }
    anchors
}

/// A pinned guest file, or a directory of files, that t1's tests fetch into
/// the tree, or a pinned harness file that T2 downloads into its cache. A
/// store in the shared git directory keeps it, so that a fresh tree needn't
/// fetch it.
struct Kept {
    name: &'static str,
    digest: String,
    tree: PathBuf,
    store: PathBuf,
    /// The files in a directory, relative to it, or none for a file. The last
    /// one has the pinned digest. Each names the digest, so copies of two
    /// pins never mix.
    files: Vec<PathBuf>,
}

impl Kept {
    /// The guest files that the workspace pins. A pin that t1 can't read
    /// fails its tests, so the gate needn't say so.
    fn guest(root: &Path) -> Result<Vec<Kept>, Problem> {
        let store = lock::directory(root)?;
        let mut kept = Vec::new();
        if let Some(digest) = pinned(root, "guest/kernel/pin.toml") {
            kept.push(Kept {
                name: "kernel",
                digest,
                tree: root.join("target/guest/vmlinux"),
                store: store.join("kernel/vmlinux"),
                files: Vec::new(),
            });
        }
        // t1's tests keep each OS layer in a store that holds only it, as
        // `ap build` keeps a layer: compressed, then uncompressed. The gate
        // keeps one copy of each layer, which a new pin replaces, named as
        // the pin names it: `os` for the layer at its top level, and
        // `os-<name>` for the layer in each table.
        let pin = fs::read_to_string(root.join("guest/os/pin.toml")).unwrap_or_default();
        for (layer, digest) in bench::os_layers(&pin) {
            let directory = match layer.as_str() {
                "minimal" => "os".to_string(),
                above => format!("os-{above}"),
            };
            kept.push(Kept {
                name: "os",
                tree: root.join("target/guest").join(format!("os-{digest}")),
                store: store.join(directory),
                files: ["zstd-layers", "plain-layers"]
                    .map(|directory| Path::new(directory).join(&digest))
                    .into(),
                digest,
            });
        }
        Ok(kept)
    }

    /// The harness files that the T2 pins lock, between the shared git
    /// directory and `cache`. `ap` names each cached file by its digest.
    fn harnesses_in(root: &Path, cache: &Path) -> Result<Vec<Kept>, Problem> {
        let store = lock::directory(root)?.join("harnesses");
        let pins = fs::read_to_string(root.join(nightly::PINS)).unwrap_or_default();
        Ok(harness_digests(&pins)
            .into_iter()
            .map(|digest| Kept {
                name: "harness",
                tree: cache.join(digest),
                store: store.join(digest),
                files: Vec::new(),
                digest: digest.to_string(),
            })
            .collect())
    }

    /// The harness files that the T2 pins lock, for T2's download cache under
    /// `CARGO_TARGET_TMPDIR`.
    fn harnesses(root: &Path) -> Result<Vec<Kept>, Problem> {
        Kept::harnesses_in(root, &lock::target(root).join("tmp/t2-cache/ap"))
    }

    /// Copies it from the store to the tree, or from the tree to the store,
    /// unless the side it goes to holds it. The copy replaces what was there
    /// only once its digest matches, so a reader finds a whole copy or none.
    /// It saves a download, so a failure only warns.
    fn copy(&self, side: Side) {
        let (from, to) = match side {
            Side::Tree => (&self.store, &self.tree),
            Side::Store => (&self.tree, &self.store),
        };
        if self.whole(to) || !self.paths(from).iter().all(|path| path.is_file()) {
            return;
        }
        let partial = to.with_extension(format!("{}.part", process::id()));
        let remove = |path: &Path| {
            let _ = fs::remove_file(path).or_else(|_| fs::remove_dir_all(path));
        };
        remove(&partial);
        let name = self.name;
        if let Err(e) = self.copy_files(from, &partial) {
            eprintln!("{name}: couldn't copy {}: {e}", from.display());
        } else if !self.whole(&partial) {
            eprintln!("{name}: {} doesn't match its pin", from.display());
        } else {
            if to.is_dir() {
                remove(to);
            }
            // Another gate may have put a whole copy there first.
            if let Err(e) = fs::rename(&partial, to)
                && !self.whole(to)
            {
                eprintln!("{name}: couldn't move it to {}: {e}", to.display());
            }
        }
        remove(&partial);
    }

    fn copy_files(&self, from: &Path, to: &Path) -> io::Result<()> {
        for (from, to) in self.paths(from).into_iter().zip(self.paths(to)) {
            to.parent().map_or(Ok(()), fs::create_dir_all)?;
            fs::copy(from, to)?;
        }
        Ok(())
    }

    /// Its files, under `path`.
    fn paths(&self, path: &Path) -> Vec<PathBuf> {
        if self.files.is_empty() {
            return vec![path.to_path_buf()];
        }
        self.files.iter().map(|file| path.join(file)).collect()
    }

    /// Whether `path` holds every file, and the last has the pinned digest.
    fn whole(&self, path: &Path) -> bool {
        let paths = self.paths(path);
        paths.iter().all(|path| path.is_file())
            && paths
                .last()
                .is_some_and(|last| bench::is_copy(last, &self.digest).unwrap_or(false))
    }
}

/// Where a kept file is copied to.
enum Side {
    Tree,
    Store,
}

/// Seeds `cache` with verified copies of the pinned harness files from the
/// shared git directory. Missing or corrupt entries are left out.
pub fn seed_harnesses(root: &Path, cache: &Path) -> Result<(), Problem> {
    for kept in Kept::harnesses_in(root, cache)? {
        kept.copy(Side::Tree);
    }
    Ok(())
}

/// The digests of the files that each `HARNESS` line in `pins` locks. A
/// field that isn't a digest, such as `-` for a file that isn't published,
/// names none.
fn harness_digests(pins: &str) -> Vec<&str> {
    let is_digest = |field: &&str| {
        field.len() == 64
            && field
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    pins.lines()
        .filter_map(|line| line.strip_prefix("HARNESS "))
        .flat_map(|rest| rest.split(' ').skip(2).filter(is_digest))
        .collect()
}

/// The digest that the pin at `file` names, or `None` if it names none.
fn pinned(root: &Path, file: &str) -> Option<String> {
    let text = fs::read_to_string(root.join(file)).unwrap_or_default();
    bench::pinned_digest(file, &text).ok()
}

pub fn record(name: &'static str, passed: bool, failed: &mut Failed) {
    println!("{} {name}", if passed { "pass" } else { "fail" });
    if !passed {
        failed.push(name);
    }
}

/// The programs that the tests compare our AV1 and WebM code with, each with
/// the flag that prints its version and the package it comes in.
const VIDEO_TOOLS: [(&str, &str, &str); 4] = [
    ("dav1d", "--version", "dav1d"),
    ("ffmpeg", "-version", "ffmpeg"),
    ("ffprobe", "-version", "ffmpeg"),
    ("mkvinfo", "--version", "mkvtoolnix"),
];

/// Fails before any check runs when a tool, a program that a test runs, or the
/// macOS target is missing, or when `git` is older than a test needs, because
/// none of these says anything about the change.
pub fn require_tools(root: &Path) -> Result<(), Problem> {
    for (tool, component) in [("fmt", "rustfmt"), ("clippy", "clippy")] {
        let output = Command::new("cargo")
            .args([tool, "--version"])
            .current_dir(root)
            .output()
            .map_err(no_cargo)?;
        if !output.status.success() {
            return Err(Problem(format!(
                "`cargo {tool}` can't run: {}. Install it with `rustup component add {component}`",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    // The compiler cargo runs, as cargo finds it.
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let name = rustc.to_string_lossy();
    let output = Command::new(&rustc)
        .args(["--print", "target-libdir", "--target", MACOS])
        .current_dir(root)
        .output()
        .map_err(|error| Problem(format!("couldn't run `{name}`: {error}")))?;
    if !output.status.success() {
        return Err(Problem(format!(
            "`{name}` can't run: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let libdir = String::from_utf8_lossy(&output.stdout);
    if !Path::new(libdir.trim()).is_dir() {
        return Err(Problem(format!(
            "the toolchain has no standard library for `{MACOS}`, which `lint-macos` needs. Install it with `rustup target add {MACOS}`"
        )));
    }
    require_program(
        shellcheck(root).arg("--version"),
        "the `shell` check",
        "shellcheck",
    )?;
    let sources = sources(root)?;
    let runs = format!("Command::new(\"{STRACE}\")");
    if let Some((file, _)) = sources.iter().find(|(_, text)| text.contains(&runs)) {
        require_program(
            Command::new(STRACE).arg("-V"),
            &format!("a test in {}", file.display()),
            STRACE,
        )?;
    }
    for (name, flag, package) in VIDEO_TOOLS {
        require_program(Command::new(name).arg(flag), "a test", package)?;
    }
    require_git(root, &sources)
}

/// Fails when the program that `command` runs is missing or can't run, which
/// `user` needs, and which comes in `package`.
fn require_program(command: &mut Command, user: &str, package: &str) -> Result<(), Problem> {
    let output = command.output();
    let name = command.get_program().to_string_lossy();
    let output = output.map_err(|error| {
        Problem(format!(
            "couldn't run `{name}`, which {user} needs: {error}. Install `{package}`"
        ))
    })?;
    if !output.status.success() {
        return Err(Problem(format!(
            "`{name}` can't run: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Each Rust file in the workspace's packages, as its path in `root` and its
/// text.
fn sources(root: &Path) -> Result<Vec<(PathBuf, String)>, Problem> {
    let mut sources = Vec::new();
    for package in workspace::packages(root)? {
        for file in score::rust_files(&package.directory)? {
            let source = fs::read_to_string(&file)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
            let shown = file.strip_prefix(root).unwrap_or(&file).to_path_buf();
            sources.push((shown, source));
        }
    }
    Ok(sources)
}

/// A program that the gate needs only when a test runs it. It is a constant so
/// that this file doesn't look like one that does.
const STRACE: &str = "strace";

/// A line of a Rust file in the workspace that starts with this says which
/// git its tests need, as in `//! Needs git 2.52.0 or later.` Such tests
/// compare our code with git, and an older git fails them in ways that say
/// nothing about the change.
const NEEDS_GIT: &str = "//! Needs git ";

/// Fails when the `git` on `PATH` is older than a file in `sources` says it
/// needs.
fn require_git(root: &Path, sources: &[(PathBuf, String)]) -> Result<(), Problem> {
    let mut needed: Option<([u32; 3], &Path)> = None;
    for (file, source) in sources {
        for line in source.lines().map(str::trim) {
            let Some(text) = line.strip_prefix(NEEDS_GIT) else {
                continue;
            };
            let needs = version(text).ok_or_else(|| {
                Problem(format!(
                    "{}: `{line}` names no version of git as three numbers, as in `2.52.0`",
                    file.display()
                ))
            })?;
            if needed.is_none_or(|(most, _)| needs > most) {
                needed = Some((needs, file));
            }
        }
    }
    let Some((needs, file)) = needed else {
        return Ok(());
    };
    let found = base::git_text(root, &["--version"])?;
    if new_enough(&found, needs) {
        return Ok(());
    }
    let [major, minor, patch] = needs;
    Err(Problem(format!(
        "{} needs git {major}.{minor}.{patch} or later, but `git --version` says `{}`. Put a newer git first on PATH",
        file.display(),
        found.trim()
    )))
}

/// Whether `git --version` printed a version of `needs` or later.
fn new_enough(found: &str, needs: [u32; 3]) -> bool {
    let found = found.trim();
    version(found.strip_prefix("git version ").unwrap_or(found)) >= Some(needs)
}

/// The version that `text` starts with, as in `2.39.5 (Apple Git-154)` or
/// `2.52.0.windows.1`.
fn version(text: &str) -> Option<[u32; 3]> {
    let mut numbers = text.split([' ', '.']).map(|number| number.parse().ok());
    Some([numbers.next()??, numbers.next()??, numbers.next()??])
}

/// Runs a cargo command, with its output on our stderr, so that stdout carries
/// only the result. `CC` and `CXX` point at a program that fails, so a build
/// that tries to compile C fails even if the floors missed it. In a merge,
/// our input is the pipe to the supervisor, which the tree's code mustn't
/// reach.
pub fn cargo_passes(root: &Path, args: &[&str]) -> Result<bool, Problem> {
    let status = Command::new("cargo")
        .args(args)
        .current_dir(root)
        .env("CC", "false")
        .env("CXX", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()))
        .status()
        .map_err(no_cargo)?;
    Ok(status.success())
}

/// Checks tests in cross-platform packages (all workspace packages except
/// `LINUX_ONLY_PACKAGES`) for runtime Linux-only patterns without
/// `#[cfg(target_os = "linux")]`.
fn macos_tests(root: &Path) -> Result<Vec<String>, Problem> {
    let mut findings = Vec::new();
    for package in workspace::packages(root)? {
        if LINUX_ONLY_PACKAGES.contains(&package.name.as_str()) {
            continue;
        }
        findings.extend(macos_tests_in_package(root, &package)?);
    }
    Ok(findings)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    String(String),
    Punct(char),
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    line: usize,
}

impl Token {
    fn is_ident(&self, word: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(s) if s == word)
    }

    fn is_punct(&self, ch: char) -> bool {
        self.kind == TokenKind::Punct(ch)
    }
}

/// Tokenizes Rust source enough to skip comments, char literals, and raw/plain
/// string delimiters while tracking line numbers and braces accurately.
fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    let mut line = 1usize;
    while at < bytes.len() {
        let b = bytes[at];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            at += 1;
            continue;
        }
        if b == b'/' && bytes.get(at + 1) == Some(&b'/') {
            at += 2;
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(at + 1) == Some(&b'*') {
            at += 2;
            let mut depth = 1usize;
            while at < bytes.len() && depth > 0 {
                if bytes[at] == b'\n' {
                    line += 1;
                    at += 1;
                } else if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'*') {
                    depth += 1;
                    at += 2;
                } else if bytes[at] == b'*' && bytes.get(at + 1) == Some(&b'/') {
                    depth -= 1;
                    at += 2;
                } else {
                    at += 1;
                }
            }
            continue;
        }
        // Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#.
        if let Some((start, hashes)) = raw_string_prefix(bytes, at) {
            let start_line = line;
            at = start;
            let content_start = at;
            while at < bytes.len() {
                if bytes[at] == b'\n' {
                    line += 1;
                    at += 1;
                    continue;
                }
                if bytes[at] == b'"'
                    && at + 1 + hashes <= bytes.len()
                    && bytes[at + 1..at + 1 + hashes].iter().all(|&c| c == b'#')
                {
                    let text = source[content_start..at].to_string();
                    tokens.push(Token {
                        kind: TokenKind::String(text),
                        line: start_line,
                    });
                    at += 1 + hashes;
                    break;
                }
                at += 1;
            }
            continue;
        }
        // Plain, byte, and C strings: "...", b"...", c"...".
        let plain_string_start = if b == b'"' {
            Some(at + 1)
        } else if matches!(b, b'b' | b'c') && bytes.get(at + 1) == Some(&b'"') {
            Some(at + 2)
        } else {
            None
        };
        if let Some(start) = plain_string_start {
            let start_line = line;
            at = start;
            let mut text = String::new();
            while at < bytes.len() {
                let c = bytes[at];
                if c == b'\\' {
                    if let Some(next) = source[at + 1..].chars().next() {
                        if next == '\n' {
                            line += 1;
                        } else {
                            text.push(next);
                        }
                        at += 1 + next.len_utf8();
                        continue;
                    }
                    at += 1;
                    break;
                }
                if c == b'"' {
                    at += 1;
                    break;
                }
                if c == b'\n' {
                    line += 1;
                }
                let ch = source[at..].chars().next().unwrap();
                text.push(ch);
                at += ch.len_utf8();
            }
            tokens.push(Token {
                kind: TokenKind::String(text),
                line: start_line,
            });
            continue;
        }
        // Byte char literal: b'...'
        if b == b'b' && bytes.get(at + 1) == Some(&b'\'') {
            at = skip_char_literal(source, at + 1, &mut line);
            continue;
        }
        // Char literal vs lifetime.
        if b == b'\'' {
            if is_char_literal(source, at) {
                at = skip_char_literal(source, at, &mut line);
            } else {
                at += 1;
                while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                    at += 1;
                }
            }
            continue;
        }
        // Raw identifier: r#ident.
        if b == b'r'
            && bytes.get(at + 1) == Some(&b'#')
            && bytes
                .get(at + 2)
                .is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_')
        {
            let start = at + 2;
            at = start;
            while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                at += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(source[start..at].to_string()),
                line,
            });
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = at;
            while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                at += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(source[start..at].to_string()),
                line,
            });
            continue;
        }
        if b.is_ascii_digit() {
            while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                at += 1;
            }
            continue;
        }
        let ch = source[at..].chars().next().unwrap();
        if ch.is_ascii_punctuation() {
            tokens.push(Token {
                kind: TokenKind::Punct(ch),
                line,
            });
        }
        at += ch.len_utf8();
    }
    tokens
}

fn raw_string_prefix(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let mut pos = at;
    if matches!(bytes[pos], b'b' | b'c') && bytes.get(pos + 1) == Some(&b'r') {
        pos += 2;
    } else if bytes[pos] == b'r' {
        pos += 1;
    } else {
        return None;
    }
    let hash_start = pos;
    while bytes.get(pos) == Some(&b'#') {
        pos += 1;
    }
    (bytes.get(pos) == Some(&b'"')).then_some((pos + 1, pos - hash_start))
}

fn is_char_literal(source: &str, at: usize) -> bool {
    let rest = &source[at + 1..];
    if rest.starts_with('\\') {
        return true;
    }
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first != '\n' && chars.next() == Some('\'')
}

fn skip_char_literal(source: &str, at: usize, line: &mut usize) -> usize {
    let bytes = source.as_bytes();
    let mut pos = at + 1;
    while pos < bytes.len() {
        if bytes[pos] == b'\\' {
            pos = (pos + 2).min(bytes.len());
            continue;
        }
        if bytes[pos] == b'\n' {
            *line += 1;
        }
        if bytes[pos] == b'\'' {
            return pos + 1;
        }
        pos += 1;
    }
    pos
}

/// Finds the index of the closing delimiter matching the opening delimiter at
/// `open`, or `tokens.len()` if unbalanced.
fn matching_delim(tokens: &[Token], open: usize, left: char, right: char) -> usize {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind == TokenKind::Punct(left) {
            depth += 1;
        } else if token.kind == TokenKind::Punct(right) {
            depth -= 1;
            if depth == 0 {
                return index;
            }
        }
    }
    tokens.len()
}

/// Parses an inner (`#![...]`) or outer (`#[...]`) attribute starting at `at`.
/// Returns `(is_inner, inside_slice, next_index)`.
fn parse_attr(tokens: &[Token], at: usize) -> Option<(bool, &[Token], usize)> {
    if !tokens.get(at)?.is_punct('#') {
        return None;
    }
    let (is_inner, bracket) = if tokens.get(at + 1).is_some_and(|t| t.is_punct('!')) {
        (true, at + 2)
    } else {
        (false, at + 1)
    };
    if !tokens.get(bracket)?.is_punct('[') {
        return None;
    }
    let close = matching_delim(tokens, bracket, '[', ']');
    if close >= tokens.len() {
        return None;
    }
    Some((is_inner, &tokens[bracket + 1..close], close + 1))
}

#[derive(Default)]
struct AttrFlags {
    is_test: bool,
    is_test_cfg: bool,
    is_linux_only: bool,
    path: Option<String>,
}

fn collect_outer_attrs(tokens: &[Token], mut at: usize) -> (AttrFlags, usize) {
    let mut flags = AttrFlags::default();
    while let Some((is_inner, inside, next)) = parse_attr(tokens, at) {
        if is_inner {
            break;
        }
        if is_test_attr(inside) {
            flags.is_test = true;
        }
        if let Some(expr) = cfg_args(inside) {
            flags.is_linux_only |= is_linux_only_cfg(expr);
            flags.is_test_cfg |= is_test_cfg(expr);
        }
        if let Some(path) = path_attr(inside) {
            flags.path = Some(path.to_string());
        }
        at = next;
    }
    (flags, at)
}

fn has_file_cfg(tokens: &[Token], pred: fn(&[Token]) -> bool) -> bool {
    let mut at = 0;
    while let Some((is_inner, inside, next)) = parse_attr(tokens, at) {
        if !is_inner {
            break;
        }
        if cfg_args(inside).is_some_and(pred) {
            return true;
        }
        at = next;
    }
    false
}

fn has_file_linux_cfg(tokens: &[Token]) -> bool {
    has_file_cfg(tokens, is_linux_only_cfg)
}

fn has_file_test_cfg(tokens: &[Token]) -> bool {
    has_file_cfg(tokens, is_test_cfg)
}

fn is_test_attr(inside: &[Token]) -> bool {
    let Some(last) = inside.last() else {
        return false;
    };
    if !last.is_ident("test") {
        return false;
    }
    inside.len() == 1
        || inside[..inside.len() - 1]
            .iter()
            .all(|t| matches!(t.kind, TokenKind::Ident(_) | TokenKind::Punct(':')))
}

fn cfg_args(inside: &[Token]) -> Option<&[Token]> {
    if !inside.first()?.is_ident("cfg") || !inside.get(1)?.is_punct('(') {
        return None;
    }
    let close = matching_delim(inside, 1, '(', ')');
    (close + 1 == inside.len()).then_some(&inside[2..close])
}

fn path_attr(inside: &[Token]) -> Option<&str> {
    if inside.len() != 3 || !inside[0].is_ident("path") || !inside[1].is_punct('=') {
        return None;
    }
    match &inside[2].kind {
        TokenKind::String(path) => Some(path.as_str()),
        _ => None,
    }
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => depth += 1,
            TokenKind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
            TokenKind::Punct(',') if depth == 0 => {
                if start < index {
                    parts.push(&tokens[start..index]);
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

/// Whether a `cfg(...)` predicate compiles only when `target_os = "linux"`.
fn is_linux_only_cfg(expr: &[Token]) -> bool {
    match expr {
        [
            Token {
                kind: TokenKind::Ident(key),
                ..
            },
            Token {
                kind: TokenKind::Punct('='),
                ..
            },
            Token {
                kind: TokenKind::String(value),
                ..
            },
        ] => key == "target_os" && value == "linux",
        [
            Token {
                kind: TokenKind::Ident(op),
                ..
            },
            Token {
                kind: TokenKind::Punct('('),
                ..
            },
            ..,
        ] => {
            let close = matching_delim(expr, 1, '(', ')');
            if close + 1 != expr.len() {
                return false;
            }
            let items = split_top_level_commas(&expr[2..close]);
            match op.as_str() {
                "all" => items.iter().any(|item| is_linux_only_cfg(item)),
                "any" => !items.is_empty() && items.iter().all(|item| is_linux_only_cfg(item)),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Whether a `cfg(...)` predicate requires `test` (such as `#[cfg(test)]` or
/// `#[cfg(all(test, ...))]`).
fn is_test_cfg(expr: &[Token]) -> bool {
    match expr {
        [
            Token {
                kind: TokenKind::Ident(name),
                ..
            },
        ] => name == "test",
        [
            Token {
                kind: TokenKind::Ident(op),
                ..
            },
            Token {
                kind: TokenKind::Punct('('),
                ..
            },
            ..,
        ] if op == "all" => {
            let close = matching_delim(expr, 1, '(', ')');
            close + 1 == expr.len()
                && split_top_level_commas(&expr[2..close])
                    .iter()
                    .any(|item| is_test_cfg(item))
        }
        _ => false,
    }
}

/// Skips optional visibility (`pub`, `pub(...)`).
fn skip_visibility(tokens: &[Token], mut at: usize) -> usize {
    if tokens.get(at).is_some_and(|t| t.is_ident("pub")) {
        at += 1;
        if tokens.get(at).is_some_and(|t| t.is_punct('(')) {
            let close = matching_delim(tokens, at, '(', ')');
            if close < tokens.len() {
                at = close + 1;
            }
        }
    }
    at
}

/// Skips optional function qualifiers (`default`, `const`, `async`, `unsafe`,
/// `extern "..."`).
fn skip_fn_qualifiers(tokens: &[Token], mut at: usize) -> usize {
    loop {
        match tokens.get(at).map(|t| &t.kind) {
            Some(TokenKind::Ident(word))
                if matches!(word.as_str(), "default" | "const" | "async" | "unsafe") =>
            {
                at += 1;
            }
            Some(TokenKind::Ident(word)) if word == "extern" => {
                at += 1;
                if matches!(tokens.get(at).map(|t| &t.kind), Some(TokenKind::String(_))) {
                    at += 1;
                }
            }
            _ => return at,
        }
    }
}

/// Advances past one statement, expression element, or item starting at `at`,
/// used to skip `#[cfg(target_os = "linux")]`-gated code.
fn skip_item_or_stmt(tokens: &[Token], mut at: usize) -> usize {
    let (_, next) = collect_outer_attrs(tokens, at);
    at = next;
    if at >= tokens.len() {
        return at;
    }
    if tokens[at].is_punct('{') {
        let close = matching_delim(tokens, at, '{', '}');
        return (close + 1).min(tokens.len());
    }
    let after_vis = skip_visibility(tokens, at);
    let first_word = match tokens.get(after_vis).map(|t| &t.kind) {
        Some(TokenKind::Ident(word)) => Some(word.as_str()),
        _ => None,
    };
    let is_fn_item = tokens
        .get(skip_fn_qualifiers(tokens, after_vis))
        .is_some_and(|t| t.is_ident("fn"));
    let is_const_item = first_word == Some("const")
        && !is_fn_item
        && !tokens.get(after_vis + 1).is_some_and(|t| t.is_punct('{'));
    let needs_semi = is_const_item || matches!(first_word, Some("let" | "static" | "use" | "type"));
    let is_item = after_vis > at
        || is_fn_item
        || matches!(
            first_word,
            Some("struct" | "enum" | "trait" | "impl" | "mod" | "union")
        );
    let mut depth = 0usize;
    while at < tokens.len() {
        match tokens[at].kind {
            TokenKind::Punct('(' | '[') => {
                depth += 1;
                at += 1;
            }
            TokenKind::Punct(')' | ']') => {
                if depth == 0 {
                    return at;
                }
                depth -= 1;
                at += 1;
            }
            TokenKind::Punct('}') if depth == 0 => {
                return at;
            }
            TokenKind::Punct('{') => {
                let close = matching_delim(tokens, at, '{', '}');
                at = (close + 1).min(tokens.len());
                if depth == 0 && !needs_semi {
                    if tokens.get(at).is_some_and(|t| t.is_ident("else")) {
                        at += 1;
                        continue;
                    }
                    return at;
                }
            }
            TokenKind::Punct(';') if depth == 0 => {
                return at + 1;
            }
            TokenKind::Punct(',') if depth == 0 && !needs_semi && !is_item => {
                return at + 1;
            }
            _ => at += 1,
        }
    }
    at
}

/// Collects the ungated tokens of a block or expression slice, skipping any
/// statement, block, or item guarded by `#[cfg(target_os = "linux")]`.
fn ungated_tokens(tokens: &[Token]) -> Vec<Token> {
    let mut kept = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        if tokens[at].kind == TokenKind::Punct('#') {
            let (flags, next) = collect_outer_attrs(tokens, at);
            if next > at {
                if flags.is_linux_only {
                    at = skip_item_or_stmt(tokens, next);
                    continue;
                }
                at = next;
                continue;
            }
        }
        kept.push(tokens[at].clone());
        at += 1;
    }
    kept
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HelperKind {
    Fn,
    Const,
}

struct Helper {
    name: String,
    kind: HelperKind,
    tokens: Vec<Token>,
}

struct UngatedTest {
    name: String,
    line: usize,
    tokens: Vec<Token>,
}

#[derive(Default)]
struct ParsedFile {
    tests: Vec<UngatedTest>,
    helpers: Vec<Helper>,
}

#[derive(Default)]
struct ExternalMods {
    linux: HashSet<PathBuf>,
    cross: HashSet<PathBuf>,
    test: HashSet<PathBuf>,
}

/// Finds external `mod <name>;` declarations in `tokens` and records any paths
/// they point to as Linux-only, cross-platform, or `#[cfg(test)]`.
fn collect_external_mods(
    child_dir: &Path,
    file_dir: &Path,
    tokens: &[Token],
    in_linux_only: bool,
    in_test: bool,
    mods: &mut ExternalMods,
) {
    let in_linux_only = in_linux_only || has_file_linux_cfg(tokens);
    let in_test = in_test || has_file_test_cfg(tokens);
    let mut at = 0;
    while at < tokens.len() {
        if let Some((true, _, next)) = parse_attr(tokens, at) {
            at = next;
            continue;
        }
        let (flags, item_start) = collect_outer_attrs(tokens, at);
        let item_linux = in_linux_only || flags.is_linux_only;
        let item_test = in_test || flags.is_test_cfg;
        let after_vis = skip_visibility(tokens, item_start);
        if tokens.get(after_vis).is_some_and(|t| t.is_ident("mod"))
            && let Some(TokenKind::Ident(name)) = tokens.get(after_vis + 1).map(|t| &t.kind)
        {
            match tokens.get(after_vis + 2).map(|t| &t.kind) {
                Some(TokenKind::Punct(';')) => {
                    let targets = if let Some(rel) = flags.path {
                        vec![file_dir.join(rel)]
                    } else {
                        vec![
                            child_dir.join(format!("{name}.rs")),
                            child_dir.join(name).join("mod.rs"),
                        ]
                    };
                    for target in targets {
                        if item_linux {
                            mods.linux.insert(target.clone());
                        } else {
                            mods.cross.insert(target.clone());
                        }
                        if item_test {
                            mods.test.insert(target);
                        }
                    }
                    at = after_vis + 3;
                    continue;
                }
                Some(TokenKind::Punct('{')) => {
                    let close = matching_delim(tokens, after_vis + 2, '{', '}');
                    let body = &tokens[after_vis + 3..close.min(tokens.len())];
                    let nested_dir = match flags.path {
                        Some(rel) => file_dir.join(rel),
                        None => child_dir.join(name),
                    };
                    collect_external_mods(&nested_dir, file_dir, body, item_linux, item_test, mods);
                    at = (close + 1).min(tokens.len());
                    continue;
                }
                _ => {}
            }
        }
        at = skip_item_or_stmt(tokens, item_start).max(at + 1);
    }
}

fn module_child_dir(package_dir: &Path, file: &Path) -> PathBuf {
    let dir = file.parent().unwrap_or(file);
    let is_crate_root_dir = file
        .strip_prefix(package_dir)
        .ok()
        .and_then(|rel| rel.parent())
        .is_some_and(|parent| {
            matches!(
                parent.to_str(),
                Some("tests" | "src/bin" | "examples" | "benches")
            )
        });
    if is_crate_root_dir {
        return dir.to_path_buf();
    }
    match file.file_name().and_then(|n| n.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => dir.to_path_buf(),
        _ => match file.file_stem() {
            Some(stem) => dir.join(stem),
            None => dir.to_path_buf(),
        },
    }
}

/// Classifies a package's files into `(linux_files, test_files)` by iterating
/// external `mod` edges to a fixed point. Rebuilds `ExternalMods` each round
/// so modules discovered to be Linux-only don't leave stale cross-platform
/// edges behind, and uses exact file paths so a cross-platform parent module
/// doesn't shadow a nested `#[cfg(target_os = "linux")]` submodule.
fn classify_files(
    package_dir: &Path,
    tokenized: &[(PathBuf, Vec<Token>)],
) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let tests_dir = package_dir.join("tests");
    let mut linux_files = HashSet::new();
    let mut test_files = HashSet::new();
    for (file, tokens) in tokenized {
        if has_file_linux_cfg(tokens) {
            linux_files.insert(file.clone());
        }
        if file.starts_with(&tests_dir) || has_file_test_cfg(tokens) {
            test_files.insert(file.clone());
        }
    }
    loop {
        let before = (linux_files.len(), test_files.len());
        let mut mods = ExternalMods::default();
        for (file, tokens) in tokenized {
            let child_dir = module_child_dir(package_dir, file);
            let file_dir = file.parent().unwrap_or(file);
            collect_external_mods(
                &child_dir,
                file_dir,
                tokens,
                linux_files.contains(file),
                test_files.contains(file),
                &mut mods,
            );
        }
        for (file, _) in tokenized {
            if mods.linux.contains(file) && !mods.cross.contains(file) {
                linux_files.insert(file.clone());
            }
            if mods.test.contains(file) {
                test_files.insert(file.clone());
            }
        }
        if (linux_files.len(), test_files.len()) == before {
            break;
        }
    }
    (linux_files, test_files)
}

/// Extracts ungated `#[test]` functions and test helpers from `tokens`.
fn parse_test_items(tokens: &[Token], in_test_code: bool, out: &mut ParsedFile) {
    if has_file_linux_cfg(tokens) {
        return;
    }
    let mut at = 0;
    while at < tokens.len() {
        if let Some((true, _, next)) = parse_attr(tokens, at) {
            at = next;
            continue;
        }
        let (flags, item_start) = collect_outer_attrs(tokens, at);
        if flags.is_linux_only {
            at = skip_item_or_stmt(tokens, item_start);
            continue;
        }
        let item_in_test = in_test_code || flags.is_test_cfg;
        let after_vis = skip_visibility(tokens, item_start);
        // Inline module: recurse.
        if tokens.get(after_vis).is_some_and(|t| t.is_ident("mod"))
            && matches!(
                tokens.get(after_vis + 1).map(|t| &t.kind),
                Some(TokenKind::Ident(_))
            )
            && tokens.get(after_vis + 2).is_some_and(|t| t.is_punct('{'))
        {
            let close = matching_delim(tokens, after_vis + 2, '{', '}');
            let body = &tokens[after_vis + 3..close.min(tokens.len())];
            parse_test_items(body, item_in_test, out);
            at = (close + 1).min(tokens.len());
            continue;
        }
        // Function item.
        let fn_pos = skip_fn_qualifiers(tokens, after_vis);
        if tokens.get(fn_pos).is_some_and(|t| t.is_ident("fn"))
            && let Some(Token {
                kind: TokenKind::Ident(name),
                line,
            }) = tokens.get(fn_pos + 1)
            && let Some((open, close)) = find_item_body(tokens, fn_pos + 2)
        {
            if flags.is_test {
                out.tests.push(UngatedTest {
                    name: name.clone(),
                    line: *line,
                    tokens: ungated_tokens(&tokens[open + 1..close]),
                });
            } else if item_in_test {
                out.helpers.push(Helper {
                    name: name.clone(),
                    kind: HelperKind::Fn,
                    tokens: ungated_tokens(&tokens[open + 1..close]),
                });
            }
            at = (close + 1).min(tokens.len());
            continue;
        }
        // Const or static item inside test code.
        if item_in_test
            && tokens
                .get(after_vis)
                .is_some_and(|t| t.is_ident("const") || t.is_ident("static"))
        {
            let mut name_pos = after_vis + 1;
            if tokens.get(name_pos).is_some_and(|t| t.is_ident("mut")) {
                name_pos += 1;
            }
            if let Some(TokenKind::Ident(name)) = tokens.get(name_pos).map(|t| &t.kind) {
                let end = skip_item_or_stmt(tokens, item_start);
                if name != "_" {
                    out.helpers.push(Helper {
                        name: name.clone(),
                        kind: HelperKind::Const,
                        tokens: ungated_tokens(&tokens[name_pos + 1..end]),
                    });
                }
                at = end;
                continue;
            }
        }
        at = skip_item_or_stmt(tokens, item_start).max(at + 1);
    }
}

/// Finds the `{ ... }` body of a function starting from after its name,
/// skipping generic parameters, parameter list, return type, and `where`
/// clause. Returns `None` if the function ends with `;`.
fn find_item_body(tokens: &[Token], mut at: usize) -> Option<(usize, usize)> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    while at < tokens.len() {
        match tokens[at].kind {
            TokenKind::Punct('(') => paren += 1,
            TokenKind::Punct(')') => paren = paren.saturating_sub(1),
            TokenKind::Punct('[') => bracket += 1,
            TokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            TokenKind::Punct(';') if paren == 0 && bracket == 0 => return None,
            TokenKind::Punct('{') if paren == 0 && bracket == 0 => {
                let close = matching_delim(tokens, at, '{', '}');
                return (close < tokens.len()).then_some((at, close));
            }
            _ => {}
        }
        at += 1;
    }
    None
}

#[derive(Clone, Default, PartialEq, Eq)]
struct HelperTraits {
    kind: Option<HelperKind>,
    proc: bool,
    systemd: bool,
    musl: bool,
    merge_proof: bool,
    stand_in: bool,
}

impl HelperTraits {
    fn merge(&mut self, other: &Self) -> bool {
        let before = self.clone();
        self.proc |= other.proc;
        self.systemd |= other.systemd;
        self.musl |= other.musl;
        self.merge_proof |= other.merge_proof;
        self.stand_in |= other.stand_in;
        *self != before
    }
}

fn references_helper(tokens: &[Token], name: &str, kind: HelperKind) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        if !token.is_ident(name) {
            return false;
        }
        if index > 0 && tokens[index - 1].is_punct('.') {
            return false;
        }
        match kind {
            HelperKind::Const => true,
            HelperKind::Fn => {
                tokens.get(index + 1).is_some_and(|next| next.is_punct('('))
                    || (tokens.get(index + 1).is_some_and(|t| t.is_punct(':'))
                        && tokens.get(index + 2).is_some_and(|t| t.is_punct(':'))
                        && tokens.get(index + 3).is_some_and(|t| t.is_punct('<')))
            }
        }
    })
}

fn uses_proc(tokens: &[Token]) -> Option<usize> {
    tokens.iter().find_map(|token| match &token.kind {
        TokenKind::String(text) if text == "/proc" || text.contains("/proc/") => Some(token.line),
        _ => None,
    })
}

fn uses_systemd_run(tokens: &[Token]) -> Option<usize> {
    tokens.iter().find_map(|token| match &token.kind {
        TokenKind::String(text) if text.contains("systemd-run") => Some(token.line),
        _ => None,
    })
}

fn uses_musl_triple(tokens: &[Token]) -> Option<usize> {
    tokens.iter().find_map(|token| {
        let TokenKind::String(text) = &token.kind else {
            return None;
        };
        MUSL_TRIPLES
            .iter()
            .any(|triple| {
                text == triple
                    || text.contains(&format!("--target={triple}"))
                    || text.contains(&format!("--target {triple}"))
                    || text.starts_with(&format!("target/{triple}/"))
                    || text.contains(&format!("/{triple}/release/"))
            })
            .then_some(token.line)
    })
}

fn calls_merge_full_proof(tokens: &[Token]) -> Option<(usize, &'static str)> {
    tokens.iter().enumerate().find_map(|(index, token)| {
        let TokenKind::Ident(name) = &token.kind else {
            return None;
        };
        let helper = MERGE_FULL_PROOF_HELPERS
            .iter()
            .copied()
            .find(|&h| h == name)?;
        tokens
            .get(index + 1)
            .is_some_and(|next| next.kind == TokenKind::Punct('('))
            .then_some((token.line, helper))
    })
}

fn uses_stand_in_proof(tokens: &[Token]) -> bool {
    tokens.iter().any(|token| match &token.kind {
        TokenKind::Ident(name) => name == "standing_in",
        TokenKind::String(text) => text == "STAND_IN_PROOF",
        _ => false,
    })
}

fn propagate_helpers(
    helpers: &[Helper],
    check_merge: bool,
    shared: &BTreeMap<String, HelperTraits>,
) -> BTreeMap<String, HelperTraits> {
    let mut map: BTreeMap<String, HelperTraits> = shared.clone();
    let mut local_names = HashSet::new();
    for helper in helpers {
        let traits = HelperTraits {
            kind: Some(helper.kind),
            proc: uses_proc(&helper.tokens).is_some(),
            systemd: uses_systemd_run(&helper.tokens).is_some(),
            musl: uses_musl_triple(&helper.tokens).is_some(),
            merge_proof: check_merge && calls_merge_full_proof(&helper.tokens).is_some(),
            stand_in: check_merge && uses_stand_in_proof(&helper.tokens),
        };
        if local_names.insert(helper.name.clone()) {
            map.insert(helper.name.clone(), traits);
        } else if let Some(existing) = map.get_mut(&helper.name) {
            existing.merge(&traits);
        }
    }
    loop {
        let mut changed = false;
        let snapshot = map.clone();
        for helper in helpers {
            let Some(current) = map.get_mut(&helper.name) else {
                continue;
            };
            for (other, traits) in &snapshot {
                if other == &helper.name {
                    continue;
                }
                let Some(kind) = traits.kind else {
                    continue;
                };
                if references_helper(&helper.tokens, other, kind) && current.merge(traits) {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    map
}

fn declares_mod(tokens: &[Token], name: &str) -> bool {
    tokens.windows(3).any(|window| {
        window[0].is_ident("mod") && window[1].is_ident(name) && window[2].is_punct(';')
    })
}

fn macos_tests_in_package(root: &Path, package: &Package) -> Result<Vec<String>, Problem> {
    let files = score::rust_files(&package.directory)?;
    let mut tokenized = Vec::with_capacity(files.len());
    for file in files {
        let source = fs::read_to_string(&file)
            .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
        let tokens = tokenize(&source);
        tokenized.push((file, tokens));
    }

    // Pass 1: identify Linux-only files/modules and external `#[cfg(test)]` modules.
    let (linux_files, test_files) = classify_files(&package.directory, &tokenized);
    let tests_dir = package.directory.join("tests");

    // Collect shared helpers from `<package>/tests/common/`.
    let common_dir = package.directory.join("tests/common");
    let mut common_helpers = Vec::new();
    for (file, tokens) in &tokenized {
        if !file.starts_with(&common_dir) || linux_files.contains(file) {
            continue;
        }
        let mut parsed = ParsedFile::default();
        parse_test_items(tokens, true, &mut parsed);
        common_helpers.extend(parsed.helpers);
    }
    let common_traits = propagate_helpers(&common_helpers, false, &BTreeMap::new());

    // Pass 2: check every ungated `#[test]` in non-Linux-only files.
    let merge_dir = package.directory.join("tests/merge");
    let merge_shared = merge_dir.join("shared.rs");
    let mut findings = Vec::new();
    for (file, tokens) in &tokenized {
        if linux_files.contains(file) {
            continue;
        }
        let in_tests_dir = file.starts_with(&tests_dir);
        let is_test_file = test_files.contains(file);
        let check_merge =
            package.name == "xtask" && file.starts_with(&merge_dir) && *file != merge_shared;
        let mut parsed = ParsedFile::default();
        parse_test_items(tokens, is_test_file, &mut parsed);
        if parsed.tests.is_empty() {
            continue;
        }
        let empty = BTreeMap::new();
        let shared = if in_tests_dir && declares_mod(tokens, "common") {
            &common_traits
        } else {
            &empty
        };
        let helpers = propagate_helpers(&parsed.helpers, check_merge, shared);
        let shown = file
            .strip_prefix(root)
            .unwrap_or(file)
            .display()
            .to_string();
        for test in &parsed.tests {
            let helper_with = |pred: fn(&HelperTraits) -> bool| -> Option<&str> {
                helpers.iter().find_map(|(name, traits)| {
                    (pred(traits)
                        && traits
                            .kind
                            .is_some_and(|kind| references_helper(&test.tokens, name, kind)))
                    .then_some(name.as_str())
                })
            };
            let stand_in = check_merge
                && (uses_stand_in_proof(&test.tokens) || helper_with(|t| t.stand_in).is_some());

            if let Some(line) = uses_proc(&test.tokens) {
                findings.push(format!(
                    "{shown}:{line}: test `{}` uses `/proc/` without `#[cfg(target_os = \"linux\")]`",
                    test.name
                ));
            } else if let Some(helper) = helper_with(|t| t.proc) {
                findings.push(format!(
                    "{shown}:{}: test `{}` uses `{helper}` (which reads `/proc/`) without `#[cfg(target_os = \"linux\")]`",
                    test.line, test.name
                ));
            }
            if let Some(line) = uses_systemd_run(&test.tokens) {
                findings.push(format!(
                    "{shown}:{line}: test `{}` uses `systemd-run` without `#[cfg(target_os = \"linux\")]`",
                    test.name
                ));
            } else if let Some(helper) = helper_with(|t| t.systemd) {
                findings.push(format!(
                    "{shown}:{}: test `{}` uses `{helper}` (which invokes `systemd-run`) without `#[cfg(target_os = \"linux\")]`",
                    test.line, test.name
                ));
            }
            if let Some(line) = uses_musl_triple(&test.tokens) {
                findings.push(format!(
                    "{shown}:{line}: test `{}` uses a musl target triple without `#[cfg(target_os = \"linux\")]`",
                    test.name
                ));
            } else if let Some(helper) = helper_with(|t| t.musl) {
                findings.push(format!(
                    "{shown}:{}: test `{}` uses `{helper}` (which references a musl target triple) without `#[cfg(target_os = \"linux\")]`",
                    test.line, test.name
                ));
            }
            if check_merge && !stand_in {
                if let Some((line, helper)) = calls_merge_full_proof(&test.tokens) {
                    findings.push(format!(
                        "{shown}:{line}: test `{}` calls `{helper}` without a stand-in proof or `#[cfg(target_os = \"linux\")]`",
                        test.name
                    ));
                } else if let Some(helper) = helper_with(|t| t.merge_proof) {
                    findings.push(format!(
                        "{shown}:{}: test `{}` calls `{helper}` (a full-proof merge helper) without a stand-in proof or `#[cfg(target_os = \"linux\")]`",
                        test.line, test.name
                    ));
                }
            }
        }
    }
    Ok(findings)
}

/// Whether every standalone `.rs` fixture under `FIXTURES`, outside
/// `UNFORMATTED_FIXTURES`, passes `rustfmt --edition 2024 --check`.
fn fixtures_formatted(root: &Path) -> Result<bool, Problem> {
    let files = fixture_files(root)?;
    if files.is_empty() {
        return Ok(true);
    }
    let rustfmt = env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
    let name = rustfmt.to_string_lossy();
    let status = Command::new(&rustfmt)
        .args(["--edition", "2024", "--check", "--"])
        .args(&files)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()))
        .status()
        .map_err(|error| Problem(format!("couldn't run `{name}`: {error}")))?;
    Ok(status.success())
}

/// The `.rs` files under `FIXTURES`, relative to `root`, leaving out any
/// under `UNFORMATTED_FIXTURES`. A tree without `FIXTURES` has none.
fn fixture_files(root: &Path) -> Result<Vec<PathBuf>, Problem> {
    let base = root.join(FIXTURES);
    if !base.exists() {
        return Ok(Vec::new());
    }
    let opt_out = base.join(UNFORMATTED_FIXTURES);
    Ok(score::rust_files(&base)?
        .into_iter()
        .filter(|path| !path.starts_with(&opt_out))
        .map(|path| path.strip_prefix(root).unwrap_or(&path).to_path_buf())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_digest_on_each_harness_line_is_kept() {
        let [a, b, c] = ["a", "b", "c"].map(|letter| letter.repeat(64));
        let pins = format!(
            "# HARNESS claude 1.0.0 {a}\n\nHARNESS claude 1.0.0 {a}\nHARNESS codex 0.1.0 {b} - {c}\nHARNESS codex 0.2.0 {}\n",
            "A".repeat(64)
        );
        assert_eq!(harness_digests(&pins), [&a, &b, &c]);
    }

    /// A pin check that this tree no longer has by its name would leave a
    /// stale pin to the end of the tests.
    #[test]
    fn the_tree_has_each_pin_check() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for [package, program, test] in PINS {
            let file = format!("crates/{package}/tests/{program}.rs");
            let source = fs::read_to_string(root.join(&file)).unwrap();
            assert!(source.contains(&format!("\nfn {test}() {{\n")), "{file}");
        }
    }

    /// The cases of github-slugger's published fixtures that are all ASCII,
    /// as the documents are, in the order that one slugger reads them.
    #[test]
    fn each_anchor_is_the_one_that_github_slugger_makes() {
        let cases = [
            ("alpha", "alpha"),
            ("alpha", "alpha-1"),
            ("bravoCharlieDelta", "bravocharliedelta"),
            ("__proto__", "__proto__"),
            ("__proto__", "__proto__-1"),
            ("hasOwnProperty", "hasownproperty"),
            ("echo", "echo"),
            ("echo", "echo-1"),
            ("echo 1", "echo-1-1"),
            ("echo-1", "echo-1-2"),
            ("echo", "echo-2"),
            ("foxtrot-1", "foxtrot-1"),
            ("foxtrot", "foxtrot"),
            ("foxtrot", "foxtrot-2"),
            ("heading with a - dash", "heading-with-a---dash"),
            (
                "heading with an _ underscore",
                "heading-with-an-_-underscore",
            ),
            ("heading with a period.txt", "heading-with-a-periodtxt"),
            (
                "exchange.bind_headers(exchange, routing [, bindCallback])",
                "exchangebind_headersexchange-routing--bindcallback",
            ),
            (" ", "-"),
            (" a", "-a"),
            ("a ", "a-"),
            (" a ", "-a-"),
            ("-a-", "-a--1"),
            ("golf", "golf"),
            ("golf", "golf-1"),
            ("golf", "golf-2"),
            ("dash-dash", "dash-dash"),
            (":smile: - a gemoji", "smile---a-gemoji"),
            (":ok: No underscore", "ok-no-underscore"),
            (":ok_hand: Single", "ok_hand-single"),
            (
                ":ok_hand::hatched_chick: Two in a row with no spaces",
                "ok_handhatched_chick-two-in-a-row-with-no-spaces",
            ),
            (
                ":ok_hand: :hatched_chick: Two in a row",
                "ok_hand-hatched_chick-two-in-a-row",
            ),
        ];
        let (titles, made): (Vec<&str>, Vec<&str>) = cases.into_iter().unzip();
        assert_eq!(anchors_of(titles), made);
    }

    /// GitHub reads code in a heading as its text, and leaves out closing
    /// `#`s and a fence's lines, as it renders these headings of SPEC.md and
    /// HARNESS.md, and a heading with closing `#`s.
    #[test]
    fn a_documents_anchors_are_those_github_makes_for_its_headings() {
        let text = "#### What `ap` leaves out of ACP\n\n### Budgets\n\n```\n# Fenced\n```\n\n### Budgets\n\n### Closing hashes ##\n";
        let made = [
            "what-ap-leaves-out-of-acp",
            "budgets",
            "budgets-1",
            "closing-hashes",
        ];
        assert_eq!(anchors(text), HashSet::from(made.map(String::from)));
    }

    /// A line is indented code four columns past where the text of the list
    /// item it's in starts, after a blank line or more code. A paragraph's
    /// line is never indented code, and a fence's lines are always code.
    #[test]
    fn indented_code_is_four_columns_past_the_text_of_its_list_item() {
        let lines = [
            ("10. An item", false),
            ("", false),
            ("    Its text.", false),
            ("", false),
            ("        Its code.", true),
            ("    - A nested item", false),
            ("", false),
            ("          Its code.", true),
            ("", false),
            ("Prose, which ends both items.", false),
            ("", false),
            ("    Code.", true),
            ("    More code.", true),
            ("Prose.", false),
            ("    Not code.", false),
            ("```", true),
            ("- A fenced line.", true),
            ("```", true),
        ];
        let (lines, expected): (Vec<&str>, Vec<bool>) = lines.into_iter().unzip();
        assert_eq!(code(&lines), expected);
    }

    /// GitHub's Markdown API renders `RENDERED` with each line that holds
    /// `CODE` in a code block, each that holds `TEXT` out of one, and links to
    /// `LINKED`, in order.
    #[test]
    fn code_and_links_are_what_github_renders() {
        let lines: Vec<&str> = RENDERED.lines().collect();
        let code = code(&lines);
        for (line, code) in lines.iter().zip(&code) {
            assert!(!line.contains("CODE") || *code, "{line}");
            assert!(!line.contains("TEXT") || !*code, "{line}");
        }
        let prose = prose(&lines, &code);
        let linked: Vec<&str> = prose.iter().flat_map(|line| destinations(line)).collect();
        assert_eq!(linked, LINKED);
    }

    const LINKED: [&str; 9] = [
        "h.md", "a.md", "b.md", "i.png", "c.md#d", "f.md", "#g", "j.md", "h2.md",
    ];

    const RENDERED: &str = r#"# Heading with [a link](h.md)

10. An item, TEXT1, with [a](a.md "a title").

    Its text, TEXT2, with `code that runs
    across lines, [no](x1.md)` and [b](<b.md>).

        CODE1 in the item, [no](x2.md).
    - A nested item, TEXT3, with ![an image](i.png).

          CODE2 in the nested item.

Prose, TEXT4, which ends both items, with ``a ` tick [no](x3.md)``.

    CODE3 after a blank line.
    CODE4 that goes on.
Prose, TEXT5, with a lone \` tick, [c](c.md#d), and `e`.
    TEXT6 goes on, with [`f`](f.md), [g](#g), and [j]( j.md ).

```text
CODE5 in a fence, [no](x4.md).
```

- An item, TEXT7.

  ```sh
  CODE6 in a fenced block in the item.
  ```

| TEXT8 | [h](h2.md) |
|---|---|
"#;

    #[test]
    fn a_git_of_the_version_a_test_needs_or_later_is_new_enough() {
        let needs = [2, 52, 0];
        assert!(new_enough("git version 2.52.0\n", needs));
        assert!(new_enough("git version 2.52.1 (Apple Git-155)\n", needs));
        assert!(new_enough("git version 2.53.0.windows.1\n", needs));
        assert!(!new_enough("git version 2.51.3\n", needs));
        assert!(!new_enough("", needs));
    }

    #[test]
    fn linux_only_cfg_predicates_are_distinguished_from_cross_platform_ones() {
        let linux = |expr: &str| is_linux_only_cfg(&tokenize(expr));
        assert!(linux("target_os = \"linux\""));
        assert!(linux("all(test, target_os = \"linux\")"));
        assert!(linux(
            "all(target_os = \"linux\", target_arch = \"x86_64\")"
        ));
        assert!(linux(
            "any(target_os = \"linux\", all(test, target_os = \"linux\"))"
        ));
        assert!(!linux("target_os = \"macos\""));
        assert!(!linux("any(target_os = \"linux\", target_os = \"macos\")"));
        assert!(!linux("not(target_os = \"linux\")"));
        assert!(!linux("not(target_os = \"macos\")"));
        assert!(!linux("test"));
    }

    #[test]
    fn comments_char_literals_and_raw_strings_do_not_confuse_test_scanning() {
        let proc_path = ["/pr", "oc/self/stat"].concat();
        let source = format!(
            "// {proc_path}\n/* /* {proc_path} */ */\n#[test]\nfn ignores_comments_and_braces() {{\n    let open = '{{';\n    let close = '}}';\n    let _ = (open, close, r#\"plain\"#);\n}}\n\n#[cfg(all(test, target_os = \"linux\"))]\nmod linux_only {{\n    #[test]\n    fn allowed() {{\n        let _ = \"{proc_path}\";\n    }}\n}}\n"
        );
        let tokens = tokenize(&source);
        let mut parsed = ParsedFile::default();
        parse_test_items(&tokens, true, &mut parsed);
        assert_eq!(parsed.tests.len(), 1);
        assert_eq!(parsed.tests[0].name, "ignores_comments_and_braces");
        assert!(uses_proc(&parsed.tests[0].tokens).is_none());
    }

    #[test]
    fn musl_triple_detection_flags_targets_and_skips_asset_names() {
        let triple = ["x86_64-unknown-", "linux-musl"].concat();
        let flag = |code: &str| uses_musl_triple(&tokenize(code)).is_some();
        assert!(flag(&format!("let _ = \"{triple}\";")));
        assert!(flag(&format!("let _ = \"--target={triple}\";")));
        assert!(flag(&format!("let _ = \"--target {triple}\";")));
        assert!(flag(&format!("let _ = \"target/{triple}/release/ap\";")));
        assert!(!flag(&format!("let _ = \"codex-{triple}.zst\";")));
        assert!(!flag(&format!("let _ = \"target/{triple}\";")));
        assert!(!flag(&format!(
            "let _ = \"t1-guest/{triple}/debug/.cargo-lock\";"
        )));
    }

    #[test]
    fn helper_propagation_catches_ungated_test_calling_linux_helper() {
        let proc_path = ["/pr", "oc/locks"].concat();
        let source = format!(
            "const _: &str = \"{proc_path}\";\nfn read_locks() -> &'static str {{\n    \"{proc_path}\"\n}}\n\n#[test]\nfn uses_helper() {{\n    let _ = read_locks();\n}}\n\n#[test]\nfn field_and_annotation_do_not_match_fn_helper() {{\n    let read_locks: u32 = 1;\n    let _ = (read_locks, read_locks::<u32>());\n}}\n"
        );
        let tokens = tokenize(&source);
        let mut parsed = ParsedFile::default();
        parse_test_items(&tokens, true, &mut parsed);
        let helpers = propagate_helpers(&parsed.helpers, false, &BTreeMap::new());
        assert!(!helpers.contains_key("_"));
        assert!(helpers.get("read_locks").is_some_and(|h| h.proc));
        assert!(references_helper(
            &parsed.tests[0].tokens,
            "read_locks",
            HelperKind::Fn
        ));
        assert!(!references_helper(
            &tokenize("let read_locks: u32 = 1; S { read_locks: 2 }"),
            "read_locks",
            HelperKind::Fn
        ));
        assert!(references_helper(
            &tokenize("read_locks::<u32>()"),
            "read_locks",
            HelperKind::Fn
        ));
    }

    #[test]
    fn inner_cfg_tail_expr_and_const_fn_skip_only_linux_code() {
        let proc_path = ["/pr", "oc/self/stat"].concat();
        let systemd = ["systemd", "-run"].concat();
        let source = format!(
            "#[cfg(target_os = \"linux\")]\nconst fn linux_only_const_fn<A, B>() -> usize {{\n    let _ = \"{proc_path}\";\n    1\n}}\n\n#[test]\nfn array_and_tail_expr() {{\n    #[cfg(target_os = \"linux\")]\n    const fn inner_generic<A, B>() {{\n        let _ = \"{proc_path}\";\n    }}\n    let items = [\n        #[cfg(target_os = \"linux\")]\n        \"{proc_path}\",\n        \"ok\",\n    ];\n    if !items.is_empty() {{\n        #[cfg(target_os = \"linux\")]\n        check(\"{proc_path}\")\n    }}\n    let _ = \"{systemd}\";\n}}\n\nmod inline_linux {{\n    #![cfg(target_os = \"linux\")]\n    #[test]\n    fn skipped() {{\n        let _ = \"{proc_path}\";\n    }}\n}}\n"
        );
        let tokens = tokenize(&source);
        let mut parsed = ParsedFile::default();
        parse_test_items(&tokens, true, &mut parsed);
        assert_eq!(parsed.tests.len(), 1);
        assert_eq!(parsed.tests[0].name, "array_and_tail_expr");
        // All `/proc/` references are inside `#[cfg(target_os = "linux")]`
        // (including a generic `const fn`, an array element, and a tail
        // expression before `}`), while `systemd-run` after `}` is still seen.
        assert!(uses_proc(&parsed.tests[0].tokens).is_none());
        assert!(uses_systemd_run(&parsed.tests[0].tokens).is_some());
    }

    #[test]
    fn stray_closing_delimiters_do_not_hang_the_scanner() {
        let tokens = tokenize("} ) ] #[test] fn after() {}\n");
        let mut mods = ExternalMods::default();
        collect_external_mods(
            Path::new("/pkg/src"),
            Path::new("/pkg/src"),
            &tokens,
            false,
            false,
            &mut mods,
        );
        let mut parsed = ParsedFile::default();
        parse_test_items(&tokens, true, &mut parsed);
        assert_eq!(parsed.tests.len(), 1);
        assert_eq!(parsed.tests[0].name, "after");
    }

    #[test]
    fn classify_files_handles_sorted_linux_parents_nested_submodules_and_common() {
        let pkg = Path::new("/pkg");
        // Sorted order visits `a.rs` before `lib.rs` (parent of `a`), and
        // `backend/linux.rs` under cross-platform `backend/mod.rs`.
        let tokenized = vec![
            (PathBuf::from("/pkg/src/a.rs"), tokenize("mod b;\n")),
            (PathBuf::from("/pkg/src/a/b.rs"), tokenize("")),
            (
                PathBuf::from("/pkg/src/backend/mod.rs"),
                tokenize("#[cfg(target_os = \"linux\")]\nmod linux;\n"),
            ),
            (PathBuf::from("/pkg/src/backend/linux.rs"), tokenize("")),
            (PathBuf::from("/pkg/src/extra.rs"), tokenize("")),
            (
                PathBuf::from("/pkg/src/file_test.rs"),
                tokenize("#![cfg(test)]\nmod helper;\n"),
            ),
            (PathBuf::from("/pkg/src/file_test/helper.rs"), tokenize("")),
            (
                PathBuf::from("/pkg/src/lib.rs"),
                tokenize(
                    "pub const fn helper() -> usize { 1 }\n#[cfg(target_os = \"linux\")]\nmod a;\nmod backend;\n#[cfg(target_os = \"linux\")]\nmod outer { mod inner; }\n#[cfg(test)]\nmod extra;\n",
                ),
            ),
            (PathBuf::from("/pkg/src/inner.rs"), tokenize("")),
            (PathBuf::from("/pkg/src/outer/inner.rs"), tokenize("")),
            (
                PathBuf::from("/pkg/tests/api.rs"),
                tokenize("#![cfg(target_os = \"linux\")]\nmod common;\n"),
            ),
            (
                PathBuf::from("/pkg/tests/build.rs"),
                tokenize("mod common;\n"),
            ),
            (PathBuf::from("/pkg/tests/common/mod.rs"), tokenize("")),
        ];
        let (linux_files, test_files) = classify_files(pkg, &tokenized);
        assert!(linux_files.contains(Path::new("/pkg/src/a.rs")));
        assert!(linux_files.contains(Path::new("/pkg/src/a/b.rs")));
        assert!(!linux_files.contains(Path::new("/pkg/src/backend/mod.rs")));
        assert!(linux_files.contains(Path::new("/pkg/src/backend/linux.rs")));
        assert!(linux_files.contains(Path::new("/pkg/src/outer/inner.rs")));
        assert!(!linux_files.contains(Path::new("/pkg/src/inner.rs")));
        assert!(linux_files.contains(Path::new("/pkg/tests/api.rs")));
        assert!(!linux_files.contains(Path::new("/pkg/tests/common/mod.rs")));
        assert!(test_files.contains(Path::new("/pkg/src/extra.rs")));
        assert!(test_files.contains(Path::new("/pkg/src/file_test.rs")));
        assert!(test_files.contains(Path::new("/pkg/src/file_test/helper.rs")));
    }

    #[test]
    fn diff_hunks_parse_edits_insertions_and_deletions() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -2 +2 @@ fn answer()
-    42
+    43
@@ -5,0 +6,3 @@
+fn added() {}
@@ -10,2 +12,0 @@
-fn removed() {}
@@ -15,3 +15,4 @@
-@@ -99 +99 @@
+@@ -100 +100 @@
";
        let hunks = parse_diff_hunks(diff);
        assert_eq!(hunks.old, [(2, 2), (10, 11), (15, 17)]);
        assert_eq!(hunks.new, [(2, 2), (6, 8), (15, 18)]);
    }

    #[test]
    fn line_spans_separate_library_code_from_inline_and_file_tests() {
        let source = "\
pub fn answer() -> u32 {
    42
}

// comment between items

#[cfg(test)]
mod tests {
    #[test]
    fn checks() {}
}

mod inner {
    pub fn helper() {}

    #[cfg(all(test, target_os = \"linux\"))]
    mod linux_tests {
        #[test]
        fn only_linux() {}
    }
}

#[test]
fn top_level_test() {}

#[cfg(test)]
mod external;
";
        let spans = file_line_spans(&tokenize(source), false);
        assert!(spans.overlaps_code(1, 3));
        assert!(!spans.overlaps_test(1, 3));
        // Comment and blank lines between items belong to neither span.
        assert!(!spans.overlaps_code(4, 6));
        assert!(!spans.overlaps_test(4, 6));
        assert!(spans.overlaps_test(7, 11));
        assert!(!spans.overlaps_code(7, 11));
        assert!(spans.overlaps_code(14, 14));
        assert!(spans.overlaps_test(16, 20));
        assert!(spans.overlaps_test(23, 24));
        assert!(spans.overlaps_test(26, 27));
        assert!(!spans.overlaps_code(26, 27));

        let file_cfg = file_line_spans(&tokenize("#![cfg(test)]\nfn helper() {}\n"), false);
        assert!(file_cfg.code.is_empty());
        assert!(file_cfg.overlaps_test(2, 2));

        let external = file_line_spans(&tokenize("fn helper() {}\n"), true);
        assert!(external.code.is_empty());
        assert!(external.overlaps_test(1, 1));
    }

    /// A package of a made-up workspace at `root`, in `directory`, built from
    /// itself and `built_from`, and tested with those and `dev`.
    fn package(root: &Path, name: &str, built_from: &[&str], dev: &[&str]) -> Package {
        let directory = if name == XTASK {
            name.to_string()
        } else {
            format!("crates/{name}")
        };
        let mut from: Vec<String> = [name]
            .iter()
            .chain(built_from)
            .map(|n| n.to_string())
            .collect();
        from.sort();
        let mut tested_with = from.clone();
        tested_with.extend(dev.iter().map(|n| n.to_string()));
        tested_with.sort();
        Package {
            name: name.to_string(),
            directory: root.join(directory),
            fake: false,
            built_from: from,
            tested_with,
            programs: Vec::new(),
        }
    }

    /// A made-up workspace: `ap` is built from `git`, `t1` from `ap` and `git`,
    /// with `vmm` as a dev-dependency, and `xtask` from nothing.
    fn workspace(root: &Path) -> Vec<Package> {
        vec![
            package(root, XTASK, &[], &[]),
            package(root, "ap", &["git"], &[]),
            package(root, "git", &[], &[]),
            package(root, "vmm", &[], &[]),
            package(root, "t1", &["ap", "git"], &["vmm"]),
            package(root, "fake-harness", &[], &[]),
        ]
    }

    /// What each package named in `named` names: packages, and paths, in
    /// every file, and if `built`, in the files it is built from too.
    fn reads_of(packages: &[Package], named: &[(&str, bool, &[&str], &[&str])]) -> Vec<Reads> {
        let place = |name: &str| packages.iter().position(|p| p.name == name).unwrap();
        let mut reads: Vec<Reads> = packages.iter().map(|_| Reads::default()).collect();
        for (name, built, names, paths) in named {
            let Reads { all, built: from } = &mut reads[place(name)];
            for into in [Some(all), built.then_some(from)].into_iter().flatten() {
                into.packages.extend(names.iter().map(|name| place(name)));
                into.paths.extend(paths.iter().map(|path| path.to_string()));
            }
        }
        reads
    }

    fn runs(packages: &[Package], reads: &[Reads], changed: &[&str]) -> Vec<String> {
        let root = Path::new("/w");
        let changed: Vec<String> = changed.iter().map(|path| path.to_string()).collect();
        (packages.iter().zip(tested(root, packages, reads, &changed)))
            .filter(|(_, tested)| *tested)
            .map(|(package, _)| package.name.clone())
            .collect()
    }

    #[test]
    fn a_package_runs_when_it_or_a_package_it_is_tested_with_changed() {
        let packages = workspace(Path::new("/w"));
        let reads = reads_of(&packages, &[]);
        assert_eq!(runs(&packages, &reads, &["xtask/src/gate.rs"]), [XTASK]);
        assert_eq!(
            runs(&packages, &reads, &["crates/ap/src/main.rs"]),
            ["ap", "t1"]
        );
        assert_eq!(
            runs(&packages, &reads, &["crates/git/tests/oracle.rs"]),
            ["ap", "git", "t1"]
        );
        assert_eq!(
            runs(&packages, &reads, &["crates/vmm/build.rs"]),
            ["vmm", "t1"]
        );
        assert_eq!(runs(&packages, &reads, &["LICENSE"]), Vec::<String>::new());
    }

    #[test]
    fn a_change_to_what_every_test_reads_runs_every_package() {
        let packages = workspace(Path::new("/w"));
        let reads = reads_of(&packages, &[]);
        let every: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        for path in [
            "Cargo.lock",
            "Cargo.toml",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            "xtask/src/testrun.rs",
            "xtask/src/limit.rs",
            "xtask/src/workspace.rs",
        ] {
            assert_eq!(runs(&packages, &reads, &[path]), every, "{path}");
        }
        assert_eq!(
            runs(&packages, &reads, &["crates/ap/Cargo.toml"]),
            ["ap", "t1"]
        );
    }

    /// A path that a package's library names counts for each package tested
    /// with it, and one that only its tests name counts for it alone.
    #[test]
    fn a_path_runs_each_package_whose_code_or_whose_libraries_name_it() {
        let packages = workspace(Path::new("/w"));
        let reads = reads_of(
            &packages,
            &[
                ("ap", true, &[], &["guest/kernel/pin.toml"]),
                ("git", false, &[], &["SPEC.md"]),
                (XTASK, false, &[], &["harness"]),
            ],
        );
        assert_eq!(
            runs(&packages, &reads, &["guest/kernel/pin.toml"]),
            ["ap", "t1"]
        );
        assert_eq!(
            runs(&packages, &reads, &["guest/kernel/other"]),
            Vec::<String>::new()
        );
        assert_eq!(runs(&packages, &reads, &["SPEC.md"]), ["git"]);
        assert_eq!(runs(&packages, &reads, &["harness/journey/1.sh"]), [XTASK]);
        assert_eq!(
            runs(&packages, &reads, &["harness.md"]),
            Vec::<String>::new()
        );
    }

    /// T1 builds the fake harness with `cargo build`, which Cargo's
    /// dependencies don't say.
    #[test]
    fn a_package_that_code_names_runs_its_tests_too() {
        let packages = workspace(Path::new("/w"));
        let reads = reads_of(&packages, &[("ap", true, &["fake-harness"], &[])]);
        assert_eq!(
            runs(&packages, &reads, &["crates/fake-harness/src/main.rs"]),
            ["ap", "t1", "fake-harness"]
        );
        let reads = reads_of(&packages, &[("vmm", false, &["fake-harness"], &[])]);
        assert_eq!(
            runs(&packages, &reads, &["crates/fake-harness/src/main.rs"]),
            ["vmm", "fake-harness"]
        );
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A made-up workspace in the target directory, with a fresh `name`.
    fn made_up(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/unit")
            .join(name);
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        fs::create_dir_all(&root).unwrap();
        root.canonicalize().unwrap()
    }

    #[test]
    fn a_package_names_paths_and_packages_from_its_strings() {
        let root = made_up("package-reads");
        let packages = workspace(&root);
        write(
            &root.join("crates/ap/src/fetch.rs"),
            "const PIN: &str = include_str!(\"../../../guest/kernel/pin.toml\");\n\
             const OWN: &str = include_str!(\"../Cargo.toml\");\n\
             fn build() { cargo(\"fake-harness\"); }\n",
        );
        write(
            &root.join("crates/ap/tests/spec.rs"),
            "#[path = \"../../git/tests/plant.rs\"]\nmod plant;\n\
             const SPEC: &str = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../SPEC.md\");\n\
             const WORDS: &str = \"not a path\";\nconst ROOT: &str = \"../..\";\n\
             const VMM: &str = \"../../vmm\";\n",
        );
        write(
            &root.join("xtask/src/gate.rs"),
            "const PATHS: [&str; 3] = [\"crates/ap/src/\", \"t1\", \"HARNESS.md\"];\n",
        );
        let reads = |name: &str| {
            let package = packages.iter().find(|p| p.name == name).unwrap();
            package_reads(&root, &packages, package).unwrap()
        };
        let names = |named: &Named| -> Vec<String> {
            named
                .packages
                .iter()
                .map(|&at| packages[at].name.clone())
                .collect()
        };
        let ap = reads("ap");
        assert_eq!(names(&ap.all), ["git", "vmm", "fake-harness"]);
        assert_eq!(names(&ap.built), ["fake-harness"]);
        assert!(
            ap.all.paths.contains("guest/kernel/pin.toml"),
            "{:?}",
            ap.all.paths
        );
        assert!(ap.all.paths.contains("SPEC.md"), "{:?}", ap.all.paths);
        assert!(!ap.built.paths.contains("SPEC.md"), "{:?}", ap.built.paths);
        assert!(!ap.all.paths.iter().any(|path| path.contains("not a path")));
        let xtask = reads(XTASK);
        assert!(xtask.all.packages.is_empty(), "{:?}", names(&xtask.all));
        assert!(
            xtask.all.paths.contains("HARNESS.md"),
            "{:?}",
            xtask.all.paths
        );
    }

    /// What a test program declares, even a path the tree doesn't have yet,
    /// and each package under a directory it declares.
    #[test]
    fn a_package_reads_what_its_test_programs_declare() {
        let root = made_up("declared-reads");
        let mut packages = workspace(&root);
        let source = root.join("crates/ap/tests/data.rs");
        write(
            &source,
            "//! Its tests read `data.txt`, `crates/`, and `crates/git/tests/`.\n",
        );
        packages[1].programs.push(workspace::Part {
            selects: vec!["--test".to_string(), "data".to_string()],
            source: Some(source),
        });
        let reads = package_reads(&root, &packages, &packages[1]).unwrap();
        let names: Vec<&str> = (reads.all.packages.iter())
            .map(|&at| packages[at].name.as_str())
            .collect();
        assert_eq!(names, ["git", "vmm", "t1", "fake-harness"]);
        let paths: Vec<&str> = reads.all.paths.iter().map(String::as_str).collect();
        assert_eq!(paths, ["crates", "data.txt"]);
        assert!(reads.built.packages.is_empty() && reads.built.paths.is_empty());
    }

    /// The nightly job and the runner gate test `main` as it is, so they run
    /// every package's tests.
    #[test]
    fn a_tree_that_is_main_as_it_is_runs_every_package() {
        let root = made_up("selected");
        let packages = workspace(&root);
        for package in &packages {
            write(&package.directory.join("src/lib.rs"), "\n");
        }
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
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let names = |base: Option<&str>| {
            let (ran, skipped) = selected(&root, &packages, base).unwrap();
            let names = |list: Vec<&Package>| -> Vec<String> {
                list.into_iter().map(|p| p.name.clone()).collect()
            };
            (names(ran), names(skipped))
        };
        let every: Vec<String> = packages.iter().map(|p| p.name.clone()).collect();
        assert_eq!(names(None), (every.clone(), Vec::new()));
        assert_eq!(names(Some(base.trim())), (every.clone(), Vec::new()));
        write(&root.join(ledger::path(123)), "issue = 123\n");
        assert_eq!(names(Some(base.trim())), (every, Vec::new()));
        write(&root.join("xtask/src/lib.rs"), "fn changed() {}\n");
        let (ran, skipped) = names(Some(base.trim()));
        assert_eq!(ran, [XTASK]);
        assert_eq!(skipped, ["ap", "git", "vmm", "t1", "fake-harness"]);
    }

    /// The definition of done of the issue that made the selection, on this
    /// tree. A change under `crates/` alone doesn't run this test, so it
    /// asserts little that such a change could break: only that `t1` and `t2`
    /// name nothing in `xtask/`.
    #[test]
    fn this_tree_runs_no_test_of_t1_or_t2_for_xtask_alone_or_of_xtask_for_ap_alone() {
        let root = workspace::root().unwrap();
        let packages = workspace::packages(&root).unwrap();
        let reads: Vec<Reads> = (packages.iter())
            .map(|package| package_reads(&root, &packages, package).unwrap())
            .collect();
        let runs = |changed: &str| -> Vec<String> {
            let tested = tested(&root, &packages, &reads, &[changed.to_string()]);
            (packages.iter().zip(tested))
                .filter(|(_, tested)| *tested)
                .map(|(package, _)| package.name.clone())
                .collect()
        };
        let xtask = runs("xtask/src/gate.rs");
        assert!(xtask.iter().any(|name| name == XTASK), "{xtask:?}");
        assert!(
            !xtask.iter().any(|name| name == "t1" || name == "t2"),
            "{xtask:?}"
        );
        let ap = runs("crates/ap/src/main.rs");
        assert!(!ap.iter().any(|name| name == XTASK), "{ap:?}");
        let every: Vec<String> = packages.iter().map(|p| p.name.clone()).collect();
        assert_eq!(runs("Cargo.lock"), every);
    }
}
