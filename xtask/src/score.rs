//! `cargo xtask score`: which promises in SPEC.md have a passing check.

use crate::gate::{T2_PACKAGE, XTASK};
use crate::journey::{self, JOURNEY_FILE};
use crate::lock::{self, Hold};
use crate::readme::{self, README_FILE};
use crate::spec::Arrives;
use crate::testrun::{self, Results};
use crate::workspace::{self, Package, Part};
use crate::{Problem, Verdict, accepts, bench, ledger, rust, spec, waits};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// A SPEC.md heading, and a unit's text under it.
pub type Sentence = (String, String);

/// The heading of what only one harness does, or what compares harnesses.
/// The promises under it, or under a heading nested in it, aren't general.
const HARNESSES: &str = "Harnesses";

/// What a budget that counts the spec score counts. Every record whose proof
/// ran the tests reads it, and the bench doesn't measure it.
#[derive(Clone, Copy)]
pub enum Count {
    /// Every promise.
    Promises,
    /// The promises that aren't under `HARNESSES`.
    General,
    /// The promises that no passing check proves.
    Unproven,
    /// The general promises that no passing check proves.
    GeneralUnproven,
}

/// What the budget `key` counts, if it counts the spec score.
pub fn count_of(key: &str) -> Option<Count> {
    match key {
        "spec_promises" => Some(Count::Promises),
        "spec_general" => Some(Count::General),
        "spec_unproven" => Some(Count::Unproven),
        "spec_general_unproven" => Some(Count::GeneralUnproven),
        _ => None,
    }
}

impl Count {
    pub fn of(self, scores: &ledger::Scores) -> usize {
        match self {
            Count::Promises => scores.promises,
            Count::General => scores.general,
            Count::Unproven => scores.unproven,
            Count::GeneralUnproven => scores.general_unproven,
        }
    }
}

pub struct Score {
    pub proven: usize,
    /// How many of the proven promises only a check for a Mac proves.
    pub only_mac: usize,
    pub promises: HashSet<Sentence>,
    /// How many of the promises are general: not under `HARNESSES`.
    pub general: usize,
    /// How many checks quote each sentence.
    pub quoted: HashMap<Sentence, usize>,
    pub findings: Vec<String>,
    /// The promises no passing check proves, in SPEC order.
    pub unproven: Vec<Sentence>,
    /// How many of the unproven promises are general.
    pub general_unproven: usize,
}

impl Score {
    fn verdict(&self) -> Verdict {
        if self.findings.is_empty() {
            Verdict::Pass
        } else {
            Verdict::Fail
        }
    }
}

/// The result of running score-relevant tests and computing the spec score,
/// with wall durations for `gaps` timing.
pub struct Measured {
    pub score: Score,
    pub tests: Duration,
    pub scoring: Duration,
}

/// Whether `package` earns spec score: it is neither `xtask` nor linked
/// against a `fake-*` crate, and at least one of its non-doc test targets
/// contains a `// spec(` check.
pub fn earns_score(package: &Package) -> Result<bool, Problem> {
    Ok(!spec_targets(package, true)?.is_empty())
}

/// Retains only the non-doc test targets of `package` whose module tree
/// contains at least one `// spec(` check, returning `None` if `package`
/// earns no spec score (`xtask` or `package.fake`) or if no target qualifies.
fn select_spec_targets(mut package: Package) -> Result<Option<Package>, Problem> {
    let keep = spec_targets(&package, false)?;
    if keep.is_empty() {
        return Ok(None);
    }
    package.programs = keep;
    Ok(Some(package))
}

/// Non-doc test targets of `package` whose module tree contains at least one
/// `// spec(` check, or none if `package` cannot earn spec score (`xtask` or
/// `package.fake`). When `first_only` is true, stops after the first match.
fn spec_targets(package: &Package, first_only: bool) -> Result<Vec<Part>, Problem> {
    if package.name == XTASK || package.fake {
        return Ok(Vec::new());
    }
    let mut cache = HashMap::new();
    let mut keep = Vec::new();
    for part in &package.programs {
        if let Some(source) = &part.source
            && target_has_checks(source, &mut cache)?
        {
            keep.push(part.clone());
            if first_only {
                break;
            }
        }
    }
    Ok(keep)
}

/// Runs only the spec-bearing test targets of non-`xtask`, non-fake, non-`t2`
/// packages and computes the spec score. When any promise quoted by `t2` lacks
/// a passing non-fake check outside `t2`, runs `t2`'s spec-bearing targets as
/// a fallback and recomputes before returning so outputs, findings, and exit
/// statuses match a full workspace run.
pub fn measure(root: &Path, hold: &mut Hold) -> Result<Measured, Problem> {
    let scan_start = Instant::now();
    let mut selected = Vec::new();
    let mut t2 = None;
    for package in workspace::packages(root)? {
        if package.name == T2_PACKAGE {
            t2 = Some(package);
            continue;
        }
        if let Some(package) = select_spec_targets(package)? {
            selected.push(package);
        }
    }
    let mut scoring = scan_start.elapsed();

    let tests_start = Instant::now();
    let mut results = Results::none();
    testrun::run_targets(root, &selected, hold, &mut results)?;
    let mut tests = tests_start.elapsed();

    let compute_start = Instant::now();
    let (mut score, needs_t2) = tally(root, Some(&results), ON_MAC)?;
    scoring += compute_start.elapsed();

    if needs_t2 && let Some(t2) = t2 {
        let fallback_scan_start = Instant::now();
        let t2 = select_spec_targets(t2)?;
        scoring += fallback_scan_start.elapsed();

        if let Some(t2) = t2 {
            let fallback_tests_start = Instant::now();
            testrun::run_targets(root, &[t2], hold, &mut results)?;
            tests += fallback_tests_start.elapsed();

            let fallback_compute_start = Instant::now();
            score = compute(root, &results)?;
            scoring += fallback_compute_start.elapsed();
        }
    }

    Ok(Measured {
        score,
        tests,
        scoring,
    })
}

pub fn run(json: bool) -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let mut hold = lock::testing(&root)?;
    let score = measure(&root, &mut hold)?.score;
    report_findings(&score);
    let (proven, promises) = (score.proven, score.promises.len());
    let only_mac = Some(score.only_mac).filter(|count| *count > 0);
    let record = ledger::at_head(&root)?;
    let journey = record.as_ref().map(|record| (record.passing, record.steps));
    let budgets = match &record {
        Some(record) if root.join(bench::BUDGETS_FILE).exists() => {
            Some(accepts::met(&bench::read_budgets(&root)?, &record.budgets))
        }
        _ => None,
    };
    if json {
        let only_mac = only_mac.map_or(String::new(), |count| format!(",\"only_mac\":{count}"));
        let journey = journey.map_or(String::new(), |(passing, steps)| {
            format!(",\"journey\":{{\"passing\":{passing},\"steps\":{steps}}}")
        });
        let budgets = budgets.map_or(String::new(), |(met, targets)| {
            format!(",\"budgets\":{{\"met\":{met},\"targets\":{targets}}}")
        });
        println!(
            "{{\"spec\":{{\"proven\":{proven},\"promises\":{promises}{only_mac}}}{journey}{budgets}}}"
        );
    } else {
        println!("spec {proven} of {promises}");
        if let Some(count) = only_mac {
            println!("only a Mac proves {count} of them");
        }
        if let Some((passing, steps)) = journey {
            println!("journey {passing} of {steps}");
        }
        if let Some((met, targets)) = budgets {
            println!("budgets {met} of {targets}");
        }
    }
    Ok(score.verdict())
}

/// `cargo xtask spec`: the findings that need no test result, so it runs no
/// test and takes no place.
pub fn run_spec() -> Result<Verdict, Problem> {
    let score = before_tests(&workspace::root()?)?;
    report_findings(&score);
    Ok(score.verdict())
}

pub fn report_findings(score: &Score) {
    for finding in &score.findings {
        eprintln!("spec: {finding}");
    }
}

pub fn compute(root: &Path, results: &Results) -> Result<Score, Problem> {
    Ok(tally(root, Some(results), ON_MAC)?.0)
}

/// The score before any test has run, which proves nothing. Its findings are
/// all of `compute`'s but the one that reads a test's result.
pub fn before_tests(root: &Path) -> Result<Score, Problem> {
    Ok(tally(root, None, ON_MAC)?.0)
}

/// Whether the tests run on a Mac here.
const ON_MAC: bool = cfg!(target_os = "macos");

/// The score that `results` give, from tests that ran on a Mac or not, and
/// whether a promise needs T2's tests to be proven.
fn tally(root: &Path, results: Option<&Results>, on_mac: bool) -> Result<(Score, bool), Problem> {
    let text = fs::read_to_string(root.join("SPEC.md"))
        .map_err(|e| Problem(format!("couldn't read SPEC.md: {e}")))?;
    let extracted = spec::extract(&text).map_err(|e| Problem(format!("SPEC.md: {e}")))?;
    let mut findings: Vec<String> = (extracted.findings.into_iter())
        .map(|(line, finding)| format!("SPEC.md:{line}: {finding}"))
        .collect();
    let mut ordered: Vec<Sentence> = Vec::new();
    let mut promises = HashSet::new();
    for unit in extracted.units {
        let sentence = (unit.heading, unit.text);
        if unit.waived.is_none() {
            promises.insert(sentence.clone());
        }
        ordered.push(sentence);
    }
    let units: HashSet<Sentence> = ordered.iter().cloned().collect();

    let mut proven = HashSet::new();
    let mut off_mac = HashSet::new();
    let mut quoted = HashMap::new();
    // The gate runs T2 only for an adapter change, so a promise that only a
    // T2 check proves would leave the score whenever T2 doesn't run. Before
    // the tests run, any non-fake check outside T2 satisfies this statically;
    // after the tests, at least one must have passed.
    let mut in_t2: HashMap<Sentence, (String, usize)> = HashMap::new();
    let mut elsewhere = HashSet::new();
    for package in workspace::packages(root)? {
        if package.name == XTASK {
            continue;
        }
        let mut definitions: HashMap<String, usize> = HashMap::new();
        let mut checks = Vec::new();
        for file in rust_files(&package.directory)? {
            let source = fs::read_to_string(&file)
                .map_err(|e| Problem(format!("couldn't read {}: {e}", file.display())))?;
            let shown = file
                .strip_prefix(root)
                .unwrap_or(&file)
                .display()
                .to_string();
            for sentence in quotes_in(&source) {
                *quoted.entry(sentence).or_default() += 1;
            }
            for name in test_functions(&source) {
                *definitions.entry(name).or_default() += 1;
            }
            for item in scan(&source) {
                match item {
                    Scanned::Orphan { line } => findings.push(format!(
                        "{shown}:{line}: a spec comment must be `// spec(<heading>): <sentence>`, directly above a #[test] function"
                    )),
                    Scanned::Check {
                        line,
                        quotes,
                        function,
                    } => checks.push((shown.clone(), line, quotes, function)),
                }
            }
        }
        let only_mac = match results {
            Some(_) if !checks.is_empty() => only_mac_tests(&package)?,
            _ => HashSet::new(),
        };
        for (shown, line, quotes, function) in checks {
            if definitions.get(&function).copied().unwrap_or(0) > 1 {
                findings.push(format!(
                    "{shown}:{line}: `{function}` names more than one test in package {}. A check's name must be unique within its package",
                    package.name
                ));
                continue;
            }
            // Linux can't run a check that only a Mac compiles, so it takes
            // it as passing, and the Mac check says when it fails.
            let needs_mac = only_mac.contains(&function);
            let passed = results.is_some_and(|results| {
                results.passed(&package.name, &function) || needs_mac && !on_mac
            });
            for quote in quotes {
                let key = (quote.heading, quote.text);
                if promises.contains(&key) {
                    if package.name == T2_PACKAGE {
                        in_t2
                            .entry(key.clone())
                            .or_insert_with(|| (shown.clone(), quote.line));
                    } else if !package.fake && (results.is_none() || passed) {
                        elsewhere.insert(key.clone());
                    }
                    // A Mac doesn't run each check that Linux does, so there
                    // one without a pass may still prove its sentence.
                    if !needs_mac && !package.fake && (passed || on_mac) {
                        off_mac.insert(key.clone());
                    }
                    if passed && !package.fake {
                        proven.insert(key);
                    }
                } else if units.contains(&key) {
                    findings.push(format!(
                        "{shown}:{}: this sentence under `{}` is waived, so it isn't a promise: {}. Remove the check or the waiver",
                        quote.line, key.0, key.1
                    ));
                } else {
                    findings.push(format!(
                        "{shown}:{}: no such sentence under `{}` in SPEC.md: {}. Match the quote to SPEC.md, or remove the check",
                        quote.line, key.0, key.1
                    ));
                }
            }
        }
    }
    let mut needs_t2 = false;
    for sentence in &ordered {
        if let Some((shown, line)) = in_t2.get(sentence)
            && !elsewhere.contains(sentence)
        {
            needs_t2 = true;
            let what = if results.is_some() {
                "no passing check"
            } else {
                "no check"
            };
            findings.push(format!(
                "{shown}:{line}: {what} outside {T2_PACKAGE} proves this sentence under `{}`: {}. The gate runs {T2_PACKAGE} only for an adapter change, so add a check in another tier",
                sentence.0, sentence.1
            ));
        }
    }
    findings.extend(command_findings(root, &text)?);
    let unproven: Vec<Sentence> = ordered
        .into_iter()
        .filter(|sentence| promises.contains(sentence) && !proven.contains(sentence))
        .collect();
    let general = general_in(&text, &promises);
    let general_unproven = general_in(&text, &unproven);
    Ok((
        Score {
            proven: proven.len(),
            only_mac: proven.difference(&off_mac).count(),
            promises,
            general,
            quoted,
            findings,
            unproven,
            general_unproven,
        },
        needs_t2,
    ))
}

/// How many general promises SPEC.md makes at a commit.
pub fn general_at(root: &Path, commit: &str) -> Result<usize, Problem> {
    let text = waits::file_at(root, commit, "SPEC.md")?.unwrap_or_default();
    let extracted =
        spec::extract(&text).map_err(|e| Problem(format!("SPEC.md at {commit}: {e}")))?;
    let promises: HashSet<Sentence> = (extracted.units.into_iter())
        .filter(|unit| unit.waived.is_none())
        .map(|unit| (unit.heading, unit.text))
        .collect();
    Ok(general_in(&text, &promises))
}

/// How many of these promises of `spec` are general.
fn general_in<'a>(spec: &str, promises: impl IntoIterator<Item = &'a Sentence>) -> usize {
    let harnesses = spec::nested_in(spec, HARNESSES);
    (promises.into_iter())
        .filter(|(heading, _)| !harnesses.contains(heading))
        .count()
}

/// The milestones must list exactly the commands that SPEC.md has for v0.1.0,
/// so that neither file names a command the other doesn't know. The README
/// must describe every command, so that the roadmap can.
fn command_findings(root: &Path, spec: &str) -> Result<Vec<String>, Problem> {
    let commands = spec::commands(spec);
    let headings = spec::headings(spec);
    let mut findings = Vec::new();
    for command in &commands {
        for title in &command.specified_by {
            if !headings.contains(title) {
                findings.push(format!(
                    "SPEC.md: `{}` says that `{title}` specifies it, and SPEC.md has no `{title}` heading. Name a heading as it is written",
                    command.name
                ));
            }
        }
    }
    // A journey file from before milestones lists no commands, and one from
    // before summaries has none. Today's reader refuses both. The nightly
    // bisect gates such trees, so they are left alone here, as is a workspace
    // with no journey file.
    let listing = fs::read_to_string(root.join(JOURNEY_FILE)).unwrap_or_default();
    let has_milestones = listing.lines().any(|line| line.trim() == "[[milestone]]");
    let key = |line: &str| line.split_once('=').map(|(key, _)| key.trim() == "summary");
    let has_summaries = listing.lines().any(|line| key(line) == Some(true));
    if !has_milestones || !has_summaries {
        return Ok(findings);
    }
    let milestones = journey::milestones(root)?;
    for milestone in &milestones {
        for name in &milestone.commands {
            let what = match commands.iter().find(|command| command.name == *name) {
                None => {
                    "which has no heading under Commands in SPEC.md. Add the heading, or fix the name"
                }
                Some(command) if command.arrives != Arrives::V010 => {
                    "which SPEC.md marks as planned or proposed. Remove the mark, or take the command out of the milestone"
                }
                Some(_) => continue,
            };
            findings.push(format!(
                "{JOURNEY_FILE}: milestone `{}` lists `{name}`, {what}",
                milestone.name
            ));
        }
    }
    let listed = |name: &String| milestones.iter().any(|m| m.commands.contains(name));
    for command in &commands {
        if command.arrives == Arrives::V010 && !listed(&command.name) {
            findings.push(format!(
                "SPEC.md: `{}` is a v0.1.0 command, and no milestone in {JOURNEY_FILE} lists it. Add it to a milestone, or mark it `**Planned.**`",
                command.name
            ));
        }
    }
    // The roadmap describes each command with its item in the README. A
    // README that is missing describes none.
    let text = match fs::read_to_string(root.join(README_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Problem(format!("couldn't read {README_FILE}: {e}"))),
    };
    let lines = readme::command_lines(&text);
    for command in &commands {
        if readme::line_for(&lines, &command.name).is_none() {
            findings.push(format!(
                "{README_FILE}: `{}` is a command in SPEC.md, and no item under Core commands describes it. Add an item that starts with the command in backticks, then a colon and what it does",
                command.name
            ));
        }
    }
    Ok(findings)
}

/// Each sentence quoted by a check in this source, once per check.
pub fn quotes_in(source: &str) -> Vec<Sentence> {
    let mut sentences = Vec::new();
    for item in scan(source) {
        if let Scanned::Check { quotes, .. } = item {
            let distinct: HashSet<Sentence> =
                quotes.into_iter().map(|q| (q.heading, q.text)).collect();
            sentences.extend(distinct);
        }
    }
    sentences
}

pub fn rust_files(directory: &Path) -> Result<Vec<PathBuf>, Problem> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = fs::read_dir(&current)
            .map_err(|e| Problem(format!("couldn't read {}: {e}", current.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| Problem(format!("couldn't read a directory: {e}")))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| Problem(format!("couldn't read {}: {e}", path.display())))?;
            if kind.is_dir() {
                if entry.file_name() != "target" {
                    pending.push(path);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

struct Quote {
    line: usize,
    heading: String,
    text: String,
}

enum Scanned {
    Check {
        line: usize,
        quotes: Vec<Quote>,
        function: String,
    },
    Orphan {
        line: usize,
    },
}

/// Finds runs of `// spec(...)` comments and the test each run sits above.
fn scan(source: &str) -> Vec<Scanned> {
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let mut found = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        if !lines[at].starts_with("// spec(") {
            at += 1;
            continue;
        }
        let first_line = at + 1;
        let mut quotes = Vec::new();
        let mut malformed = false;
        while at < lines.len() && lines[at].starts_with("// spec(") {
            match parse_quote(lines[at]) {
                Some((heading, text)) => quotes.push(Quote {
                    line: at + 1,
                    heading: heading.to_string(),
                    text: text.to_string(),
                }),
                None => malformed = true,
            }
            at += 1;
        }
        let (after, is_test) = skip_attributes(&lines, at);
        at = after;
        let function = lines.get(at).copied().and_then(function_name);
        match function {
            Some(function) if is_test && !malformed => found.push(Scanned::Check {
                line: first_line,
                quotes,
                function: function.to_string(),
            }),
            _ => found.push(Scanned::Orphan { line: first_line }),
        }
    }
    found
}

/// Moves past any attributes, including ones spread over several lines, and
/// says whether one of them was `#[test]`.
fn skip_attributes(lines: &[&str], mut at: usize) -> (usize, bool) {
    let mut is_test = false;
    while at < lines.len() && lines[at].starts_with("#[") {
        is_test |= lines[at] == "#[test]";
        let mut depth = 0i32;
        while at < lines.len() {
            depth += lines[at].matches('[').count() as i32;
            depth -= lines[at].matches(']').count() as i32;
            at += 1;
            if depth <= 0 {
                break;
            }
        }
    }
    (at, is_test)
}

/// The name of every `#[test]` function, including disabled ones.
pub fn test_functions(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let mut names = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if *line == "#[test]" {
            let (after, _) = skip_attributes(&lines, index);
            if let Some(name) = lines.get(after).copied().and_then(function_name) {
                names.push(name.to_string());
            }
        }
    }
    names
}

fn parse_quote(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("// spec(")?;
    let (heading, text) = rest.split_once("): ")?;
    (!heading.is_empty() && !text.trim().is_empty()).then(|| (heading, text.trim()))
}

fn function_name(line: &str) -> Option<&str> {
    let mut rest = line;
    for prefix in ["pub ", "async "] {
        rest = rest.strip_prefix(prefix).unwrap_or(rest);
    }
    let rest = rest.strip_prefix("fn ")?;
    let end = rest.find(['(', '<'])?;
    Some(rest[..end].trim())
}

/// What one build has of a Rust source file, or what the file has whatever
/// the build: whether it quotes the spec, its tests, and its module
/// declarations.
struct ParsedFile {
    has_checks: bool,
    tests: Vec<String>,
    items: Rc<[rust::ModItem]>,
}

/// The files that were read, each for one build, or for `None` whatever the
/// build.
type Parsed = HashMap<(PathBuf, Option<rust::Build>), Rc<ParsedFile>>;

/// Returns whether the target rooted at `root_source` reaches at least one
/// `// spec(` check through its root file, imported modules, inline modules,
/// `#[path]` attributes, or literal `include!` directives.
fn target_has_checks(root_source: &Path, cache: &mut Parsed) -> Result<bool, Problem> {
    let mut visited = HashSet::new();
    let mut visit = |parsed: &ParsedFile| parsed.has_checks;
    walk_file(root_source, true, None, cache, &mut visited, &mut visit)
}

/// The tests of `package` that `cargo test` compiles and runs on a Mac, and
/// that no other system compiles. A program that needs a feature may be left
/// out on a Mac, and may be built elsewhere.
fn only_mac_tests(package: &Package) -> Result<HashSet<String>, Problem> {
    let mut cache = Parsed::new();
    let mut tests_of = |build| {
        let mut tests = HashSet::new();
        let programs = (package.programs.iter())
            .filter(|it| build == rust::Build::NotMac || !it.needs_feature);
        for source in programs.filter_map(|it| it.source.as_ref()) {
            let mut visit = |parsed: &ParsedFile| {
                tests.extend(parsed.tests.iter().cloned());
                false
            };
            let mut visited = HashSet::new();
            walk_file(
                source,
                true,
                Some(build),
                &mut cache,
                &mut visited,
                &mut visit,
            )?;
        }
        Ok(tests)
    };
    let mut tests: HashSet<String> = tests_of(rust::Build::MacTests)?;
    if !tests.is_empty() {
        let elsewhere = tests_of(rust::Build::NotMac)?;
        tests.retain(|test| !elsewhere.contains(test));
    }
    Ok(tests)
}

fn parsed_file(
    normalized: &Path,
    build: Option<rust::Build>,
    cache: &mut Parsed,
) -> Result<Rc<ParsedFile>, Problem> {
    let key = (normalized.to_path_buf(), build);
    if let Some(parsed) = cache.get(&key) {
        return Ok(Rc::clone(parsed));
    }
    let source = fs::read_to_string(normalized)
        .map_err(|e| Problem(format!("couldn't read {}: {e}", normalized.display())))?;
    let mut tokens = rust::tokenize(&source);
    if let Some(build) = build {
        tokens = build.compiled(&tokens);
    }
    let parsed = Rc::new(ParsedFile {
        has_checks: !quotes_in(&source).is_empty(),
        tests: rust::tests_in(&tokens),
        items: Rc::from(rust::parse_mod_items(&tokens)),
    });
    cache.insert(key, Rc::clone(&parsed));
    Ok(parsed)
}

/// Gives `visit` each file that `build` reaches from the one at `path`, until
/// it returns true, and says whether it did.
fn walk_file(
    path: &Path,
    owns_dir: bool,
    build: Option<rust::Build>,
    cache: &mut Parsed,
    visited: &mut HashSet<(PathBuf, rust::ModScope)>,
    visit: &mut dyn FnMut(&ParsedFile) -> bool,
) -> Result<bool, Problem> {
    let normalized = rust::normalize_path(path);
    if !normalized.is_file() {
        return Ok(false);
    }
    let parsed = parsed_file(&normalized, build, cache)?;
    let scope = rust::ModScope::for_file(&normalized, owns_dir, false, false);
    if !visited.insert((normalized.clone(), scope.clone())) {
        return Ok(false);
    }
    if visit(&parsed) {
        return Ok(true);
    }
    let flow = rust::resolve_mod_items(&normalized, &parsed.items, &scope, &mut |edge| match edge
        .kind
    {
        rust::ModEdgeKind::Module { owns_dir } => {
            if walk_file(&edge.path, owns_dir, build, cache, visited, visit)? {
                Ok(rust::ResolveAction::Break(()))
            } else {
                Ok(rust::ResolveAction::Continue)
            }
        }
        rust::ModEdgeKind::Include => {
            if !edge.path.is_file() {
                return Ok(rust::ResolveAction::Continue);
            }
            let inc_parsed = parsed_file(&edge.path, build, cache)?;
            if visit(&inc_parsed) {
                Ok(rust::ResolveAction::Break(()))
            } else {
                Ok(rust::ResolveAction::Expand(Rc::clone(&inc_parsed.items)))
            }
        }
    })?;
    Ok(flow.is_break())
}

#[cfg(test)]
mod tests {
    use super::{earns_score, select_spec_targets, tally, target_has_checks};
    use crate::testrun::Results;
    use crate::workspace::{Package, Part};
    use std::collections::HashMap;
    use std::env;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = env::temp_dir().join(format!("xtask-score-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (file, content) in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        root
    }

    fn package(name: &str, directory: &Path, fake: bool, programs: Vec<Part>) -> Package {
        Package {
            name: name.to_string(),
            directory: directory.to_path_buf(),
            fake,
            built_from: Vec::new(),
            tested_with: Vec::new(),
            programs,
            guest_programs: Vec::new(),
        }
    }

    fn part(selects: &[&str], source: Option<PathBuf>) -> Part {
        Part {
            selects: selects.iter().map(|s| (*s).to_string()).collect(),
            source,
            needs_feature: false,
        }
    }

    #[test]
    fn target_has_checks_resolves_non_mod_rs_submodules_path_attrs_and_cycles() {
        const SPEC_CHECK: &str = "// spec(A): One.\n#[test]\nfn one() {}\n";
        let root = tree(
            "resolution",
            &[
                ("src/lib.rs", "mod devices;\nmod cycle_a;\n"),
                // In a non-mod.rs file, `#[path]` resolves from `src/` (parent),
                // while bare `mod` resolves from `src/devices/` (stem dir).
                (
                    "src/devices.rs",
                    "#[path = \"../shared/screen.rs\"]\nmod screen;\n",
                ),
                ("shared/screen.rs", SPEC_CHECK),
                ("src/cycle_a.rs", "#[path = \"cycle_b.rs\"]\nmod cycle_b;\n"),
                ("src/cycle_b.rs", "#[path = \"cycle_a.rs\"]\nmod cycle_a;\n"),
                // A 0-spec target that only hits the cycle must terminate and return false.
                (
                    "tests/cycle_only.rs",
                    "#[path = \"../src/cycle_a.rs\"]\nmod cycle_a;\n",
                ),
                // A directory integration target `tests/suite/main.rs`.
                ("tests/suite/main.rs", "mod nested;\n"),
                ("tests/suite/nested.rs", "mod leaf;\n"),
                ("tests/suite/nested/leaf.rs", SPEC_CHECK),
                // A conditional `#[cfg_attr(..., path = "...")]` still checks the default module.
                (
                    "tests/cfg_fallback.rs",
                    "#[cfg_attr(unix, path = \"unix_imp.rs\")]\nmod imp;\n",
                ),
                ("tests/unix_imp.rs", "pub fn unix() {}\n"),
                ("tests/imp.rs", SPEC_CHECK),
            ],
        );
        let mut cache = HashMap::new();
        assert!(target_has_checks(&root.join("src/lib.rs"), &mut cache).unwrap());
        assert!(!target_has_checks(&root.join("tests/cycle_only.rs"), &mut cache).unwrap());
        assert!(target_has_checks(&root.join("tests/suite/main.rs"), &mut cache).unwrap());
        assert!(target_has_checks(&root.join("tests/cfg_fallback.rs"), &mut cache).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn select_spec_targets_excludes_xtask_fakes_and_zero_spec_packages() {
        const SPEC_CHECK: &str = "// spec(A): One.\n#[test]\nfn one() {}\n";
        const PLAIN: &str = "#[test]\nfn plain() {}\n";
        let root = tree(
            "earns-score",
            &[
                ("src/lib.rs", PLAIN),
                ("tests/spec.rs", SPEC_CHECK),
                ("tests/plain.rs", PLAIN),
                ("unused.rs", SPEC_CHECK),
            ],
        );
        let with_spec = || {
            vec![
                part(&["--lib"], Some(root.join("src/lib.rs"))),
                part(&["--test", "spec"], Some(root.join("tests/spec.rs"))),
                part(&["--test", "plain"], Some(root.join("tests/plain.rs"))),
                part(&["--doc"], None),
            ]
        };
        let without_spec = || {
            vec![
                part(&["--lib"], Some(root.join("src/lib.rs"))),
                part(&["--test", "plain"], Some(root.join("tests/plain.rs"))),
                part(&["--doc"], None),
            ]
        };

        let demo_with_spec = package("demo", &root, false, with_spec());
        assert!(earns_score(&demo_with_spec).unwrap());
        let selected = select_spec_targets(demo_with_spec)
            .unwrap()
            .expect("eligible package with spec target should be selected");
        assert_eq!(selected.programs.len(), 1);
        assert_eq!(selected.programs[0].selects, ["--test", "spec"]);

        let demo_without_spec = package("demo", &root, false, without_spec());
        assert!(!earns_score(&demo_without_spec).unwrap());
        assert!(select_spec_targets(demo_without_spec).unwrap().is_none());

        let xtask_pkg = package("xtask", &root, false, with_spec());
        assert!(!earns_score(&xtask_pkg).unwrap());
        assert!(select_spec_targets(xtask_pkg).unwrap().is_none());

        let fake_pkg = package("uses-fake", &root, true, with_spec());
        assert!(!earns_score(&fake_pkg).unwrap());
        assert!(select_spec_targets(fake_pkg).unwrap().is_none());

        let _ = fs::remove_dir_all(&root);
    }

    /// Which of `names` a check proves on a Mac or on Linux when no test has a
    /// result, and the package `demo` has `files`. Each name is a sentence,
    /// and the test that quotes it.
    fn proven(on_mac: bool, name: &str, names: &[&str], files: &[(&str, &str)]) -> String {
        let spec: String = names.iter().map(|name| format!("- {name}.\n")).collect();
        let spec = format!("# A\n\n{spec}");
        let mut all = vec![
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nedition = \"2024\"\n",
            ),
            ("SPEC.md", spec.as_str()),
        ];
        all.extend_from_slice(files);
        let root = tree(name, &all);
        let (score, _) = tally(&root, Some(&Results::none()), on_mac).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!(score.findings, Vec::<String>::new());
        let unproven: Vec<String> = score.unproven.into_iter().map(|(_, text)| text).collect();
        let proven = names
            .iter()
            .filter(|it| !unproven.contains(&format!("{it}.")));
        proven.copied().collect::<Vec<_>>().join(" ")
    }

    /// A check that quotes the sentence it is named after, below `attributes`.
    fn check(name: &str, attributes: &str) -> String {
        format!("// spec(A): {name}.\n{attributes}#[test]\nfn {name}() {{}}\n")
    }

    const MAC: &str = "#[cfg(target_os = \"macos\")]\n";

    #[test]
    fn a_check_that_only_a_mac_compiles_proves_its_sentence() {
        let lib = [
            check("itself", MAC),
            check(
                "narrower",
                "#[cfg(all(target_os = \"macos\", target_arch = \"aarch64\", debug_assertions))]\n",
            ),
            check(
                "twice",
                "#[cfg(unix)]\n#[cfg(any(target_os = \"macos\"))]\n",
            ),
            check(
                "vendor",
                "#[cfg(all(target_os = \"macos\", target_vendor = \"apple\", target_pointer_width = \"64\"))]\n",
            ),
            check("comma", "#[cfg(target_os = \"macos\",)]\n"),
            check(
                "allows",
                &format!("{MAC}#[cfg_attr(feature = \"extra\", allow(unused))]\n"),
            ),
            format!(
                "#[cfg(all(test, target_os = \"macos\"))]\nmod tests {{\n{}}}\n",
                check("module", "")
            ),
            format!(
                "mod inner {{\n#![cfg(target_os = \"macos\")]\n{}}}\n",
                check("inside", "")
            ),
            format!("{MAC}mod declared;\n"),
            "#[cfg_attr(target_os = \"macos\", path = \"mac.rs\")]\nmod host;\n".to_string(),
        ]
        .concat();
        let file = format!("#![cfg(target_os = \"macos\")]\n{}", check("file", ""));
        let names = [
            "itself", "narrower", "twice", "vendor", "comma", "allows", "module", "inside",
            "declared", "path", "file",
        ];
        let files = [
            ("src/lib.rs", lib.as_str()),
            ("src/declared.rs", &check("declared", "")),
            ("src/mac.rs", &check("path", "")),
            ("src/host.rs", ""),
            ("tests/file.rs", &file),
        ];
        assert_eq!(proven(false, "mac-only", &names, &files), names.join(" "));
        // A Mac runs these checks, so there only a result proves anything.
        assert_eq!(proven(true, "mac-only", &names, &files), "");
    }

    /// Nothing says that any of these passes.
    #[test]
    fn a_check_that_no_mac_runs_or_that_linux_compiles_too_proves_nothing_by_itself() {
        let mac = |attribute: &str| format!("{MAC}{attribute}\n");
        let lib = [
            check("plain", ""),
            check("ignored", &mac("#[ignore]")),
            check("reasoned", &mac("#[ignore = \"slow\"]")),
            check(
                "ignored_there",
                &mac("#[cfg_attr(target_os = \"macos\", ignore)]"),
            ),
            check(
                "ignored_elsewhere",
                "#[cfg_attr(not(target_os = \"macos\"), ignore)]\n",
            ),
            check(
                "maybe_ignored",
                &mac("#[cfg_attr(feature = \"extra\", ignore)]"),
            ),
            check("intel", &mac("#[cfg(target_arch = \"x86_64\")]")),
            check("release", &mac("#[cfg(not(debug_assertions))]")),
            check("feature", &mac("#[cfg(feature = \"extra\")]")),
            check("never", &mac("#[cfg(any())]")),
            check(
                "both",
                "#[cfg(any(target_os = \"macos\", target_os = \"linux\"))]\n",
            ),
            check("unix", "#[cfg(unix)]\n"),
            check("arm", "#[cfg(target_arch = \"aarch64\")]\n"),
            check("others", "#[cfg(not(target_os = \"macos\"))]\n"),
            format!(
                "macro_rules! unused {{\n() => {{\n{}}};\n}}\n",
                check("expanded", MAC)
            ),
            format!("{MAC}#[path = \"shared.rs\"]\nmod shared;\n"),
        ]
        .concat();
        let names = [
            "plain",
            "ignored",
            "reasoned",
            "ignored_there",
            "ignored_elsewhere",
            "maybe_ignored",
            "intel",
            "release",
            "feature",
            "never",
            "both",
            "unix",
            "arm",
            "others",
            "expanded",
            "shared",
            "orphan",
            "unbuilt",
        ];
        let files = [
            ("src/lib.rs", lib.as_str()),
            ("src/shared.rs", &check("shared", "")),
            ("src/orphan.rs", &check("orphan", MAC)),
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nedition = \"2024\"\n[features]\nextra = []\n[[test]]\nname = \"unbuilt\"\nrequired-features = [\"extra\"]\n",
            ),
            ("tests/unbuilt.rs", &check("unbuilt", MAC)),
            (
                "tests/shared.rs",
                "#[path = \"../src/shared.rs\"]\nmod shared;\n",
            ),
        ];
        assert_eq!(proven(false, "not-mac-only", &names, &files), "");
    }
}
