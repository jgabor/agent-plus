//! The record of a Mac's run: what its tests, its journey, and its bench gave
//! for one commit of `main`. HARNESS.md says where a record is.

use crate::forge::{Forge, Gh};
use crate::nightly::{FAIL, PASS, SKIP};
use crate::toml::{self, Value};
use crate::{Problem, ledger};
use std::collections::BTreeMap;
use std::path::Path;

/// The status that says a commit has a record, and links to it.
const STATUS: &str = "xtask/mac";
/// How many pages of 100 commits to look through, which is about a week.
const PAGES: usize = 5;

#[derive(Debug, PartialEq)]
pub struct Record {
    /// The commit that the Mac tested.
    pub commit: String,
    /// When the run ended, in seconds since 1970.
    pub ended: i64,
    /// Whether the Mac's tests passed.
    pub tested: bool,
    /// Each journey step's state, by its id.
    pub steps: BTreeMap<i64, &'static str>,
    pub budgets: BTreeMap<String, f64>,
}

impl Record {
    pub fn render(&self) -> String {
        let mut text = format!(
            "commit = {}\nended = {}\ntests = {}\n\n[steps]\n",
            toml::quoted(&self.commit),
            self.ended,
            toml::quoted(if self.tested { PASS } else { FAIL }),
        );
        for (step, state) in &self.steps {
            text.push_str(&format!("{step} = {}\n", toml::quoted(state)));
        }
        text.push_str("\n[budgets]\n");
        ledger::push_budgets(&mut text, &self.budgets);
        text
    }

    fn parse(text: &str) -> Result<Record, String> {
        let table = toml::document(text)?;
        let steps = table.table("steps").ok_or("it has no `[steps]`")?;
        Ok(Record {
            commit: table.str("commit").ok_or("it has no `commit`")?.to_string(),
            ended: table.int("ended").ok_or("it has no integer `ended`")?,
            tested: state("tests", table.get("tests"), &[PASS, FAIL])? == PASS,
            steps: steps
                .entries()
                .map(|(step, value)| {
                    let id = step
                        .parse()
                        .map_err(|_| format!("`{step}` isn't a step's id"))?;
                    Ok((id, state(step, Some(value), &[PASS, FAIL, SKIP])?))
                })
                .collect::<Result<_, String>>()?,
            budgets: ledger::read_values(&table, "budgets")?,
        })
    }
}

/// The one of `states` that `value` names, which `key` has.
fn state(
    key: &str,
    value: Option<&Value>,
    states: &[&'static str],
) -> Result<&'static str, String> {
    states
        .iter()
        .find(|state| matches!(value, Some(Value::Str(text)) if text == *state))
        .copied()
        .ok_or_else(|| format!("`{key}` isn't one of {}", states.join(", ")))
}

/// The record on the newest commit that has one, from `head` back, or `None`
/// if there is none. A record counts only when the repository's owner posted
/// both its status and the comment that the status links to.
pub fn newest(root: &Path, head: &str) -> Result<Option<Record>, Problem> {
    let gh = Gh::new(root);
    let owner = gh.owner()?;
    let mut after = None;
    for _ in 0..PAGES {
        let (statuses, next) = gh.statuses_before(head, STATUS, after.as_deref())?;
        for status in statuses {
            if status.author != owner {
                continue;
            }
            let id =
                (status.link.split_once("#commitcomment-")).and_then(|(_, id)| id.parse().ok());
            let Some(id) = id else {
                continue;
            };
            let Some(body) = gh.commit_comment(id, &owner)? else {
                continue;
            };
            let bad = |what: String| Problem(format!("the record on {}: {what}", status.commit));
            let record = Record::parse(&body).map_err(bad)?;
            if record.commit != status.commit {
                return Err(bad(format!("it is of {}", record.commit)));
            }
            return Ok(Some(record));
        }
        after = next;
        if after.is_none() {
            break;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::Record;
    use std::collections::BTreeMap;

    #[test]
    fn a_record_reads_back_as_it_was_written() {
        for tested in [true, false] {
            let record = Record {
                commit: "984b8834a4930ca75ecdbe29b2b9b1ac14d8872c".to_string(),
                ended: 1_798_800_000,
                tested,
                steps: BTreeMap::from([(1, "pass"), (2, "fail"), (12, "skip")]),
                budgets: BTreeMap::from([
                    ("boot_ms".to_string(), 141.25),
                    ("binary_bytes".to_string(), 9_000_000.0),
                ]),
            };
            assert_eq!(Record::parse(&record.render()), Ok(record));
        }
    }

    #[test]
    fn a_record_with_a_part_missing_or_mistyped_is_refused() {
        let good = "commit = \"c\"\nended = 5\ntests = \"pass\"\n\n[steps]\n1 = \"pass\"\n\n[budgets]\nboot_ms = 1.5\n";
        assert!(Record::parse(good).is_ok());
        for (part, instead) in [
            ("commit = \"c\"\n", ""),
            ("ended = 5", "ended = \"5\""),
            ("tests = \"pass\"", "tests = \"skip\""),
            ("[steps]\n1 = \"pass\"\n", ""),
            ("1 = \"pass\"", "one = \"pass\""),
            ("1 = \"pass\"", "1 = true"),
            ("[budgets]\nboot_ms = 1.5\n", ""),
            ("1.5", "\"fast\""),
        ] {
            let bad = good.replace(part, instead);
            assert_ne!(bad, good);
            assert!(Record::parse(&bad).is_err(), "{bad}");
        }
    }
}
