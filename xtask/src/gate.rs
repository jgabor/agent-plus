//! `cargo xtask gate`: the checks a change must pass.

use crate::lock::Hold;
use crate::workspace::{self, Package, no_cargo};
use crate::{
    Problem, Verdict, accepts, base, bench, floors, ledger, lock, nightly, score, testrun,
};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::{env, fs, io};

struct Check {
    name: &'static str,
    args: &'static [&'static str],
}

const CHECKS: &[Check] = &[
    Check {
        name: "format",
        args: &["fmt", "--all", "--check"],
    },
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

/// What a merge already knows, which changes two of the checks.
pub struct Merging<'a> {
    /// `prepare` leaves these to the owner, who decides by merging.
    pub prepare: bool,
    /// Hears the name of a slow check as it starts.
    pub starting: &'a dyn Fn(&str),
    /// The base's record, when nothing that a test reads changed since it, so
    /// that no test runs and its spec counts stand.
    pub untested: Option<&'a ledger::Record>,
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

pub fn run() -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let mut hold = lock::testing(&root)?;
    let (failed, _) = check(&root, &mut hold, None)?;
    Ok(verdict(&failed))
}

/// Runs every check, and returns those that failed and the spec score that
/// the tests earned. A T2 check that didn't run earns nothing. A spec finding
/// that needs no test result, or a stale pin, stops it before the tests, with
/// no score.
pub fn check(
    root: &Path,
    hold: &mut Hold,
    merging: Option<&Merging>,
) -> Result<(Failed, Option<score::Score>), Problem> {
    require_tools(root)?;
    let mut failed = Failed::new();
    let findings = floors::check(root)?;
    for finding in &findings {
        eprintln!("floor: {finding}");
    }
    record("floors", findings.is_empty(), &mut failed);
    for check in CHECKS {
        let passed = cargo_passes(root, check.args)?;
        record(check.name, passed, &mut failed);
    }
    // No test result can change these findings, so the tests don't start.
    let early = score::before_tests(root)?;
    let score = if !early.findings.is_empty() {
        score::report_findings(&early);
        record("spec", false, &mut failed);
        None
    } else if let Some(base) = merging.and_then(|merging| merging.untested) {
        println!("skip tests");
        eprintln!(
            "tests: nothing a test reads changed since the base's record, so no test ran, and the record keeps that record's spec counts. HARNESS.md says what no test reads"
        );
        Some(score::Score {
            proven: base.proven,
            ..early
        })
    } else {
        test(root, hold, merging, &mut failed)?
    };
    if let Some(score) = &score {
        score::report_findings(score);
        record("spec", score.findings.is_empty(), &mut failed);
        compare_with_base(root, score, merging, &mut failed)?;
    }
    let word = match verdict(&failed) {
        Verdict::Pass => "pass",
        Verdict::Fail => "fail",
    };
    println!("gate: {word}");
    Ok((failed, score))
}

/// Runs the tests, and returns the score they earn, or none if a check of a
/// pin failed.
fn test(
    root: &Path,
    hold: &mut Hold,
    merging: Option<&Merging>,
    failed: &mut Failed,
) -> Result<Option<score::Score>, Problem> {
    if let Some(merging) = merging {
        (merging.starting)("tests");
    }
    let packages = workspace::packages(root)?;
    if !pins_hold(root, hold, &packages, failed)? {
        eprintln!("pins: a check of a published layer's pin failed, so no other test ran");
        return Ok(None);
    }
    let kept = Kept::guest(root)?;
    for kept in &kept {
        kept.copy(Side::Tree);
    }
    let mut results = testrun::run_except(root, hold, Some(T2_PACKAGE))?;
    for kept in &kept {
        kept.copy(Side::Store);
    }
    record("tests", results.all_passed(), failed);
    let has_t2 = packages.iter().any(|package| package.name == T2_PACKAGE);
    if has_t2 && needs_t2(root)? {
        if let Some(merging) = merging {
            (merging.starting)(T2_PACKAGE);
        }
        let kept = Kept::harnesses(root)?;
        for kept in &kept {
            kept.copy(Side::Tree);
        }
        let passed = testrun::run_package(root, T2_PACKAGE, hold, &mut results)?;
        for kept in &kept {
            kept.copy(Side::Store);
        }
        record("t2", passed, failed);
    } else if has_t2 {
        println!("skip t2");
        eprintln!("t2: no change touches an adapter path, so T2 didn't run. HARNESS.md lists them");
    }
    score::compute(root, &results).map(Some)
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

/// Whether the tree, with its untracked files, differs from its base on an
/// adapter path, a file or a directory that ends in `/`. A tree with no base,
/// or one that differs from it only in the ledger, where an earlier attempt at
/// a record may be, is `main` as it is, which T2 checks too.
fn needs_t2(root: &Path) -> Result<bool, Problem> {
    let Some(commit) = base::find(root)? else {
        return Ok(true);
    };
    let changed = base::git_text(
        root,
        &["diff", "--name-only", "--no-renames", "-z", &commit, "--"],
    )?;
    let untracked = base::git_text(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    let mut paths = changed
        .split('\0')
        .chain(untracked.split('\0'))
        .filter(|path| !path.is_empty() && !path.starts_with(&format!("{}/", ledger::DIRECTORY)))
        .peekable();
    let unchanged = paths.peek().is_none();
    Ok(unchanged || paths.any(|path| accepts::covers(&ADAPTER_PATHS, path)))
}

fn compare_with_base(
    root: &Path,
    score: &score::Score,
    merging: Option<&Merging>,
    failed: &mut Failed,
) -> Result<(), Problem> {
    let Some(commit) = base::find(root)? else {
        println!("skip base");
        eprintln!("base: no origin/main in this repository, so nothing was compared");
        return Ok(());
    };
    let allowed = merging.is_some_and(|merging| merging.prepare);
    let findings = if allowed && base::is_exact_revert(root, &commit)? {
        Vec::new()
    } else {
        base::removed_checks(root, &commit, score)?
    };
    for finding in &findings {
        eprintln!("floor: {finding}");
    }
    record("checks-kept", findings.is_empty(), failed);
    let floor = ledger::newest(root, &commit)?.map_or(0, |base| base.proven);
    if score.proven < floor {
        eprintln!(
            "hills: proven promises fell from {floor} to {}. Restore what proved them, or hand the PR to the owner",
            score.proven
        );
    }
    if merging.is_none() && score.proven == floor {
        eprintln!(
            "hills: the spec count is level with the base's at {floor}, so the PR body needs a `Hill: none, <reason>` line unless the journey or a budget rises"
        );
    }
    record("hills", score.proven >= floor || allowed, failed);
    Ok(())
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

    /// The harness files that the T2 pins lock. T2 keeps its downloads in
    /// `CARGO_TARGET_TMPDIR`, and `ap` names each by its digest.
    fn harnesses(root: &Path) -> Result<Vec<Kept>, Problem> {
        let store = lock::directory(root)?.join("harnesses");
        let cache = lock::target(root).join("tmp/t2-cache/ap");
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

/// Fails before any check runs when a tool or the macOS target is missing, or
/// when `git` is older than a test needs, because none of these says anything
/// about the change.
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
    require_git(root)
}

/// A line of a Rust file in the workspace that starts so says which git its
/// tests need, as in `//! Needs git 2.52.0 or later.` Such tests compare our
/// code with git, and an older git fails them in ways that say nothing about
/// the change.
const NEEDS_GIT: &str = "//! Needs git ";

/// Fails when the `git` on `PATH` is older than a test in the workspace says
/// it needs.
fn require_git(root: &Path) -> Result<(), Problem> {
    let mut needed: Option<([u32; 3], PathBuf)> = None;
    for package in workspace::packages(root)? {
        for file in score::rust_files(&package.directory)? {
            let source = fs::read_to_string(&file)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
            for line in source.lines().map(str::trim) {
                let Some(text) = line.strip_prefix(NEEDS_GIT) else {
                    continue;
                };
                let needs = version(text).ok_or_else(|| {
                    Problem(format!(
                        "{}: `{line}` names no version of git",
                        file.display()
                    ))
                })?;
                if needed.as_ref().is_none_or(|(most, _)| needs > *most) {
                    needed = Some((needs, file.clone()));
                }
            }
        }
    }
    let Some((needs, file)) = needed else {
        return Ok(());
    };
    let output = Command::new("git")
        .arg("--version")
        .output()
        .map_err(|e| Problem(format!("couldn't run `git`: {e}")))?;
    let found = String::from_utf8_lossy(&output.stdout);
    if new_enough(&found, needs) {
        return Ok(());
    }
    let [major, minor, patch] = needs;
    Err(Problem(format!(
        "{} needs git {major}.{minor}.{patch} or later, but `git --version` says `{}`. Put a newer git first on PATH",
        file.strip_prefix(root).unwrap_or(&file).display(),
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

    #[test]
    fn a_git_of_the_version_a_test_needs_or_later_is_new_enough() {
        let needs = [2, 52, 0];
        assert!(new_enough("git version 2.52.0\n", needs));
        assert!(new_enough("git version 2.52.1 (Apple Git-155)\n", needs));
        assert!(new_enough("git version 2.53.0.windows.1\n", needs));
        assert!(!new_enough("git version 2.51.3\n", needs));
        assert!(!new_enough("", needs));
    }
}
