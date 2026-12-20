//! `cargo xtask score`: which promises in SPEC.md have a passing check.

use crate::gate::{T2_PACKAGE, XTASK};
use crate::journey::{self, JOURNEY_FILE};
use crate::lock::{self, Hold};
use crate::readme::{self, README_FILE};
use crate::spec::Arrives;
use crate::testrun::{self, Results};
use crate::workspace::{self, Package, Part};
use crate::{Problem, Verdict, accepts, bench, ledger, spec};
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
    let (mut score, needs_t2) = tally(root, Some(&results))?;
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
    let record = ledger::at_head(&root)?;
    let journey = record.as_ref().map(|record| (record.passing, record.steps));
    let budgets = match &record {
        Some(record) if root.join(bench::BUDGETS_FILE).exists() => {
            Some(accepts::met(&bench::read_budgets(&root)?, &record.budgets))
        }
        _ => None,
    };
    if json {
        let journey = journey.map_or(String::new(), |(passing, steps)| {
            format!(",\"journey\":{{\"passing\":{passing},\"steps\":{steps}}}")
        });
        let budgets = budgets.map_or(String::new(), |(met, targets)| {
            format!(",\"budgets\":{{\"met\":{met},\"targets\":{targets}}}")
        });
        println!("{{\"spec\":{{\"proven\":{proven},\"promises\":{promises}}}{journey}{budgets}}}");
    } else {
        println!("spec {proven} of {promises}");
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
    Ok(tally(root, Some(results))?.0)
}

/// The score before any test has run, which proves nothing. Its findings are
/// all of `compute`'s but the one that reads a test's result.
pub fn before_tests(root: &Path) -> Result<Score, Problem> {
    Ok(tally(root, None)?.0)
}

fn tally(root: &Path, results: Option<&Results>) -> Result<(Score, bool), Problem> {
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
        for (shown, line, quotes, function) in checks {
            if definitions.get(&function).copied().unwrap_or(0) > 1 {
                findings.push(format!(
                    "{shown}:{line}: `{function}` names more than one test in package {}. A check's name must be unique within its package",
                    package.name
                ));
                continue;
            }
            let passed = results.is_some_and(|results| results.passed(&package.name, &function));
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
    let harnesses = spec::nested_in(&text, HARNESSES);
    let is_general = |(heading, _): &&Sentence| !harnesses.contains(heading);
    let general = promises.iter().filter(is_general).count();
    let general_unproven = unproven.iter().filter(is_general).count();
    Ok((
        Score {
            proven: proven.len(),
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

/// A parsed Rust source file's spec-check presence and module declarations.
struct ParsedFile {
    has_checks: bool,
    items: Vec<ModItem>,
}

/// Candidate `#[path]` overrides collected on a `mod` item.
#[derive(Debug, Default, PartialEq, Eq)]
struct PathAttrs {
    paths: Vec<String>,
    /// True when at least one unconditional `#[path = "..."]` was present.
    unconditional: bool,
}

/// A module or `include!` declaration extracted from Rust source.
#[derive(Debug, PartialEq, Eq)]
enum ModItem {
    External {
        name: String,
        paths: PathAttrs,
    },
    Inline {
        name: String,
        paths: PathAttrs,
        items: Vec<ModItem>,
    },
    Include(String),
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir) => {}
                _ => normalized.push(component),
            },
            other => normalized.push(other),
        }
    }
    normalized
}

/// Returns whether the target rooted at `root_source` reaches at least one
/// `// spec(` check through its root file, imported modules, inline modules,
/// `#[path]` attributes, or literal `include!` directives.
fn target_has_checks(
    root_source: &Path,
    cache: &mut HashMap<PathBuf, Rc<ParsedFile>>,
) -> Result<bool, Problem> {
    let mut visited = HashSet::new();
    walk_file(root_source, true, cache, &mut visited)
}

fn parsed_file(
    path: &Path,
    cache: &mut HashMap<PathBuf, Rc<ParsedFile>>,
) -> Result<(PathBuf, Rc<ParsedFile>), Problem> {
    let normalized = normalize_path(path);
    if let Some(parsed) = cache.get(&normalized) {
        return Ok((normalized, Rc::clone(parsed)));
    }
    let source = fs::read_to_string(&normalized)
        .map_err(|e| Problem(format!("couldn't read {}: {e}", normalized.display())))?;
    let parsed = Rc::new(ParsedFile {
        has_checks: !quotes_in(&source).is_empty(),
        items: parse_mod_items(&lex(&source)),
    });
    cache.insert(normalized.clone(), Rc::clone(&parsed));
    Ok((normalized, parsed))
}

fn walk_file(
    path: &Path,
    owns_dir: bool,
    cache: &mut HashMap<PathBuf, Rc<ParsedFile>>,
    visited: &mut HashSet<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)>,
) -> Result<bool, Problem> {
    if !path.is_file() {
        return Ok(false);
    }
    let (normalized, parsed) = parsed_file(path, cache)?;
    let parent = normalized
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let owns_dir = owns_dir || normalized.file_name().is_some_and(|name| name == "mod.rs");
    let default_dir = if owns_dir {
        parent.clone()
    } else {
        match normalized.file_stem() {
            Some(stem) => parent.join(stem),
            None => parent.clone(),
        }
    };
    let default_dirs = vec![default_dir];
    let attr_dirs = vec![parent.clone()];
    if !visited.insert((normalized, default_dirs.clone(), attr_dirs.clone())) {
        return Ok(false);
    }
    if parsed.has_checks {
        return Ok(true);
    }
    walk_items(
        &parsed.items,
        &parent,
        &default_dirs,
        &attr_dirs,
        cache,
        visited,
    )
}

fn walk_items(
    items: &[ModItem],
    file_dir: &Path,
    default_dirs: &[PathBuf],
    attr_dirs: &[PathBuf],
    cache: &mut HashMap<PathBuf, Rc<ParsedFile>>,
    visited: &mut HashSet<(PathBuf, Vec<PathBuf>, Vec<PathBuf>)>,
) -> Result<bool, Problem> {
    for item in items {
        match item {
            ModItem::External { name, paths } => {
                for rel in &paths.paths {
                    for dir in attr_dirs {
                        if walk_file(&dir.join(rel), true, cache, visited)? {
                            return Ok(true);
                        }
                    }
                }
                if !paths.unconditional {
                    for dir in default_dirs {
                        if walk_file(&dir.join(format!("{name}.rs")), false, cache, visited)? {
                            return Ok(true);
                        }
                        if walk_file(&dir.join(name).join("mod.rs"), true, cache, visited)? {
                            return Ok(true);
                        }
                    }
                }
            }
            ModItem::Inline { name, paths, items } => {
                let mut child_dirs: Vec<PathBuf> = attr_dirs
                    .iter()
                    .flat_map(|dir| paths.paths.iter().map(move |rel| dir.join(rel)))
                    .collect();
                if !paths.unconditional {
                    child_dirs.extend(default_dirs.iter().map(|dir| dir.join(name)));
                }
                if walk_items(items, file_dir, &child_dirs, &child_dirs, cache, visited)? {
                    return Ok(true);
                }
            }
            ModItem::Include(rel) => {
                let included = file_dir.join(rel);
                if !included.is_file() {
                    continue;
                }
                let (normalized, parsed) = parsed_file(&included, cache)?;
                if !visited.insert((
                    normalized.clone(),
                    default_dirs.to_vec(),
                    attr_dirs.to_vec(),
                )) {
                    continue;
                }
                if parsed.has_checks {
                    return Ok(true);
                }
                let inc_dir = normalized
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_path_buf();
                if walk_items(
                    &parsed.items,
                    &inc_dir,
                    default_dirs,
                    attr_dirs,
                    cache,
                    visited,
                )? {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Ident(String),
    RawIdent(String),
    String(String),
    Punct(char),
    Other,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn lex_ident(source: &str, start: usize) -> (&str, usize) {
    let mut end = start;
    for ch in source[start..].chars() {
        if is_ident_continue(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    (&source[start..end], end)
}

fn try_raw_string(source: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = source.as_bytes();
    let mut i = start;
    let mut hashes = 0;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let content_start = i;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && bytes.len() - (i + 1) >= hashes
            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some((&source[content_start..i], i + 1 + hashes));
        }
        i += 1;
    }
    Some((&source[content_start..], bytes.len()))
}

fn lex_quoted_string(source: &str, start: usize) -> (String, usize) {
    let mut out = String::new();
    let mut i = start + 1;
    while i < source.len() {
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '"' {
            return (out, i);
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = source[i..].chars().next() else {
            break;
        };
        i += esc.len_utf8();
        match esc {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '\n' | '\r' => {
                while let Some(ws) = source[i..].chars().next() {
                    if matches!(ws, ' ' | '\t' | '\n' | '\r') {
                        i += ws.len_utf8();
                    } else {
                        break;
                    }
                }
            }
            'x' => {
                if let Some(hex) = source.get(i..i + 2)
                    && let Ok(byte) = u8::from_str_radix(hex, 16)
                {
                    out.push(char::from(byte));
                    i += 2;
                }
            }
            'u' if source.as_bytes().get(i) == Some(&b'{') => {
                if let Some(close) = source[i + 1..].find('}') {
                    let hex: String = source[i + 1..i + 1 + close]
                        .chars()
                        .filter(|&c| c != '_')
                        .collect();
                    if let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(decoded) = char::from_u32(code)
                    {
                        out.push(decoded);
                    }
                    i += close + 2;
                }
            }
            other => out.push(other),
        }
    }
    (out, i)
}

fn lex_char_escape(source: &str, start: usize) -> usize {
    // `start` points at `\` inside `'...'` or `b'...'`.
    let mut i = start + 1;
    if let Some(ch) = source[i..].chars().next() {
        i += ch.len_utf8();
    }
    while i < source.len() {
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '\'' || ch == '\n' {
            break;
        }
    }
    i
}

/// Tokenizes Rust source enough to find `mod` items, `#[path]` / `#[cfg_attr]`
/// attributes, and `include!` directives while ignoring comments, strings,
/// char literals, and lifetimes.
fn lex(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment.
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment.
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string `r"..."` / `r#"..."#` or raw identifier `r#ident`.
        if b == b'r' {
            if let Some((content, next)) = try_raw_string(source, i + 1) {
                tokens.push(Token::String(content.to_string()));
                i = next;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'#')
                && source[i + 2..].chars().next().is_some_and(is_ident_start)
            {
                let (ident, next) = lex_ident(source, i + 2);
                tokens.push(Token::RawIdent(ident.to_string()));
                i = next;
                continue;
            }
        }
        // Byte/C string literals and byte char literals.
        if b == b'b' || b == b'c' {
            if bytes.get(i + 1) == Some(&b'"') {
                let (_, next) = lex_quoted_string(source, i + 1);
                tokens.push(Token::Other);
                i = next;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'r')
                && let Some((_, next)) = try_raw_string(source, i + 2)
            {
                tokens.push(Token::Other);
                i = next;
                continue;
            }
            if b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
                if bytes.get(i + 2) == Some(&b'\\') {
                    i = lex_char_escape(source, i + 2);
                } else if let Some(ch) = source[i + 2..].chars().next() {
                    let after = i + 2 + ch.len_utf8();
                    i = if bytes.get(after) == Some(&b'\'') {
                        after + 1
                    } else {
                        after
                    };
                } else {
                    i += 2;
                }
                tokens.push(Token::Other);
                continue;
            }
        }
        if b == b'"' {
            let (content, next) = lex_quoted_string(source, i);
            tokens.push(Token::String(content));
            i = next;
            continue;
        }
        // Char literal or lifetime/label.
        if b == b'\'' {
            let after = i + 1;
            if bytes.get(after) == Some(&b'\\') {
                i = lex_char_escape(source, after);
            } else if let Some(ch) = source[after..].chars().next()
                && ch != '\''
                && ch != '\n'
                && ch != '\r'
                && bytes.get(after + ch.len_utf8()) == Some(&b'\'')
            {
                i = after + ch.len_utf8() + 1;
            } else {
                i = after;
                if bytes.get(i) == Some(&b'r')
                    && bytes.get(i + 1) == Some(&b'#')
                    && source[i + 2..].chars().next().is_some_and(is_ident_start)
                {
                    let (_, next) = lex_ident(source, i + 2);
                    i = next;
                } else if source[i..].chars().next().is_some_and(is_ident_start) {
                    let (_, next) = lex_ident(source, i);
                    i = next;
                }
            }
            tokens.push(Token::Other);
            continue;
        }
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if is_ident_start(ch) {
            let (ident, next) = lex_ident(source, i);
            tokens.push(Token::Ident(ident.to_string()));
            i = next;
            continue;
        }
        i += ch.len_utf8();
        if matches!(
            ch,
            '#' | '[' | ']' | '{' | '}' | '(' | ')' | ';' | '=' | ',' | '!'
        ) {
            tokens.push(Token::Punct(ch));
        } else {
            tokens.push(Token::Other);
        }
    }
    tokens
}

fn matching_delim(tokens: &[Token], open_idx: usize, open: char, close: char) -> usize {
    let mut depth = 0usize;
    for (idx, token) in tokens.iter().enumerate().skip(open_idx) {
        if *token == Token::Punct(open) {
            depth += 1;
        } else if *token == Token::Punct(close) {
            depth -= 1;
            if depth == 0 {
                return idx;
            }
        }
    }
    tokens.len()
}

fn extract_attr_paths(tokens: &[Token], out: &mut PathAttrs, conditional: bool) {
    let tokens = match tokens.last() {
        Some(Token::Punct(',')) => &tokens[..tokens.len() - 1],
        _ => tokens,
    };
    if let [Token::Ident(key), Token::Punct('='), Token::String(path)] = tokens
        && key == "path"
    {
        out.paths.push(path.clone());
        if !conditional {
            out.unconditional = true;
        }
        return;
    }
    if tokens.len() >= 4
        && matches!(&tokens[0], Token::Ident(name) if name == "cfg_attr")
        && tokens[1] == Token::Punct('(')
        && tokens.last() == Some(&Token::Punct(')'))
    {
        let inner = &tokens[2..tokens.len() - 1];
        let mut depth = 0usize;
        let mut start = 0;
        let mut first = true;
        for (idx, token) in inner.iter().enumerate() {
            match token {
                Token::Punct('(' | '[' | '{') => depth += 1,
                Token::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
                Token::Punct(',') if depth == 0 => {
                    if !first {
                        extract_attr_paths(&inner[start..idx], out, true);
                    }
                    first = false;
                    start = idx + 1;
                }
                _ => {}
            }
        }
        if !first && start < inner.len() {
            extract_attr_paths(&inner[start..], out, true);
        }
    }
}

fn ident_name(token: Option<&Token>) -> Option<&str> {
    match token {
        Some(Token::Ident(name) | Token::RawIdent(name)) => Some(name.as_str()),
        _ => None,
    }
}

fn parse_mod_items(tokens: &[Token]) -> Vec<ModItem> {
    parse_items(tokens, 0, false).0
}

fn parse_items(tokens: &[Token], mut i: usize, stop_at_rbrace: bool) -> (Vec<ModItem>, usize) {
    let mut items = Vec::new();
    let mut pending_paths = PathAttrs::default();
    while i < tokens.len() {
        if stop_at_rbrace && tokens[i] == Token::Punct('}') {
            return (items, i + 1);
        }
        if tokens[i] == Token::Punct('#') && tokens.get(i + 1) == Some(&Token::Punct('[')) {
            let end = matching_delim(tokens, i + 1, '[', ']');
            if i + 2 <= end {
                extract_attr_paths(&tokens[i + 2..end], &mut pending_paths, false);
            }
            i = end.saturating_add(1);
            continue;
        }
        if tokens[i] == Token::Punct('#')
            && tokens.get(i + 1) == Some(&Token::Punct('!'))
            && tokens.get(i + 2) == Some(&Token::Punct('['))
        {
            let end = matching_delim(tokens, i + 2, '[', ']');
            i = end.saturating_add(1);
            continue;
        }
        if matches!(&tokens[i], Token::Ident(name) if name == "pub") {
            i += 1;
            if tokens.get(i) == Some(&Token::Punct('(')) {
                let end = matching_delim(tokens, i, '(', ')');
                i = end.saturating_add(1);
            }
            continue;
        }
        if matches!(&tokens[i], Token::Ident(name) if name == "mod")
            && let Some(name) = ident_name(tokens.get(i + 1))
        {
            match tokens.get(i + 2) {
                Some(Token::Punct(';')) => {
                    let paths = std::mem::take(&mut pending_paths);
                    items.push(ModItem::External {
                        name: name.to_string(),
                        paths,
                    });
                    i += 3;
                    continue;
                }
                Some(Token::Punct('{')) => {
                    let paths = std::mem::take(&mut pending_paths);
                    let (inner, next) = parse_items(tokens, i + 3, true);
                    items.push(ModItem::Inline {
                        name: name.to_string(),
                        paths,
                        items: inner,
                    });
                    i = next;
                    continue;
                }
                _ => {}
            }
        }
        if matches!(&tokens[i], Token::Ident(name) if name == "include")
            && tokens.get(i + 1) == Some(&Token::Punct('!'))
            && let Some(Token::Punct(open @ ('(' | '[' | '{'))) = tokens.get(i + 2)
            && let Some(Token::String(path)) = tokens.get(i + 3)
        {
            let close = match open {
                '(' => ')',
                '[' => ']',
                _ => '}',
            };
            if tokens.get(i + 4) == Some(&Token::Punct(close)) {
                pending_paths = PathAttrs::default();
                items.push(ModItem::Include(path.clone()));
                i += 5;
                continue;
            }
        }
        if tokens[i] == Token::Punct('{') {
            pending_paths = PathAttrs::default();
            let (inner, next) = parse_items(tokens, i + 1, true);
            items.extend(inner);
            i = next;
            continue;
        }
        pending_paths = PathAttrs::default();
        i += 1;
    }
    (items, i)
}

#[cfg(test)]
mod tests {
    use super::{
        ModItem, PathAttrs, earns_score, lex, parse_mod_items, select_spec_targets,
        target_has_checks,
    };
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
        }
    }

    fn part(selects: &[&str], source: Option<PathBuf>) -> Part {
        Part {
            selects: selects.iter().map(|s| (*s).to_string()).collect(),
            source,
        }
    }

    #[test]
    fn parse_mod_items_ignores_comments_strings_chars_and_lifetimes() {
        let source = r##"
            // mod ignored_line;
            /* mod ignored_block; /* mod nested_block; */ mod still_block; */
            const S: &str = "mod ignored_str; \" { }";
            const R: &str = r#"mod ignored_raw; { }"#;
            const B: &[u8] = b"mod ignored_bytes;";
            const C: char = '{';
            const Q: char = '\'';
            fn f<'a>(_: &'a str) { let r#mod = 1; }
            #[cfg(unix)]
            #[path = "custom/a.rs"]
            #[allow(dead_code)]
            pub(crate) mod alpha;
            #[cfg_attr(unix, allow(unused), path = r"custom/b.rs")]
            pub mod beta;
            #[path = "dir"]
            mod inline {
                pub mod r#type;
            }
            include!("part.rs");
        "##;
        assert_eq!(
            parse_mod_items(&lex(source)),
            vec![
                ModItem::External {
                    name: "alpha".to_string(),
                    paths: PathAttrs {
                        paths: vec!["custom/a.rs".to_string()],
                        unconditional: true,
                    },
                },
                ModItem::External {
                    name: "beta".to_string(),
                    paths: PathAttrs {
                        paths: vec!["custom/b.rs".to_string()],
                        unconditional: false,
                    },
                },
                ModItem::Inline {
                    name: "inline".to_string(),
                    paths: PathAttrs {
                        paths: vec!["dir".to_string()],
                        unconditional: true,
                    },
                    items: vec![ModItem::External {
                        name: "type".to_string(),
                        paths: PathAttrs::default(),
                    }],
                },
                ModItem::Include("part.rs".to_string()),
            ]
        );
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
}
