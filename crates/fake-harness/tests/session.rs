//! The fake harness's session mode, driven with ACP's lines as a client
//! drives it, with the `acp` crate reading and writing them.

use acp::{
    Content, Error, Id, Message, Notification, OptionKind, Outcome, Refusal, Request,
    SessionUpdate, ToolCallUpdate, ToolContent, ToolStatus, Value,
};
use extensions::json;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

/// A guard against a hang, far past the slowest run.
const HANG: Duration = Duration::from_secs(60);

fn empty_directory(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("session")
        .join(name);
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    fs::create_dir_all(&directory).unwrap();
    // As the harness's working directory reports it, whatever the target
    // directory's path holds.
    directory.canonicalize().unwrap()
}

/// The harness in its session mode, and what it writes, line by line.
struct Harness {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Vec<u8>>,
    /// The ID of the client's last request.
    sent: i64,
}

impl Harness {
    /// Starts the harness with `arguments`, in a directory of its own, with
    /// nothing of yours in its environment.
    fn start(directory: &Path, arguments: &[&str]) -> Harness {
        Harness::start_with_env(directory, arguments, &[])
    }

    /// Starts the harness with `arguments` and extra environment variables.
    fn start_with_env(directory: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Harness {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fake-harness"));
        command
            .args(arguments)
            .current_dir(directory)
            .env_clear()
            .env("CLAUDE_CONFIG_DIR", directory.join("configuration"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in stdout.split(b'\n') {
                if sender.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        Harness {
            stdin: child.stdin.take(),
            child,
            lines,
            sent: 0,
        }
    }

    /// Starts the harness in `directory`, and opens a session in `work`
    /// there, whose ID it returns with `work`.
    fn open(directory: &Path) -> (Harness, String, PathBuf) {
        let work = directory.join("work");
        fs::create_dir(&work).unwrap();
        let mut harness = Harness::start(directory, &["app-server", "--"]);
        let initialize = Request::Initialize {
            protocol_version: acp::VERSION,
        };
        let initialized = harness.result(initialize).unwrap();
        assert_eq!(
            initialized.get("protocolVersion"),
            Some(&Value::Number("1".to_string()))
        );
        let new = Request::NewSession(acp::NewSession {
            cwd: work.to_string_lossy().into_owned(),
            mcp_servers: Vec::new(),
            additional_directories: Vec::new(),
            system_prompt: None,
            agent: None,
            network: Vec::new(),
            share: true,
        });
        let opened = harness.result(new).unwrap();
        let session = opened.get("sessionId").and_then(Value::as_str).unwrap();
        (harness, session.to_string(), work)
    }

    fn send(&mut self, message: &Message) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{}", message.write().unwrap()).unwrap();
    }

    /// Sends `request`, and returns its ID.
    fn request(&mut self, request: Request) -> Id {
        self.sent += 1;
        let id = Id::Number(self.sent);
        self.send(&Message::Request {
            id: id.clone(),
            request,
        });
        id
    }

    /// The next message the harness writes, as `acp::read` reads it.
    fn next(&mut self) -> Result<Message, Refusal> {
        let line = (self.lines.recv_timeout(HANG)).expect("the harness should write a line");
        acp::read(&line)
    }

    /// The result of `request`, which comes before anything else.
    fn result(&mut self, request: Request) -> Result<Value, Error> {
        let id = self.request(request);
        match self.next() {
            Ok(Message::Response {
                id: answered,
                result,
            }) if answered == id => result,
            other => panic!("{other:?}"),
        }
    }

    fn prompt(&mut self, session: &str, text: &str) -> Id {
        self.request(Request::Prompt {
            session_id: session.to_string(),
            prompt: vec![Content::Text(text.to_string())],
        })
    }

    /// What the harness writes until it answers `prompt`: the turn's
    /// updates, and the prompt's result. A request from the harness fails
    /// the test.
    fn turn(&mut self, prompt: &Id) -> (Vec<SessionUpdate>, Result<Value, Error>) {
        let mut updates = Vec::new();
        loop {
            match self.next() {
                Ok(Message::Notification(Notification::Update { update, .. })) => {
                    updates.push(update);
                }
                Ok(Message::Response { id, result }) if id == *prompt => {
                    return (updates, result);
                }
                other => panic!("{other:?} after {updates:?}"),
            }
        }
    }

    /// Closes the harness's input, and waits for it to exit.
    fn close(mut self) -> ExitStatus {
        drop(self.stdin.take());
        let (sender, status) = mpsc::channel();
        thread::spawn(move || sender.send(self.child.wait().unwrap()));
        status.recv_timeout(HANG).expect("the harness should exit")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn stop_reason(result: Result<Value, Error>) -> String {
    let result = result.unwrap();
    let reason = result.get("stopReason").and_then(Value::as_str);
    reason.unwrap().to_string()
}

/// The tool calls in `updates`, by ID, each with its title and its updates.
fn tool_calls(updates: &[SessionUpdate]) -> Vec<(String, String, Vec<ToolCallUpdate>)> {
    let mut calls: Vec<(String, String, Vec<ToolCallUpdate>)> = Vec::new();
    for update in updates {
        match update {
            SessionUpdate::ToolCall(call) => {
                assert_eq!(call.status, ToolStatus::InProgress);
                calls.push((call.id.clone(), call.title.clone(), Vec::new()));
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let call = calls.iter_mut().find(|call| call.0 == update.id);
                call.expect("a tool call starts before its updates")
                    .2
                    .push(update.clone());
            }
            _ => {}
        }
    }
    calls
}

fn text(update: &ToolCallUpdate) -> Option<&str> {
    match update.content.as_deref() {
        Some([ToolContent::Content(Content::Text(text))]) => Some(text),
        _ => None,
    }
}

#[test]
fn it_takes_two_turns_in_its_session_s_directory_and_exits_once_its_input_closes() {
    let (mut harness, session, directory) = Harness::open(&empty_directory("turns"));
    for (file, text) in [("one.txt", "first"), ("two.txt", "second")] {
        let prompt = harness.prompt(&session, &format!("put {file} {text}\nnot a step"));
        let (updates, result) = harness.turn(&prompt);
        assert_eq!(stop_reason(result), "end_turn");
        // The turn starts with the report, which names the session's
        // directory.
        let Some(SessionUpdate::AgentMessage(Content::Text(report))) = updates.first() else {
            panic!("{updates:?}");
        };
        let shown = format!("\"directory\":\"{}\"", directory.display());
        assert!(report.contains(&shown), "{report}");
        let calls = tool_calls(&updates);
        assert_eq!(calls.len(), 1, "{updates:?}");
        let (_, title, changes) = &calls[0];
        assert_eq!(title, &format!("put {file} {text}"));
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].status, Some(ToolStatus::Completed));
        assert_eq!(
            fs::read_to_string(directory.join(file)).unwrap(),
            format!("{text}\n")
        );
    }
    // Both turns ran in one process, which still runs until its input
    // closes.
    assert!(harness.child.try_wait().unwrap().is_none());
    assert!(harness.close().success());
}

#[test]
fn a_step_s_tool_call_says_what_it_says_and_how_it_ended() {
    let started = empty_directory("calls");
    let (mut harness, session, directory) = Harness::open(&started);
    let configuration = started.join("configuration");
    fs::create_dir_all(&configuration).unwrap();
    fs::write(configuration.join(".credentials.json"), "you\n").unwrap();
    let prompt = harness.prompt(&session, "signed-in");
    let (updates, result) = harness.turn(&prompt);
    assert_eq!(stop_reason(result), "end_turn");
    let calls = tool_calls(&updates);
    let [(_, title, changes)] = &calls[..] else {
        panic!("{updates:?}");
    };
    assert_eq!(title, "signed-in");
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(text(&changes[0]), Some("signed in as you\n"));
    assert_eq!(changes[0].status, None);
    assert_eq!(changes[1].status, Some(ToolStatus::Completed));

    // A step that fails stops the turn, which answers with why, and the
    // session goes on.
    let prompt = harness.prompt(&session, "delete missing.txt\nput after.txt no");
    let (updates, result) = harness.turn(&prompt);
    let error = result.unwrap_err();
    assert!(
        error.message.contains("couldn't delete missing.txt"),
        "{error:?}"
    );
    let calls = tool_calls(&updates);
    let [(_, title, changes)] = &calls[..] else {
        panic!("{updates:?}");
    };
    assert_eq!(title, "delete missing.txt");
    let [failed] = &changes[..] else {
        panic!("{changes:?}");
    };
    assert_eq!(failed.status, Some(ToolStatus::Failed));
    assert_eq!(text(failed), Some(&*error.message));
    assert!(!directory.join("after.txt").exists());

    let prompt = harness.prompt(&session, "put after.txt yes");
    assert_eq!(stop_reason(harness.turn(&prompt).1), "end_turn");
    assert!(harness.close().success());
}

/// Reads the turn until the harness asks for a permission, checks what it
/// asks, and returns the updates before it, and the request's ID.
fn asked(harness: &mut Harness) -> (Vec<SessionUpdate>, Id) {
    let mut updates = Vec::new();
    loop {
        match harness.next() {
            Ok(Message::Notification(Notification::Update { update, .. })) => {
                updates.push(update);
            }
            Ok(Message::Request {
                id,
                request: Request::RequestPermission(asked),
            }) => {
                let options: Vec<_> = (asked.options.iter())
                    .map(|option| (option.id.as_str(), option.kind))
                    .collect();
                assert_eq!(
                    options,
                    [
                        ("allow", OptionKind::AllowOnce),
                        ("reject", OptionKind::RejectOnce)
                    ]
                );
                return (updates, id);
            }
            other => panic!("{other:?}"),
        }
    }
}

fn answer(harness: &mut Harness, asked: Id, outcome: Outcome) {
    let result = Ok(acp::Answer::RequestPermission(outcome).value());
    harness.send(&Message::Response { id: asked, result });
}

#[test]
fn it_asks_for_a_permission_and_takes_either_answer() {
    let (mut harness, session, directory) = Harness::open(&empty_directory("ask"));
    for (option, said) in [("allow", "allowed"), ("reject", "rejected")] {
        let prompt = harness.prompt(&session, "ask to write it\nput it.txt yes");
        let (mut updates, asked) = asked(&mut harness);
        answer(&mut harness, asked, Outcome::Selected(option.to_string()));
        let (rest, result) = harness.turn(&prompt);
        assert_eq!(stop_reason(result), "end_turn");
        updates.extend(rest);
        let calls = tool_calls(&updates);
        let (_, title, changes) = &calls[0];
        assert_eq!(title, "ask to write it");
        assert_eq!(text(&changes[0]), Some(&*format!("{said} to write it\n")));
        // A rejected question is the step's answer, and the turn goes on.
        assert_eq!(calls[1].1, "put it.txt yes");
        assert!(directory.join("it.txt").exists());
        fs::remove_file(directory.join("it.txt")).unwrap();
    }
    assert!(harness.close().success());
}

#[test]
fn a_cancelled_turn_ends_as_cancelled() {
    let (mut harness, session, directory) = Harness::open(&empty_directory("cancel"));
    // A cancel while it asks ends the turn at once, as does a question
    // answered as cancelled, which ACP asks of a client that cancels.
    for cancel in [true, false] {
        let prompt = harness.prompt(&session, "ask to write it\nput it.txt yes");
        let (_, asked) = asked(&mut harness);
        if cancel {
            let cancel = Notification::Cancel {
                session_id: session.clone(),
            };
            harness.send(&Message::Notification(cancel));
        } else {
            answer(&mut harness, asked, Outcome::Cancelled);
        }
        let (_, result) = harness.turn(&prompt);
        assert_eq!(stop_reason(result), "cancelled");
        assert!(!directory.join("it.txt").exists());
    }
    // The session goes on.
    let prompt = harness.prompt(&session, "put it.txt yes");
    assert_eq!(stop_reason(harness.turn(&prompt).1), "end_turn");
    assert!(harness.close().success());
}

#[test]
fn it_sends_its_client_a_request_and_says_the_answer() {
    let (mut harness, session, _) = Harness::open(&empty_directory("request"));
    let prompt = harness.prompt(
        &session,
        "request fs/read_text_file {\"path\":\"/etc/hostname\"}\nrequest x/y []",
    );
    let mut said = Vec::new();
    for answer in [
        Ok(Value::Object(vec![(
            "content".to_string(),
            Value::String("guest".to_string()),
        )])),
        Err(Error {
            code: Error::METHOD_NOT_FOUND,
            message: "no".to_string(),
            data: None,
        }),
    ] {
        let id = loop {
            match harness.next() {
                Ok(Message::Notification(Notification::Update { update, .. })) => {
                    said.push(update);
                }
                Err(Refusal::UnknownMethod {
                    id: Some(id),
                    method,
                }) => {
                    assert!(["fs/read_text_file", "x/y"].contains(&&*method));
                    break id;
                }
                other => panic!("{other:?}"),
            }
        };
        harness.send(&Message::Response { id, result: answer });
    }
    let (updates, result) = harness.turn(&prompt);
    assert_eq!(stop_reason(result), "end_turn");
    said.extend(updates);
    let texts: Vec<_> = tool_calls(&said)
        .iter()
        .filter_map(|(_, _, changes)| text(&changes[0]).map(str::to_string))
        .collect();
    assert_eq!(
        texts,
        [
            "answered fs/read_text_file {\"content\":\"guest\"}\n",
            "refused x/y {\"code\":-32601,\"message\":\"no\"}\n",
        ]
    );
    assert!(harness.close().success());
}

#[test]
fn a_session_s_client_hears_what_a_step_tells_of_the_model() {
    let directory = empty_directory("told");
    let (mut harness, session, _) = Harness::open(&directory);
    let counts = r#"{"inputTokens":10,"outputTokens":2,"totalTokens":12}"#;
    let prompt = format!(
        "text Done.\ntool /a.txt Read a.txt\ntokens {counts}\ntokens {counts}\ncost 0.5 USD\nmodel m"
    );
    let prompt = harness.prompt(&session, &prompt);
    let (updates, result) = harness.turn(&prompt);
    let [_report, said, called, cost] = updates.as_slice() else {
        panic!("{updates:?}");
    };
    assert_eq!(
        said,
        &SessionUpdate::AgentMessage(Content::Text("Done.".to_owned()))
    );
    assert!(
        matches!(called, SessionUpdate::ToolCall(call)
            if call.title == "Read a.txt" && call.locations[0].path == "/a.txt"),
        "{called:?}"
    );
    assert!(
        matches!(cost, SessionUpdate::UsageUpdate(usage)
            if usage.cost.as_ref().is_some_and(|cost| cost.amount == 0.5)),
        "{cost:?}"
    );
    let usage = result.unwrap();
    let usage = usage.get("_meta").and_then(|meta| meta.get("ap/usage"));
    let total = usage.and_then(|usage| usage.get("totalTokens"));
    assert_eq!(total, Some(&Value::Number("24".to_owned())));

    // It has no file to put a line in.
    let prompt = harness.prompt(&session, "unknown {}");
    let (_, result) = harness.turn(&prompt);
    assert!(result.is_err());
}

#[test]
fn it_exits_when_its_input_closes_before_any_session() {
    let directory = empty_directory("closed");
    let harness = Harness::start(&directory, &["app-server", "--"]);
    assert!(harness.close().success());
}

/// Runs the harness outside a session, with `prompt`, as a headless run
/// starts it.
fn headless(prompt: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fake-harness"))
        .args(["-p", "--", prompt])
        .current_dir(empty_directory("headless"))
        .env_clear()
        .output()
        .unwrap()
}

#[test]
fn outside_a_session_ask_is_denied_and_request_fails() {
    // Nothing can answer, so each question is denied, and the steps go on.
    let output = headless("ask to write it\nask again");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    // The report comes first.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let said: Vec<&str> = stdout.lines().skip(1).collect();
    assert_eq!(said, ["rejected to write it", "rejected again"], "{stdout}");

    let output = headless("request x/y {}");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "fake-harness: only a session has a client to ask\n"
    );
}

#[test]
fn session_new_reports_configured_model_from_file_or_env() {
    let directory = empty_directory("model");
    let work = directory.join("work");
    fs::create_dir(&work).unwrap();
    let model_file = work.join("model.txt");

    let open_with = |env: &[(&str, &str)]| {
        let mut harness = Harness::start_with_env(&directory, &["app-server", "--"], env);
        harness
            .result(Request::Initialize {
                protocol_version: acp::VERSION,
            })
            .unwrap();
        let opened = harness
            .result(Request::NewSession(acp::NewSession {
                cwd: work.to_string_lossy().into_owned(),
                mcp_servers: Vec::new(),
                additional_directories: Vec::new(),
                system_prompt: None,
                agent: None,
                network: Vec::new(),
                share: true,
            }))
            .unwrap();
        assert!(harness.close().success());
        acp::Answer::read(acp::Method::NewSession, &opened).unwrap()
    };

    // Without either variable, no configOptions are sent.
    let acp::Answer::NewSession { config_options, .. } = open_with(&[]) else {
        panic!("expected NewSession");
    };
    assert!(config_options.is_empty(), "{config_options:?}");

    // With FAKE_HARNESS_MODEL_FILE, the model moves when the file changes, and
    // preserves internal spaces/newlines while stripping one trailing newline.
    for (contents, expected) in [
        ("fake-model-1\n", "fake-model-1"),
        ("fake-model-2\n", "fake-model-2"),
        ("bad model\n", "bad model"),
        ("bad\nmodel\n", "bad\nmodel"),
    ] {
        fs::write(&model_file, contents).unwrap();
        let acp::Answer::NewSession { config_options, .. } =
            open_with(&[("FAKE_HARNESS_MODEL_FILE", "model.txt")])
        else {
            panic!("expected NewSession");
        };
        let model = config_options.iter().find_map(acp::ConfigOption::model);
        assert_eq!(model, Some(expected), "{contents:?}");
    }

    // With FAKE_HARNESS_MODEL and no file variable, the env value is reported.
    let acp::Answer::NewSession { config_options, .. } =
        open_with(&[("FAKE_HARNESS_MODEL", "fake-env-1")])
    else {
        panic!("expected NewSession");
    };
    let model = config_options.iter().find_map(acp::ConfigOption::model);
    assert_eq!(model, Some("fake-env-1"));
}

/// The events of a turn for each of `prompts`, in Claude Code's structured
/// mode, in `directory`, with `env`.
fn stream_turns(directory: &Path, env: &[(&str, &str)], prompts: &[&str]) -> Vec<Value> {
    let mut harness = Harness::start_with_env(
        directory,
        &[
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ],
        env,
    );
    let mut events = Vec::new();
    for text in prompts {
        let prompt = format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":{}}}]}},\"parent_tool_use_id\":null,\"session_id\":\"\"}}\n",
            json::string(text)
        );
        (harness.stdin.as_mut().unwrap())
            .write_all(prompt.as_bytes())
            .unwrap();
        loop {
            let line = (harness.lines.recv_timeout(HANG))
                .expect("the harness should write a stream-json line");
            let value = json::parse(std::str::from_utf8(&line).unwrap()).unwrap();
            let done = value.get("type").and_then(Value::as_str) == Some("result");
            events.push(value);
            if done {
                break;
            }
        }
    }
    assert!(harness.close().success());
    events
}

#[test]
fn stream_json_tells_of_the_model_as_claude_code_does() {
    let directory = empty_directory("stream-told");
    let counts = r#"{"inputTokens":10,"cachedReadTokens":4,"outputTokens":2,"totalTokens":12}"#;
    let prompt = format!(
        "text Done.\ntool /a.txt Read\ntokens {counts}\ntokens {counts}\ncost 0.5 USD\nmodel m"
    );
    let events = stream_turns(&directory, &[], &[&prompt, "cost 1 credits"]);
    let lines: Vec<String> = (events.iter())
        .map(|event| json::text(event, json::Layout::Compact))
        .collect();
    let [_report, said, called, result, ended, ..] = lines.as_slice() else {
        panic!("{lines:?}");
    };
    assert!(said.contains(r#""text":"Done.""#), "{said}");
    assert!(
        called.contains(r#""name":"Read","input":{"file_path":"/a.txt"}"#),
        "{called}"
    );
    assert!(result.contains(r#""is_error":false"#), "{result}");
    let usage = r#""usage":{"input_tokens":12,"cache_read_input_tokens":8,"cache_creation_input_tokens":0,"output_tokens":4},"total_cost_usd":0.5"#;
    assert!(ended.contains(usage), "{ended}");
    // Its cost is always in USD.
    let last = lines.last().unwrap();
    assert!(last.contains(r#""is_error":true"#), "{last}");
}

#[test]
fn stream_json_reports_configured_model_once_on_first_turn() {
    let directory = empty_directory("stream-model");
    let model_file = directory.join("model.txt");

    let init_models = |events: &[Value]| -> Vec<String> {
        events
            .iter()
            .filter(|event| {
                event.get("type").and_then(Value::as_str) == Some("system")
                    && event.get("subtype").and_then(Value::as_str) == Some("init")
            })
            .filter_map(|event| {
                event
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect()
    };

    // Without either variable, no system/init event is emitted.
    let events = stream_turns(&directory, &[], &["hi"]);
    assert!(init_models(&events).is_empty(), "{events:?}");

    // With FAKE_HARNESS_MODEL_FILE, the first turn emits system/init once with
    // one trailing newline stripped, keeping internal spaces and newlines, and
    // a second turn emits no second system/init.
    for (contents, expected) in [
        ("fake-model-1\n", "fake-model-1"),
        ("fake-model-2\n", "fake-model-2"),
        ("bad model\n", "bad model"),
        ("bad\nmodel\n", "bad\nmodel"),
    ] {
        fs::write(&model_file, contents).unwrap();
        let events = stream_turns(
            &directory,
            &[("FAKE_HARNESS_MODEL_FILE", "model.txt")],
            &["one", "two"],
        );
        assert_eq!(
            init_models(&events),
            [expected],
            "{contents:?} -> {events:?}"
        );
        assert_eq!(
            events[0].get("type").and_then(Value::as_str),
            Some("system"),
            "system/init should come before the turn's assistant message: {events:?}"
        );
    }

    // With FAKE_HARNESS_MODEL and no file variable, the env value is reported.
    let events = stream_turns(&directory, &[("FAKE_HARNESS_MODEL", "fake-env-1")], &["hi"]);
    assert_eq!(init_models(&events), ["fake-env-1"], "{events:?}");
}

#[test]
fn session_supports_auth_methods_modes_and_config_options() {
    let directory = empty_directory("acp-config");
    let work = directory.join("work");
    fs::create_dir(&work).unwrap();
    let new_session = || {
        Request::NewSession(acp::NewSession {
            cwd: work.to_string_lossy().into_owned(),
            mcp_servers: Vec::new(),
            additional_directories: Vec::new(),
            system_prompt: None,
            agent: None,
            network: Vec::new(),
            share: true,
        })
    };

    let mut harness = Harness::start_with_env(
        &directory,
        &["app-server", "--"],
        &[
            ("FAKE_HARNESS_AUTH_METHODS", "api-key,terminal@terminal"),
            ("FAKE_HARNESS_AUTH_REQUIRED", "api-key"),
            ("FAKE_HARNESS_MODES", "default,auto"),
            ("FAKE_HARNESS_REFUSE_MODES", "auto"),
            (
                "FAKE_HARNESS_CONFIG_OPTIONS",
                "model:model=base,alias=>resolved-v2;effort:thought_level=medium,high",
            ),
        ],
    );

    // `initialize` advertises the configured auth methods.
    let initialized = harness
        .result(Request::Initialize {
            protocol_version: acp::VERSION,
        })
        .unwrap();
    let acp::Answer::Initialize { auth_methods, .. } =
        acp::Answer::read(acp::Method::Initialize, &initialized).unwrap()
    else {
        panic!("expected Initialize");
    };
    assert_eq!(auth_methods.len(), 2);
    assert_eq!(auth_methods[0].id, "api-key");
    assert!(!auth_methods[0].terminal);
    assert_eq!(auth_methods[1].id, "terminal");
    assert!(auth_methods[1].terminal);

    // Before authentication, `session/new` fails with AUTH_REQUIRED.
    let err = harness.result(new_session()).unwrap_err();
    assert_eq!(err.code, Error::AUTH_REQUIRED);

    // An unsupported auth method is refused.
    let err = harness
        .result(Request::Authenticate {
            method_id: "wrong".to_owned(),
        })
        .unwrap_err();
    assert_eq!(err.code, Error::INVALID_PARAMS);
    assert!(err.message.contains("unsupported auth method: wrong"));

    // Authenticating with an accepted method succeeds, and `session/new` opens
    // with the advertised modes and config options.
    let auth_ok = harness
        .result(Request::Authenticate {
            method_id: "api-key".to_owned(),
        })
        .unwrap();
    assert_eq!(
        acp::Answer::read(acp::Method::Authenticate, &auth_ok).unwrap(),
        acp::Answer::Authenticate
    );
    let opened = harness.result(new_session()).unwrap();
    let acp::Answer::NewSession {
        session_id,
        modes,
        config_options,
    } = acp::Answer::read(acp::Method::NewSession, &opened).unwrap()
    else {
        panic!("expected NewSession");
    };
    let modes = modes.expect("modes should be advertised");
    assert_eq!(modes.current_mode_id, "default");
    assert_eq!(modes.available_modes.len(), 2);
    assert_eq!(config_options.len(), 2);

    // Refused mode returns the harness error; allowed mode succeeds.
    let err = harness
        .result(Request::SetMode {
            session_id: session_id.clone(),
            mode_id: "auto".to_owned(),
        })
        .unwrap_err();
    assert!(err.message.contains("mode auto is not available"));
    let ok = harness
        .result(Request::SetMode {
            session_id: session_id.clone(),
            mode_id: "default".to_owned(),
        })
        .unwrap();
    assert_eq!(
        acp::Answer::read(acp::Method::SetMode, &ok).unwrap(),
        acp::Answer::SetMode
    );

    // Refused config option value returns an error.
    let err = harness
        .result(Request::SetConfigOption {
            session_id: session_id.clone(),
            config_id: "model".to_owned(),
            value: acp::ConfigOptionValue::Select("missing".to_owned()),
        })
        .unwrap_err();
    assert!(err.message.contains("unsupported value missing for model"));

    // Setting `model` to `alias` resolves to `resolved-v2` and returns the
    // full updated `configOptions`.
    let set = harness
        .result(Request::SetConfigOption {
            session_id: session_id.clone(),
            config_id: "model".to_owned(),
            value: acp::ConfigOptionValue::Select("alias".to_owned()),
        })
        .unwrap();
    let acp::Answer::SetConfigOption { config_options } =
        acp::Answer::read(acp::Method::SetConfigOption, &set).unwrap()
    else {
        panic!("expected SetConfigOption");
    };
    assert_eq!(
        config_options.iter().find_map(acp::ConfigOption::model),
        Some("resolved-v2")
    );

    // Setting `effort` updates it while preserving `model`, and the first
    // turn's report reflects all three.
    harness
        .result(Request::SetConfigOption {
            session_id: session_id.clone(),
            config_id: "effort".to_owned(),
            value: acp::ConfigOptionValue::Select("high".to_owned()),
        })
        .unwrap();
    let prompt = harness.prompt(&session_id, "put ok.txt yes");
    let (updates, result) = harness.turn(&prompt);
    assert_eq!(stop_reason(result), "end_turn");
    let Some(SessionUpdate::AgentMessage(Content::Text(report))) = updates.first() else {
        panic!("{updates:?}");
    };
    assert!(
        report.contains(
            r#""session":{"auth":"api-key","mode":"default","config":{"model":"resolved-v2","effort":"high"}}"#
        ),
        "{report}"
    );
    assert!(harness.close().success());
}
