//! `ap check [--strict] [dir]`, from SPEC.md's `ap check` section. It runs
//! `ap fmt` in check mode, `ap lint`, and `ap build`'s reading without
//! building, in one pass, and prints each finding once in that order, by
//! line then message within each part.

use std::ffi::OsString;
use std::path::PathBuf;

use super::build::Level;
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
    let formatted = match agentfile::format(&located.source, ap::adapter::reserved) {
        Ok(formatted) => formatted,
        Err(errors) => {
            for error in &errors {
                output::eprintln(ap::format_agentfile_error(&shown, error));
            }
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
    contract.retain(|finding| !lint.contains(finding));
    contract.sort_by(|a, b| {
        (a.line, &a.message, a.level == Level::Warning).cmp(&(
            b.line,
            &b.message,
            b.level == Level::Warning,
        ))
    });
    contract.dedup();
    print_findings(&shown, &contract);
    let error = unformatted.is_some()
        || lint.iter().any(|finding| finding.level == Level::Error)
        || contract.iter().any(|finding| finding.level == Level::Error);
    let any = !lint.is_empty() || !contract.is_empty();
    u8::from(error || (args.strict && any))
}
