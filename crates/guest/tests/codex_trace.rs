//! Codex's session-file transcript reader, against the golden files in
//! `golden/codex/` and live-followed files via [`guest::transcript::Follower`],
//! with every emitted ACP line validated against `crates/acp`'s published JSON
//! schema and the `agent-client-protocol` Rust SDK.
//!
//! Its tests read `crates/guest/tests/golden/codex/` and
//! `crates/acp/tests/schema/schema.json`.

mod traced;

use acp::{Error, StopReason, TurnUsage};
use guest::codex_trace::Reader;
use guest::transcript::{Event, Reader as _};
use traced::answers;

/// Plays a golden file of Codex's.
fn play_golden(name: &str) -> Vec<Vec<u8>> {
    traced::play_golden("codex", name, &mut Reader::default())
}

/// The tokens of responses that together took `input` and wrote `output`,
/// and that number `responses`: each took 30 from the cache, wrote 7 to it,
/// and reasoned for 5.
fn tokens(responses: u64, input: u64, output: u64) -> Option<TurnUsage> {
    Some(TurnUsage {
        input_tokens: Some(input),
        cached_read_tokens: Some(30 * responses),
        cached_write_tokens: Some(7 * responses),
        output_tokens: Some(output),
        thought_tokens: Some(5 * responses),
    })
}

// spec(ap trace across harnesses): | `codex` | `rollout-<time>-<id>.jsonl` under `~/.codex/sessions/<year>/<month>/<day>/` (see [PERSIST](#persist)), appended in place including on `--resume` | `token_usage_record` `payload.usage`, summed over each response in `payload.turn_id`: `inputTokens` is `input_tokens` (includes cached reads and writes); `outputTokens` is `output_tokens` (includes reasoning); `totalTokens` is `inputTokens` + `outputTokens`; `cachedReadTokens` (`cached_input_tokens`), `cachedWriteTokens` (`cache_write_input_tokens`), and `thoughtTokens` (`reasoning_output_tokens`) are absent when the turn's sum is `0` or omitted, because Codex writes `0` when the model omits them (OpenAI's Responses API omits cache writes) | `turn_context.payload.model` of the turn's last `turn_context` entry before the turn ends | None (prints `-`) | No API stop reason (`task_complete` records completion and `turn_aborted` records interruption) | Subagent turns and tokens (each subagent keeps its own `rollout-<time>-<id>.jsonl` with `thread_source: "subagent"`; the parent keeps only the spawn/wait calls and final reply); a command's output or an MCP tool's result past 64 KiB; reasoning summaries unless enabled (`turn_context.payload.summary` defaults to `"none"`); transient streaming deltas, plan updates, approvals, and hooks. Nothing is left out on compaction or rollback: earlier turns stay in the file before a `compacted` or `thread_rolled_back` marker |
#[test]
fn codex_session_golden_turns_match_spec_and_pass_acp_schema_and_sdk() {
    let got = answers(&play_golden("trace_turn"));
    assert_eq!(got.len(), 2);
    // The first turn has two responses: 101 + 102 in, and 21 + 22 out.
    for ((stop, meta), expected) in got.iter().zip([tokens(2, 203, 43), tokens(1, 103, 23)]) {
        assert_eq!(stop, &Ok(StopReason::EndTurn));
        assert_eq!(meta.model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(meta.usage, expected);
    }
}

// spec(ap trace under Codex): A call that starts, messages, or interrupts a subagent of Codex's is a tool call.
// spec(ap trace under Codex): With Codex's newer tools for subagents, one that fails isn't in the transcript.
// spec(ap trace under Codex): The transcript leaves out an image that Codex makes, a pause that it takes, and what a hook tells it.
#[test]
fn codex_tool_calls_come_whole_once_they_end() {
    let got = answers(&play_golden("trace_tools"));
    assert!((got.iter()).all(|(stop, _)| *stop == Ok(StopReason::EndTurn)));
    assert_eq!(got.len(), 5);
}

// spec(ap trace under Codex): Each message that Codex takes starts a turn, even one that it takes while it works.
// spec(ap trace under Codex): A turn that such a message cuts short, or that you interrupt, has stop reason `cancelled`.
// spec(ap trace under Codex): A `!` command that you give Codex starts no turn, and is a tool call that is part of none.
// spec(ap trace under Codex): Neither does a slash command that Codex runs itself, such as `/compact`.
// spec(ap trace under Codex): When Codex goes on by itself towards a goal that you gave it with `/goal`, what it says and does is in the transcript, but is part of no turn.
// spec(ap trace under Codex): No total counts the tokens that Codex uses when no turn is open, as it does for `/compact` and for a goal, and `ap trace` says on standard error that the transcript leaves something out.
// spec(ap trace under Codex): It says so too when an error ends what Codex does then.
// spec(ap trace under Codex): A tool call of Codex's comes once it ends, so one of a command that Codex left running can come in a later turn, or after the last one.
// spec(ap trace under Codex): A `/review` in Codex is a turn that reports no tokens and no model, because a subagent does the review.
#[test]
fn a_codex_session_has_a_turn_for_each_message() {
    let got = answers(&play_golden("trace_session"));
    let turns: Vec<_> = (got.iter())
        .map(|(stop, meta)| (stop.clone().unwrap(), meta.usage, meta.model.is_some()))
        .collect();
    let (cancelled, ended) = (StopReason::Cancelled, StopReason::EndTurn);
    assert_eq!(
        turns,
        [
            (cancelled, tokens(1, 101, 21), true),
            (ended, tokens(1, 102, 22), true),
            // The plan, which takes two responses.
            (ended, tokens(2, 207, 47), true),
            // The model was still answering, and no response had ended.
            (cancelled, None, true),
            (ended, tokens(1, 106, 26), true),
            // Neither the `!` command nor `/compact` is a turn. The next two
            // have an image.
            (ended, tokens(1, 108, 28), true),
            (ended, None, true),
            (ended, None, false),
        ]
    );
}

// spec(ap trace under Codex): A turn that you interrupt in Codex reports no tokens, because Codex keeps none for a response that it cut short, and doesn't say whether it cut one.
// spec(ap trace under Codex): A turn that an error ends in Codex has that error as its answer, with ACP's code for a missing sign-in when Codex isn't signed in.
// spec(ap trace): In any other run, a turn that its run's end cut short has no answer.
#[test]
fn a_codex_turn_ends_as_codex_says() {
    let emitted = play_golden("trace_stops");
    let codes: Vec<_> = (emitted.iter())
        .filter_map(|line| match acp::read(line).unwrap() {
            acp::Message::Response { result, .. } => Some(result.err().map(|error| error.code)),
            _ => None,
        })
        .collect();
    let (signed_out, failed) = (Some(Error::AUTH_REQUIRED), Some(Error::INTERNAL));
    // The last turn has no answer.
    assert_eq!(codes, [failed, signed_out, signed_out, failed, None]);
    let (stop, meta) = answers(&emitted).pop().unwrap();
    assert_eq!((stop, meta.usage), (Ok(StopReason::Cancelled), None));
}

// spec(ap trace under Codex): A session that Codex starts for itself, and not for you, isn't in the transcript.
#[test]
fn a_session_of_codex_s_own_gives_nothing() {
    assert!(play_golden("trace_subagent").is_empty());
    for (source, ours) in [
        (r#""thread_source":"user""#, true),
        (r#""thread_source":null"#, true),
        (r#""id":"1""#, true),
        (r#""thread_source":"subagent""#, false),
        (r#""thread_source":"guardian_review""#, false),
    ] {
        let mut reader = Reader::default();
        let mut feed = |line: &str| reader.feed(line.as_bytes(), &mut 0);
        let meta = format!(r#"{{"type":"session_meta","payload":{{{source}}}}}"#);
        assert_eq!(feed(&meta), [], "{source}");
        assert_eq!(feed(ASKED).len(), usize::from(ours), "{source}");
    }
}

#[test]
fn what_codex_keeps_nowhere_is_left_out() {
    play_golden("trace_unknown");
    // A file that doesn't say whose session it holds may be a subagent's.
    let mut reader = Reader::default();
    assert_eq!(reader.feed(ASKED.as_bytes(), &mut 0), [Event::LeftOut]);
    assert_eq!(reader.feed(ASKED.as_bytes(), &mut 0), []);
}

#[test]
fn a_line_that_codex_didnt_write_stops_no_reader() {
    let mut reader = Reader::default();
    reader.feed(br#"{"type":"session_meta","payload":{}}"#, &mut 0);
    let call = r#"{"type":"CollabAgentToolCall","id":"1","tool":"send_\u00e9"}"#;
    let diff = r#"{"type":"update","unified_diff":"@@\n\u00e9\n","move_path":null}"#;
    let patch = format!(r#"{{"type":"FileChange","id":"2","changes":{{"/a":{diff}}}}}"#);
    for item in [call, &patch] {
        let line = format!(
            r#"{{"type":"event_msg","payload":{{"type":"item_completed","item":{item}}}}}"#
        );
        let events = reader.feed(line.as_bytes(), &mut 0);
        assert!(matches!(&events[..], [Event::Acp(_)]), "{item}: {events:?}");
    }
}

/// The first line of a session of the user's, and of a subagent's.
#[cfg(target_os = "linux")]
const MINE: &str = r#"{"type":"session_meta","payload":{"thread_source":"user"}}"#;
#[cfg(target_os = "linux")]
const SUBAGENT: &str = r#"{"type":"session_meta","payload":{"thread_source":"subagent"}}"#;
const ASKED: &str = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"1","content":[{"type":"text","text":"Go."}]}}}"#;
#[cfg(target_os = "linux")]
const SAID: &str = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"2","content":[{"type":"Text","text":"Gone."}]}}}"#;
#[cfg(target_os = "linux")]
const ENDED: &str = r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#;

#[cfg(target_os = "linux")]
mod live {
    use super::*;
    use guest::codex_trace::{LOCKS, session_id};
    use guest::protocol::{SessionFormat, ToHost};
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use traced::{follow, followed};

    /// The path of a session file below `sessions`, for the `day` of the
    /// month and with an ID that ends in `end`.
    fn file(sessions: &Path, day: u32, end: u32) -> PathBuf {
        let id = format!("01a29d8f-a657-7a42-bf1e-b1ed5ff646{end:02}");
        sessions.join(format!(
            "2026/12/{day:02}/rollout-2026-12-{day:02}T11-42-46-{id}.jsonl"
        ))
    }

    /// Adds `lines` to `file`, as Codex does: it makes the session's lock and
    /// the day's directory first, if there is none, and writes each line whole.
    fn add(file: &Path, lines: &[&str]) {
        let id = session_id(file.file_name().unwrap()).unwrap();
        let id = str::from_utf8(id).unwrap();
        let home = file.ancestors().nth(5).unwrap();
        fs::write(home.join(format!("{LOCKS}/{id}.lock")), "").unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mut file = (fs::File::options().append(true).create(true))
            .open(file)
            .unwrap();
        for line in lines {
            file.write_all(format!("{line}\n").as_bytes()).unwrap();
        }
    }

    /// The text of each message, and the ID of the turn that each answer
    /// ends.
    fn shown(messages: impl Iterator<Item = ToHost>) -> Vec<String> {
        messages
            .map(|message| {
                let ToHost::Acp(line) = message else {
                    return "left out".to_owned();
                };
                traced::assert_valid_acp_messages(std::slice::from_ref(&line));
                match acp::read(&line).unwrap() {
                    acp::Message::Response { id, .. } => format!("{id:?} ended"),
                    _ => {
                        let line = String::from_utf8(line).unwrap();
                        let (_, text) = line.split_once(r#""text":""#).unwrap();
                        text.split('"').next().unwrap().to_owned()
                    }
                }
            })
            .collect()
    }

    // spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
    #[test]
    fn a_run_s_sessions_are_followed_in_each_day_s_directory() {
        let (dir, running, received) = followed("codex-days", SessionFormat::Codex);
        drop((running, received));
        let sessions = dir.join("watched");
        // What earlier runs kept on an older day.
        let resumed = file(&sessions, 21, 1);
        let old = ASKED.replace("Go.", "Old.");
        add(&resumed, &[MINE, &old, SAID, ENDED]);
        let helper = file(&sessions, 21, 2);
        add(&helper, &[SUBAGENT, MINE, &old, ENDED]);

        // The day's directory isn't there when the run starts.
        let (running, received) = follow(&sessions, SessionFormat::Codex);
        add(&file(&sessions, 22, 3), &[MINE, ASKED]);
        // It comes while the run goes on.
        assert_eq!(shown(received.iter().take(1)), ["Go."]);
        add(&file(&sessions, 22, 3), &[SAID, ENDED]);
        assert_eq!(shown(received.iter().take(2)), ["Gone.", "Number(1) ended"]);

        let subagents = ASKED.replace("Go.", "A subagent's.");
        add(
            &file(&sessions, 22, 4),
            &[SUBAGENT, MINE, &subagents, ENDED],
        );
        add(&helper, &[&subagents, ENDED]);
        add(&resumed, &[&ASKED.replace("Go.", "Again."), ENDED]);
        assert_eq!(
            shown(received.iter().take(2)),
            ["Again.", "Number(2) ended"]
        );
        drop(running);
        assert_eq!(shown(received.iter()), [""; 0]);

        // A run that does nothing sends nothing.
        let (running, received) = follow(&sessions, SessionFormat::Codex);
        drop(running);
        assert_eq!(shown(received.iter()), [""; 0]);
        fs::remove_dir_all(&dir).unwrap();
    }

    // spec(ap trace under Codex): When a message to Codex holds more than text, when Codex moves its session file elsewhere, or when it resumes a session that an older version kept in another format, `ap trace` says on standard error that the transcript leaves something out.
    #[test]
    fn what_codex_keeps_otherwise_is_left_out() {
        let sent = |lines: &[&str], moved: bool| {
            let (dir, running, received) = followed("codex-otherwise", SessionFormat::Codex);
            let session = file(&dir.join("watched"), 22, 1);
            add(&session, lines);
            let first = shown(received.iter().take(1));
            if moved {
                fs::rename(&session, dir.join("archived")).unwrap();
            }
            drop(running);
            let rest = shown(received.iter());
            fs::remove_dir_all(&dir).unwrap();
            [first, rest].concat()
        };
        assert_eq!(sent(&[MINE, ASKED], true), ["Go.", "left out"]);
        let image = r#"{"type":"local_image","path":"/tmp/x.png"},{"type":"text""#;
        let image = ASKED.replace(r#"{"type":"text""#, image);
        assert_eq!(sent(&[MINE, &image], false), ["left out", "Go."]);
        let older = r#"{"type":"event_msg","payload":{"type":"user_message","message":"Go."}}"#;
        assert_eq!(sent(&[MINE, older], false), ["left out"]);
    }
}
