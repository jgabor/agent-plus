//! `ap lint [--strict] [dir]`, from SPEC.md's `ap lint` section. It reads
//! the agent as `ap build` does, through [`build::read`], as far as the
//! approval you gave the Agentfile reaches, and runs the rules of the `lint`
//! crate on the `SYSTEM` text and the skills it read. It prints what they
//! find, each error that stopped it from reading what a rule reads, and a
//! `not checked` warning for each thing it didn't read.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

use super::build::{self, Finding, Level, Located, Reach};
use ap::output;

/// The arguments of `ap lint`.
pub struct Args {
    strict: bool,
    /// The directory, or `None` for the current one.
    dir: Option<PathBuf>,
}

/// Reads `ap lint`'s arguments: `--strict` and a directory, each at most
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

/// Lints the agent, prints each finding on standard error, and returns the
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
            output::eprintln(ap::diagnostic_at(&shown, 1, message));
            return u8::from(args.strict);
        }
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    // What `ap fmt` can't read, it prints as `ap fmt` does.
    if let Err(errors) = agentfile::parse(&located.source) {
        for error in &errors {
            output::eprintln(ap::format_agentfile_error(&shown, error));
        }
        return 1;
    }
    let findings = match find(&located) {
        Ok(findings) => findings,
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    for finding in &findings {
        let message = match finding.level {
            Level::Error => finding.message.clone(),
            Level::Warning => format!("warning: {}", finding.message),
        };
        output::eprintln(ap::diagnostic_at(&shown, finding.line, message));
    }
    let error = findings.iter().any(|finding| finding.level == Level::Error);
    u8::from(error || (args.strict && !findings.is_empty()))
}

/// What `ap lint` finds in the agent that `located` holds, in the order it
/// prints them: by line, then by message. These are the errors that
/// stopped it from reading what a rule reads, a `not checked` warning for
/// each thing it didn't read, and each rule's warnings. It reads as `ap
/// build` does, through [`build::read`], outside the build context only
/// what your approval of the Agentfile covers, and a remote source only
/// from the download cache.
pub fn find(located: &Located) -> Result<Vec<Finding>, String> {
    let places = build::Places::read()?;
    let cache = places.cache()?;
    let approved = ::store::Approvals::new(&places.root)
        .get(located.agentfile.path())
        .map_err(|error| format!("ap: {error}"))?;
    let reach = Reach::Approved(approved.map(Box::new));
    let reading = build::read(located, &places.home, Some(cache), reach, false)?;
    let texts = reading.texts;
    let system: Vec<lint::Value> = (texts.system.iter())
        .map(|value| lint::Value {
            line: value.line,
            file: value.file.as_deref(),
            text: &value.text,
        })
        .collect();
    let values: Vec<Vec<u8>> = texts
        .system
        .iter()
        .map(|value| value.text.clone())
        .collect();
    let written = ap::adapter::system(&values);
    // Of two skills with one name, which `ap build` reports, the rules read
    // only the one on the earlier line.
    let mut skills: Vec<&build::SkillText> = texts.skills.iter().collect();
    skills.sort_by_key(|skill| skill.line);
    let mut named = HashSet::new();
    skills.retain(|skill| named.insert(skill.name.as_str()));
    let skills: Vec<lint::Skill> = (skills.into_iter())
        .map(|skill| lint::Skill {
            line: skill.line,
            name: &skill.name,
            text: &skill.text,
        })
        .collect();
    let mut findings = texts.errors;
    findings.extend(reading.unread);
    let system_read = !system.is_empty()
        && system
            .iter()
            .all(|value| value.text.len() <= lint::MAX_FILE);
    let system_limit = match texts.harness {
        Some(harness) if system_read => {
            match ap::adapter::system_limit(harness, texts.harness_version.as_deref()) {
                ap::adapter::SystemLimit::None => None,
                ap::adapter::SystemLimit::Bytes(limit) => Some(limit),
                ap::adapter::SystemLimit::NeedsVersion => {
                    if !texts.lock_unread {
                        findings.push(Finding {
                            line: texts.agent_line,
                            level: Level::Warning,
                            message: format!(
                                "not checked: neither Agentfile.lock nor AGENT gives an exact \
                                 version of {}. Run `ap build` to lock one",
                                ap::adapter::name(harness)
                            ),
                        });
                    }
                    None
                }
            }
        }
        _ => None,
    };
    let found = lint::check(&system, &written, system_limit, &skills);
    findings.extend(found.into_iter().map(|finding| Finding {
        line: finding.line,
        level: Level::Warning,
        message: finding.message,
    }));
    findings.sort_by(|a, b| (a.line, &a.message).cmp(&(b.line, &b.message)));
    Ok(findings)
}
