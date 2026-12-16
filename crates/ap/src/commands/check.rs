//! `ap check [--strict] [dir]`, from SPEC.md's `ap check` section. It runs
//! `ap fmt` in check mode, `ap lint`, and `ap build`'s reading without
//! building, in one pass, and prints each finding once in that order, by
//! line then message within each part.

use std::ffi::OsString;
use std::fmt::Display;
use std::path::PathBuf;

use super::build::{self, Finding, Level, Located, Reach};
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
    let mut strict = false;
    let mut dir = None;
    for arg in args {
        if arg == "--strict" && !strict {
            strict = true;
        } else if arg.as_encoded_bytes().starts_with(b"-") || dir.is_some() {
            return None;
        } else {
            dir = Some(PathBuf::from(arg));
        }
    }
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
    let located = match build::locate_limited(args.dir.as_deref(), lint::MAX_FILE) {
        Ok(Some(located)) => located,
        Ok(None) => {
            let message = format!(
                "warning: not checked: {}",
                ap::add::over_limit(&shown.to_string(), lint::MAX_FILE)
            );
            let message = agentfile::printable(&message);
            output::eprintln(format_args!("{shown}:1: {message}"));
            return u8::from(args.strict);
        }
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    let formatted = match agentfile::format(&located.source) {
        Ok(formatted) => formatted,
        Err(errors) => {
            for error in errors {
                output::eprintln(format_args!("{shown}:{}: {}", error.line, error.message));
            }
            return 1;
        }
    };
    let unformatted = (formatted != located.source).then(|| format!("ap: {shown} isn't formatted"));
    if let Some(message) = &unformatted {
        output::eprintln(message);
    }
    let lint = match super::lint::find(&located) {
        Ok(findings) => findings,
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    print(&shown, &lint);
    let mut contract = match contract(&located) {
        Ok(findings) => findings,
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    contract.retain(|finding| !lint.contains(finding));
    print(&shown, &contract);
    let error = unformatted.is_some()
        || lint.iter().any(|finding| finding.level == Level::Error)
        || contract.iter().any(|finding| finding.level == Level::Error);
    let any = !lint.is_empty() || !contract.is_empty();
    u8::from(error || (args.strict && any))
}

/// What `ap build` finds in the agent that `located` holds before it asks
/// for approval, fetches, or writes, as far as your approval of the
/// Agentfile reaches, in the order `ap check` prints it: by line, then by
/// message.
fn contract(located: &Located) -> Result<Vec<Finding>, String> {
    let places = build::Places::read()?;
    let cache = places.cache()?;
    let approved = ::store::Approvals::new(&places.root)
        .get(located.agentfile.path())
        .map_err(|error| format!("ap: {error}"))?;
    let reach = Reach::Approved(approved.map(Box::new));
    let mut findings = build::read(located, &places.home, Some(cache), reach, false)?.findings;
    findings.sort_by(|a, b| {
        (a.line, &a.message, a.level == Level::Warning).cmp(&(
            b.line,
            &b.message,
            b.level == Level::Warning,
        ))
    });
    findings.dedup();
    Ok(findings)
}

fn print(shown: &impl Display, findings: &[Finding]) {
    for finding in findings {
        let message = match finding.level {
            Level::Error => finding.message.clone(),
            Level::Warning => format!("warning: {}", finding.message),
        };
        let message = agentfile::printable(&message);
        output::eprintln(format_args!("{shown}:{}: {message}", finding.line));
    }
}
