//! The fake upstream answers as a fake model on Anthropic's Messages API, in
//! the shapes that Anthropic's pages give: "Create a Message"
//! (<https://platform.claude.com/docs/en/api/messages/create>) for a whole
//! answer, and "Streaming messages"
//! (<https://platform.claude.com/docs/en/build-with-claude/streaming>) for a
//! stream.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{self, Child, Command, Stdio};
use std::sync::Arc;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::{Value, json};

/// The command the fake model's tool runs, unless `<directory>/command`
/// names another.
const COMMAND: &str = "echo the tool ran > tool-ran";

/// The fake upstream, killed when dropped.
struct Upstream {
    child: Child,
    port: u16,
}

impl Upstream {
    /// Starts the fake upstream in `directory`.
    fn start(directory: &Path) -> Upstream {
        fs::create_dir_all(directory).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_fake-upstream"))
            .arg(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // It is killed even if what it prints fails a check.
        let mut upstream = Upstream { child, port: 0 };
        let mut line = String::new();
        BufReader::new(upstream.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let words: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(words.get(2), Some(&"tls"), "{line}");
        upstream.port = words[3].parse().unwrap();
        upstream
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Posts `body` to `target` on the fake upstream's HTTPS listener, as
/// `host.ap.internal`, trusting the authority in `directory`. Returns the
/// answer's content type and its body.
fn post(upstream: &Upstream, directory: &Path, target: &str, body: &str) -> (String, String) {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(ap::network::roots(&directory.join("ca.pem")));
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from("host.ap.internal").unwrap();
    let connection = ClientConnection::new(Arc::new(config), name).unwrap();
    let socket = TcpStream::connect(("127.0.0.1", upstream.port)).unwrap();
    let mut stream = BufReader::new(StreamOwned::new(connection, socket));
    write!(
        stream.get_mut(),
        "POST {target} HTTP/1.1\r\nHost: host.ap.internal\r\nContent-Type: application/json\r\n\
         X-Api-Key: not-a-real-key\r\nAnthropic-Version: 2023-06-01\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    stream.get_mut().flush().unwrap();
    let mut status = String::new();
    stream.read_line(&mut status).unwrap();
    assert_eq!(status, "HTTP/1.1 200 OK\r\n");
    let (mut kind, mut length) = (String::new(), 0);
    loop {
        let mut header = String::new();
        stream.read_line(&mut header).unwrap();
        if header == "\r\n" {
            break;
        }
        let (name, value) = header.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-type" => kind = value.trim().to_owned(),
            "content-length" => length = value.trim().parse().unwrap(),
            _ => {}
        }
    }
    let mut answer = String::new();
    stream.take(length).read_to_string(&mut answer).unwrap();
    (kind, answer)
}

/// A request that Claude Code could send, with Claude Code's `Bash` tool,
/// that asks for a stream when `stream` is true. With `result`, it holds the
/// result of the tool's call, as the docs' tool use pages show one.
fn request(stream: bool, result: bool) -> String {
    let mut messages = vec![json!({"role": "user", "content": "Run the tool."})];
    if result {
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": COMMAND}},
        ]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": ""},
        ]}));
    }
    let request = json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 32000,
        "stream": stream,
        "messages": messages,
        "tools": [{
            "name": "Bash",
            "description": "Runs a command.",
            "input_schema": {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
            },
        }],
    });
    // Anthropic's examples put a space after each colon, and Claude Code's
    // `JSON.stringify` puts none.
    match stream {
        true => request.to_string(),
        false => serde_json::to_string_pretty(&request).unwrap(),
    }
}

/// The message in a whole answer, which "Create a Message" describes.
fn whole(kind: &str, answer: &str) -> Value {
    assert_eq!(kind, "application/json", "{answer}");
    serde_json::from_str(answer).unwrap()
}

/// The message that a stream builds, as "Streaming messages" describes it:
/// a `message_start` with the message and empty content, then each content
/// block, as a `content_block_start`, its deltas, and a
/// `content_block_stop`, then a `message_delta` with what changed at the top
/// level, and a `message_stop`. Each event's data has the event's name as its
/// `type`. A `tool_use` block's input comes as partial JSON, and a `text`
/// block's text comes in parts.
fn streamed(kind: &str, answer: &str) -> Value {
    assert_eq!(kind, "text/event-stream", "{answer}");
    assert!(answer.ends_with("\n\n"), "{answer}");
    let mut events = Vec::new();
    for event in answer.split_terminator("\n\n") {
        let (name, data) = (event.split_once('\n'))
            .and_then(|(name, data)| Some((name.strip_prefix("event: ")?, data)))
            .and_then(|(name, data)| Some((name, data.strip_prefix("data: ")?)))
            .unwrap_or_else(|| panic!("not an event: {event:?}"));
        let data: Value = serde_json::from_str(data).unwrap();
        assert_eq!(data["type"], name, "{answer}");
        events.push(data);
    }
    let names: Vec<&str> = (events.iter())
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(names.first(), Some(&"message_start"), "{names:?}");
    assert_eq!(names.last(), Some(&"message_stop"), "{names:?}");
    let mut message = events[0]["message"].clone();
    assert_eq!(message["content"], json!([]), "{answer}");
    assert_eq!(message["stop_reason"], Value::Null, "{answer}");
    let mut blocks: Vec<Value> = Vec::new();
    let mut partial = String::new();
    let mut open = false;
    for event in &events[1..events.len() - 1] {
        match event["type"].as_str().unwrap() {
            "content_block_start" => {
                // Every block comes before the `message_delta`.
                assert!(!open, "{answer}");
                assert_eq!(message["stop_reason"], Value::Null, "{answer}");
                assert_eq!(event["index"], blocks.len(), "{answer}");
                if event["content_block"]["type"] == "text" {
                    assert_eq!(event["content_block"]["text"], "", "{answer}");
                }
                blocks.push(event["content_block"].clone());
                partial.clear();
                open = true;
            }
            "content_block_delta" => {
                assert!(open, "{answer}");
                assert_eq!(event["index"], blocks.len() - 1, "{answer}");
                let block = blocks.last_mut().unwrap();
                let delta = &event["delta"];
                match (block["type"].as_str(), delta["type"].as_str()) {
                    (Some("text"), Some("text_delta")) => {
                        let text = block["text"].as_str().unwrap().to_owned();
                        block["text"] = json!(text + delta["text"].as_str().unwrap());
                    }
                    (Some("tool_use"), Some("input_json_delta")) => {
                        partial.push_str(delta["partial_json"].as_str().unwrap());
                    }
                    _ => panic!("a delta that doesn't fit its block: {answer}"),
                }
            }
            "content_block_stop" => {
                assert!(open, "{answer}");
                assert_eq!(event["index"], blocks.len() - 1, "{answer}");
                let block = blocks.last_mut().unwrap();
                if block["type"] == "tool_use" {
                    assert_eq!(block["input"], json!({}), "{answer}");
                    block["input"] = serde_json::from_str(&partial).unwrap();
                }
                open = false;
            }
            "message_delta" => {
                assert!(!open, "{answer}");
                for (name, value) in event["delta"].as_object().unwrap() {
                    message[name] = value.clone();
                }
                assert!(event["usage"]["output_tokens"].is_u64(), "{answer}");
            }
            "ping" => {}
            other => panic!("an event the docs don't give: {other}"),
        }
    }
    assert!(!open, "{answer}");
    message["content"] = Value::Array(blocks);
    message
}

/// Fails unless `message` is a Message object, whose content is `blocks`,
/// and which stopped for `stop`.
fn check(message: &Value, blocks: &[Value], stop: &str) {
    assert_eq!(message["type"], "message", "{message}");
    assert_eq!(message["role"], "assistant", "{message}");
    assert!(message["id"].is_string(), "{message}");
    assert!(message["model"].is_string(), "{message}");
    assert_eq!(message["content"], json!(blocks), "{message}");
    assert_eq!(message["stop_reason"], stop, "{message}");
    assert_eq!(message["stop_sequence"], Value::Null, "{message}");
    assert!(message["usage"]["input_tokens"].is_u64(), "{message}");
    assert!(message["usage"]["output_tokens"].is_u64(), "{message}");
}

/// The `tool_use` block that runs `command` with Claude Code's `Bash` tool,
/// with the id that `message` gave it.
fn bash(message: &Value, command: &str) -> Value {
    let id = &message["content"][0]["id"];
    assert!(
        id.as_str().is_some_and(|id| id.starts_with("toolu_")),
        "{message}"
    );
    json!({"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}})
}

#[test]
fn the_fake_model_answers_on_anthropics_messages_api() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let directory = tmp.join(format!("messages-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    let upstream = Upstream::start(&directory);
    // Claude Code asks for its beta features in the target's query.
    let target = "/v1/messages?beta=true";
    let ask = |stream, result| post(&upstream, &directory, target, &request(stream, result));

    // With no tool's result, the model calls the tool, whole and streamed.
    let (kind, answer) = ask(false, false);
    let message = whole(&kind, &answer);
    check(&message, &[bash(&message, COMMAND)], "tool_use");
    // The command goes into JSON twice, so its quotes are escaped twice.
    let other = r#"printf '%s\n' "another \"command\"""#;
    fs::write(directory.join("command"), other).unwrap();
    let (kind, answer) = ask(true, false);
    let message = streamed(&kind, &answer);
    check(&message, &[bash(&message, other)], "tool_use");

    // Once the request holds the tool's result, the model sends a message.
    let text = [json!({"type": "text", "text": "done"})];
    let (kind, answer) = ask(false, true);
    check(&whole(&kind, &answer), &text, "end_turn");
    let (kind, answer) = ask(true, true);
    check(&streamed(&kind, &answer), &text, "end_turn");

    // Each request is noted, and kept whole.
    let seen = fs::read_to_string(directory.join("seen")).unwrap();
    assert_eq!(seen, format!("tls {target}\n").repeat(4));
    for (number, (stream, result)) in
        (1..).zip([(false, false), (true, false), (false, true), (true, true)])
    {
        let kept = fs::read_to_string(directory.join(format!("requests/{number}"))).unwrap();
        assert!(
            kept.starts_with(&format!("POST {target} HTTP/1.1\r\n")),
            "{kept}"
        );
        assert!(
            kept.ends_with(&format!("\r\n\r\n{}", request(stream, result))),
            "{kept}"
        );
    }
    drop(upstream);
    fs::remove_dir_all(&directory).unwrap();
}

/// The fake model makes the calls that a line of its prompt names, all in one
/// message, unless the request offers it no tool.
#[test]
fn the_fake_model_makes_the_calls_that_its_prompt_names() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let directory = tmp.join(format!("calls-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    let upstream = Upstream::start(&directory);
    let calls = [
        json!({"name": "read", "input": {"path": "a \"b\".txt"}}),
        json!({"name": "shell", "input": {"command": "true"}}),
    ];
    let prompt = format!("Make these.\ncalls: {}\nThanks.", json!(calls));
    let block = json!([{"type": "text", "text": prompt}]);
    let ask = |stream, content: &Value, tools: &Value| {
        let body = json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 32000,
            "stream": stream,
            "messages": [{"role": "user", "content": content}],
            "tools": tools,
        });
        post(&upstream, &directory, "/v1/messages", &body.to_string())
    };
    let blocks: Vec<Value> = (calls.iter().zip(["toolu_1", "toolu_2"]))
        .map(|(call, id)| {
            json!({"type": "tool_use", "id": id, "name": call["name"], "input": call["input"]})
        })
        .collect();
    let tools = json!([{"name": "read", "input_schema": {"type": "object"}}]);
    // Claude Code sends its prompt as text with no blocks.
    for content in [&block, &json!(prompt)] {
        let (kind, answer) = ask(false, content, &tools);
        check(&whole(&kind, &answer), &blocks, "tool_use");
        let (kind, answer) = ask(true, content, &tools);
        check(&streamed(&kind, &answer), &blocks, "tool_use");
    }
    let (kind, answer) = ask(false, &block, &json!([]));
    let text = [json!({"type": "text", "text": "done"})];
    check(&whole(&kind, &answer), &text, "end_turn");
    drop(upstream);
    fs::remove_dir_all(&directory).unwrap();
}

/// With `calls once offered`, the fake model runs `sleep 1` until the request
/// offers it every tool that the line names. Then it makes the calls, and it
/// ends once it has made them, or has waited 300 times. A request with no tool
/// gets the message at once.
#[test]
fn the_fake_model_waits_for_the_tools_that_its_prompt_names() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let directory = tmp.join(format!("awaited-{}", process::id()));
    let _ = fs::remove_dir_all(&directory);
    let upstream = Upstream::start(&directory);
    let named = json!([{"name": "notes_note", "input": {}}, {"name": "ap_list", "input": {}}]);
    let prompt = format!("calls once offered: {named}");
    let ask = |called: &[&str], offered: &[&str]| {
        let mut messages =
            vec![json!({"role": "user", "content": [{"type": "text", "text": prompt}]})];
        for (at, name) in called.iter().enumerate() {
            let id = format!("toolu_{}", at + 1);
            messages.push(json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": name, "input": {}},
            ]}));
            messages.push(json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": ""},
            ]}));
        }
        let tools: Vec<Value> = (offered.iter())
            .map(|name| json!({"name": name, "input_schema": {"type": "object"}}))
            .collect();
        let body = json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 32000,
            "stream": false,
            "messages": messages,
            "tools": tools,
        });
        let (kind, answer) = post(&upstream, &directory, "/v1/messages", &body.to_string());
        whole(&kind, &answer)
    };
    let call = |id: &str, name: &str, input: Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let wait = |id| [call(id, "shell", json!({"command": "sleep 1"}))];
    let done = [json!({"type": "text", "text": "done"})];
    let all = ["shell", "notes_note", "ap_list"];

    check(&ask(&[], &all[..1]), &wait("toolu_1"), "tool_use");
    check(&ask(&["shell"], &all[..2]), &wait("toolu_2"), "tool_use");
    let calls = [
        call("toolu_2", "notes_note", json!({})),
        call("toolu_3", "ap_list", json!({})),
    ];
    check(&ask(&["shell"], &all), &calls, "tool_use");
    check(&ask(&all, &all), &done, "end_turn");
    check(
        &ask(&["shell"; 299], &all[..1]),
        &wait("toolu_300"),
        "tool_use",
    );
    check(&ask(&["shell"; 300], &all[..1]), &done, "end_turn");
    check(&ask(&[], &[]), &done, "end_turn");
    drop(upstream);
    fs::remove_dir_all(&directory).unwrap();
}
