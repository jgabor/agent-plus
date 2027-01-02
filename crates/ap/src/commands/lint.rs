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
use std::path::{Path, PathBuf};

use super::build::{self, ComponentBody, Finding, Level, Located, PromptState, Reach};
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
    let ([strict, cost], dir) = flags_and_dir(args, ["--strict", "--cost"])?;
    if strict && cost {
        return None;
    }
    Some(Args { strict, cost, dir })
}

/// Reads which of `flags` are in `args`, and a directory, each at most once,
/// in any order. Any other flag is bad usage.
pub fn flags_and_dir<const N: usize>(
    args: &[OsString],
    flags: [&str; N],
) -> Option<([bool; N], Option<PathBuf>)> {
    let mut given = [false; N];
    let mut dir = None;
    for arg in args {
        if let Some(flag) = flags.iter().position(|flag| arg == flag)
            && !given[flag]
        {
            given[flag] = true;
        } else if arg.as_encoded_bytes().starts_with(b"-") || dir.is_some() {
            return None;
        } else {
            dir = Some(PathBuf::from(arg));
        }
    }
    Some((given, dir))
}

/// The agent in `dir`, or in the current directory. An Agentfile past
/// [`lint::MAX_FILE`] gives `None`, once it printed that it isn't checked.
pub fn locate(dir: Option<&Path>, shown: &str) -> Result<Option<Located>, String> {
    let located = build::locate_limited(dir, lint::MAX_FILE)?;
    if located.is_none() {
        let message = format!(
            "warning: not checked: {}",
            ap::add::over_limit(shown, lint::MAX_FILE)
        );
        output::eprintln(ap::diagnostic_at(shown, 1, message));
    }
    Ok(located)
}

/// Prints each of `findings` on standard error, as one line.
pub fn print_findings(shown: &str, findings: &[Finding]) {
    for finding in findings {
        let message = match finding.level {
            Level::Error => finding.message.clone(),
            Level::Warning => format!("warning: {}", finding.message),
        };
        output::eprintln(ap::diagnostic_at(shown, finding.line, message));
    }
}

/// Reads `located` as `ap lint` and `ap check` read it: as `ap build` does,
/// through [`build::read`], outside the build context only what your approval
/// of the Agentfile covers, and a remote source only from the download cache.
pub fn read_agent(located: &Located) -> Result<build::Reading, String> {
    let places = build::Places::read()?;
    let cache = places.cache()?;
    let approved = ::store::Approvals::new(&places.root)
        .get(located.agentfile.path())
        .map_err(|error| format!("ap: {}", output::chosen(error)))?;
    let reach = Reach::Approved(approved.map(Box::new));
    build::read(located, &places.home, Some(cache), reach, false)
}

/// Lints the agent, prints each finding on standard error (or with `--cost`,
/// the token-cost table on standard output), and returns the exit status: 1
/// for an error, or with `--strict` for any finding, and otherwise 0.
pub fn run(args: &Args) -> u8 {
    // Findings show the Agentfile by the path `ap fmt` shows, and not the
    // path of the file that a linked Agentfile leads to.
    let shown = super::fmt::shown(args.dir.as_deref());
    let located = match locate(args.dir.as_deref(), &shown) {
        Ok(Some(located)) => located,
        Ok(None) => {
            if args.cost {
                let row = lint::cost::Row::not_checked(1, &shown);
                return print_table(&lint::cost::table(&[row], None));
            }
            return u8::from(args.strict);
        }
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    // What `ap fmt` can't read, it prints as `ap fmt` does.
    if let Err(message) = super::fmt::formatted(&located.source, &located.context, &shown) {
        output::eprintln(message);
        return 1;
    }
    let reading = match read_agent(&located) {
        Ok(reading) => reading,
        Err(message) => {
            output::eprintln(message);
            return 1;
        }
    };
    if args.cost {
        let (findings, table) = cost(reading);
        print_findings(&shown, &findings);
        return table.map_or(1, |table| print_table(&table));
    }
    let findings = find(reading);
    print_findings(&shown, &findings);
    let error = findings.iter().any(|finding| finding.level == Level::Error);
    u8::from(error || (args.strict && !findings.is_empty()))
}

/// Prints the token-cost table, and returns the exit status: 1 if it can't
/// write the table, and otherwise 0.
fn print_table(table: &str) -> u8 {
    match output::write(table) {
        Ok(()) => 0,
        Err(error) => {
            output::eprintln(format_args!("ap: {error}"));
            1
        }
    }
}

fn cost_mode(loading: Loading) -> lint::cost::Mode {
    match loading {
        Loading::Start => lint::cost::Mode::Start,
        Loading::SummaryAtStart => lint::cost::Mode::SummaryAtStart,
        Loading::OnUse => lint::cost::Mode::OnUse,
        Loading::Runtime => lint::cost::Mode::Runtime,
    }
}

fn push_component_rows(
    rows: &mut Vec<lint::cost::Row>,
    kind: &str,
    loading: Option<Loading>,
    items: &[build::CostComponent],
) {
    let Some(loading) = loading else {
        return;
    };
    let mode = cost_mode(loading);
    let mut sorted: Vec<&build::CostComponent> = items.iter().collect();
    sorted.sort_by_key(|item| item.line);
    let mut named = HashSet::new();
    for item in sorted {
        // As in `distinct_skills`, one past the size takes no name.
        if !matches!(item.body, ComponentBody::OverLimit) && !named.insert(item.name.as_str()) {
            continue;
        }
        match item.body {
            ComponentBody::Bytes(body_bytes) => rows.push(lint::cost::Row::component(
                item.line,
                kind,
                &item.name,
                item.description.as_deref(),
                body_bytes,
                mode,
            )),
            ComponentBody::OverLimit => {
                rows.push(lint::cost::Row::component_over_limit(
                    item.line, kind, &item.name,
                ));
            }
            ComponentBody::Unreadable => {
                rows.push(lint::cost::Row::not_checked_source(
                    item.line, kind, &item.name,
                ));
            }
        }
    }
}

/// `skills` by line, without each one whose shown name an earlier one has,
/// which `ap build` reports. One past the size that a rule reads is kept, and
/// takes no name from another.
fn distinct_skills(skills: &[build::SkillText]) -> Vec<&build::SkillText> {
    let mut skills: Vec<&build::SkillText> = skills.iter().collect();
    skills.sort_by_key(|skill| skill.line);
    let mut named = HashSet::new();
    skills.retain(|skill| skill.text.len() > lint::MAX_FILE || named.insert(&skill.name));
    skills
}

/// Computes the `ap lint --cost` table and stderr findings (errors and `not
/// checked` warnings, with no rule findings) for `reading`. Returns `None` for
/// the table when an error stopped reading.
fn cost(reading: build::Reading) -> (Vec<Finding>, Option<String>) {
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
        return (findings, None);
    };
    if has_error {
        return (findings, None);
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

    // Skills
    if let Some(loading) = ap::adapter::loading(harness, ContextPart::Skill) {
        let mode = cost_mode(loading);
        for skill in distinct_skills(&texts.skills) {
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

    // Commands and subagents (deduplicated by shown name, earliest line wins).
    push_component_rows(
        &mut rows,
        "command",
        ap::adapter::loading(harness, ContextPart::Command),
        &cost_data.commands,
    );
    push_component_rows(
        &mut rows,
        "subagent",
        ap::adapter::loading(harness, ContextPart::Subagent),
        &cost_data.subagents,
    );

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
    let ap_tools = offered
        .any()
        .then(|| ap::adapter::offered_tools_json(offered));
    let table = lint::cost::table(&rows, ap_tools.as_deref().map(str::as_bytes));
    (findings, Some(table))
}

/// What `ap lint` finds in `reading`, which [`read_agent`] gave, in the order
/// it prints them: by line, then by message. These are the errors that
/// stopped it from reading what a rule reads, a `not checked` warning for
/// each thing it didn't read, and each rule's warnings.
pub fn find(reading: build::Reading) -> Vec<Finding> {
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
    let skills: Vec<lint::Skill> = (distinct_skills(&texts.skills).into_iter())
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
    let cost = &texts.cost;
    for (kind, parts) in [("command", &cost.commands), ("subagent", &cost.subagents)] {
        let past = (parts.iter()).filter(|part| matches!(part.body, ComponentBody::OverLimit));
        findings.extend(past.map(|part| Finding {
            line: part.line,
            level: Level::Warning,
            message: lint::past_skill_size(kind, &part.name),
        }));
    }
    let found = lint::check(&system, &written, system_limit, &skills);
    findings.extend(found.into_iter().map(|finding| Finding {
        line: finding.line,
        level: Level::Warning,
        message: finding.message,
    }));
    findings.sort_by(|a, b| (a.line, &a.message).cmp(&(b.line, &b.message)));
    findings
}
