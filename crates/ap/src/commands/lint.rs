//! `ap lint [--strict] [--cost] [dir]`, from SPEC.md's `ap lint` section. It
//! reads the agent as `ap build` does, through [`build::read`], as far as the
//! approval you gave the Agentfile reaches, and runs the rules of the `lint`
//! crate on the `SYSTEM` text and the skills it read. It prints what they
//! find, each error that stopped it from reading what a rule reads, and a
//! `not checked` warning for each thing it didn't read. With `--cost`, it
//! prints no rule's finding, and prints a token-cost table on standard output
//! instead.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

use super::build::{self, Finding, Level, Located, PromptState, Reach};
use ap::adapter::{ContextPart, Loading};
use ap::output;

/// The arguments of `ap lint`.
pub struct Args {
    strict: bool,
    cost: bool,
    /// The directory, or `None` for the current one.
    dir: Option<PathBuf>,
}

/// Reads `ap lint`'s arguments: `--strict`, `--cost`, and a directory, each at
/// most once, in any order. `--cost` with `--strict` or any other flag is bad
/// usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut strict = false;
    let mut cost = false;
    let mut dir = None;
    for arg in args {
        if arg == "--strict" && !strict {
            strict = true;
        } else if arg == "--cost" && !cost {
            cost = true;
        } else if arg.as_encoded_bytes().starts_with(b"-") || dir.is_some() {
            return None;
        } else {
            dir = Some(PathBuf::from(arg));
        }
    }
    if strict && cost {
        return None;
    }
    Some(Args { strict, cost, dir })
}

/// Lints the agent, prints each finding on standard error (or with `--cost`,
/// the token-cost table on standard output), and returns the exit status: 1
/// for an error, or with `--strict` for any finding, and otherwise 0.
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
            if args.cost {
                let table = lint::cost::table(
                    &[lint::cost::Row::not_checked(1, &shown.to_string())],
                    None,
                );
                output::print(table);
            }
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
    if args.cost {
        let (findings, table) = match cost(&located) {
            Ok(result) => result,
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
        if let Some(table) = table {
            output::print(table);
            return 0;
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

fn cost_mode(loading: Loading) -> lint::cost::Mode {
    match loading {
        Loading::Start => lint::cost::Mode::Start,
        Loading::SummaryAtStart => lint::cost::Mode::SummaryAtStart,
        Loading::OnUse => lint::cost::Mode::OnUse,
        Loading::Runtime => lint::cost::Mode::Runtime,
    }
}

/// Computes the `ap lint --cost` table and stderr findings (errors and `not
/// checked` warnings, with no rule findings) for `located`. Returns `None` for
/// the table when an error stopped reading.
fn cost(located: &Located) -> Result<(Vec<Finding>, Option<String>), String> {
    let places = build::Places::read()?;
    let cache = places.cache()?;
    let approved = ::store::Approvals::new(&places.root)
        .get(located.agentfile.path())
        .map_err(|error| format!("ap: {error}"))?;
    let reach = Reach::Approved(approved.map(Box::new));
    let reading = build::read(located, &places.home, Some(cache), reach, false)?;
    let texts = reading.texts;
    let mut cost_data = texts.cost;
    let mut findings = texts.errors;
    for error in std::mem::take(&mut cost_data.errors) {
        if !findings.contains(&error) {
            findings.push(error);
        }
    }
    findings.extend(reading.unread);
    findings.sort_by(|a, b| (a.line, &a.message).cmp(&(b.line, &b.message)));

    let has_error = findings.iter().any(|finding| finding.level == Level::Error);
    let Some(harness) = texts.harness else {
        return Ok((findings, None));
    };
    if has_error {
        return Ok((findings, None));
    }

    let mut rows = Vec::new();

    // SYSTEM
    if ap::adapter::loading(harness, ContextPart::System).is_some()
        && let Some(line) = cost_data.system_line
    {
        if cost_data.system_not_checked {
            rows.push(lint::cost::Row::system_not_checked(line));
        } else if texts
            .system
            .iter()
            .any(|value| value.text.len() > lint::MAX_FILE)
        {
            rows.push(lint::cost::Row::system_over_limit(line));
        } else if !texts.system.is_empty() {
            let values: Vec<Vec<u8>> = texts
                .system
                .iter()
                .map(|value| value.text.clone())
                .collect();
            let written = ap::adapter::system(&values);
            rows.push(lint::cost::Row::system(line, &written));
        }
    }

    // PROMPT
    if ap::adapter::loading(harness, ContextPart::Prompt).is_some()
        && let Some(prompt) = &cost_data.prompt
    {
        match &prompt.state {
            PromptState::Read(bytes) => rows.push(lint::cost::Row::prompt(prompt.line, bytes)),
            PromptState::OverLimit => rows.push(lint::cost::Row::prompt_over_limit(prompt.line)),
            PromptState::NotChecked => rows.push(lint::cost::Row::prompt_not_checked(prompt.line)),
        }
    }

    // Skills (deduplicated by shown name, earliest line wins).
    if let Some(loading) = ap::adapter::loading(harness, ContextPart::Skill) {
        let mode = cost_mode(loading);
        let mut skills: Vec<&build::SkillText> = cost_data.skills.iter().collect();
        skills.sort_by_key(|skill| skill.line);
        let mut named = HashSet::new();
        for skill in skills {
            if !named.insert(skill.name.as_str()) {
                continue;
            }
            if skill.text.len() > lint::MAX_FILE {
                rows.push(lint::cost::Row::component_over_limit(
                    skill.line,
                    "skill",
                    &skill.name,
                ));
            } else {
                let description = extensions::skill::description(&skill.text);
                let body = extensions::skill::body(&skill.text);
                rows.push(lint::cost::Row::component(
                    skill.line,
                    "skill",
                    &skill.name,
                    description.as_deref(),
                    skill.text.len() - body,
                    mode,
                ));
            }
        }
    }

    // Commands (deduplicated by shown name, earliest line wins).
    if let Some(loading) = ap::adapter::loading(harness, ContextPart::Command) {
        let mode = cost_mode(loading);
        let mut commands: Vec<&build::CostComponent> = cost_data.commands.iter().collect();
        commands.sort_by_key(|command| command.line);
        let mut named = HashSet::new();
        for command in commands {
            if !named.insert(command.name.as_str()) {
                continue;
            }
            match command.body_bytes {
                Some(body_bytes) => rows.push(lint::cost::Row::component(
                    command.line,
                    "command",
                    &command.name,
                    command.description.as_deref(),
                    body_bytes,
                    mode,
                )),
                None => rows.push(lint::cost::Row::component_over_limit(
                    command.line,
                    "command",
                    &command.name,
                )),
            }
        }
    }

    // Subagents (deduplicated by shown name, earliest line wins).
    if let Some(loading) = ap::adapter::loading(harness, ContextPart::Subagent) {
        let mode = cost_mode(loading);
        let mut subagents: Vec<&build::CostComponent> = cost_data.subagents.iter().collect();
        subagents.sort_by_key(|agent| agent.line);
        let mut named = HashSet::new();
        for agent in subagents {
            if !named.insert(agent.name.as_str()) {
                continue;
            }
            match agent.body_bytes {
                Some(body_bytes) => rows.push(lint::cost::Row::component(
                    agent.line,
                    "subagent",
                    &agent.name,
                    agent.description.as_deref(),
                    body_bytes,
                    mode,
                )),
                None => rows.push(lint::cost::Row::component_over_limit(
                    agent.line,
                    "subagent",
                    &agent.name,
                )),
            }
        }
    }

    // MCP servers (deduplicated by shown name, earliest line wins).
    if let Some(loading) = ap::adapter::loading(harness, ContextPart::McpServer) {
        let mode = cost_mode(loading);
        let mut servers: Vec<&build::CostServer> = cost_data.mcp_servers.iter().collect();
        servers.sort_by_key(|server| server.line);
        let mut named = HashSet::new();
        for server in servers {
            if !named.insert(server.name.as_str()) {
                continue;
            }
            rows.push(lint::cost::Row::component(
                server.line,
                "MCP",
                &server.name,
                None,
                0,
                mode,
            ));
        }
    }

    // Unchecked `SKILL`, `MCP`, and `PLUGIN` sources.
    for unread in &cost_data.not_checked {
        rows.push(lint::cost::Row::not_checked_source(
            unread.line,
            unread.kind,
            &unread.source,
        ));
    }

    // `ap`'s own MCP server tools (single source of truth from `crates/mcp`).
    let offered = mcp::Offered {
        computer: cost_data.os == agentfile::Os::Desktop,
        agents: cost_data.calls,
    };
    let ap_tools = offered.any().then(|| offered.tools_json());
    let table = lint::cost::table(&rows, ap_tools.as_deref().map(str::as_bytes));
    Ok((findings, Some(table)))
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
