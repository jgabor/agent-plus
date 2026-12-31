//! `ap trace [--json] <run>`, from SPEC.md's `ap trace` section. It reads the
//! run's stored ACP transcript from the store and either prints the stored
//! JSON-RPC lines (`--json`) or renders each turn with the shared turn
//! renderer in [`ap::session::Transcript`], followed by each turn's tokens and
//! model, and the run's totals and cost.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};

use acp::{
    Cost, Id, Message, Notification, Refusal, Request, SessionUpdate, TranscriptMeta, TurnUsage,
};
use ap::output;
use ap::session::Transcript;
use store::TranscriptMark;

use super::logs::Failed;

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
    let has = |mark| {
        (runs.transcript_has(&args.name, mark)).map_err(|error: io::Error| error.to_string())
    };
    let limited = has(TranscriptMark::Limited)?;
    let left_out = has(TranscriptMark::LeftOut)?;
    // Read before the length, or a run that ends in between could seem to have
    // cut its last message short.
    let active = runs.active(&args.name).map_err(|error| error.to_string())?
        || unfinished(&transcript).map_err(|error| error.to_string())?;
    // An active run's transcript ends where it was when it was opened.
    let length = transcript
        .metadata()
        .map_err(|error| error.to_string())?
        .len();
    let mut messages = Messages {
        reader: BufReader::new(transcript.take(length)),
        active,
        cut: false,
    };
    let mut stdout = output::stdout().lock();
    let mut stderr = output::stderr().lock();
    let mut notices = String::new();
    if limited {
        notices += &format!(
            "ap: transcript of run {} reached the 256 MiB limit and stops here\n",
            args.name
        );
    }
    if left_out {
        notices += &format!(
            "ap: transcript of run {} leaves out something that the harness kept, because ap doesn't know what it is or can't read it\n",
            args.name
        );
    }
    let shown = if args.json {
        show_json(&mut messages, &mut stdout)
    } else {
        show(&mut messages, &mut stdout, &mut stderr)
    };
    if messages.cut {
        notices += &format!(
            "ap: transcript of run {} leaves out a message that was cut short, as on a full disk\n",
            args.name
        );
    }
    shown
        .and_then(|()| write_bytes(&mut stderr, notices.as_bytes()))
        .or_else(|failed| failed.report(&format!("the transcript of run {}", args.name)))
}

/// Whether the run's `ap run` still has the transcript locked, as it does
/// until it has written the last message, which can be after the run ends.
fn unfinished(transcript: &File) -> io::Result<bool> {
    match transcript.try_lock_shared() {
        Ok(()) => transcript.unlock().map(|()| false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// The whole messages of a transcript, in order.
struct Messages<R> {
    reader: R,
    /// Whether the last message may still be being written.
    active: bool,
    /// Whether a message was left out because it was cut short.
    cut: bool,
}

/// A message's line, without its newline, and what it says if `ap` knows it.
type Kept = (Vec<u8>, Result<(Message, TranscriptMeta), Refusal>);

impl<R: BufRead> Messages<R> {
    /// The next whole message. One that was cut short isn't JSON, because a
    /// JSON object isn't whole before its last byte.
    fn next(&mut self) -> Result<Option<Kept>, Failed> {
        while let Some((line, terminated)) =
            read_line_bounded(&mut self.reader).map_err(Failed::Read)?
        {
            if line.is_empty() {
                continue;
            }
            match acp::read_with_meta(&line) {
                Err(Refusal::NotJson) => self.cut |= terminated || !self.active,
                read => return Ok(Some((line, read))),
            }
        }
        Ok(None)
    }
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

/// Prints the line of each whole message as kept.
fn show_json(messages: &mut Messages<impl BufRead>, stdout: &mut impl Write) -> Result<(), Failed> {
    while let Some((line, _)) = messages.next()? {
        write_bytes(stdout, &line)?;
        write_bytes(stdout, b"\n")?;
    }
    stdout.flush().map_err(Failed::Write)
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

/// Renders the transcript's `messages` to `stdout`, using the shared turn
/// renderer in [`Transcript`], and writes any omitted-turns notice to `stderr`.
/// Completed turns and out-of-turn updates stream out as soon as no earlier
/// turn is still open, and ignored fields (reasoning, plans, tool I/O) are
/// discarded immediately so memory stays bounded on large transcripts.
fn show(
    messages: &mut Messages<impl BufRead>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), Failed> {
    let mut turns: VecDeque<Turn> = VecDeque::new();
    let mut open_turns: VecDeque<usize> = VecDeque::new();
    let mut base_index: usize = 0;
    let mut last_cost: Option<Cost> = None;
    let mut renderer = Transcript::default();
    let mut totals = Totals::default();

    while let Some((_, read)) = messages.next()? {
        let Ok((message, meta)) = read else {
            continue;
        };
        match message {
            Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            } => {
                let index = base_index + turns.len();
                turns.push_back(Turn {
                    id,
                    prompt,
                    updates: Vec::new(),
                    answer: None,
                });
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
                    turns[index - base_index].updates.push(slim);
                } else {
                    write_bytes(stdout, &renderer.push_update(&slim))?;
                }
            }
            Message::Response { id, .. } => {
                let found = open_turns
                    .iter()
                    .position(|&index| turns[index - base_index].id == id);
                if let Some(pos) = found {
                    let index = open_turns.remove(pos).expect("index came from position");
                    turns[index - base_index].answer = Some(TurnAnswer {
                        usage: meta.usage,
                        model: meta.model,
                    });
                }
            }
            _ => {}
        }

        // Flush any front turns that are complete (preceding the earliest
        // still-open turn, or all turns when no turn is open).
        let stop_at = open_turns
            .front()
            .copied()
            .unwrap_or(base_index + turns.len());
        while base_index < stop_at {
            let turn = turns.pop_front().expect("base_index < stop_at");
            base_index += 1;
            emit_turn(turn, &mut renderer, &mut totals, stdout)?;
        }
    }

    while let Some(turn) = turns.pop_front() {
        emit_turn(turn, &mut renderer, &mut totals, stdout)?;
    }

    write_bytes(stdout, &renderer.end())?;
    write_bytes(stdout, &renderer.line_start())?;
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
    write_bytes(stdout, run_line.as_bytes())?;
    stdout.flush().map_err(Failed::Write)?;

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
        let notice = format!("ap: run totals leave out {omitted} {word} with missing counts\n");
        write_bytes(stderr, notice.as_bytes())?;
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

fn emit_turn(
    turn: Turn,
    renderer: &mut Transcript,
    totals: &mut Totals,
    stdout: &mut impl Write,
) -> Result<(), Failed> {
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

fn write_bytes(out: &mut impl Write, bytes: &[u8]) -> Result<(), Failed> {
    if bytes.is_empty() {
        return Ok(());
    }
    out.write_all(bytes).map_err(Failed::Write)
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
