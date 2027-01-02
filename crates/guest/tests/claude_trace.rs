//! Claude Code's session-file transcript reader, against the golden files in
//! `golden/claude/` and live-followed files via [`guest::transcript::Follower`],
//! with every emitted ACP line validated against `crates/acp`'s published JSON
//! schema and the `agent-client-protocol` Rust SDK.
//!
//! Its tests read `crates/guest/tests/golden/claude/` and
//! `crates/acp/tests/schema/schema.json`.

mod traced;

use acp::{StopReason, TurnUsage};
use guest::claude_trace::{Copies, Older, Reader};
#[cfg(target_os = "linux")]
use guest::protocol::SessionFormat;
use guest::transcript::{Event, Reader as _};
#[cfg(target_os = "linux")]
use std::{fs, path::Path};
use traced::{answers, assert_valid_acp_messages};
#[cfg(target_os = "linux")]
use traced::{follow, followed};

/// Plays a golden file of Claude Code's.
fn play_golden(name: &str) -> Vec<Vec<u8>> {
    traced::play_golden("claude", name, &mut Reader::default())
}

// spec(ap trace across harnesses): | `claude` | `<session-id>.jsonl` in the working directory's folder under `~/.claude/projects/` (see [PERSIST](#persist)), appended in place including on `--resume` | `assistant` `message.usage`, counted once per `requestRef` and skipping `"<synthetic>"`: `inputTokens` is `input_tokens` + `cache_read_input_tokens` + `cache_creation_input_tokens` (treating omitted cache counts as `0`, since `input_tokens` holds all uncached input); `outputTokens` is `output_tokens` (includes thinking); `totalTokens` is `inputTokens` + `outputTokens`; `cachedReadTokens` (`cache_read_input_tokens`), `cachedWriteTokens` (`cache_creation_input_tokens`), and `thoughtTokens` (`output_tokens_details.thinking_tokens`) are absent when the turn's sum is `0` or omitted, because Claude Code writes `0` when the model omits them | `message.model` of the turn's last non-synthetic `assistant` entry, or that entry's `requestedModel` when absent | `cost-state.totalCostUSD` in `USD`, written at exit; cumulative over the session (includes subagents and earlier resumed runs, even though `run:` tokens leave both out), and absent (`-`) while active or if killed before it exits | `message.stop_reason` of the turn's last non-synthetic `assistant` entry | Subagent turns (kept in `<session-id>/subagents/agent-<id>.jsonl`; the main file keeps only the `Agent` call and its result); thinking text the API doesn't send (headless runs ask the API for none by default with `thinkingDisplay` `"omitted"`, while the file keeps whatever thinking text the API sends). Nothing is left out on compaction: compacted turns stay in the file before a `compact_boundary` marker and an `isCompactSummary: true` summary |
#[test]
fn claude_session_golden_turns_match_spec_and_pass_acp_schema_and_sdk() {
    let emitted = play_golden("trace_turn");
    let got = answers(&emitted);
    assert_eq!(got.len(), 2);
    // Turn 1: req-1 (10+50+100=160 in, 40 out, 100 read, 50 write, 15 thought)
    // + req-w (5+20=25 in, 10 out, 20 read)
    // + req-2 counted once across 2 apiBlockIndex entries (7 in, 12 out)
    // = 192 in, 120 read, 50 write, 62 out, 15 thought, 254 total.
    assert_eq!(got[0].0, Ok(StopReason::EndTurn));
    assert_eq!(got[0].1.model.as_deref(), Some("claude-opus-5-5-test"));
    assert_eq!(
        got[0].1.usage,
        Some(TurnUsage {
            input_tokens: Some(192),
            cached_read_tokens: Some(120),
            cached_write_tokens: Some(50),
            output_tokens: Some(62),
            thought_tokens: Some(15),
        })
    );
    // Turn 2: zero cache/thinking omitted; requestedModel fallback.
    assert_eq!(got[1].0, Ok(StopReason::EndTurn));
    assert_eq!(got[1].1.model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(
        got[1].1.usage,
        Some(TurnUsage {
            input_tokens: Some(4),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(9),
            thought_tokens: None,
        })
    );
}

// spec(ap trace under Claude Code): Each prompt that Claude Code takes starts a turn, even one that it takes while it works.
// spec(ap trace under Claude Code): A turn that such a prompt cuts short, or that you interrupt, has stop reason `cancelled`.
// spec(ap trace under Claude Code): A `!` command that you give Claude Code starts a turn.
// spec(ap trace under Claude Code): What the command prints, a slash command that Claude Code runs itself, such as `/compact`, and a notice that Claude Code writes itself start none.
// spec(ap trace under Claude Code): A turn that leaves Claude Code's agents running in the background goes on until they end or the next prompt comes, and holds what Claude Code answers until then.
// spec(ap trace under Claude Code): What Claude Code answers when no turn is open, as when a command that it left in the background ends, is part of no turn.
// spec(ap trace under Claude Code): No total counts its tokens, and `ap trace` says on standard error that the transcript leaves something out.
// spec(ap trace under Claude Code): A turn that a hook or a tool ends in Claude Code, with no answer from the model after it, has stop reason `end_turn`.
// spec(ap trace under Claude Code): A conversation that Claude Code copies into a new session, as `/branch` does, isn't in the transcript a second time.
// spec(ap trace under Claude Code): A turn that an API error ends in Claude Code has that error as its answer, with ACP's code for a missing sign-in when Claude Code couldn't sign in.
// spec(ap trace under Claude Code): A turn that Claude Code stops at the limit that its `--max-turns` sets has stop reason `max_turn_requests`.
// spec(ap trace under Claude Code): A turn that fills the context window of Claude Code's model has stop reason `max_tokens`, and one that Claude Code gives a stop reason that ACP lacks has `end_turn`.
// spec(ap trace under Claude Code): When a prompt to Claude Code holds more than text, `ap trace` says on standard error that the transcript leaves something out.
// spec(ap trace): In any other run, a turn that its run's end cut short has no answer.
#[test]
fn claude_session_golden_edge_cases_pass_acp_schema_and_sdk() {
    let emitted = play_golden("trace_edge_cases");
    let got = answers(&emitted);
    let stops: Vec<_> = got.iter().map(|(stop, _)| stop.clone()).collect();
    // The last turn is cut short by the run's end, so it has no answer.
    assert_eq!(
        stops,
        [
            Ok(StopReason::MaxTokens),
            Ok(StopReason::Refusal),
            Ok(StopReason::Cancelled),
            Err("Not logged in · Please run /login".to_owned()),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::Cancelled),
            Ok(StopReason::EndTurn),
            Ok(StopReason::MaxTurnRequests),
            Err("API Error: 500".to_owned()),
            Ok(StopReason::MaxTokens),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::EndTurn),
            Ok(StopReason::Cancelled),
            Ok(StopReason::MaxTurnRequests),
        ]
    );
    // The turn with a background agent counts the answer to its notice.
    assert_eq!(
        got[4].1.usage,
        Some(TurnUsage {
            input_tokens: Some(3),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(9),
            thought_tokens: None,
        })
    );
}

// spec(ap trace under Claude Code): Where Claude Code's session file holds half of a surrogate pair, the transcript has U+FFFD in its place.
// spec(ap trace under Claude Code): Where that makes two names in one object the same, the transcript leaves the entry out, and `ap trace` says so on standard error.
#[test]
fn half_of_a_surrogate_pair_is_replaced() {
    play_golden("trace_halves");
    // An entry with such a half is known as a copy too, even one that is left
    // out.
    for content in [r#""\ud83d""#, r#"{"a\ud83d":1,"a\ud83e":2}"#] {
        let uuid = "a0000000-0000-4000-8000-000000000001";
        let line =
            format!(r#"{{"type":"user","uuid":"{uuid}","message":{{"content":{content}}}}}"#);
        let copies = Copies::default();
        Older(copies.clone()).feed(line.as_bytes(), &mut 0);
        assert_eq!(Reader::new(copies).feed(line.as_bytes(), &mut 0), []);
    }
}

#[test]
fn partial_missing_usage_member_is_omitted_never_partial() {
    let mut reader = Reader::default();
    let lines = [
        r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":"Check partial."}}"#,
        r#"{"type":"assistant","isSidechain":false,"requestRef":"r1","message":{"model":"m","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"true"}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}}}"#,
        r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":""}]}}"#,
        // Second request omits output_tokens -> turn outputTokens & totalTokens must be absent.
        r#"{"type":"assistant","isSidechain":false,"requestRef":"r2","message":{"model":"m","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":20}}}"#,
    ];
    let mut emitted = Vec::new();
    for line in lines {
        for ev in reader.feed(line.as_bytes(), &mut 0) {
            if let Event::Acp(bytes) = ev {
                emitted.push(bytes);
            }
        }
    }
    for ev in reader.finish() {
        if let Event::Acp(bytes) = ev {
            emitted.push(bytes);
        }
    }
    assert_valid_acp_messages(&emitted);
    let got = answers(&emitted);
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].1.usage,
        Some(TurnUsage {
            input_tokens: Some(30),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: None,
            thought_tokens: None,
        })
    );
}

#[cfg(target_os = "linux")]
#[test]
fn follower_streams_claude_session_files_resumes_in_place_and_skips_subagents() {
    use guest::protocol::ToHost;
    use std::io::Write;

    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("claude-follower-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let session_id = "6fcfb75c-1296-44b4-819a-93aed013361c";
    let session_path = dir.join(format!("{session_id}.jsonl"));

    // Pre-existing turn from an earlier run (before `--resume`).
    fs::write(
        &session_path,
        concat!(
            r#"{"type":"user","isSidechain":false,"message":{"role":"user","content":"Old turn."}}"#,
            "\n",
            r#"{"type":"assistant","isSidechain":false,"requestRef":"old-1","message":{"model":"m-old","content":[{"type":"text","text":"Old answer."}],"stop_reason":"end_turn","usage":{"input_tokens":99,"output_tokens":99}}}"#,
            "\n",
            r#"{"type":"last-prompt","lastPrompt":"Old turn."}"#,
            "\n",
        ),
    )
    .unwrap();

    let (running, received) = follow(&dir, SessionFormat::Claude);

    // Subagent file in `<session-id>/subagents/` and non-UUID `.jsonl` are ignored.
    let subagents = dir.join(session_id).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    fs::write(
        subagents.join("agent-a1.jsonl"),
        concat!(
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"Sub prompt."}}"#,
            "\n",
        ),
    )
    .unwrap();
    fs::write(dir.join("notes.jsonl"), "not json\n").unwrap();

    // Append a new resumed turn live and observe `session/prompt` arrive while still active.
    let mut file = fs::File::options()
        .append(true)
        .open(&session_path)
        .unwrap();
    writeln!(
        file,
        r#"{{"type":"user","isSidechain":false,"message":{{"role":"user","content":"New turn."}}}}"#
    )
    .unwrap();
    file.flush().unwrap();
    let first = received.recv().unwrap();
    let ToHost::Acp(prompt_bytes) = first else {
        panic!("expected Acp prompt, got {first:?}");
    };
    assert!(
        std::str::from_utf8(&prompt_bytes)
            .unwrap()
            .contains("New turn.")
    );

    writeln!(
        file,
        r#"{{"type":"assistant","isSidechain":false,"requestRef":"new-1","message":{{"model":"m-new","content":[{{"type":"text","text":"New answer."}}],"stop_reason":"end_turn","usage":{{"input_tokens":3,"output_tokens":7}}}}}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"type":"cost-state","sessionId":"{session_id}","totalCostUSD":0.05}}"#
    )
    .unwrap();
    file.flush().unwrap();

    // End the run; collect the rest.
    drop(running);
    let mut all = vec![prompt_bytes];
    for msg in received {
        match msg {
            ToHost::Acp(bytes) => all.push(bytes),
            ToHost::LeftOut => panic!("unexpected LeftOut"),
            other => panic!("unexpected ToHost: {other:?}"),
        }
    }

    assert_valid_acp_messages(&all);
    let joined: String = all
        .iter()
        .map(|b| std::str::from_utf8(b).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("Old turn."), "{joined}");
    assert!(!joined.contains("Sub prompt."), "{joined}");
    let got = answers(&all);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, Ok(StopReason::EndTurn));
    assert_eq!(got[0].1.model.as_deref(), Some("m-new"));
    assert_eq!(
        got[0].1.usage,
        Some(TurnUsage {
            input_tokens: Some(3),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(7),
            thought_tokens: None,
        })
    );
    assert!(
        joined.contains(r#""amount":0.05,"currency":"USD""#),
        "{joined}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
const FILE: &str = "6fcfb75c-1296-44b4-819a-93aed013361c.jsonl";
#[cfg(target_os = "linux")]
const ASKED: &str = concat!(
    r#"{"type":"user","message":{"role":"user","content":"Go."}}"#,
    "\n"
);
#[cfg(target_os = "linux")]
const PARTIAL: &str = concat!(
    r#"{"type":"assistant","requestRef":"r1","message":{"model":"m","content":[{"type":"text","text":"Half an"}],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}}}"#,
    "\n"
);
#[cfg(target_os = "linux")]
const ANSWERED: &str = concat!(
    r#"{"type":"assistant","requestRef":"r2","message":{"model":"m","content":[{"type":"text","text":"All of it."}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":7}}}"#,
    "\n"
);

#[cfg(target_os = "linux")]
#[test]
fn a_message_that_claude_code_takes_back_leaves_its_turn_open() {
    use guest::protocol::ToHost;
    use std::io::Write;
    let (dir, running, received) = followed("claude-taken-back", SessionFormat::Claude);
    let path = dir.join("watched").join(FILE);
    fs::write(&path, format!("{ASKED}{PARTIAL}")).unwrap();
    for _ in 0..2 {
        assert!(matches!(received.recv().unwrap(), ToHost::Acp(_)));
    }
    let mut file = fs::File::options().append(true).open(&path).unwrap();
    file.set_len(ASKED.len() as u64).unwrap();
    assert_eq!(received.recv().unwrap(), ToHost::LeftOut);
    file.write_all(ANSWERED.as_bytes()).unwrap();
    drop(running);
    let rest: Vec<Vec<u8>> = received
        .iter()
        .map(|message| match message {
            ToHost::Acp(line) => line,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let got = answers(&rest);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, Ok(StopReason::EndTurn));
    assert_eq!(got[0].1.usage.unwrap().output_tokens, Some(8));
    fs::remove_dir_all(&dir).unwrap();
}

/// An entry that Claude Code writes in a session file that it has moved.
#[cfg(target_os = "linux")]
const RELOCATED: &str = "{\"type\":\"relocated\"}\n";

/// How long a message can take before the run counts as hung.
#[cfg(target_os = "linux")]
const HANG: std::time::Duration = std::time::Duration::from_secs(60);

/// The messages that the run sends, up to one that holds `text`, or to the
/// last. It leaves nothing out.
#[cfg(target_os = "linux")]
fn until(
    received: &std::sync::mpsc::Receiver<guest::protocol::ToHost>,
    text: Option<&str>,
) -> Vec<Vec<u8>> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut messages = Vec::new();
    loop {
        let line = match received.recv_timeout(HANG) {
            Ok(guest::protocol::ToHost::Acp(line)) => line,
            Err(RecvTimeoutError::Disconnected) if text.is_none() => break,
            other => panic!("{other:?} came before {text:?}"),
        };
        let last = text.is_some_and(|text| std::str::from_utf8(&line).unwrap().contains(text));
        messages.push(line);
        if last {
            break;
        }
    }
    messages
}

// spec(ap trace under Claude Code): When Claude Code moves its session file to another directory's folder, as it does when it enters or leaves a worktree and on `/cd`, the transcript goes on with the turns that come after.
#[cfg(target_os = "linux")]
#[test]
fn a_session_file_that_claude_code_moves_is_read_on_where_it_went() {
    use std::io::Write;
    let (dir, running, received) = followed("claude-moved", SessionFormat::Claude);
    let (home, worktree) = (dir.join("watched"), dir.join("worktree"));
    let add = |folder: &Path, name: &str, text: &str| {
        (fs::File::options().append(true).create(true))
            .open(folder.join(name))
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .unwrap();
    };
    // The folder of the other directory holds a session from before.
    let older = FILE.replace('6', "8");
    fs::create_dir(&worktree).unwrap();
    add(&worktree, &older, &turn(9, 9999));

    // The turn that is open as the file moves ends in the other folder.
    let first = turn(1, 9999);
    let (asked, answered) = first.split_once('\n').unwrap();
    add(&home, FILE, &format!("{asked}\n"));
    let mut messages = until(&received, Some("Turn 1."));
    fs::rename(home.join(FILE), worktree.join(FILE)).unwrap();
    add(&worktree, FILE, &format!("{RELOCATED}{answered}"));
    messages.extend(until(&received, Some("Answer 1.")));
    // Claude Code goes on there, in this session, a new one, and the older.
    for (name, number) in [(FILE, 2), (FORK, 3), (&older, 4)] {
        add(&worktree, name, &turn(number, 9999));
        messages.extend(until(&received, Some(&format!("Answer {number}."))));
    }
    // It leaves the worktree, which moves the file back.
    fs::rename(worktree.join(FILE), home.join(FILE)).unwrap();
    add(&home, FILE, &format!("{RELOCATED}{}", turn(5, 9999)));
    drop(running);
    messages.extend(until(&received, None));

    assert_valid_acp_messages(&messages);
    let mut answered: Vec<_> = output_tokens(&messages).into_iter().flatten().collect();
    answered.sort_unstable();
    assert_eq!(answered, [1, 2, 3, 4, 5]);
    // Each has its prompt, its text, and its answer.
    assert_eq!(messages.len(), 15);
    fs::remove_dir_all(&dir).unwrap();
}

/// A turn of Claude Code's from `year`, whose answer has `number` tokens. The
/// lines have the shape that Claude Code 2.1.323 gives them.
#[cfg(target_os = "linux")]
fn turn(number: u8, year: u16) -> String {
    format!(
        r#"{{"type":"user","message":{{"role":"user","content":"Turn {number}."}},"uuid":"{number}0000000-0000-4000-8000-000000000000","timestamp":"{year}-12-26T18:02:47.870Z"}}
{{"type":"assistant","requestRef":"r{number}","message":{{"model":"m","content":[{{"type":"text","text":"Answer {number}."}}],"stop_reason":"end_turn","usage":{{"input_tokens":1,"output_tokens":{number}}}}},"uuid":"{number}0000000-0000-4000-8000-000000000001","timestamp":"{year}-12-26T18:02:48.003Z"}}
"#
    )
}

/// The session that a test forks another into.
#[cfg(target_os = "linux")]
const FORK: &str = "7aa3545f-22b1-4eb8-b859-0b591c8bbfab.jsonl";

/// The output tokens of each answer in `lines`.
#[cfg(target_os = "linux")]
fn output_tokens(lines: &[Vec<u8>]) -> Vec<Option<u64>> {
    let answers = answers(lines).into_iter();
    answers.map(|(_, meta)| meta.usage?.output_tokens).collect()
}

// spec(ap trace under Claude Code): A conversation that Claude Code copies into a new session, as `/branch` does, isn't in the transcript a second time.
#[cfg(target_os = "linux")]
#[test]
fn a_session_that_claude_code_forks_is_in_the_transcript_once() {
    use guest::protocol::ToHost;
    let cost = "{\"type\":\"cost-state\",\"totalCostUSD\":0.05}\n";
    let (dir, running, received) = followed("claude-forked", SessionFormat::Claude);
    let watched = dir.join("watched");

    // A turn from before the run is only in the copies. The run adds the
    // second to one session, and the third to a fork of that one.
    let copied = turn(1, 2020) + &turn(2, 9999);
    fs::write(watched.join(FILE), format!("{copied}{cost}")).unwrap();
    let mut lines = Vec::new();
    let mut take = |message| match message {
        ToHost::Acp(line) => lines.push(line),
        other => panic!("unexpected {other:?}"),
    };
    // The prompt, the text, the answer, and the cost.
    (0..4).for_each(|_| take(received.recv().unwrap()));
    let third = turn(3, 9999);
    fs::write(watched.join(FORK), format!("{copied}{third}{cost}")).unwrap();
    drop(running);
    received.iter().for_each(&mut take);

    assert_valid_acp_messages(&lines);
    assert_eq!(output_tokens(&lines), [Some(2), Some(3)]);
    assert_eq!(lines.len(), 8);
    fs::remove_dir_all(&dir).unwrap();
}

// The guest's clock can be behind that of the run before, so a turn from before
// the run can be newer than the run's start.
// spec(ap trace under Claude Code): A conversation that Claude Code copies into a new session, as `/branch` does, isn't in the transcript a second time.
#[cfg(target_os = "linux")]
#[test]
fn a_fork_of_a_session_from_before_the_run_gives_only_what_the_run_added() {
    use guest::protocol::ToHost;
    use std::io::Write;
    // The run forks the session as it was, or adds a turn to it first.
    for resumed in [false, true] {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("claude-behind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let session = dir.join(FILE);
        fs::write(&session, turn(1, 9999)).unwrap();
        // However slow the test is, the file is newer than the run too.
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(24 * 60 * 60);
        (fs::File::options().append(true).open(&session))
            .and_then(|file| file.set_modified(later))
            .unwrap();
        let (running, received) = follow(&dir, SessionFormat::Claude);

        let mut expected = Vec::new();
        if resumed {
            let mut file = fs::File::options().append(true).open(&session).unwrap();
            file.write_all(turn(2, 9999).as_bytes()).unwrap();
            expected.push(Some(2));
        }
        let copied = fs::read_to_string(&session).unwrap();
        fs::write(dir.join(FORK), copied + &turn(3, 9999)).unwrap();
        expected.push(Some(3));
        drop(running);
        let lines: Vec<Vec<u8>> = (received.iter())
            .map(|message| match message {
                ToHost::Acp(line) => line,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_valid_acp_messages(&lines);
        assert_eq!(output_tokens(&lines), expected, "resumed: {resumed}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
