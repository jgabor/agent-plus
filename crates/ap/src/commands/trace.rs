//! `ap trace [--json] <run>`, from SPEC.md's `ap trace` section. It reads the
//! run's stored ACP transcript from the store and either prints the stored
//! JSON-RPC lines (`--json`) or renders each turn with the shared turn
//! renderer in [`ap::session::Transcript`], followed by each turn's tokens and
//! model, and the run's totals and cost.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};

use acp::{Cost, Id, Message, Notification, Request, SessionUpdate, TurnUsage};
use ap::output;
use ap::session::Transcript;

/// The arguments of `ap trace`.
pub struct Args {
    name: String,
    json: bool,
}

/// Reads `ap trace`'s arguments: one run's name, and `--json` at most once,
/// before or after it. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut name = None;
    let mut json = false;
    for arg in args {
        if arg == "--json" && !json {
            json = true;
        } else if arg.as_encoded_bytes().starts_with(b"-") || name.is_some() {
            return None;
        } else {
            name = Some(arg.to_str()?.to_owned());
        }
    }
    Some(Args { name: name?, json })
}

/// Prints the run's transcript, and returns the exit status.
pub fn run(args: &Args) -> u8 {
    match print(args) {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(format_args!("ap: {message}"));
            1
        }
    }
}

fn print(args: &Args) -> Result<(), String> {
    let runs = super::logs::open_run(&args.name)?;
    let transcript = runs
        .transcript(&args.name)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the transcript of run {} was deleted", args.name))?;
    let limited = runs
        .transcript_limited(&args.name)
        .map_err(|error| error.to_string())?;
    // An active run's transcript ends where it was when it was opened.
    let length = transcript
        .metadata()
        .map_err(|error| error.to_string())?
        .len();
    let reader = BufReader::new(transcript.take(length));
    let unreadable =
        |error: io::Error| format!("can't read the transcript of run {}: {error}", args.name);
    let mut stdout = output::stdout().lock();
    let mut stderr = output::stderr().lock();
    if args.json {
        show_json(reader, &mut stdout).map_err(unreadable)?;
    } else {
        show(reader, &mut stdout, &mut stderr).map_err(unreadable)?;
    }
    if limited {
        let _ = writeln!(
            stderr,
            "ap: transcript of run {} reached the 256 MiB limit and stops here",
            args.name
        );
    }
    Ok(())
}

/// Reads the next line up to `acp::MAX_MESSAGE` bytes. Returns `Ok(None)` at
/// EOF, or `Ok(Some((line, terminated)))` where `terminated` says whether the
/// line ended with `\n` (a false value on the final chunk may be an active
/// run mid-write). Lines past `acp::MAX_MESSAGE` are skipped.
fn read_line_bounded(reader: &mut impl BufRead) -> io::Result<Option<(Vec<u8>, bool)>> {
    loop {
        let mut line = Vec::new();
        let mut too_long = false;
        let terminated = loop {
            let buffer = match reader.fill_buf() {
                Ok(buffer) => buffer,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if buffer.is_empty() {
                break false;
            }
            let end = buffer.iter().position(|byte| *byte == b'\n');
            let part = &buffer[..end.unwrap_or(buffer.len())];
            too_long |= line.len() + part.len() > acp::MAX_MESSAGE;
            if too_long {
                line.clear();
            } else {
                line.extend_from_slice(part);
            }
            let taken = end.map_or(buffer.len(), |at| at + 1);
            reader.consume(taken);
            if end.is_some() {
                break true;
            }
        };
        if !terminated && line.is_empty() && !too_long {
            return Ok(None);
        }
        if too_long {
            continue;
        }
        return Ok(Some((line, terminated)));
    }
}

/// Prints the stored JSON-RPC lines as kept, stopping cleanly if a reader
/// closes stdout or if an active run left a partial trailing line.
fn show_json(mut reader: impl BufRead, stdout: &mut impl Write) -> io::Result<()> {
    while let Some((line, terminated)) = read_line_bounded(&mut reader)? {
        if line.is_empty() {
            continue;
        }
        if !terminated && acp::read_with_meta(&line).is_err() {
            break;
        }
        if stdout.write_all(&line).is_err() || stdout.write_all(b"\n").is_err() {
            return Ok(());
        }
    }
    let _ = stdout.flush();
    Ok(())
}

enum Item {
    Turn(Turn),
    Loose(SessionUpdate),
}

struct Turn {
    id: Id,
    prompt: Vec<acp::Content>,
    updates: Vec<SessionUpdate>,
    answer: Option<TurnAnswer>,
}

struct TurnAnswer {
    usage: Option<TurnUsage>,
    model: Option<String>,
}

/// Renders the transcript in `reader` to `stdout`, using the shared turn
/// renderer in [`Transcript`], and writes any omitted-turns notice to `stderr`.
/// Completed turns and out-of-turn updates stream out as soon as no earlier
/// turn is still open, and ignored fields (reasoning, plans, tool I/O) are
/// discarded immediately so memory stays bounded on large transcripts.
fn show(
    mut reader: impl BufRead,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<()> {
    let mut items: VecDeque<Item> = VecDeque::new();
    let mut open_turns: VecDeque<usize> = VecDeque::new();
    let mut base_index: usize = 0;
    let mut last_cost: Option<Cost> = None;
    let mut renderer = Transcript::default();
    let mut totals = Totals::default();

    while let Some((line, terminated)) = read_line_bounded(&mut reader)? {
        if line.is_empty() {
            continue;
        }
        let Ok((message, meta)) = acp::read_with_meta(&line) else {
            if !terminated {
                break;
            }
            continue;
        };
        match message {
            Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            } => {
                let index = base_index + items.len();
                items.push_back(Item::Turn(Turn {
                    id,
                    prompt,
                    updates: Vec::new(),
                    answer: None,
                }));
                open_turns.push_back(index);
            }
            Message::Notification(Notification::Update { update, .. }) => {
                if let SessionUpdate::UsageUpdate(ref usage) = update {
                    if let Some(cost) = &usage.cost {
                        last_cost = Some(cost.clone());
                    }
                    continue;
                }
                let Some(slim) = strip_ignored_update(update) else {
                    continue;
                };
                if let Some(&index) = open_turns.front() {
                    if let Item::Turn(turn) = &mut items[index - base_index] {
                        turn.updates.push(slim);
                    }
                } else if items.is_empty() {
                    if write_bytes(stdout, &renderer.push_update(&slim)).is_err() {
                        return Ok(());
                    }
                } else {
                    items.push_back(Item::Loose(slim));
                }
            }
            Message::Response { id, .. } => {
                let found = open_turns.iter().position(|&index| {
                    matches!(&items[index - base_index], Item::Turn(turn) if turn.id == id)
                });
                if let Some(pos) = found {
                    let index = open_turns.remove(pos).expect("index came from position");
                    if let Item::Turn(turn) = &mut items[index - base_index] {
                        turn.answer = Some(TurnAnswer {
                            usage: meta.usage,
                            model: meta.model,
                        });
                    }
                }
            }
            _ => {}
        }

        // Flush any front items that are complete (preceding the earliest
        // still-open turn, or all items when no turn is open).
        let stop_at = open_turns
            .front()
            .copied()
            .unwrap_or(base_index + items.len());
        while base_index < stop_at {
            let item = items.pop_front().expect("base_index < stop_at");
            base_index += 1;
            if emit_item(item, &mut renderer, &mut totals, stdout).is_err() {
                return Ok(());
            }
        }
    }

    while let Some(item) = items.pop_front() {
        if emit_item(item, &mut renderer, &mut totals, stdout).is_err() {
            return Ok(());
        }
    }

    if write_bytes(stdout, &renderer.end()).is_err()
        || write_bytes(stdout, &renderer.line_start()).is_err()
    {
        return Ok(());
    }
    let cost = match &last_cost {
        Some(cost) => {
            let amount = if cost.amount == 0.0 { 0.0 } else { cost.amount };
            format!("{amount} {}", agentfile::printable(&cost.currency))
        }
        None => "-".to_owned(),
    };
    let run_line = format!(
        "run: {} in, {} out, {} total, cost {cost}\n",
        fmt_count(totals.input),
        fmt_count(totals.output),
        fmt_count(totals.total),
    );
    if write_bytes(stdout, run_line.as_bytes()).is_err() || stdout.flush().is_err() {
        return Ok(());
    }

    let omitted = totals
        .answered_usages
        .iter()
        .filter(|usage| {
            (totals.input.is_some() && usage.and_then(|u| u.input_tokens).is_none())
                || (totals.output.is_some() && usage.and_then(|u| u.output_tokens).is_none())
                || (totals.total.is_some() && usage.and_then(|u| u.total_tokens()).is_none())
        })
        .count();
    if omitted > 0 {
        let word = if omitted == 1 { "turn" } else { "turns" };
        let _ = writeln!(
            stderr,
            "ap: run totals leave out {omitted} {word} with missing counts"
        );
    }
    Ok(())
}

#[derive(Default)]
struct Totals {
    input: Option<u128>,
    output: Option<u128>,
    total: Option<u128>,
    answered_usages: Vec<Option<TurnUsage>>,
}

/// Drops update kinds and tool payload fields that `ap trace` leaves out, so
/// buffered open turns don't retain reasoning, plans, or large tool I/O.
fn strip_ignored_update(update: SessionUpdate) -> Option<SessionUpdate> {
    match update {
        SessionUpdate::AgentMessage(content @ acp::Content::Text(_)) => {
            Some(SessionUpdate::AgentMessage(content))
        }
        SessionUpdate::ToolCall(mut call) => {
            call.content.clear();
            call.locations.clear();
            call.raw_input = None;
            call.raw_output = None;
            Some(SessionUpdate::ToolCall(call))
        }
        SessionUpdate::ToolCallUpdate(mut call) => {
            call.content = None;
            call.locations = None;
            call.raw_input = None;
            call.raw_output = None;
            Some(SessionUpdate::ToolCallUpdate(call))
        }
        _ => None,
    }
}

fn emit_item(
    item: Item,
    renderer: &mut Transcript,
    totals: &mut Totals,
    stdout: &mut impl Write,
) -> io::Result<()> {
    match item {
        Item::Loose(update) => write_bytes(stdout, &renderer.push_update(&update)),
        Item::Turn(turn) => {
            write_bytes(stdout, &renderer.end())?;
            write_bytes(stdout, &renderer.push_prompt(&turn.prompt))?;
            for update in &turn.updates {
                write_bytes(stdout, &renderer.push_update(update))?;
            }
            write_bytes(stdout, &renderer.end())?;
            if let Some(answer) = turn.answer {
                write_bytes(stdout, &renderer.line_start())?;
                let input = answer.usage.and_then(|u| u.input_tokens);
                let output = answer.usage.and_then(|u| u.output_tokens);
                let total = answer.usage.and_then(|u| u.total_tokens());
                let model = answer
                    .model
                    .as_deref()
                    .map(agentfile::printable)
                    .unwrap_or_else(|| "-".to_owned());
                let line = format!(
                    "turn: {} in, {} out, {} total, model {model}\n",
                    fmt_count(input),
                    fmt_count(output),
                    fmt_count(total),
                );
                write_bytes(stdout, line.as_bytes())?;
                add_opt(&mut totals.input, input);
                add_opt(&mut totals.output, output);
                add_opt(&mut totals.total, total);
                totals.answered_usages.push(answer.usage);
            }
            Ok(())
        }
    }
}

fn write_bytes(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    out.write_all(bytes)
}

fn add_opt(acc: &mut Option<u128>, value: Option<u64>) {
    if let Some(value) = value {
        *acc = Some(acc.unwrap_or(0) + u128::from(value));
    }
}

fn fmt_count(value: Option<impl std::fmt::Display>) -> String {
    value.map_or_else(|| "-".to_owned(), |n| n.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_run_and_optional_json_flag() {
        let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        let parsed = parse(&os(&["k3x9q2mf"])).unwrap();
        assert_eq!(parsed.name, "k3x9q2mf");
        assert!(!parsed.json);

        let parsed = parse(&os(&["--json", "k3x9q2mf"])).unwrap();
        assert_eq!(parsed.name, "k3x9q2mf");
        assert!(parsed.json);

        let parsed = parse(&os(&["k3x9q2mf", "--json"])).unwrap();
        assert_eq!(parsed.name, "k3x9q2mf");
        assert!(parsed.json);

        for bad in [
            &[][..],
            &["--json"],
            &["--json", "--json", "k3x9q2mf"],
            &["--other", "k3x9q2mf"],
            &["a", "b"],
            &["-x"],
        ] {
            assert!(parse(&os(bad)).is_none(), "{bad:?}");
        }
    }
}
