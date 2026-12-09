//! `cargo xtask gate`: the checks a change must pass.

use crate::lock::Hold;
use crate::workspace::{self, Package, no_cargo};
use crate::{
    Problem, Verdict, accepts, base, bench, floors, ledger, lock, nightly, score, spec, testrun,
};
use std::collections::{HashMap, HashSet};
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

/// The documents that the `docs` check reads, beside the task briefs.
const DOCUMENTS: [&str; 4] = ["SPEC.md", "README.md", "HARNESS.md", "AGENTS.md"];

/// The directory of the task briefs, whose Markdown files the `docs` check
/// reads too.
const BRIEFS: &str = "harness/tasks";

/// The most columns that a line of prose in a document may take.
const WIDTH: usize = 80;

/// What a merge already knows, which changes how the tests run. A merge
/// compares each level of its stack with the level below it itself, so the
/// gate leaves that, and saying how it ended, to the merge.
pub struct Merging<'a> {
    /// Hears the name of a slow check as it starts.
    pub starting: &'a dyn Fn(&str),
    /// The base's record, when nothing that a test reads changed since it, so
    /// that no test runs and its spec counts stand.
    pub untested: Option<&'a ledger::Record>,
}

/// What the tests earned: the tree's spec score, and the results that earned
/// it, which a merge scores each level below the top of its stack with. A
/// gate that ran no test has no results.
pub struct Tested {
    pub score: score::Score,
    pub results: Option<testrun::Results>,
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
    let score = score::compute(root, &results)?;
    Ok(Some(Tested {
        score,
        results: Some(results),
    }))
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
    Ok(())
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

/// A line of a Rust file in the workspace that starts with this says which
/// git its tests need, as in `//! Needs git 2.52.0 or later.` Such tests
/// compare our code with git, and an older git fails them in ways that say
/// nothing about the change.
const NEEDS_GIT: &str = "//! Needs git ";

/// Fails when the `git` on `PATH` is older than a test in the workspace says
/// it needs.
fn require_git(root: &Path) -> Result<(), Problem> {
    let mut needed: Option<([u32; 3], PathBuf)> = None;
    for package in workspace::packages(root)? {
        for file in score::rust_files(&package.directory)? {
            let source = fs::read_to_string(&file)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
            let shown = file.strip_prefix(root).unwrap_or(&file);
            for line in source.lines().map(str::trim) {
                let Some(text) = line.strip_prefix(NEEDS_GIT) else {
                    continue;
                };
                let needs = version(text).ok_or_else(|| {
                    Problem(format!(
                        "{}: `{line}` names no version of git as three numbers, as in `2.52.0`",
                        shown.display()
                    ))
                })?;
                if needed.as_ref().is_none_or(|(most, _)| needs > *most) {
                    needed = Some((needs, shown.to_path_buf()));
                }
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
}
