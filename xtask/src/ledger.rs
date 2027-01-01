//! `harness/ledger/`: the scores and budgets recorded for each merge.

use crate::toml::{self, Table, Value};
use crate::{Problem, Verdict, base, bench, journey, lock, score, testrun, workspace};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

pub const DIRECTORY: &str = "harness/ledger";
const MEASURED: &str = "target/bench/result.toml";

#[derive(Debug, PartialEq)]
pub struct Record {
    pub issue: usize,
    pub pr: usize,
    pub commit: String,
    /// The `main` commit this was measured on. Older records have none.
    base: Option<String>,
    /// The batch whose one proof covered this record. A record proven alone
    /// has none.
    batch: Option<Batch>,
    date: String,
    host: String,
    pub proven: usize,
    pub promises: usize,
    /// Whether the proof ran the tests. When it didn't, the spec counts are
    /// its base record's.
    pub tested: bool,
    /// The packages whose tests the proof ran, when it left some out of
    /// those that a change reaches. A record without it ran every package's,
    /// but `t2` when that has its own rule, or ran no test.
    pub ran: Option<Vec<String>>,
    pub passing: usize,
    pub steps: usize,
    /// Whether the proof walked the journey. When it didn't, the journey
    /// counts are its base record's.
    pub walked: bool,
    pub reason: String,
    pub budgets: BTreeMap<String, f64>,
    /// Where the proof's time went. Older records have none.
    pub seconds: Option<Seconds>,
    /// What the proof fetched. Older records have none.
    pub downloads: Option<Downloads>,
    /// Each test program that passed in the proof, or kept the result of the
    /// proof before it, with the digests that its result rests on. A record
    /// whose proof hashed none has none.
    pub binaries: Vec<Binary>,
}

/// A test program that passed, by its package and the file that cargo names
/// it by, with the digest of its bytes, and of what it reads of the tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Binary {
    pub package: String,
    pub name: String,
    pub bytes: String,
    pub inputs: String,
}

impl Binary {
    fn render(&self) -> String {
        format!(
            "{{ package = {}, name = {}, bytes = {}, inputs = {} }}",
            toml::quoted(&self.package),
            toml::quoted(&self.name),
            toml::quoted(&self.bytes),
            toml::quoted(&self.inputs)
        )
    }

    fn parse(table: &Table) -> Result<Vec<Binary>, String> {
        let Some(binaries) = table.get("binaries") else {
            return Ok(Vec::new());
        };
        let Value::Arr(binaries) = binaries else {
            return Err("`binaries` isn't an array".to_string());
        };
        (binaries.iter())
            .map(|binary| {
                let Value::Table(binary) = binary else {
                    return Err("a binary isn't a table".to_string());
                };
                Ok(Binary {
                    package: string(binary, "package")?,
                    name: string(binary, "name")?,
                    bytes: string(binary, "bytes")?,
                    inputs: string(binary, "inputs")?,
                })
            })
            .collect()
    }
}

/// A proof that covered several PRs: the head that was gated, and the PRs it
/// covered, in the order they merged.
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    pub top: String,
    pub prs: Vec<usize>,
}

/// Where a proof's time went, in seconds. It decides nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct Seconds {
    /// Each wait, then each phase that ran, as `lint` or `own_xtask`.
    pub spent: Vec<(String, f64)>,
    /// Each journey step that ran, by its id.
    pub steps: Vec<(i64, f64)>,
    /// The test programs that took longest, longest first.
    pub programs: Vec<Program>,
}

/// One test program that a package's `cargo test` ran, named as cargo names
/// it, such as `tests/ledger.rs`, and what its tests took when that is known.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub package: String,
    pub name: String,
    pub seconds: f64,
    pub tests: Option<Tests>,
}

/// What the tests of a test program took: how many ran, the name and the
/// seconds of the one that took longest, and the sum of their seconds.
///
/// A test's seconds run from when libtest started it to when its line came.
/// With several threads, they also count the time the test waited for a CPU
/// while others ran, and the sum can be more than the program's seconds.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tests {
    pub count: usize,
    pub longest: Option<(String, f64)>,
    pub seconds: f64,
}

/// What the journey and the bench fetched: the pinned OS layers that their
/// stores gained, and the other files that they and the journey's download
/// cache gained.
#[derive(Clone, Debug, PartialEq)]
pub struct Downloads {
    pub layers: usize,
    pub files: usize,
}

impl Seconds {
    fn render(&self) -> String {
        let mut text = String::new();
        for (name, seconds) in &self.spent {
            text.push_str(&format!("{name} = {}\n", tenths(*seconds)));
        }
        let steps: Vec<String> = self
            .steps
            .iter()
            .map(|(id, seconds)| format!("{id} = {}", tenths(*seconds)))
            .collect();
        text.push_str(&format!("steps = {{ {} }}\n", steps.join(", ")));
        let programs: Vec<String> = self
            .programs
            .iter()
            .map(|program| {
                let tests = match &program.tests {
                    None => String::new(),
                    Some(Tests {
                        count,
                        longest,
                        seconds,
                    }) => {
                        let longest = longest.as_ref().map_or(String::new(), |(name, most)| {
                            format!(
                                ", longest = {{ name = {}, seconds = {} }}",
                                toml::quoted(name),
                                tenths(*most)
                            )
                        });
                        format!(", tests = {count}{longest}, sum = {}", tenths(*seconds))
                    }
                };
                format!(
                    "{{ package = {}, name = {}, seconds = {}{tests} }}",
                    toml::quoted(&program.package),
                    toml::quoted(&program.name),
                    tenths(program.seconds)
                )
            })
            .collect();
        text.push_str(&format!("programs = [{}]\n", programs.join(", ")));
        text
    }

    fn parse(table: &Table) -> Result<Seconds, String> {
        let mut seconds = Seconds {
            spent: Vec::new(),
            steps: Vec::new(),
            programs: Vec::new(),
        };
        for (name, value) in table.entries() {
            match (name, value) {
                ("steps", Value::Table(steps)) => {
                    for (key, value) in steps.entries() {
                        let id = key
                            .parse()
                            .map_err(|_| format!("step `{key}` isn't an id"))?;
                        seconds.steps.push((id, number(value, key)?));
                    }
                }
                ("programs", Value::Arr(programs)) => {
                    for program in programs {
                        let Value::Table(program) = program else {
                            return Err("a program isn't a table".to_string());
                        };
                        seconds.programs.push(Program {
                            package: string(program, "package")?,
                            name: string(program, "name")?,
                            seconds: number_at(program, "seconds")?,
                            tests: Tests::parse(program)?,
                        });
                    }
                }
                ("steps", _) => return Err("`steps` isn't a table".to_string()),
                ("programs", _) => return Err("`programs` isn't an array".to_string()),
                (name, value) => seconds.spent.push((name.to_string(), number(value, name)?)),
            }
        }
        Ok(seconds)
    }

    /// The lines that `merge` prints once a proof ends.
    pub fn show(&self) -> String {
        let mut text = "where the proof's time went, in seconds:".to_string();
        let mut line = |what: String, seconds: f64| {
            text.push_str(&format!("\n  {what} {}", tenths(seconds)));
        };
        for (name, seconds) in &self.spent {
            line(name.replace('_', " "), *seconds);
        }
        for (id, seconds) in &self.steps {
            line(format!("step {id}"), *seconds);
        }
        for program in &self.programs {
            line(
                format!("{} {}", program.package, program.name),
                program.seconds,
            );
        }
        text
    }
}

impl Tests {
    /// What a program's tests took, if it says. Records from before don't.
    fn parse(program: &Table) -> Result<Option<Tests>, String> {
        if program.get("tests").is_none() {
            return Ok(None);
        }
        let ran = count(program, "tests")?;
        let longest = optional(program, "longest", |longest| {
            Ok((string(longest, "name")?, number_at(longest, "seconds")?))
        })?;
        if ran > 0 && longest.is_none() {
            return Err("a program with tests has no `longest`".to_string());
        }
        Ok(Some(Tests {
            count: ran,
            longest,
            seconds: number_at(program, "sum")?,
        }))
    }
}

impl Downloads {
    pub fn show(&self) -> String {
        let plural = |count: usize, word: &str| match count {
            1 => format!("1 {word}"),
            _ => format!("{count} {word}s"),
        };
        format!(
            "the proof fetched {} and {}",
            plural(self.layers, "layer"),
            plural(self.files, "file")
        )
    }
}

/// Seconds to a tenth, which is all a slow step needs.
fn tenths(seconds: f64) -> String {
    format!("{seconds:.1}")
}

fn number(value: &Value, name: &str) -> Result<f64, String> {
    value
        .number()
        .ok_or_else(|| format!("`{name}` isn't a number"))
}

/// The number at `key` in the table, which must have one.
fn number_at(table: &Table, key: &str) -> Result<f64, String> {
    table
        .get(key)
        .and_then(Value::number)
        .ok_or_else(|| format!("`{key}` isn't a number"))
}

impl Record {
    /// Moves a record of a batch onto `commit`, its PR's own level rebased
    /// onto `base`, the squash that merged the PR before it, or `main` for the
    /// first, and names the `batch` whose proof covered it.
    pub fn rebased(&mut self, commit: &str, base: &str, batch: Batch) {
        self.commit = commit.to_string();
        self.base = Some(base.to_string());
        self.batch = Some(batch);
    }

    fn render(&self) -> String {
        let base = self.base.as_deref().map_or(String::new(), |base| {
            format!("base = {}\n", toml::quoted(base))
        });
        let batch = self
            .batch
            .as_ref()
            .map_or(String::new(), |Batch { top, prs }| {
                let prs: Vec<String> = prs.iter().map(usize::to_string).collect();
                format!(
                    "batch = {{ top = {}, prs = [{}] }}\n",
                    toml::quoted(top),
                    prs.join(", ")
                )
            });
        let mut tested = if self.tested { "" } else { ", tested = false" }.to_string();
        if let Some(ran) = &self.ran {
            let ran: Vec<String> = ran.iter().map(|name| toml::quoted(name)).collect();
            tested.push_str(&format!(", ran = [{}]", ran.join(", ")));
        }
        let walked = if self.walked { "" } else { ", walked = false" };
        let mut text = format!(
            "issue = {}\npr = {}\ncommit = {}\n{base}{batch}date = {}\nhost = {}\nspec = {{ proven = {}, promises = {}{tested} }}\njourney = {{ passing = {}, steps = {}{walked} }}\nreason = {}\n\n[budgets]\n",
            self.issue,
            self.pr,
            toml::quoted(&self.commit),
            toml::quoted(&self.date),
            toml::quoted(&self.host),
            self.proven,
            self.promises,
            self.passing,
            self.steps,
            toml::quoted(&self.reason),
        );
        push_budgets(&mut text, &self.budgets);
        if let Some(seconds) = &self.seconds {
            text.push_str("\n[seconds]\n");
            text.push_str(&seconds.render());
        }
        if let Some(Downloads { layers, files }) = &self.downloads {
            text.push_str(&format!(
                "\n[downloads]\nlayers = {layers}\nfiles = {files}\n"
            ));
        }
        if !self.binaries.is_empty() {
            let binaries: Vec<String> = self.binaries.iter().map(Binary::render).collect();
            text.push_str(&format!(
                "\n[tests]\nbinaries = [{}]\n",
                binaries.join(", ")
            ));
        }
        text
    }

    fn parse(text: &str) -> Result<Record, String> {
        let table = toml::document(text)?;
        let spec = section(&table, "spec")?;
        let journey = section(&table, "journey")?;
        Ok(Record {
            issue: count(&table, "issue")?,
            pr: count(&table, "pr")?,
            commit: string(&table, "commit")?,
            base: match table.get("base") {
                Some(_) => Some(string(&table, "base")?),
                None => None,
            },
            batch: optional(&table, "batch", |batch| {
                Ok(Batch {
                    top: string(batch, "top")?,
                    prs: batch
                        .ints("prs")
                        .and_then(|prs| {
                            prs.into_iter().map(|pr| usize::try_from(pr).ok()).collect()
                        })
                        .ok_or_else(|| "`prs` isn't a list of PRs".to_string())?,
                })
            })?,
            date: string(&table, "date")?,
            host: string(&table, "host")?,
            proven: count(spec, "proven")?,
            promises: count(spec, "promises")?,
            tested: flag(spec, "tested")?,
            ran: match spec.get("ran") {
                Some(_) => Some(
                    (spec.strs("ran"))
                        .ok_or_else(|| "`ran` isn't a list of packages".to_string())?
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                ),
                None => None,
            },
            passing: count(journey, "passing")?,
            steps: count(journey, "steps")?,
            walked: flag(journey, "walked")?,
            reason: string(&table, "reason")?,
            budgets: read_values(&table, "budgets")?,
            seconds: optional(&table, "seconds", Seconds::parse)?,
            downloads: optional(&table, "downloads", |downloads| {
                Ok(Downloads {
                    layers: count(downloads, "layers")?,
                    files: count(downloads, "files")?,
                })
            })?,
            binaries: optional(&table, "tests", Binary::parse)?.unwrap_or_default(),
        })
    }
}

/// What a passing bench measured, kept for `record`, and for the counts that
/// `merge` compares.
#[derive(Debug, PartialEq)]
pub struct Measured {
    pub commit: String,
    /// The `main` commit whose build was the base.
    pub base: String,
    pub reason: String,
    /// The candidate's values.
    pub budgets: BTreeMap<String, f64>,
    /// The base's values from the same run. A budget the base can't be
    /// measured for has none.
    pub base_budgets: BTreeMap<String, f64>,
}

impl Measured {
    fn render(&self) -> String {
        let mut text = format!(
            "commit = {}\nbase = {}\nreason = {}\n\n[budgets]\n",
            toml::quoted(&self.commit),
            toml::quoted(&self.base),
            toml::quoted(&self.reason),
        );
        push_budgets(&mut text, &self.budgets);
        text.push_str("\n[base_budgets]\n");
        push_budgets(&mut text, &self.base_budgets);
        text
    }

    fn parse(text: &str) -> Result<Measured, String> {
        let table = toml::document(text)?;
        Ok(Measured {
            commit: string(&table, "commit")?,
            base: string(&table, "base")?,
            reason: string(&table, "reason")?,
            budgets: read_values(&table, "budgets")?,
            base_budgets: read_values(&table, "base_budgets")?,
        })
    }
}

pub fn clear_measured(root: &Path) -> Result<(), Problem> {
    match fs::remove_file(root.join(MEASURED)) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(Problem(format!("couldn't remove {MEASURED}: {e}")))
        }
        _ => Ok(()),
    }
}

pub fn write_measured(root: &Path, measured: &Measured) -> Result<(), Problem> {
    fs::write(root.join(MEASURED), measured.render())
        .map_err(|e| Problem(format!("couldn't write {MEASURED}: {e}")))
}

/// What the bench measured for the base, if the last bench was of `commit`
/// against `base`.
pub fn measured_base(
    root: &Path,
    commit: &str,
    base: &str,
) -> Result<Option<BTreeMap<String, f64>>, Problem> {
    Ok(read_measured(root, commit)?
        .filter(|measured| measured.base == base)
        .map(|measured| measured.base_budgets))
}

/// What the bench measured, if the last bench was of this commit.
fn read_measured(root: &Path, commit: &str) -> Result<Option<Measured>, Problem> {
    let text = match fs::read_to_string(root.join(MEASURED)) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Problem(format!("couldn't read {MEASURED}: {e}"))),
    };
    let measured = Measured::parse(&text).map_err(|e| Problem(format!("{MEASURED}: {e}")))?;
    Ok((measured.commit == commit).then_some(measured))
}

pub fn push_budgets(text: &mut String, budgets: &BTreeMap<String, f64>) {
    for (name, value) in budgets {
        text.push_str(&format!("{name} = {value}\n"));
    }
}

pub fn read_values(table: &Table, key: &str) -> Result<BTreeMap<String, f64>, String> {
    let mut budgets = BTreeMap::new();
    for (name, value) in section(table, key)?.entries() {
        let value = number(value, name).map_err(|e| format!("budget {e}"))?;
        budgets.insert(name.to_string(), value);
    }
    Ok(budgets)
}

/// The table under `key`, read with `parse`, or `None` if there is none.
fn optional<T>(
    table: &Table,
    key: &str,
    parse: impl Fn(&Table) -> Result<T, String>,
) -> Result<Option<T>, String> {
    match table.get(key) {
        Some(_) => section(table, key).and_then(parse).map(Some),
        None => Ok(None),
    }
}

fn section<'a>(table: &'a Table, key: &str) -> Result<&'a Table, String> {
    table
        .table(key)
        .ok_or_else(|| format!("`{key}` isn't a table"))
}

fn count(table: &Table, key: &str) -> Result<usize, String> {
    table
        .int(key)
        .and_then(|number| usize::try_from(number).ok())
        .ok_or_else(|| format!("`{key}` isn't a count"))
}

/// A flag that a record writes only when it is false, so a record without it
/// reads as true.
fn flag(table: &Table, key: &str) -> Result<bool, String> {
    match table.get(key) {
        None => Ok(true),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(format!("`{key}` isn't true or false")),
    }
}

fn string(table: &Table, key: &str) -> Result<String, String> {
    table
        .str(key)
        .map(str::to_string)
        .ok_or_else(|| format!("`{key}` isn't a string"))
}

/// Writes the record for the current head, which must be what the tree holds,
/// because the record says these are that commit's scores.
pub fn record(issue: &str, pr: &str) -> Result<Verdict, Problem> {
    let number = |flag: &str, word: &str| {
        word.parse::<usize>()
            .map_err(|_| Problem(format!("{flag} takes a number, but got `{word}`")))
    };
    let (issue, pr) = (number("--issue", issue)?, number("--pr", pr)?);
    let root = workspace::root()?;
    if !root.join(".git").exists() {
        return Err(Problem(
            "`record` describes a commit, so run it at the top of a git repository".to_string(),
        ));
    }
    let mut hold = lock::testing(&root)?;
    let changed = changes(&root)?;
    if !changed.is_empty() {
        return Err(Problem(format!(
            "the tree differs from HEAD, so its scores aren't that commit's. Commit or discard these first:\n{}",
            changed.trim_end()
        )));
    }
    let commit = base::git_text(&root, &["rev-parse", "HEAD"])?;

    let results = testrun::run(&root, &mut hold)?;
    let score = score::compute(&root, &results)?;
    let (passing, steps) = journey::count(&root)?;
    let scores = Scores {
        proven: score.proven,
        promises: score.promises.len(),
        general: score.general,
        unproven: score.unproven.len(),
        general_unproven: score.general_unproven,
        tested: true,
        ran: None,
        passing,
        steps,
        walked: true,
        binaries: Vec::new(),
    };
    let measured_on = base::find(&root)?;
    let record = compose(
        &root,
        issue,
        pr,
        commit.trim(),
        measured_on.as_deref(),
        scores,
        true,
    )?;
    println!("{}", store(&root, &record)?);
    Ok(Verdict::Pass)
}

/// What a commit earned, from runs that have already happened.
pub struct Scores {
    pub proven: usize,
    pub promises: usize,
    /// How many promises aren't under the `Harnesses` heading.
    pub general: usize,
    /// How many promises no passing check proves.
    pub unproven: usize,
    /// How many of those aren't under the `Harnesses` heading.
    pub general_unproven: usize,
    pub tested: bool,
    /// The packages whose tests ran, when some didn't.
    pub ran: Option<Vec<String>>,
    pub passing: usize,
    pub steps: usize,
    pub walked: bool,
    /// Each test program that passed, or kept the result of the proof
    /// before, with its digests.
    pub binaries: Vec<Binary>,
}

/// The record for `commit`. Budgets that weren't measured keep their last
/// values, and the bench's result is used only if it was for this commit.
/// Whenever the tests ran, the budgets that count the spec score are read from
/// `scores`, and if `pinned`, the sizes of the pinned guest files are read from
/// the copies that the tests fetched. Otherwise nothing that a test reads
/// changed since the last record, SPEC.md and the pins included, so its values
/// stand.
pub fn compose(
    root: &Path,
    issue: usize,
    pr: usize,
    commit: &str,
    base: Option<&str>,
    scores: Scores,
    pinned: bool,
) -> Result<Record, Problem> {
    let date = base::git_text(root, &["show", "-s", "--format=%cs", commit])?;
    let mut budgets = at_head(root)?.map_or_else(BTreeMap::new, |previous| previous.budgets);
    let mut reason = String::new();
    if let Some(measured) = read_measured(root, commit)? {
        budgets.extend(measured.budgets);
        reason = measured.reason;
    }
    if scores.tested {
        let counted = bench::budgets_at(root, commit)?.into_iter();
        let counts = counted.filter_map(|budget| {
            let count = score::count_of(&budget.key)?;
            Some((budget.key, count.of(&scores) as f64))
        });
        budgets.extend(counts);
        if pinned {
            budgets.extend(bench::pinned_sizes(root, commit)?);
        }
    }
    Ok(Record {
        issue,
        pr,
        commit: commit.to_string(),
        base: base.map(str::to_string),
        batch: None,
        date: date.trim().to_string(),
        host: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        proven: scores.proven,
        promises: scores.promises,
        tested: scores.tested,
        ran: scores.ran,
        passing: scores.passing,
        steps: scores.steps,
        walked: scores.walked,
        reason,
        budgets,
        seconds: None,
        downloads: None,
        binaries: scores.binaries,
    })
}

pub fn path(issue: usize) -> String {
    format!("{DIRECTORY}/{issue}.toml")
}

/// Writes the record, and returns its path from the root.
pub fn store(root: &Path, record: &Record) -> Result<String, Problem> {
    let path = path(record.issue);
    let problem = |e: std::io::Error| Problem(format!("couldn't write {path}: {e}"));
    fs::create_dir_all(root.join(DIRECTORY)).map_err(problem)?;
    fs::write(root.join(&path), record.render()).map_err(problem)?;
    Ok(path)
}

/// The record for this issue that the tree holds.
pub fn read(root: &Path, issue: usize) -> Result<Record, Problem> {
    read_file(&root.join(path(issue)))
}

pub fn read_file(path: &Path) -> Result<Record, Problem> {
    let shown = path.display();
    let text =
        fs::read_to_string(path).map_err(|e| Problem(format!("couldn't read {shown}: {e}")))?;
    Record::parse(&text).map_err(|e| Problem(format!("{shown}: {e}")))
}

/// Writes a record to a file of its own, outside the ledger.
pub fn write_file(path: &Path, record: &Record) -> Result<(), Problem> {
    fs::write(path, record.render())
        .map_err(|e| Problem(format!("couldn't write {}: {e}", path.display())))
}

/// How the tree differs from HEAD, leaving out the ledger, where an earlier
/// attempt at a record may be. Empty means it doesn't.
pub fn changes(root: &Path) -> Result<String, Problem> {
    let exclude = format!(":(exclude){DIRECTORY}");
    base::git_text(
        root,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--",
            ".",
            &exclude,
        ],
    )
}

/// The newest record in the history of HEAD. `None` outside a repository, or
/// before the first commit.
pub fn at_head(root: &Path) -> Result<Option<Record>, Problem> {
    if !root.join(".git").exists() || !base::commit_exists(root, "HEAD")? {
        return Ok(None);
    }
    newest(root, "HEAD")
}

/// The newest record in the history of a commit that the commit still holds.
pub fn newest(root: &Path, commit: &str) -> Result<Option<Record>, Problem> {
    Ok(newest_held(root, commit)?.map(|(record, _)| record))
}

/// The newest record in the history of a commit that the commit still holds,
/// and the commit that wrote it.
pub fn newest_held(root: &Path, commit: &str) -> Result<Option<(Record, String)>, Problem> {
    let pattern = format!(":(glob){DIRECTORY}/*.toml");
    let listing = base::git_text(
        root,
        &[
            "log",
            "--name-only",
            "--format=",
            "-z",
            commit,
            "--",
            &pattern,
        ],
    )?;
    for path in listing.split('\0').map(str::trim).filter(|p| !p.is_empty()) {
        let object = format!("{commit}:{path}");
        if !base::git(root, &["cat-file", "-e", &object])?
            .status
            .success()
        {
            continue;
        }
        let record = read_at(root, commit, path)?;
        let args = ["log", "-1", "--format=%H", commit, "--", path];
        let written = base::git_text(root, &args)?;
        if !merged_after_main_moved(root, written.trim(), &record)? {
            return Ok(Some((record, written.trim().to_string())));
        }
    }
    Ok(None)
}

/// Whether a record was measured on another `main` than the one `commit`, its
/// squash, landed on. What it says then isn't what that `main` plus the PR
/// scores, so it can't be anyone's floor. A record not yet squashed sits right
/// on the head it measured, and is what its own branch should read.
pub fn merged_after_main_moved(
    root: &Path,
    commit: &str,
    record: &Record,
) -> Result<bool, Problem> {
    let Some(measured) = &record.base else {
        return Ok(false);
    };
    let parent = format!("{commit}~1");
    if !base::commit_exists(root, &parent)? {
        return Ok(true);
    }
    let parent = base::git_text(root, &["rev-parse", &parent])?;
    Ok(parent.trim() != measured && parent.trim() != record.commit)
}

/// The record this commit wrote, if it wrote one.
pub fn of_commit(root: &Path, commit: &str) -> Result<Option<Record>, Problem> {
    let pattern = format!(":(glob){DIRECTORY}/*.toml");
    let listing = base::git_text(
        root,
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-z",
            "--diff-filter=AM",
            commit,
            "--",
            &pattern,
        ],
    )?;
    match listing.split('\0').find(|path| !path.is_empty()) {
        Some(path) => read_at(root, commit, path).map(Some),
        None => Ok(None),
    }
}

fn read_at(root: &Path, commit: &str, path: &str) -> Result<Record, Problem> {
    let text = base::git_text(root, &["show", &format!("{commit}:{path}")])?;
    Record::parse(&text).map_err(|e| Problem(format!("{path} at {commit}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::{Batch, Binary, Downloads, Measured, Program, Record, Seconds, Tests, read, store};
    use std::collections::BTreeMap;
    use std::fs;

    fn sample(reason: &str) -> Record {
        Record {
            issue: 123,
            pr: 130,
            commit: "abc1234".to_string(),
            base: None,
            batch: None,
            date: "2026-11-20".to_string(),
            host: "linux-x86_64".to_string(),
            proven: 417,
            promises: 812,
            tested: true,
            ran: None,
            passing: 7,
            steps: 19,
            walked: true,
            reason: reason.to_string(),
            budgets: BTreeMap::from([
                ("binary_bytes".to_string(), 9312000.0),
                ("boot_ms".to_string(), 141.2),
                ("run_ms".to_string(), 930.0),
            ]),
            seconds: None,
            downloads: None,
            binaries: Vec::new(),
        }
    }

    #[test]
    fn a_bench_result_keeps_the_bases_values() {
        let measured = Measured {
            commit: "abc1234".to_string(),
            base: "def5678".to_string(),
            reason: String::new(),
            budgets: BTreeMap::from([
                ("boot_ms".to_string(), 277.0),
                ("version_ms".to_string(), 1.5),
            ]),
            base_budgets: BTreeMap::from([("version_ms".to_string(), 1.25)]),
        };
        assert_eq!(Measured::parse(&measured.render()).unwrap(), measured);
    }

    #[test]
    fn a_record_round_trips() {
        let record = sample("");
        assert_eq!(Record::parse(&record.render()).unwrap(), record);
    }

    #[test]
    fn a_base_round_trips_after_the_commit() {
        let mut record = sample("");
        record.base = Some("def5678".to_string());
        let text = record.render();
        assert!(
            text.contains("commit = \"abc1234\"\nbase = \"def5678\"\ndate ="),
            "{text}"
        );
        assert_eq!(Record::parse(&text).unwrap(), record);
    }

    #[test]
    fn a_reason_with_quotes_round_trips() {
        let record = sample("the \"new\" path\\here\nand a second line");
        assert_eq!(Record::parse(&record.render()).unwrap(), record);
    }

    #[test]
    fn the_format_matches_the_contract() {
        let mut record = sample("");
        record.budgets.remove("binary_bytes");
        assert_eq!(
            record.render(),
            "issue = 123\npr = 130\ncommit = \"abc1234\"\ndate = \"2026-11-20\"\nhost = \"linux-x86_64\"\nspec = { proven = 417, promises = 812 }\njourney = { passing = 7, steps = 19 }\nreason = \"\"\n\n[budgets]\nboot_ms = 141.2\nrun_ms = 930\n"
        );
    }

    /// The sample as the second of three PRs that one proof covered.
    fn batched() -> Record {
        Record {
            base: Some("def5678".to_string()),
            batch: Some(Batch {
                top: "fed9876".to_string(),
                prs: vec![129, 130, 131],
            }),
            ..sample("")
        }
    }

    #[test]
    fn a_batch_round_trips_through_the_ledger_and_a_record_without_one_reads() {
        let root = std::env::temp_dir().join(format!("xtask-ledger-{}-batch", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let record = batched();
        let path = store(&root, &record).unwrap();
        let text = fs::read_to_string(root.join(path)).unwrap();
        assert!(
            text.contains(
                "base = \"def5678\"\nbatch = { top = \"fed9876\", prs = [129, 130, 131] }\ndate ="
            ),
            "{text}"
        );
        assert_eq!(read(&root, 123).unwrap(), record);
        let alone = sample("");
        store(&root, &alone).unwrap();
        assert_eq!(read(&root, 123).unwrap(), alone);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_batch_with_a_missing_or_mistyped_field_is_an_error() {
        let good = batched().render();
        let prs = "prs = [129, 130, 131]";
        for (from, to) in [
            (
                "{ top = \"fed9876\", prs = [129, 130, 131] }",
                "\"fed9876\"",
            ),
            ("top = \"fed9876\", ", ""),
            ("top = \"fed9876\"", "top = 9876"),
            (", prs = [129, 130, 131]", ""),
            (prs, "prs = 129"),
            (prs, "prs = [\"129\"]"),
            (prs, "prs = [-129]"),
            (prs, "prs = [129.5]"),
        ] {
            assert!(good.contains(from), "{from}");
            let text = good.replace(from, to);
            assert!(Record::parse(&text).is_err(), "{text}");
        }
    }

    fn spent() -> (Seconds, Downloads) {
        let seconds = Seconds {
            spent: vec![
                ("slot".to_string(), 12.3),
                ("place".to_string(), 0.0),
                ("lint".to_string(), 41.24),
            ],
            steps: vec![(1, 0.3), (5, 30.0)],
            programs: vec![
                Program {
                    package: "xtask".to_string(),
                    name: "tests/nightly.rs".to_string(),
                    seconds: 41.2,
                    tests: Some(Tests {
                        count: 3,
                        longest: Some(("a::b".to_string(), 30.1)),
                        seconds: 52.0,
                    }),
                },
                Program {
                    package: "ap".to_string(),
                    name: "doc-tests".to_string(),
                    seconds: 0.4,
                    tests: Some(Tests::default()),
                },
                Program {
                    package: "ap".to_string(),
                    name: "tests/build.rs".to_string(),
                    seconds: 0.2,
                    tests: None,
                },
            ],
        };
        (
            seconds,
            Downloads {
                layers: 1,
                files: 3,
            },
        )
    }

    #[test]
    fn where_the_time_went_round_trips_after_the_budgets() {
        let mut record = sample("");
        let (seconds, downloads) = spent();
        record.seconds = Some(seconds);
        record.downloads = Some(downloads);
        let text = record.render();
        assert!(
            text.ends_with(
                "run_ms = 930\n\n[seconds]\nslot = 12.3\nplace = 0.0\nlint = 41.2\nsteps = { 1 = 0.3, 5 = 30.0 }\nprograms = [{ package = \"xtask\", name = \"tests/nightly.rs\", seconds = 41.2, tests = 3, longest = { name = \"a::b\", seconds = 30.1 }, sum = 52.0 }, { package = \"ap\", name = \"doc-tests\", seconds = 0.4, tests = 0, sum = 0.0 }, { package = \"ap\", name = \"tests/build.rs\", seconds = 0.2 }]\n\n[downloads]\nlayers = 1\nfiles = 3\n"
            ),
            "{text}"
        );
        let read = Record::parse(&text).unwrap();
        record.seconds.as_mut().unwrap().spent[2].1 = 41.2;
        assert_eq!(read, record);
    }

    #[test]
    fn a_record_without_the_time_or_the_downloads_reads() {
        let text = sample("").render();
        assert!(!text.contains("[seconds]") && !text.contains("[downloads]"));
        let record = Record::parse(&text).unwrap();
        assert_eq!((record.seconds, record.downloads), (None, None));
    }

    /// A record says only that the tests or the journey didn't run, so every
    /// record from before reads as one where both ran.
    #[test]
    fn tests_or_a_journey_that_did_not_run_are_said_and_round_trip() {
        let ran = sample("").render();
        assert!(
            ran.contains("spec = { proven = 417, promises = 812 }\n"),
            "{ran}"
        );
        assert!(
            ran.contains("journey = { passing = 7, steps = 19 }\n"),
            "{ran}"
        );
        let carried = Record {
            tested: false,
            walked: false,
            ..sample("")
        };
        let text = carried.render();
        assert!(
            text.contains("spec = { proven = 417, promises = 812, tested = false }\n"),
            "{text}"
        );
        assert!(
            text.contains("journey = { passing = 7, steps = 19, walked = false }\n"),
            "{text}"
        );
        assert_eq!(Record::parse(&text).unwrap(), carried);
    }

    /// A record lists each test program with its digests, last, and one whose
    /// proof hashed none lists none.
    #[test]
    fn the_test_programs_and_their_digests_round_trip() {
        let binary = |package: &str, name: &str| Binary {
            package: package.to_string(),
            name: name.to_string(),
            bytes: "0123456789abcdef".to_string(),
            inputs: "fedcba9876543210".to_string(),
        };
        let record = Record {
            binaries: vec![binary("ap", "src/lib.rs"), binary("xtask", "tests/gate.rs")],
            ..sample("")
        };
        let text = record.render();
        assert!(
            text.ends_with(
                "\n[tests]\nbinaries = [{ package = \"ap\", name = \"src/lib.rs\", bytes = \"0123456789abcdef\", inputs = \"fedcba9876543210\" }, { package = \"xtask\", name = \"tests/gate.rs\", bytes = \"0123456789abcdef\", inputs = \"fedcba9876543210\" }]\n"
            ),
            "{text}"
        );
        assert_eq!(Record::parse(&text).unwrap(), record);
        let none = sample("").render();
        assert!(!none.contains("[tests]"), "{none}");
        assert_eq!(Record::parse(&none).unwrap(), sample(""));
    }

    /// A record says which packages' tests ran only when some didn't.
    #[test]
    fn the_packages_whose_tests_ran_are_said_when_some_did_not_and_round_trip() {
        let record = Record {
            ran: Some(vec!["ap".to_string(), "t1".to_string()]),
            ..sample("")
        };
        let text = record.render();
        assert!(
            text.contains("spec = { proven = 417, promises = 812, ran = [\"ap\", \"t1\"] }\n"),
            "{text}"
        );
        assert_eq!(Record::parse(&text).unwrap(), record);
        let none = Record {
            ran: Some(Vec::new()),
            ..sample("")
        };
        assert_eq!(Record::parse(&none.render()).unwrap(), none);
    }

    #[test]
    fn a_missing_or_mistyped_field_is_an_error() {
        let good = sample("").render();
        for (from, to) in [
            ("issue = 123\n", ""),
            ("date =", "base = 5\ndate ="),
            ("commit = \"abc1234\"\n", "commit = 5\n"),
            ("proven = 417", "proven = -1"),
            ("steps = 19", "steps = \"19\""),
            ("steps = 19 }", "steps = 19, walked = \"no\" }"),
            ("promises = 812 }", "promises = 812, tested = 0 }"),
            ("[budgets]\n", ""),
            ("boot_ms = 141.2\n", "boot_ms = \"fast\"\n"),
        ] {
            assert!(good.contains(from), "{from}");
            let text = good.replace(from, to);
            assert!(Record::parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_mistyped_time_or_download_is_an_error() {
        let mut record = sample("");
        let (seconds, downloads) = spent();
        record.seconds = Some(seconds);
        record.downloads = Some(downloads);
        let good = record.render();
        for (from, to) in [
            ("steps = { 1 = 0.3, 5 = 30.0 }", "steps = 1"),
            ("steps = { 1 = 0.3,", "steps = { one = 0.3,"),
            ("programs = [", "programs = 2.5\nignored = ["),
            (", seconds = 41.2, tests", ", tests"),
            ("tests = 3,", "tests = -3,"),
            ("tests = 3,", "tests = 3.5,"),
            (", longest = { name = \"a::b\", seconds = 30.1 }", ""),
            ("longest = { name = \"a::b\",", "longest = {"),
            (", seconds = 30.1 }", " }"),
            (
                "longest = { name = \"a::b\", seconds = 30.1 }",
                "longest = 30.1",
            ),
            (", sum = 52.0 }", " }"),
            ("sum = 0.0 }", "sum = \"none\" }"),
            ("lint = 41.2", "lint = \"slow\""),
            ("layers = 1", "layers = \"one\""),
            ("files = 3\n", ""),
        ] {
            assert!(good.contains(from), "{from}");
            let text = good.replace(from, to);
            assert!(Record::parse(&text).is_err(), "{text}");
        }
    }
}
