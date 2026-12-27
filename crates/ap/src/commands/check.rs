//! `ap check [--strict] [dir]`, from SPEC.md's `ap check` section. It runs
//! `ap fmt` in check mode, `ap lint`, and `ap build`'s reading without
//! building, in one pass, and prints each finding once in that order, by
//! line then message within each part.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

use super::build::{Finding, Level};
use super::lint::{find, flags_and_dir, locate, print_findings, read_agent};
use ap::output;

/// The arguments of `ap check`.
pub struct Args {
    strict: bool,
    /// The directory, or `None` for the current one.
    dir: Option<PathBuf>,
}

/// Reads `ap check`'s arguments: `--strict` and a directory, each at most
/// once, in any order. Any other flag is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let ([strict], dir) = flags_and_dir(args, ["--strict"])?;
    Some(Args { strict, dir })
}

/// Checks the agent, prints each finding on standard error, and returns the
/// exit status: 1 for an error, or with `--strict` for any finding, and
/// otherwise 0.
pub fn run(args: &Args) -> u8 {
    // Findings show the Agentfile by the path `ap fmt` shows, and not the
    // path of the file that a linked Agentfile leads to.
    let path = super::fmt::shown(args.dir.as_deref());
    let shown = path.display();
    let located = match locate(args.dir.as_deref(), &shown) {
        Ok(Some(located)) => located,
        Ok(None) => return u8::from(args.strict),
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    let formatted = match super::fmt::formatted(&located.source, &located.context, &shown) {
        Ok(formatted) => formatted,
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    let unformatted = (formatted != located.source).then(|| format!("ap: {shown} isn't formatted"));
    if let Some(message) = &unformatted {
        output::eprintln(message);
    }
    // Both parts use one reading, so they agree on each file and approval.
    let mut reading = match read_agent(&located) {
        Ok(reading) => reading,
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    let mut contract = std::mem::take(&mut reading.findings);
    let lint = find(reading);
    print_findings(&shown, &lint);
    // A plugin decides how many findings each part has, so one part is never
    // searched for each finding of the other.
    let linted: HashSet<_> = lint.iter().map(order).collect();
    contract.retain(|finding| !linted.contains(&order(finding)));
    contract.sort_by(|a, b| order(a).cmp(&order(b)));
    contract.dedup();
    print_findings(&shown, &contract);
    let error = unformatted.is_some()
        || lint.iter().any(|finding| finding.level == Level::Error)
        || contract.iter().any(|finding| finding.level == Level::Error);
    let any = !lint.is_empty() || !contract.is_empty();
    u8::from(error || (args.strict && any))
}

/// All of `finding`, in the order that the contract part prints by: its line,
/// its message, and then an error before a warning.
fn order(finding: &Finding) -> (usize, &str, bool) {
    let Finding {
        line,
        level,
        message,
    } = finding;
    (*line, message, *level == Level::Warning)
}
