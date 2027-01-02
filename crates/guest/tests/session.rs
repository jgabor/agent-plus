//! A session through the pass-through driver: first the driver alone, then
//! the guest agent running the fake harness, which speaks ACP itself, for a
//! fake host, with no VM.

use acp::{
    Content, Error, Id, Message, Notification, Request, SessionUpdate, ToolCallUpdate, ToolStatus,
    VERSION,
};
use extensions::json::{self, Value};
use extensions::mcp::Format;
use guest::protocol::{ConfigKey, ConfigSetting, PassThroughConfig, Servers};
use guest::session::{self, Drive, Out, PassThrough};

/// The driver's line for the harness.
fn line(out: &Out) -> Message {
    match out {
        Out::Harness(line) => {
            assert_eq!(line.last(), Some(&b'\n'), "{out:?}");
            acp::read(&line[..line.len() - 1]).unwrap()
        }
        other => panic!("{other:?}"),
    }
}

fn result(id: i64, result: &str) -> Vec<u8> {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}\n").into_bytes()
}

fn prompt(id: i64, session: &str, text: &str) -> Vec<u8> {
    let prompt = Message::Request {
        id: Id::Number(id),
        request: Request::Prompt {
            session_id: session.to_string(),
            prompt: vec![Content::Text(text.to_string())],
        },
    };
    prompt.write().unwrap().into_bytes()
}

/// A driver whose harness's session is open, with the ID `harness`.
fn opened() -> PassThrough {
    let (mut driver, sent) = PassThrough::new("/work", PassThroughConfig::default());
    let [initialize] = &sent[..] else {
        panic!("{sent:?}");
    };
    let Message::Request {
        id,
        request: Request::Initialize { protocol_version },
    } = line(initialize)
    else {
        panic!("{initialize:?}");
    };
    assert_eq!(protocol_version, VERSION);
    let Id::Number(id) = id else { panic!() };
    let sent = driver.harness_output(&result(id, r#"{"protocolVersion":1}"#));
    let [new] = &sent[..] else {
        panic!("{sent:?}");
    };
    let Message::Request {
        id,
        request: Request::NewSession(new),
    } = line(new)
    else {
        panic!("{new:?}");
    };
    assert_eq!(new.cwd, "/work");
    assert!(new.mcp_servers.is_empty());
    let Id::Number(id) = id else { panic!() };
    let sent = driver.harness_output(&result(id, r#"{"sessionId":"harness"}"#));
    assert_eq!(sent, []);
    driver
}

// spec(AGENT across harnesses): | A harness that speaks ACP itself | The current value of its configuration option whose category is `model`, once the adapter has set the session's options, before the first prompt |
#[test]
fn pass_through_reports_the_model_config_option_once_before_prompts() {
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    let new_session = r#"{
        "sessionId": "harness",
        "configOptions": [
            {"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"edit","options":[{"value":"edit","name":"Edit"}]},
            {"id":"flag","name":"Flag","category":"model","type":"boolean","currentValue":true},
            {"id":"model","name":"Model","category":"model","type":"select","currentValue":"claude-opus-5-5","options":[{"value":"claude-opus-5-5","name":"Opus"}]},
            {"id":"model2","name":"Model 2","category":"model","type":"select","currentValue":"other","options":[{"value":"other","name":"Other"}]}
        ]
    }"#
    .replace('\n', "");
    let sent = driver.harness_output(&result(1, &new_session));
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0], Out::Model("claude-opus-5-5".to_owned()));
    assert!(matches!(line(&sent[1]), Message::Request { .. }));

    // A later message never produces a second model report.
    let update = br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}"#;
    let sent = driver.harness_output(&[&update[..], b"\n"].concat());
    assert!(
        !sent.iter().any(|out| matches!(out, Out::Model(_))),
        "{sent:?}"
    );

    // Without a select option in category "model", no model is reported.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    let no_model = r#"{"sessionId":"harness","configOptions":[{"id":"mode","name":"Mode","category":"mode","type":"select","currentValue":"edit","options":[{"value":"edit","name":"Edit"}]}]}"#;
    assert_eq!(driver.harness_output(&result(1, no_model)), []);

    // When the adapter sets options, the reported model is the final value
    // after all options are set, before the first prompt.
    let config = PassThroughConfig {
        config_options: vec![
            ConfigSetting {
                key: ConfigKey::Category("model".to_owned()),
                value: "alias".to_owned(),
            },
            ConfigSetting {
                key: ConfigKey::Category("thought_level".to_owned()),
                value: "high".to_owned(),
            },
        ],
        ..PassThroughConfig::default()
    };
    let (mut driver, _) = PassThrough::new("/work", config);
    assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    let initial = r#"{"sessionId":"harness","configOptions":[{"id":"m","name":"Model","category":"model","type":"select","currentValue":"default-model","options":[{"value":"default-model","name":"Default"},{"value":"alias","name":"Alias"}]},{"id":"t","name":"Thinking","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}"#;
    let sent = driver.harness_output(&result(1, initial));
    assert_eq!(
        sent.iter().map(line).collect::<Vec<_>>(),
        [Message::Request {
            id: Id::Number(2),
            request: Request::SetConfigOption {
                session_id: "harness".to_owned(),
                config_id: "m".to_owned(),
                value: acp::ConfigOptionValue::Select("alias".to_owned()),
            },
        }]
    );
    let after_model = r#"{"configOptions":[{"id":"m","name":"Model","category":"model","type":"select","currentValue":"resolved-model-2","options":[{"value":"resolved-model-2","name":"Resolved"}]},{"id":"t","name":"Thinking","category":"thought_level","type":"select","currentValue":"medium","options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}"#;
    let sent = driver.harness_output(&result(2, after_model));
    // Model isn't reported until all adapter options have been set.
    assert!(
        !sent.iter().any(|out| matches!(out, Out::Model(_))),
        "{sent:?}"
    );
    assert_eq!(
        sent.iter().map(line).collect::<Vec<_>>(),
        [Message::Request {
            id: Id::Number(3),
            request: Request::SetConfigOption {
                session_id: "harness".to_owned(),
                config_id: "t".to_owned(),
                value: acp::ConfigOptionValue::Select("high".to_owned()),
            },
        }]
    );
    let after_effort = r#"{"configOptions":[{"id":"m","name":"Model","category":"model","type":"select","currentValue":"resolved-model-2","options":[{"value":"resolved-model-2","name":"Resolved"}]},{"id":"t","name":"Thinking","category":"thought_level","type":"select","currentValue":"high","options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}"#;
    let sent = driver.harness_output(&result(3, after_effort));
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0], Out::Model("resolved-model-2".to_owned()));
    assert!(matches!(line(&sent[1]), Message::Request { .. }));
}

#[test]
fn the_host_s_prompts_wait_for_the_harness_s_session_and_then_name_it() {
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    assert_eq!(driver.host_message(&prompt(7, "run", "first")), []);
    let cancel = br#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"run"}}"#;
    assert_eq!(driver.host_message(cancel), []);
    let sent = driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert!(matches!(&sent[..], [Out::Harness(_)]), "{sent:?}");
    // The answer comes in two parts, and its session opens once its line
    // ends.
    let answer = result(1, r#"{"sessionId":"harness"}"#);
    let (first, second) = answer.split_at(10);
    assert_eq!(driver.harness_output(first), []);
    let sent: Vec<_> = driver.harness_output(second).iter().map(line).collect();
    assert_eq!(
        sent,
        [
            Message::Request {
                id: Id::Number(7),
                request: Request::Prompt {
                    session_id: "harness".to_string(),
                    prompt: vec![Content::Text("first".to_string())],
                },
            },
            Message::Notification(Notification::Cancel {
                session_id: "harness".to_string(),
            }),
        ]
    );
}

#[test]
fn the_end_of_the_host_s_input_reaches_the_harness_after_what_the_host_sent() {
    // Before the session opens, the end waits for it.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    assert_eq!(driver.host_message(&prompt(7, "run", "first")), []);
    assert_eq!(driver.host_ended(), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    let sent = driver.harness_output(&result(1, r#"{"sessionId":"harness"}"#));
    let [prompt, Out::End] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert!(
        matches!(line(prompt), Message::Request { .. }),
        "{prompt:?}"
    );
    // Once it is open, the end comes at once.
    assert_eq!(opened().host_ended(), [Out::End]);
    // A session that couldn't open has ended the harness's input already.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    let sent = driver.harness_output(&result(0, r#"{"protocolVersion":2}"#));
    assert!(matches!(&sent[..], [Out::Failed(_)]), "{sent:?}");
    assert_eq!(driver.host_ended(), []);
}

#[test]
fn a_session_that_can_t_open_fails_and_drops_what_the_host_sent() {
    let refused = r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32603,"message":"no"}}"#;
    for (answers, why) in [
        (
            vec![result(0, r#"{"protocolVersion":2}"#)],
            "the harness speaks ACP version 2, not 1",
        ),
        (
            vec![format!("{refused}\n").into_bytes()],
            "the harness refused initialize: no",
        ),
        (
            vec![result(0, "[]")],
            "the harness's answer to initialize isn't ACP's",
        ),
        (
            vec![
                result(0, r#"{"protocolVersion":1}"#),
                format!("{}\n", refused.replace("\"id\":0", "\"id\":1")).into_bytes(),
            ],
            "the harness couldn't start a session: no",
        ),
    ] {
        let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
        assert_eq!(driver.host_message(&prompt(7, "run", "first")), []);
        let sent: Vec<_> = answers
            .iter()
            .flat_map(|a| driver.harness_output(a))
            .collect();
        let Some(Out::Failed(failed)) = sent.last() else {
            panic!("{sent:?}");
        };
        assert!(failed.starts_with(why), "{failed}");
        // What the host sends, before or after, goes nowhere.
        assert_eq!(driver.host_message(&prompt(8, "run", "second")), []);
        let update = br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}}"#;
        assert_eq!(driver.harness_output(&[&update[..], b"\n"].concat()), []);
    }
}

#[test]
fn only_answers_to_what_the_harness_asked_reach_it() {
    let mut driver = opened();
    let answer = br#"{"jsonrpc":"2.0","id":"asked","result":{"outcome":{"outcome":"cancelled"}}}"#;
    assert_eq!(driver.host_message(answer), []);
    let ask = r#"{"jsonrpc":"2.0","id":"asked","method":"session/request_permission","params":{"sessionId":"harness","toolCall":{"toolCallId":"call"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}"#;
    let sent = driver.harness_output(format!("{ask}\n").as_bytes());
    assert_eq!(sent, [Out::Host(ask.as_bytes().to_vec())]);
    let sent = driver.host_message(answer);
    assert_eq!(
        sent.iter().map(line).collect::<Vec<_>>(),
        [acp::read(answer).unwrap()]
    );
    // Each question takes one answer.
    assert_eq!(driver.host_message(answer), []);
    // Nor does the host's own request for anything but a prompt.
    let new =
        br#"{"jsonrpc":"2.0","id":9,"method":"session/new","params":{"cwd":"/","mcpServers":[]}}"#;
    assert_eq!(driver.host_message(new), []);
}

#[test]
fn the_harness_s_other_requests_are_refused_and_its_answers_to_none_dropped() {
    let mut driver = opened();
    for (request, code) in [
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"fs/read_text_file","params":{"sessionId":"harness","path":"/etc/hostname"}}"#,
            Error::METHOD_NOT_FOUND,
        ),
        (
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/","mcpServers":[]}}"#,
            Error::METHOD_NOT_FOUND,
        ),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":"session/request_permission","params":{}}"#,
            Error::INVALID_PARAMS,
        ),
    ] {
        let sent = driver.harness_output(format!("{request}\n").as_bytes());
        let [refusal] = &sent[..] else {
            panic!("{sent:?}");
        };
        let Message::Response {
            result: Err(error), ..
        } = line(refusal)
        else {
            panic!("{refusal:?}");
        };
        assert_eq!(error.code, code, "{request}");
    }
    // An answer to a prompt the host never sent, and a line too long to be
    // a message, which is skipped to its end.
    let mut output = result(7, r#"{"stopReason":"end_turn"}"#);
    output.extend(vec![b' '; acp::MAX_MESSAGE + 1]);
    output.extend(b"\n");
    assert_eq!(driver.harness_output(&output), []);
    let sent = driver.host_message(&prompt(7, "run", "next"));
    assert_eq!(sent.len(), 1, "{sent:?}");
    let answer = result(7, r#"{"stopReason":"end_turn"}"#);
    let sent = driver.harness_output(&answer);
    assert_eq!(sent, [Out::Host(answer[..answer.len() - 1].to_vec())]);
}

// spec(Messages): A longer question is answered as no, and a longer update is dropped.
#[test]
fn a_request_too_long_to_pass_on_is_answered_without_the_host() {
    let long = "a".repeat(acp::MAX_MESSAGE);
    let almost = &long[30..];
    let cancelled = Ok(json::parse(r#"{"outcome":{"outcome":"cancelled"}}"#).unwrap());
    let refused = Err(Error {
        code: Error::INVALID_REQUEST,
        message: "the message is longer than 4194304 bytes".to_owned(),
        data: None,
    });
    let ask = r#""method":"session/request_permission""#;
    let (open, close) = ("[".repeat(63), "]".repeat(63));
    let zeros = ",0".repeat(acp::MAX_MESSAGE);
    let nested = r#"{"id":1,"method":"no","text":"\\\"}],\"id\":2,[{"}"#;
    let mut driver = opened();
    for (request, id, result) in [
        (
            format!(r#"{{"jsonrpc":"2.0","id":"q",{ask},"params":{{"title":"{long}"}}}}"#),
            Id::String("q".to_owned()),
            &cancelled,
        ),
        // The ID and the method come after all else, and what only looks
        // like them inside the params isn't the request's own.
        (
            format!(r#"{{"params":[{nested},"{long}"], {ask} , "id" : 3 ,"jsonrpc":"2.0"}}"#),
            Id::Number(3),
            &cancelled,
        ),
        (
            format!(
                r#"{{"jsonrpc":"2.0","id":4,"method":"fs/write_text_file","params":{{"content":"{long}"}}}}"#
            ),
            Id::Number(4),
            &refused,
        ),
        // A method that is too long is still a request's, and so is one that
        // would fit in a message by itself, on either side of the ID.
        (
            format!(r#"{{"jsonrpc":"2.0","method":"{long}","id":5}}"#),
            Id::Number(5),
            &refused,
        ),
        (
            format!(r#"{{"jsonrpc":"2.0","method":"{almost}","id":6}}"#),
            Id::Number(6),
            &refused,
        ),
        (
            format!(r#"{{"jsonrpc":"2.0","id":7,"method":"{almost}"}}"#),
            Id::Number(7),
            &refused,
        ),
        // Params as deep as a message may nest, and ones that would be too
        // long by themselves, are left out like any others.
        (
            format!(r#"{{"jsonrpc":"2.0","id":8,{ask},"params":{open}"{long}"{close}}}"#),
            Id::Number(8),
            &cancelled,
        ),
        (
            format!(r#"{{"jsonrpc":"2.0","id":9,{ask},"params":[0{zeros}]}}"#),
            Id::Number(9),
            &cancelled,
        ),
        (
            format!(
                r#"{{"jsonrpc":"2.0","id":10,{ask},"params":{{"id":"{long}","update":{{"id":"{long}"}}}}}}"#
            ),
            Id::Number(10),
            &cancelled,
        ),
    ] {
        // It comes in parts, as a pipe gives it, and what follows it is
        // read as ever.
        let update = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"next"}}}}"#;
        let output = format!("{request}\n{update}\n");
        let sent: Vec<_> = (output.as_bytes().chunks(65_536))
            .flat_map(|part| driver.harness_output(part))
            .collect();
        let [answer, Out::Host(next)] = &sent[..] else {
            panic!("{} for {id:?}", sent.len());
        };
        let result = result.clone();
        assert_eq!(line(answer), Message::Response { id, result });
        assert_eq!(next, update.as_bytes());
    }
    // What asks nothing gets no answer, however long it is, and nor does a
    // line that isn't a message, such as one with two IDs.
    for quiet in [
        format!(r#"{{"jsonrpc":"2.0","id":9,"id":"{long}",{ask}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":"{long}","id":9,{ask}}}"#),
        format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"x":"{long}"}}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":0,"result":{{"id":6,"method":"x","x":"{long}"}}}}"#),
        format!(r#"{{"id":7,"method":"x","params":{{"x":"{long}"}}}}"#),
        format!(r#"[{{"jsonrpc":"2.0","id":8,"method":"x"}},"{long}"]"#),
        long,
    ] {
        assert_eq!(driver.harness_output(format!("{quiet}\n").as_bytes()), []);
    }
}

// spec(Messages): An answer that would be longer than 4 MiB is an error that says so instead.
#[test]
fn an_answer_to_a_prompt_too_long_to_pass_on_is_an_error_that_says_so() {
    let long = "a".repeat(acp::MAX_MESSAGE);
    let mut driver = opened();
    for (id, answer) in [
        (
            7,
            format!(r#"{{"jsonrpc":"2.0","id":7,"result":{{"id":8,"_meta":"{long}"}}}}"#),
        ),
        (
            8,
            format!(r#"{{"error":{{"code":1,"message":"{long}"}},"id":8,"jsonrpc":"2.0"}}"#),
        ),
    ] {
        driver.host_message(&prompt(id, "run", "hi"));
        // One to a prompt that the host never sent is dropped.
        let stray = answer.replacen(&format!(r#""id":{id}"#), r#""id":9"#, 1);
        assert_eq!(driver.harness_output(format!("{stray}\n").as_bytes()), []);
        // It comes in parts, as a pipe gives it.
        let answer = format!("{answer}\n");
        let sent: Vec<_> = (answer.as_bytes().chunks(65_536))
            .flat_map(|part| driver.harness_output(part))
            .collect();
        let [Out::Host(sent)] = &sent[..] else {
            panic!("{} for {id}", sent.len());
        };
        let refused = Message::Response {
            id: Id::Number(id),
            result: Err(Error {
                code: Error::INTERNAL,
                message: "the answer is longer than 4194304 bytes".to_owned(),
                data: None,
            }),
        };
        assert_eq!(acp::read(sent), Ok(refused));
        // Each prompt takes one answer.
        assert_eq!(driver.harness_output(answer.as_bytes()), []);
    }
}

// spec(Messages): An answer that would be longer than 4 MiB is an error that says so instead.
#[test]
fn an_answer_too_long_to_read_during_setup_fails_the_session() {
    let long = "a".repeat(acp::MAX_MESSAGE);
    let answers = [
        r#"{"protocolVersion":1,"authMethods":[{"id":"key","name":"Key"}]}"#,
        "{}",
        r#"{"sessionId":"harness","modes":{"currentModeId":"ask","availableModes":[{"id":"auto","name":"Auto"}]},"configOptions":[{"id":"m","name":"Model","category":"model","type":"select","currentValue":"a","options":[{"value":"b","name":"B"}]}]}"#,
        "{}",
    ];
    for (id, method) in (0..).zip([
        "initialize",
        "authenticate",
        "session/new",
        "session/set_mode",
        "session/set_config_option",
    ]) {
        let config = PassThroughConfig {
            auth_method: Some("key".to_owned()),
            mode: Some("auto".to_owned()),
            config_options: vec![ConfigSetting {
                key: ConfigKey::Id("m".to_owned()),
                value: "b".to_owned(),
            }],
            ..PassThroughConfig::default()
        };
        let (mut driver, _) = PassThrough::new("/work", config);
        assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
        for (id, answer) in (0..id).zip(answers) {
            let sent = driver.harness_output(&result(id, answer));
            assert!(matches!(&sent[..], [Out::Harness(_)]), "{sent:?}");
        }
        // One to a request that isn't waiting for its answer is dropped, and
        // so is one to the host's prompt, which the harness doesn't have yet.
        let answer = format!(r#"{{"sessionId":"{long}"}}"#);
        for stray in [id + 1, 7] {
            assert_eq!(driver.harness_output(&result(stray, &answer)), []);
        }
        let why = format!(
            "the harness's answer to {method} isn't ACP's: it is longer than 4194304 bytes"
        );
        assert_eq!(
            driver.harness_output(&result(id, &answer)),
            [Out::Failed(why)]
        );
        assert_eq!(driver.host_message(&prompt(8, "run", "hi")), []);
    }
}

// spec(Messages): So is one of Antigravity's or OpenCode's.
// spec(Messages): Where an answer of Antigravity's or OpenCode's nests that deep, `ap` gives an error that says so in its place.
// spec(Messages): The same goes for one that nests more than 64 arrays and objects deep.
// spec(Messages): Any other update of theirs that nests that deep is dropped.
#[test]
fn a_line_that_nests_too_deep_to_read_is_answered_without_the_host() {
    let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
    let update = |update: String| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"harness","update":{update}}}}}"#
        )
    };
    // A call of an MCP server's tool, as OpenCode 2.5.1 and Antigravity 1.5.30
    // write it when its input holds `input`. The question holds it in 4 and
    // in 5 objects.
    let opencode = |input: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{{"sessionId":"harness","toolCall":{{"toolCallId":"c","name":"n_find","title":"n_find","kind":"other","status":"pending","locations":[],"rawInput":{{"a":{input}}}}},"options":[{{"optionId":"once","kind":"allow_once","name":"Allow once"}},{{"optionId":"reject","kind":"reject_once","name":"Reject"}}]}}}}"#
        )
    };
    let antigravity = |input: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/request_permission","params":{{"sessionId":"harness","toolCall":{{"sessionUpdate":"tool_call","toolCallId":"c","name":"call_mcp_tool","status":"pending","kind":"execute","title":"MCP Tool find","rawInput":{{"Arguments":{{"a":{input}}},"ServerName":"n","ToolName":"find"}}}},"options":[{{"optionId":"allow","name":"Allow","kind":"allow_once"}},{{"optionId":"deny","name":"Deny","kind":"reject_once"}}]}},"id":"1"}}"#
        )
    };
    let mut driver = opened();
    assert!(matches!(
        &driver.host_message(&prompt(7, "run", "hi"))[..],
        [Out::Harness(_)]
    ));
    let mut says = |line: &str| driver.harness_output(format!("{line}\n").as_bytes());
    for (question, deepest, id) in [
        (&opencode as &dyn Fn(&str) -> String, 60, Id::Number(0)),
        (&antigravity, 59, Id::String("1".to_owned())),
    ] {
        let asked = question(&nested(deepest));
        assert_eq!(says(&asked), [Out::Host(asked.into_bytes())]);
        let sent = says(&question(&nested(deepest + 1)));
        let [no] = &sent[..] else {
            panic!("{sent:?}");
        };
        let cancelled = json::parse(r#"{"outcome":{"outcome":"cancelled"}}"#).unwrap();
        assert_eq!(
            line(no),
            Message::Response {
                id,
                result: Ok(cancelled),
            }
        );
    }
    let deep = nested(64);
    // Any other request gets an error.
    let sent = says(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"fs/read_text_file","params":{deep}}}"#
    ));
    let [refused] = &sent[..] else {
        panic!("{sent:?}");
    };
    let error = |code, message: &str| {
        Err(Error {
            code,
            message: message.to_owned(),
            data: None,
        })
    };
    assert_eq!(
        line(refused),
        Message::Response {
            id: Id::Number(2),
            result: error(
                Error::INVALID_REQUEST,
                "the message nests more than 64 arrays and objects deep"
            ),
        }
    );
    // The call's start doesn't reach the host, and how it ends does.
    let call = |kind: &str, status: &str| {
        update(format!(
            r#"{{"sessionUpdate":"{kind}","toolCallId":"c","title":"MCP Tool find","status":"{status}","rawInput":{{"status":"pending","Arguments":{{"a":{deep}}}}}}}"#
        ))
    };
    assert_eq!(says(&call("tool_call", "in_progress")), []);
    let sent = says(&call("tool_call_update", "failed"));
    let [Out::Host(ended)] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(
        acp::read(ended),
        Ok(Message::Notification(Notification::Update {
            session_id: "harness".to_owned(),
            update: SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                id: "c".to_owned(),
                status: Some(ToolStatus::Failed),
                ..ToolCallUpdate::default()
            }),
        }))
    );
    // The prompt's answer does too, once.
    let answer = format!(
        r#"{{"jsonrpc":"2.0","id":7,"result":{{"stopReason":"end_turn","_meta":{{"a":{deep}}}}}}}"#
    );
    let sent = says(&answer);
    let [Out::Host(answered)] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(
        acp::read(answered),
        Ok(Message::Response {
            id: Id::Number(7),
            result: error(
                Error::INTERNAL,
                "the answer nests more than 64 arrays and objects deep"
            ),
        })
    );
    assert_eq!(says(&answer), []);
    // One to a request of the driver's own fails the session.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    let why = "the harness's answer to initialize isn't ACP's: it nests more than 64 arrays and objects deep";
    assert_eq!(
        driver.harness_output(&result(
            0,
            &format!(r#"{{"protocolVersion":1,"_meta":{deep}}}"#)
        )),
        [Out::Failed(why.to_owned())]
    );
}

// spec(Messages): Where OpenCode writes such a half, the client gets U+FFFD too.
// spec(Messages): `ap` handles a line of OpenCode's that repeats a name because of that as one of OpenCode's that nests more than 64 arrays and objects deep.
// spec(Messages): A tool call of OpenCode's that the client allows gets the half itself, because an answer in ACP holds no input.
#[test]
fn a_question_of_opencode_s_with_half_of_a_surrogate_pair_is_answered_and_its_call_ends() {
    // What OpenCode 2.5.1 writes, shortened, when the model gives an MCP
    // server's tool this input, and the tool's result holds a half too.
    let question = |input: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{{"sessionId":"harness","toolCall":{{"toolCallId":"c","title":"n_find","kind":"other","status":"pending","rawInput":{input}}},"options":[{{"optionId":"once","kind":"allow_once","name":"Allow once"}},{{"optionId":"reject","kind":"reject_once","name":"Reject"}}]}}}}"#
        )
    };
    let ended = |id: &str, input: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"harness","update":{{"sessionUpdate":"tool_call_update","toolCallId":"{id}","status":"completed","rawInput":{input},"content":[{{"type":"content","content":{{"type":"text","text":"found \ud83d"}}}}]}}}}}}"#
        )
    };
    let only_status = |id: &str| {
        let message = Message::Notification(Notification::Update {
            session_id: "harness".to_owned(),
            update: SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                id: id.to_owned(),
                status: Some(ToolStatus::Completed),
                ..ToolCallUpdate::default()
            }),
        });
        Out::Host(message.write().unwrap().into_bytes())
    };
    let mut driver = opened();
    driver.host_message(&prompt(7, "run", "hi"));
    let says = |driver: &mut PassThrough, line: &str| {
        driver.harness_output(format!("{line}\n").as_bytes())
    };

    // A low half before a high one, beside a whole pair and a backslash before
    // a `u`. The harness gets only the option, so its call keeps the halves.
    let halves = r#"{"a":"\ude00\ud83d\ud83d\ude00\\ud83d"}"#;
    let whole = r#"{"a":"\ufffd\ufffd\ud83d\ude00\\ud83d"}"#;
    assert_eq!(
        says(&mut driver, &question(halves)),
        [Out::Host(question(whole).into_bytes())]
    );
    let allowed =
        br#"{"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}"#;
    assert_eq!(
        driver.host_message(allowed),
        [Out::Harness([&allowed[..], b"\n"].concat())]
    );
    let end = ended("c", whole).replace(r"found \ud83d", r"found \ufffd");
    assert_eq!(
        says(&mut driver, &ended("c", halves)),
        [Out::Host(end.into_bytes())]
    );

    // Two names that differ only in such a half. The question is answered as
    // no without the client, which gets the call's status alone, and an error
    // for its prompt.
    let names = r#"{"a\ud83d":1,"a\ud83e":2}"#;
    let sent = says(&mut driver, &question(names));
    let [no] = &sent[..] else {
        panic!("{sent:?}");
    };
    let cancelled = json::parse(r#"{"outcome":{"outcome":"cancelled"}}"#).unwrap();
    assert_eq!(
        line(no),
        Message::Response {
            id: Id::Number(0),
            result: Ok(cancelled),
        }
    );
    assert_eq!(says(&mut driver, &ended("c", names)), [only_status("c")]);
    let answer = format!(
        r#"{{"jsonrpc":"2.0","id":7,"result":{{"stopReason":"end_turn","_meta":{names}}}}}"#
    );
    let error = Message::Response {
        id: Id::Number(7),
        result: Err(Error {
            code: Error::INTERNAL,
            message: "the answer has two names that differ only in half of a surrogate pair"
                .to_owned(),
            data: None,
        }),
    };
    assert_eq!(
        says(&mut driver, &answer),
        [Out::Host(error.write().unwrap().into_bytes())]
    );

    // An update that is too long as well, and whose ID holds a half.
    let long = format!(r#"{{"a":"{}"}}"#, " ".repeat(acp::MAX_MESSAGE));
    assert_eq!(
        says(&mut driver, &ended(r"c\ud83d", &long)),
        [only_status("c\u{fffd}")]
    );

    // A line that isn't JSON is still dropped, and so is one that repeats a
    // name as the harness writes it.
    for input in [r"\ud83d", r#"{"a":"\ud83d""#, r#"{"a":1,"a":2}"#] {
        assert_eq!(says(&mut driver, &question(input)), [], "{input}");
    }
}

// spec(Messages): Where a `tool_call_update` of Antigravity's or OpenCode's is longer than 4 MiB, `ap` sends one with only the call's ID and status in its place, if it has a status and no ID in it is longer than 4 KiB.
#[test]
fn a_tool_call_ends_when_the_update_that_ends_it_is_too_long() {
    let long = "a".repeat(acp::MAX_MESSAGE);
    let update = |update: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"harness","update":{update}}}}}"#
        )
    };
    let diff = format!(r#"[{{"type":"diff","path":"/w/a","oldText":"{long}","newText":"b"}}]"#);
    // As OpenCode 2.5.1 and Antigravity 1.5.30 order an edit's members, and
    // with what only looks like the call's own status and ID around them.
    let opencode = update(&format!(
        r#"{{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"completed","locations":[{{"path":"/w/a"}}],"content":{diff},"rawOutput":{{"status":"failed"}}}}"#
    ));
    let antigravity = update(&format!(
        r#"{{"sessionUpdate":"tool_call_update","toolCallId":"c","name":"edit_file","args":{{"toolCallId":"d"}},"status":"failed","kind":"edit","rawInput":{{"status":"pending"}},"content":{diff}}}"#
    ));
    let running = opencode.replacen("completed", "in_progress", 1);
    let mut driver = opened();
    for (line, status) in [
        (&running, ToolStatus::InProgress),
        (&opencode, ToolStatus::Completed),
        (&antigravity, ToolStatus::Failed),
    ] {
        // It comes in parts, as a pipe gives it.
        let line = format!("{line}\n");
        let sent: Vec<_> = (line.as_bytes().chunks(65_536))
            .flat_map(|part| driver.harness_output(part))
            .collect();
        let [Out::Host(sent)] = &sent[..] else {
            panic!("{} for {status:?}", sent.len());
        };
        let ended = Notification::Update {
            session_id: "harness".to_owned(),
            update: SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                id: "c".to_owned(),
                status: Some(status),
                ..ToolCallUpdate::default()
            }),
        };
        assert_eq!(acp::read(sent), Ok(Message::Notification(ended)));
    }
    // One with no status, one that names it twice, and one whose ID is too
    // long are dropped, and so is any other update.
    for dropped in [
        format!(r#"{{"sessionUpdate":"tool_call_update","toolCallId":"c","content":{diff}}}"#),
        format!(
            r#"{{"sessionUpdate":"tool_call_update","toolCallId":"c","status":"failed","content":{diff},"status":"completed"}}"#
        ),
        format!(
            r#"{{"sessionUpdate":"tool_call_update","toolCallId":"{long}","status":"failed"}}"#
        ),
        format!(
            r#"{{"sessionUpdate":"tool_call","toolCallId":"c","title":"{long}","status":"pending"}}"#
        ),
        format!(
            r#"{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{long}"}}}}"#
        ),
    ] {
        let line = format!("{}\n", update(&dropped));
        assert_eq!(driver.harness_output(line.as_bytes()), []);
    }
    // Until the harness has named its session, no call is there to end.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    assert_eq!(
        driver.harness_output(format!("{opencode}\n").as_bytes()),
        []
    );
}

#[test]
fn pass_through_forwards_usage_update_and_maps_prompt_usage_to_ap_usage() {
    let mut driver = opened();
    let prompt_usage = |driver: &mut PassThrough, id: i64, body: &str| {
        driver.host_message(&prompt(id, "run", "go"));
        let sent = driver.harness_output(&result(id, body));
        let [Out::Host(bytes)] = &sent[..] else {
            panic!("{sent:?}");
        };
        let Message::Response {
            id: got_id,
            result: Ok(val),
        } = acp::read(bytes).unwrap()
        else {
            panic!("{bytes:?}");
        };
        assert_eq!(got_id, Id::Number(id));
        acp::Answer::read_with_meta(acp::Method::Prompt, &val).unwrap()
    };

    // 1. usage_update notifications pass through (both with and without cost).
    let with_cost = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"usage_update","used":48210,"size":200000,"cost":{"amount":0.31,"currency":"USD"}}}}"#;
    assert_eq!(
        driver.harness_output(format!("{with_cost}\n").as_bytes()),
        [Out::Host(with_cost.as_bytes().to_vec())]
    );
    let without_cost = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"usage_update","used":1200,"size":200000}}}"#;
    assert_eq!(
        driver.harness_output(format!("{without_cost}\n").as_bytes()),
        [Out::Host(without_cost.as_bytes().to_vec())]
    );

    // 2. Inclusive `result.usage` maps into `_meta["ap/usage"]`, omitting zero
    // breakdown fields.
    let (answer, meta) = prompt_usage(
        &mut driver,
        10,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":100,"cachedReadTokens":40,"cachedWriteTokens":0,"outputTokens":25,"thoughtTokens":0,"totalTokens":125}}"#,
    );
    assert_eq!(
        answer,
        acp::Answer::Prompt {
            stop_reason: acp::StopReason::EndTurn
        }
    );
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(100),
            cached_read_tokens: Some(40),
            cached_write_tokens: None,
            output_tokens: Some(25),
            thought_tokens: None,
        })
    );

    // 3. Exclusive `result.usage` (such as OpenCode, where totalTokens equals
    // input + cachedRead + cachedWrite + output + thought) normalizes to
    // SPEC.md#ap-trace inclusive counts.
    let (_, meta) = prompt_usage(
        &mut driver,
        11,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":10,"cachedReadTokens":40,"cachedWriteTokens":5,"outputTokens":20,"thoughtTokens":8,"totalTokens":83}}"#,
    );
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(55),
            cached_read_tokens: Some(40),
            cached_write_tokens: Some(5),
            output_tokens: Some(28),
            thought_tokens: Some(8),
        })
    );

    // 4. Mixed inclusive input + exclusive output (e.g., Gemini/Antigravity)
    // normalizes outputTokens without double-counting cachedReadTokens.
    let (_, meta) = prompt_usage(
        &mut driver,
        12,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":100,"cachedReadTokens":40,"outputTokens":20,"thoughtTokens":40,"totalTokens":160}}"#,
    );
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(100),
            cached_read_tokens: Some(40),
            cached_write_tokens: None,
            output_tokens: Some(60),
            thought_tokens: Some(40),
        })
    );

    // The same with as many cached tokens as thought ones, whose total also
    // fits exclusive input + inclusive output, which no harness reports.
    let (_, meta) = prompt_usage(
        &mut driver,
        20,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":1000,"cachedReadTokens":200,"outputTokens":300,"thoughtTokens":200,"totalTokens":1500}}"#,
    );
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(1000),
            cached_read_tokens: Some(200),
            cached_write_tokens: None,
            output_tokens: Some(500),
            thought_tokens: Some(200),
        })
    );

    // Counts that are all 0 are no counts.
    let (_, meta) = prompt_usage(
        &mut driver,
        21,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":0,"outputTokens":0,"totalTokens":0}}"#,
    );
    assert_eq!(meta.usage, None);

    // 5. Without totalTokens, exclusive breakdowns smaller than the base count
    // still normalize so breakdowns never exceed their totals.
    let (_, meta) = prompt_usage(
        &mut driver,
        13,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":10,"cachedReadTokens":40,"outputTokens":5,"thoughtTokens":12}}"#,
    );
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(50),
            cached_read_tokens: Some(40),
            cached_write_tokens: None,
            output_tokens: Some(17),
            thought_tokens: Some(12),
        })
    );

    // 6. Overflowing input + output still answers the prompt without crashing
    // or dropping the turn answer (omitting `_meta["ap/usage"]`).
    let (answer, meta) = prompt_usage(
        &mut driver,
        14,
        r#"{"stopReason":"end_turn","usage":{"inputTokens":18446744073709551615,"outputTokens":1}}"#,
    );
    assert_eq!(
        answer,
        acp::Answer::Prompt {
            stop_reason: acp::StopReason::EndTurn
        }
    );
    assert_eq!(meta.usage, None);

    // 7. Existing `_meta["ap/usage"]` is preserved as-is.
    let (_, meta) = prompt_usage(
        &mut driver,
        15,
        r#"{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":12,"outputTokens":3,"totalTokens":15}}}"#,
    );
    assert_eq!(
        meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(12),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(3),
            thought_tokens: None,
        })
    );
}

#[test]
fn pass_through_authenticates_only_when_offered_or_requested_and_skips_unoffered_mode_or_options() {
    // Unoffered mode and unoffered config options are skipped, and a terminal
    // auth method is never sent to `authenticate`.
    let config = PassThroughConfig {
        auth_method: Some("terminal-login".to_owned()),
        mode: Some("auto".to_owned()),
        config_options: vec![
            ConfigSetting {
                key: ConfigKey::Id("missing".to_owned()),
                value: "x".to_owned(),
            },
            ConfigSetting {
                key: ConfigKey::Category("thought_level".to_owned()),
                value: "high".to_owned(),
            },
        ],
        reject_permissions: false,
        servers: None,
        signed_out_error: None,
    };
    let (mut driver, _) = PassThrough::new("/work", config);
    let sent = driver.harness_output(&result(
        0,
        r#"{"protocolVersion":1,"authMethods":[{"id":"terminal-login","name":"Login","type":"terminal"}]}"#,
    ));
    assert_eq!(
        sent.iter().map(line).collect::<Vec<_>>(),
        [Message::Request {
            id: Id::Number(1),
            request: Request::NewSession(acp::NewSession {
                cwd: "/work".to_owned(),
                mcp_servers: Vec::new(),
                additional_directories: Vec::new(),
                system_prompt: None,
                agent: None,
                network: Vec::new(),
                share: true,
            }),
        }]
    );
    // `modes` lacks `"auto"` and `configOptions` lacks both requested options,
    // so the session opens immediately without sending `set_mode` or
    // `set_config_option`.
    let sent = driver.harness_output(&result(
        1,
        r#"{"sessionId":"s","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]}}"#,
    ));
    assert_eq!(sent, []);
    assert_eq!(driver.host_ended(), [Out::End]);

    // When `initialize` advertises no auth methods, a `-32000` on `session/new`
    // triggers a single reactive `authenticate` and retries `session/new`.
    let config = PassThroughConfig {
        auth_method: Some("gemini-api-key".to_owned()),
        ..PassThroughConfig::default()
    };
    let (mut driver, _) = PassThrough::new("/work", config);
    let sent = driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert!(matches!(
        line(&sent[0]),
        Message::Request {
            id: Id::Number(1),
            request: Request::NewSession(_),
        }
    ));
    let auth_err =
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Authentication required"}}"#;
    let sent = driver.harness_output(&[&auth_err[..], b"\n"].concat());
    assert_eq!(
        sent.iter().map(line).collect::<Vec<_>>(),
        [Message::Request {
            id: Id::Number(2),
            request: Request::Authenticate {
                method_id: "gemini-api-key".to_owned(),
            },
        }]
    );
    let sent = driver.harness_output(&result(2, "{}"));
    assert!(matches!(
        line(&sent[0]),
        Message::Request {
            id: Id::Number(3),
            request: Request::NewSession(_),
        }
    ));
    assert_eq!(
        driver.harness_output(&result(3, r#"{"sessionId":"s"}"#)),
        []
    );
}

#[test]
fn pass_through_reports_auth_required_to_held_or_later_prompt_and_ends_session() {
    let auth_err =
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Authentication required"}}"#;
    let auth_line = [&auth_err[..], b"\n"].concat();

    // Prompt arrives before the AUTH_REQUIRED refusal.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    let sent = driver.harness_output(&auth_line);
    assert_eq!(sent.len(), 2, "{sent:?}");
    let Out::Host(response) = &sent[0] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        id: Id::Number(7),
        result: Err(error),
    } = acp::read(response).unwrap()
    else {
        panic!("{response:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(error.message, "Authentication required");
    assert!(matches!(&sent[1], Out::Failed(why) if why.contains("Authentication required")));

    // Prompt arrives after the AUTH_REQUIRED refusal.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.harness_output(&auth_line), []);
    let sent = driver.host_message(&prompt(9, "run", "hi"));
    assert_eq!(sent.len(), 2, "{sent:?}");
    let Out::Host(response) = &sent[0] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        id: Id::Number(9),
        result: Err(error),
    } = acp::read(response).unwrap()
    else {
        panic!("{response:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(error.message, "Authentication required");
    assert!(matches!(&sent[1], Out::Failed(why) if why.contains("Authentication required")));

    // Host closes without prompting after AUTH_REQUIRED.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.harness_output(&auth_line), []);
    let sent = driver.host_ended();
    assert!(matches!(&sent[..], [Out::Failed(why)] if why.contains("Authentication required")));

    // Harness exits while waiting for the first prompt after AUTH_REQUIRED.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.harness_output(&auth_line), []);
    let sent = driver.harness_ended();
    assert!(matches!(&sent[..], [Out::Failed(why)] if why.contains("Authentication required")));
    assert_eq!(driver.harness_ended(), []);

    // An oversized AUTH_REQUIRED error message still delivers AUTH_REQUIRED
    // (with a short fallback message) and fails the session.
    let long = "a".repeat(acp::MAX_MESSAGE - 80);
    let long_auth = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32000,\"message\":\"{long}\"}}}}\n"
    );
    let long_prompt = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"method\":\"session/prompt\",\"params\":{{\"sessionId\":\"ap\",\"prompt\":[]}}}}",
        "p".repeat(120)
    );
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.host_message(long_prompt.as_bytes()), []);
    let sent = driver.harness_output(long_auth.as_bytes());
    assert_eq!(sent.len(), 2, "{sent:?}");
    let Out::Host(answer) = &sent[0] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        result: Err(error), ..
    } = acp::read(answer).unwrap()
    else {
        panic!("{sent:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(error.message, "authentication required");
    assert!(matches!(&sent[1], Out::Failed(_)));

    // Same fallback when the prompt arrives after AUTH_REQUIRED.
    let (mut driver, _) = PassThrough::new("/work", PassThroughConfig::default());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.harness_output(long_auth.as_bytes()), []);
    let sent = driver.host_message(long_prompt.as_bytes());
    assert_eq!(sent.len(), 2, "{sent:?}");
    let Out::Host(answer) = &sent[0] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        result: Err(error), ..
    } = acp::read(answer).unwrap()
    else {
        panic!("{sent:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(error.message, "authentication required");
    assert!(matches!(&sent[1], Out::Failed(_)));
}

// spec(Sessions under OpenCode): OpenCode answers a prompt whose provider refuses the credentials with ACP's `auth_required` error, and goes on, so the OpenCode adapter ends the run then.
#[test]
fn pass_through_passes_auth_required_on_prompt_in_open_session() {
    let mut driver = opened();
    let sent = driver.host_message(&prompt(7, "run", "hi"));
    assert_eq!(sent.len(), 1, "{sent:?}");
    let auth_err = r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32000,"message":"Authentication required: provider authentication required","data":{}}}"#;
    let sent = driver.harness_output(format!("{auth_err}\n").as_bytes());
    let [Out::Host(response)] = &sent[..] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        id: Id::Number(7),
        result: Err(error),
    } = acp::read(response).unwrap()
    else {
        panic!("{response:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(
        error.message,
        "Authentication required: provider authentication required"
    );
}

// spec(Sessions under OpenCode): When no provider has credentials and OpenCode's free models are off, `opencode acp` refuses `session/new` with `CatalogNotReady` (`Internal error: No models are available`); the OpenCode adapter treats any `CatalogNotReady` on `session/new` when free models are off as `auth_required` so the session still reports that the agent isn't signed in.
#[test]
fn pass_through_treats_configured_signed_out_error_on_new_session_as_auth_required() {
    let config = || PassThroughConfig {
        signed_out_error: Some("CatalogNotReady".to_owned()),
        ..PassThroughConfig::default()
    };
    let catalog_err = br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"Internal error: No models are available","data":{"errorName":"CatalogNotReady"}}}"#;
    let catalog_line = [&catalog_err[..], b"\n"].concat();

    // Held prompt receives AUTH_REQUIRED and fails the session.
    let (mut driver, _) = PassThrough::new("/work", config());
    assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    let sent = driver.harness_output(&catalog_line);
    assert_eq!(sent.len(), 2, "{sent:?}");
    let Out::Host(response) = &sent[0] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        id: Id::Number(7),
        result: Err(error),
    } = acp::read(response).unwrap()
    else {
        panic!("{response:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(error.message, "Internal error: No models are available");
    assert!(matches!(&sent[1], Out::Failed(why) if why.contains("No models are available")));

    // Later prompt receives AUTH_REQUIRED and fails the session.
    let (mut driver, _) = PassThrough::new("/work", config());
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.harness_output(&catalog_line), []);
    let sent = driver.host_message(&prompt(9, "run", "hi"));
    assert_eq!(sent.len(), 2, "{sent:?}");
    let Out::Host(response) = &sent[0] else {
        panic!("{sent:?}");
    };
    let Message::Response {
        id: Id::Number(9),
        result: Err(error),
    } = acp::read(response).unwrap()
    else {
        panic!("{response:?}");
    };
    assert_eq!(error.code, Error::AUTH_REQUIRED);
    assert_eq!(error.message, "Internal error: No models are available");
    assert!(matches!(&sent[1], Out::Failed(why) if why.contains("No models are available")));

    // A different errorName, missing data, or an unconfigured driver fails
    // directly without AUTH_REQUIRED.
    let other_err =
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603,\"message\":\"boom\",\"data\":{\"errorName\":\"Other\"}}}\n";
    let plain_err =
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603,\"message\":\"boom\"}}\n";
    for (cfg, line) in [
        (config(), &other_err[..]),
        (config(), &plain_err[..]),
        (PassThroughConfig::default(), &catalog_line[..]),
    ] {
        let (mut driver, _) = PassThrough::new("/work", cfg);
        assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
        driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
        let sent = driver.harness_output(line);
        assert!(
            matches!(&sent[..], [Out::Failed(_)]),
            "expected direct Out::Failed without AUTH_REQUIRED, got {sent:?}"
        );
    }
}

#[test]
fn pass_through_rejects_permissions_internally_when_configured() {
    let config = PassThroughConfig {
        reject_permissions: true,
        ..PassThroughConfig::default()
    };
    let (mut driver, _) = PassThrough::new("/work", config);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    driver.harness_output(&result(1, r#"{"sessionId":"harness"}"#));
    let ask = r#"{"jsonrpc":"2.0","id":"q1","method":"session/request_permission","params":{"sessionId":"harness","toolCall":{"toolCallId":"c1"},"options":[{"optionId":"yes","name":"Allow","kind":"allow_once"},{"optionId":"deny-once","name":"Reject","kind":"reject_once"}]}}"#;
    let sent = driver.harness_output(format!("{ask}\n").as_bytes());
    assert_eq!(sent.len(), 1, "{sent:?}");
    let Message::Response {
        id: Id::String(id),
        result: Ok(result),
    } = line(&sent[0])
    else {
        panic!("{sent:?}");
    };
    assert_eq!(id, "q1");
    assert_eq!(
        acp::Answer::read(acp::Method::RequestPermission, &result).unwrap(),
        acp::Answer::RequestPermission(acp::Outcome::Selected("deny-once".to_owned()))
    );
}

// spec(MCP under Antigravity): In an Antigravity session, the first prompt sees every server in that file that starts within 15 seconds of Antigravity opening its session, because `ap` holds the prompt until Antigravity lists each server's tools in `~/.gemini/antigravity-cli/mcp`.
#[test]
fn pass_through_opens_the_session_once_the_harness_s_servers_start() {
    let servers = Servers {
        config: "/config".to_owned(),
        started: "/started".to_owned(),
    };
    let config = PassThroughConfig {
        servers: Some(servers.clone()),
        ..PassThroughConfig::default()
    };
    let (mut driver, _) = PassThrough::new("/work", config);
    // Before the session opens, the end of the wait changes nothing.
    assert_eq!(driver.servers_started(), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(driver.host_message(&prompt(7, "run", "hi")), []);
    assert_eq!(driver.host_ended(), []);
    let session = r#"{"sessionId":"harness","configOptions":[{"id":"model","name":"Model","category":"model","type":"select","currentValue":"m","options":[{"value":"m","name":"M"}]}]}"#;
    let sent = driver.harness_output(&result(1, session));
    assert_eq!(sent, [Out::Await(servers)]);
    // What the host sends meanwhile still waits.
    assert_eq!(driver.host_message(&prompt(8, "run", "next")), []);
    // The model comes before the prompts, in their order, and then the end
    // of the harness's input.
    let sent = driver.servers_started();
    let [Out::Model(model), first, second, Out::End] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(model, "m");
    for (out, id) in [(first, 7), (second, 8)] {
        let Message::Request {
            id: got,
            request: Request::Prompt { session_id, .. },
        } = line(out)
        else {
            panic!("{out:?}");
        };
        assert_eq!((got, session_id.as_str()), (Id::Number(id), "harness"));
    }
    assert_eq!(driver.servers_started(), []);
}

// spec(ap acp across harnesses): Once Antigravity or OpenCode has started its session, the commands that it lists reach the client at once, as `available_commands_update`, whether or not the client has sent a prompt.
#[test]
fn the_host_gets_an_update_at_once_from_when_the_harness_answers_session_new() {
    let config = PassThroughConfig {
        mode: Some("auto".to_owned()),
        config_options: vec![ConfigSetting {
            key: ConfigKey::Id("effort".to_owned()),
            value: "high".to_owned(),
        }],
        servers: Some(Servers {
            config: "/config".to_owned(),
            started: "/started".to_owned(),
        }),
        ..PassThroughConfig::default()
    };
    let (mut driver, _) = PassThrough::new("/work", config);
    let updates = [
        r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"plan","description":"Plan first","input":{"hint":"what to plan"}}]}"#,
        r#"{"sessionUpdate":"usage_update","used":0,"size":200000}"#,
    ]
    .map(|update| format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"harness","update":{update}}}}}"#));
    let says = |driver: &mut PassThrough| {
        driver.harness_output(format!("{}\n", updates.join("\n")).as_bytes())
    };
    let passed = updates
        .each_ref()
        .map(|update| Out::Host(update.as_bytes().to_vec()));

    // Until then, no session is there for an update to be about.
    assert_eq!(says(&mut driver), []);
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    assert_eq!(says(&mut driver), []);
    // From then on, one comes through while the driver sets the mode, sets an
    // option, and waits for the servers, and once the session is open.
    driver.harness_output(&result(
        1,
        r#"{"sessionId":"harness","modes":{"currentModeId":"ask","availableModes":[{"id":"ask","name":"Ask"},{"id":"auto","name":"Auto"}]},"configOptions":[{"id":"effort","name":"Effort","type":"select","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}"#,
    ));
    assert_eq!(says(&mut driver), passed);
    driver.harness_output(&result(2, "{}"));
    assert_eq!(says(&mut driver), passed);
    let sent = driver.harness_output(&result(3, r#"{"configOptions":[]}"#));
    assert!(matches!(sent[..], [Out::Await(_)]), "{sent:?}");
    assert_eq!(says(&mut driver), passed);
    assert_eq!(driver.servers_started(), []);
    assert_eq!(says(&mut driver), passed);
}

#[test]
fn server_names_are_the_keys_of_mcp_servers_that_name_a_directory() {
    let config = br#"{"mcpServers": {"notes": {}, "a.b:c-d_e": {}, "": {}, ".": {}, "..": {}, "x/y": {}, "/x": {}, "x/../y": {}, "ap": {"serverUrl": "u"}}}"#;
    assert_eq!(
        session::server_names(config, None),
        ["notes", "a.b:c-d_e", "x/y", "ap"]
    );
    for config in [
        &b"not json"[..],
        br#"{"mcpServers": []}"#,
        br#"{"servers": {"notes": {}}}"#,
        b"\xff",
    ] {
        assert_eq!(session::server_names(config, None), Vec::<String>::new());
    }
}

#[test]
fn a_plugin_s_server_names_start_with_the_plugin_s_as_antigravity_writes_it() {
    // Each is a directory that Antigravity 1.5.30 made for that plugin's
    // server.
    for (plugin, server, made) in [
        ("UP-lo_w9", "S.t \u{e9}@+", "UP-lo_w9_S.t \u{e9}@+"),
        ("a..b", "s", "a__b_s"),
        ("@x:y", "s", "_x_y_s"),
        ("\u{e9}-\u{fc}", "s", "_-__s"),
        ("\u{65e5}\u{672c}", "s", "___s"),
        ("\u{1f600}e", "s", "_e_s"),
        ("on", "io.github.acme/notes", "on_io.github.acme/notes"),
    ] {
        let config = format!(r#"{{"mcpServers": {{"{server}": {{}}}}}}"#);
        assert_eq!(
            session::server_names(config.as_bytes(), Some(plugin)),
            [made]
        );
    }
}

#[test]
fn a_project_plugin_s_server_starts_as_antigravity_starts_it() {
    // What Antigravity 1.5.30 gave each server of a plugin in the project's
    // `.agents/plugins`: its directory, `PLUGIN_ROOT`, and no data directory.
    let config = br#"{"mcpServers": {
        "bare": {"command": "./run.sh"},
        "full": {"command": "${PLUGIN_ROOT}/x", "args": ["${PLUGIN_ROOT}/a", "[${PLUGIN_DATA}]", "${HOME}"],
            "cwd": "sub", "env": {"A": "${PLUGIN_ROOT}", "PLUGIN_ROOT": "mine"}, "timeoutSeconds": 5},
        "up": {"command": "x", "cwd": "${PLUGIN_ROOT}/../.."},
        "away": {"command": "x", "cwd": "/usr"},
        "data": {"command": "x", "cwd": "${PLUGIN_DATA}"},
        "web": {"serverUrl": "https://a.example/${PLUGIN_ROOT}"}, "": {"command": "x"},
        "null": {"command": "x", "cwd": null, "env": null},
        "was": {"command": "x", "command": null, "serverUrl": "https://a.example"},
        "odd": {"command": "x", "args": "a", "cwd": 5, "env": "A=1"}}}"#;
    let servers = plugin_servers(config, Format::Antigravity);
    let expected = [
        ("my_kit_bare", r#"{"command":"./run.sh","cwd":"/p/k","env":{"PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_full", r#"{"command":"${PLUGIN_ROOT}/x","args":["/p/k/a","[]","${HOME}"],"timeoutSeconds":5,"cwd":"/p/k/sub","env":{"A":"/p/k","PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_up", r#"{"command":"x","cwd":"/p/k/../..","env":{"PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_away", r#"{"command":"x","cwd":"/usr","env":{"PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_data", r#"{"command":"x","cwd":"/p/k/","env":{"PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_web", r#"{"serverUrl":"https://a.example/${PLUGIN_ROOT}"}"#),
        ("my_kit_", r#"{"command":"x","cwd":"/p/k","env":{"PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_null", r#"{"command":"x","cwd":"/p/k","env":{"PLUGIN_ROOT":"/p/k"}}"#),
        ("my_kit_was", r#"{"serverUrl":"https://a.example"}"#),
        // Antigravity doesn't start `odd`.
    ]
    .map(|(name, server)| (name.to_owned(), server.to_owned()));
    assert_eq!(servers, expected);
}

/// The servers of `config`, the file of `format` of the plugin `my.kit` at
/// `/p/k`, by name, each as JSON.
fn plugin_servers(config: &[u8], format: Format) -> Vec<(String, String)> {
    session::project_plugin_servers(config, format, "my.kit", "/p/k")
        .into_iter()
        .map(|(name, server)| (name, json::text(&server, json::Layout::Compact)))
        .collect()
}

// spec(MCP under Antigravity): It lists no server there that Antigravity wouldn't start, such as one whose `type` is neither `stdio` nor `streamable-http`, a `stdio` one whose `command` is neither a name nor a path that starts with `./` and stays in the plugin, a `streamable-http` one with no `url`, or one with a value of the wrong type in a key that Antigravity reads.
#[test]
fn an_agent_plugins_server_starts_as_antigravity_starts_it() {
    // Each server that Antigravity 1.5.30 started from the `mcp.json` of a
    // plugin in the project's `.agents/plugins`, and how.
    for (server, started) in [
        (
            r#"{"type": "stdio", "command": "x"}"#,
            r#"{"command":"x","cwd":"/p/k","env":{"PLUGIN_ROOT":"/p/k"}}"#,
        ),
        (
            r#"{"type": "stdio", "command": ".//bin/./../run.sh", "args": ["${PLUGIN_ROOT}", "[${PLUGIN_DATA}]", "${HOME}", null],
            "cwd": "./sub", "env": {"A": "${PLUGIN_ROOT}", "B": null, "PLUGIN_ROOT": "mine"}}"#,
            r#"{"command":"/p/k/run.sh","args":["/p/k","[]","${HOME}",null],"cwd":"/p/k/./sub","env":{"A":"/p/k","B":null,"PLUGIN_ROOT":"/p/k"}}"#,
        ),
        // It reads no key but its own, and only those of the `type`.
        (
            r#"{"type": "stdio", "command": "x", "url": "https://a.example", "headers": {}, "serverUrl": 5, "disabled": true, "timeoutSeconds": "x"}"#,
            r#"{"command":"x","cwd":"/p/k","env":{"PLUGIN_ROOT":"/p/k"}}"#,
        ),
        (
            r#"{"type": "streamable-http", "url": "https://a.example/${PLUGIN_ROOT}", "headers": {"A": "${PLUGIN_ROOT}"}, "command": "/x", "cwd": "x", "disabled": true}"#,
            r#"{"serverUrl":"https://a.example/${PLUGIN_ROOT}","headers":{"A":"${PLUGIN_ROOT}"}}"#,
        ),
        // A `null` is no value.
        (
            r#"{"type": "stdio", "command": "x", "args": null, "env": null, "cwd": null, "url": null, "headers": null}"#,
            r#"{"command":"x","cwd":"/p/k","env":{"PLUGIN_ROOT":"/p/k"}}"#,
        ),
        (
            r#"{"type": "streamable-http", "url": "https://a.example", "headers": null}"#,
            r#"{"serverUrl":"https://a.example"}"#,
        ),
    ] {
        // One that it doesn't start hides no other.
        let config = format!(r#"{{"mcpServers": {{"odd": 5, "jot": {server}}}}}"#);
        let servers = plugin_servers(config.as_bytes(), Format::AgentPlugins);
        assert_eq!(
            servers,
            [("my_kit_jot".to_owned(), started.to_owned())],
            "{server}"
        );
    }
    // And each that it didn't start.
    for server in [
        "null",
        "[]",
        "{}",
        r#"{"command": "x"}"#,
        r#"{"type": null, "command": "x"}"#,
        r#"{"type": "STDIO", "command": "x"}"#,
        r#"{"type": "stdio"}"#,
        r#"{"type": "stdio", "command": ""}"#,
        r#"{"type": "stdio", "command": "/bin/x"}"#,
        r#"{"type": "stdio", "command": "bin/x"}"#,
        r#"{"type": "stdio", "command": "../k/x"}"#,
        r#"{"type": "stdio", "command": "./../k/x"}"#,
        r#"{"type": "stdio", "command": "${PLUGIN_ROOT}/x"}"#,
        r#"{"type": "stdio", "command": 5}"#,
        r#"{"type": "stdio", "command": "x", "args": "a"}"#,
        r#"{"type": "stdio", "command": "x", "args": [5]}"#,
        r#"{"type": "stdio", "command": "x", "cwd": 5}"#,
        r#"{"type": "stdio", "command": "x", "env": "A=1"}"#,
        r#"{"type": "stdio", "command": "x", "env": {"A": 5}}"#,
        r#"{"type": "stdio", "command": "x", "url": 5}"#,
        r#"{"type": "stdio", "command": "x", "headers": "A"}"#,
        r#"{"type": "stdio", "url": "https://a.example"}"#,
        r#"{"type": "streamable-http", "command": "x"}"#,
        r#"{"type": "streamable-http", "url": ""}"#,
        r#"{"type": "streamable-http", "serverUrl": "https://a.example"}"#,
        r#"{"type": "streamable-http", "url": "https://a.example", "headers": {"A": 5}}"#,
        r#"{"type": "streamable-http", "url": "https://a.example", "args": "a"}"#,
        r#"{"type": "http", "url": "https://a.example"}"#,
        r#"{"type": "sse", "url": "https://a.example"}"#,
    ] {
        let config = format!(r#"{{"mcpServers": {{"jot": {server}}}}}"#);
        assert_eq!(
            plugin_servers(config.as_bytes(), Format::AgentPlugins),
            [],
            "{server}"
        );
    }
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` reads the servers of an MCP file with `//` or `/* */` comments, with a comma after the last entry of an object or an array, or with a byte order mark, and reads such a manifest of a project's plugin, because Antigravity does.
// spec(MCP under Antigravity): It lists none from a file that ends in a `//` comment with no newline, or from an `mcp.json` with a byte order mark, because Antigravity starts none of those.
#[test]
fn a_file_with_comments_reads_as_antigravity_reads_it() {
    // Whether Antigravity 1.5.30 started the server of each file, with `@`
    // for the server.
    for (config, starts) in [
        ("// a\n{\"mcpServers\": {@}}", true),
        ("{// a\r\n\"mcpServers\": {@}}", true),
        (
            "/**/{/* \" */\"mcpServers\"/*/ */:/*\n*/{/***/@/* // */}/**/}/* a */",
            true,
        ),
        ("{// */ \"\n\"mcpServers\": {@}}// a\n", true),
        (r#"{"mcpServers": {@,}}"#, true),
        ("{\"mcpServers\": {@, // a\n /* b */ }\n,}", true),
        (
            r#"{"mcpServers": {@}, "a": [1,], "b": [/**/], "c": 1/**/}"#,
            true,
        ),
        (
            r#"{"a": "\"/*", "mcpServers": {@}, "b": "// , ] */"}"#,
            true,
        ),
        ("{\"mcpServers\": {@}}// a", false),
        ("{\"mcpServers\": {@}}// a\r", false),
        ("{// a\r\"mcpServers\": {@}}", false),
        (r#"{"mcpServers": {@}}/* a"#, false),
        (r#"/* a /* b */ */{"mcpServers": {@}}"#, false),
        (r#"{"mcpServers": {@}}/"#, false),
        ("# a\n{\"mcpServers\": {@}}", false),
        (r#"{"mcpServers": {@,,}}"#, false),
        (r#"{"mcpServers": {@,/**/,}}"#, false),
        (r#"{,"mcpServers": {@}}"#, false),
        (r#"{"mcpServers": {@}},"#, false),
        (r#"{"mcpServers": {@}, "a": {,}}"#, false),
        (r#"{"mcpServers": {@}, "a": [/**/,]}"#, false),
        (r#"{"mcpServers": {@}, "a": tr/**/ue}"#, false),
        ("// a\n", false),
    ] {
        let config = config.replace('@', r#""jot": {"type": "stdio", "command": "x",}"#);
        let names: &[&str] = if starts { &["jot"] } else { &[] };
        assert_eq!(
            session::server_names(config.as_bytes(), None),
            names,
            "{config}"
        );
        for format in [Format::Antigravity, Format::AgentPlugins] {
            let servers = plugin_servers(config.as_bytes(), format);
            assert_eq!(!servers.is_empty(), starts, "{format:?}: {config}");
        }
    }
    assert_eq!(
        session::server_names(b"/*\xff*/{\"mcpServers\": {\"jot\": {}}}", None),
        [""; 0]
    );
    let marked = "\u{feff}{\"mcpServers\": {\"jot\": {\"type\": \"stdio\", \"command\": \"x\"}}}";
    assert_eq!(session::server_names(marked.as_bytes(), None), ["jot"]);
    assert_eq!(plugin_servers(marked.as_bytes(), Format::AgentPlugins), []);
    for (manifest, loads) in [
        ("// a\n{\"name\": \"kit\",/* b */}", true),
        ("\u{feff}{\"name\": \"kit\"}", true),
        ("{\"name\": \"kit\"}// a", false),
    ] {
        let plugin = session::project_plugin(manifest.as_bytes(), "folder");
        assert_eq!(
            plugin.is_some_and(|plugin| plugin.name == "kit"),
            loads,
            "{manifest}"
        );
    }
    // The project's servers go beside those of such a file, and into one whose
    // own a `null` clears.
    let cleared = br#"{"mcpServers": {"notes": {}}, "mcpServers": null}"#;
    let jot = vec![("jot".to_owned(), Value::Object(Vec::new()))];
    let with = session::with_servers(cleared, jot).unwrap();
    assert_eq!(session::server_names(&with, None), ["jot"]);
    let config = b"{\"MCPSERVERS\": {\"notes\": {},}, // a\n}";
    let with =
        session::with_servers(config, vec![("jot".to_owned(), Value::Object(Vec::new()))]).unwrap();
    assert_eq!(session::server_names(&with, None), ["notes", "jot"]);
}

// spec(MCP under Antigravity): In an Antigravity session, a key of an MCP file counts in any case, such as `Command`, and of a server or a key given twice, the last counts.
// spec(MCP under Antigravity): Where both values of the key are objects, such as two of `mcpServers` or `env`, the members of both count.
#[test]
fn a_repeated_key_and_one_in_another_case_count_as_antigravity_counts_them() {
    // What Antigravity 1.5.30 started for each server of a plugin in the
    // project's `.agents/plugins`, from its `mcp_config.json` and its
    // `mcp.json`, by its command, directory, and environment.
    const NONE: Option<(&str, &str, &str)> = None;
    for (server, antigravity, agent_plugins) in [
        (
            r#""TYPE": "stdio", "COMMAND": "x", "Cwd": "/a", "ENV": {"A": "1"}"#,
            Some(("x", "/a", r#""A":"1","#)),
            Some(("x", "/a", r#""A":"1","#)),
        ),
        (
            r#""type": "stdio", "Command": "no", "command": "no", "COMMAND": "x""#,
            Some(("x", "/p/k", "")),
            Some(("x", "/p/k", "")),
        ),
        (
            r#""type": "stdio", "command": "x", "env": {"A": "1"}, "Env": {"B": "2"}"#,
            Some(("x", "/p/k", r#""A":"1","B":"2","#)),
            Some(("x", "/p/k", r#""A":"1","B":"2","#)),
        ),
        (
            r#""type": "stdio", "command": "x", "env": {"A": "1"}, "env": null, "cwd": null, "cwd": "/a""#,
            Some(("x", "/a", "")),
            Some(("x", "/a", "")),
        ),
        // A `null` leaves a string as it was in an `mcp.json` only.
        (
            r#""type": "stdio", "command": "x", "cwd": "/a", "cwd": null"#,
            Some(("x", "/p/k", "")),
            Some(("x", "/a", "")),
        ),
        (
            r#""type": "stdio", "command": 5, "command": "x""#,
            NONE,
            NONE,
        ),
        // Of a variable given twice, the last counts.
        (
            r#""type": "stdio", "command": "x", "env": {"A": "0", "A": "1"}, "Env": {"A": "2"}"#,
            Some(("x", "/p/k", r#""A":"2","#)),
            Some(("x", "/p/k", r#""A":"2","#)),
        ),
        // A value of the wrong type counts, whatever comes after it.
        (
            r#""type": "stdio", "command": "x", "cwd": 5, "cwd": null"#,
            NONE,
            NONE,
        ),
        (
            r#""type": "stdio", "command": "x", "args": [5], "args": ["a"]"#,
            NONE,
            NONE,
        ),
        (
            r#""type": "stdio", "command": "x", "env": {"A": 5, "A": "1"}"#,
            NONE,
            NONE,
        ),
        // Each file has keys of its own.
        (
            r#""type": 5, "type": "stdio", "command": "x""#,
            Some(("x", "/p/k", "")),
            NONE,
        ),
        (
            r#""type": "stdio", "command": "x", "disabled": 5, "disabled": false"#,
            NONE,
            Some(("x", "/p/k", "")),
        ),
    ] {
        let config = format!(r#"{{"mcpServers": {{"jot": {{{server}}}}}}}"#);
        for (format, started) in [
            (Format::Antigravity, antigravity),
            (Format::AgentPlugins, agent_plugins),
        ] {
            let servers = session::project_plugin_servers(config.as_bytes(), format, "kit", "/p/k");
            let found = servers.first().map(|(_, server)| {
                let text = |key| server.get(key).and_then(Value::as_str).unwrap().to_owned();
                let env = json::text(server.get("env").unwrap(), json::Layout::Compact);
                (text("command"), text("cwd"), env)
            });
            let started = started.map(|(command, cwd, env)| {
                let env = format!(r#"{{{env}"PLUGIN_ROOT":"/p/k"}}"#);
                (command.to_owned(), cwd.to_owned(), env)
            });
            assert_eq!(found, started, "{format:?}: {server}");
        }
    }
    // The servers whose tools it offered from each `mcp_config.json`, with a
    // command in each.
    for (config, offered) in [
        (
            r#"{"mcpServers": {"a": {}}, "MCPservers": {"b": {}}}"#,
            &["a", "b"][..],
        ),
        (r#"{"mcpServers": {"a": {}}, "mcpServers": null}"#, &[]),
        (r#"{"mcpServers": null, "mcpServers": {"a": {}}}"#, &["a"]),
        (r#"{"mcpServers": {"a": {}}, "mcpServers": 5}"#, &[]),
        (r#"{"mcpServers": {"a": {}, "A": {}}}"#, &["a", "A"]),
        (r#"{"mcpServers": {"a": {}, "a": {"disabled": true}}}"#, &[]),
        (
            r#"{"mcpServers": {"a": {"disabled": true}}, "mcpServers": {"a": {}}}"#,
            &["a"],
        ),
        (r#"{"mcpServers": {"a": {"Disabled": true}}}"#, &[]),
        (
            r#"{"mcpServers": {"a": {"disabled": true, "disabled": null}}}"#,
            &["a"],
        ),
        (
            r#"{"mcpServers": {"a": {"disabled": false, "DISABLED": true}}}"#,
            &[],
        ),
    ] {
        let servers = session::named_servers(config.as_bytes(), None);
        let found: Vec<&str> = (servers.iter())
            .filter(|(_, server)| session::server_offered(server))
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(found, offered, "{config}");
    }
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` lists no server of an `mcp_config.json` whose `command`, `args`, `env`, `cwd`, `url`, `serverUrl`, `headers`, `disabled`, `enabledTools`, `disabledTools`, or `timeoutSeconds` has a value of the wrong type, because Antigravity doesn't start it.
#[test]
fn a_server_with_a_value_of_the_wrong_type_is_not_listed() {
    // Whether Antigravity 1.5.30 started a server with each of these beside its
    // command.
    for (member, starts) in [
        (r#""COMMAND": 5"#, false),
        (r#""args": {}"#, false),
        (r#""args": [null]"#, true),
        (r#""cwd": {}"#, false),
        (r#""env": 5"#, false),
        (r#""env": {"A": 5}"#, false),
        (r#""env": {"A": null}"#, true),
        (r#""url": {}"#, false),
        (r#""serverUrl": {}"#, false),
        (r#""headers": 5"#, false),
        (r#""headers": {"A": 5}"#, false),
        (r#""disabled": {}"#, false),
        (r#""enabledTools": 5"#, false),
        (r#""disabledTools": 5"#, false),
        (r#""disabledTools": [5]"#, false),
        (r#""disabledTools": [null]"#, true),
        (r#""timeoutSeconds": "5""#, false),
        (r#""timeoutSeconds": 1.5"#, false),
        (r#""timeoutSeconds": 9223372036854775808"#, false),
        (r#""timeoutSeconds": -5"#, true),
        // It reads none of these.
        (r#""type": {}"#, true),
        (r#""httpUrl": {}"#, true),
        (r#""timeout": {}"#, true),
    ] {
        let config = format!(
            r#"{{"mcpServers": {{"odd": {{"command": "x", {member}}}, "null": null, "jot": {{}}}}}}"#
        );
        let names: &[&str] = if starts { &["odd", "jot"] } else { &["jot"] };
        assert_eq!(
            session::server_names(config.as_bytes(), None),
            names,
            "{member}"
        );
    }
    // A repeated address counts as any key does.
    let config =
        br#"{"mcpServers": {"jot": {"url": "https://a.example", "URL": "https://b.example"}}}"#;
    let servers = session::named_servers(config, None);
    let url = servers[0].1.get("url").and_then(Value::as_str);
    assert_eq!(url, Some("https://b.example"));
}

// spec(MCP under Antigravity): It lists none from one whose `$schema` is neither a string nor `null`, or is any Agent Plugins schema but that of an `mcp.json` in 1.0.0.
#[test]
fn antigravity_reads_an_mcp_json_of_the_plugin_s_agent_plugins_version() {
    use extensions::mcp::SCHEMA;
    let string = |schema: &str| format!(r#""$schema": "{schema}","#);
    for (schema, read) in [
        (String::new(), true),
        (r#""$schema": null,"#.to_owned(), true),
        (r#""$schema": 5,"#.to_owned(), false),
        (r#""$schema": 5, "$schema": null,"#.to_owned(), false),
        (string(""), true),
        (string(SCHEMA), true),
        (string("https://example.com/mcp.json"), true),
        (
            string(&SCHEMA.replace("https:", "http:").replace("1.0.0", "1.1.0")),
            true,
        ),
        (string(&SCHEMA.replace("1.0.0", "1.1.0")), false),
        (string(extensions::plugin::SCHEMA), false),
    ] {
        let config =
            format!(r#"{{{schema} "mcpServers": {{"jot": {{"type": "stdio", "command": "x"}}}}}}"#);
        let servers = plugin_servers(config.as_bytes(), Format::AgentPlugins);
        assert_eq!(!servers.is_empty(), read, "{schema}");
    }
}

#[test]
fn antigravity_loads_a_plugin_whose_manifest_it_reads_and_that_is_not_disabled() {
    use extensions::plugin::{ANTIGRAVITY_SCHEMA, SCHEMA};
    let loaded = |manifest: &str| session::project_plugin(manifest.as_bytes(), "folder");
    for (manifest, name) in [
        (r#"{"name": "k"}"#, Some("k")),
        ("{}", Some("folder")),
        (r#"{"name": ""}"#, Some("folder")),
        (r#"{"name": null}"#, Some("folder")),
        (r#"{"name": 5}"#, None),
        (r#"{"disabled": false}"#, Some("folder")),
        (r#"{"disabled": null}"#, Some("folder")),
        (r#"{"disabled": true}"#, None),
        ("[]", None),
        ("{", None),
    ] {
        let found = loaded(manifest).map(|plugin| plugin.name);
        assert_eq!(found.as_deref(), name, "{manifest}");
    }
    // Whether it loads one with this `$schema`, and where its servers are.
    for (schema, servers) in [
        (ANTIGRAVITY_SCHEMA, Some(Format::Antigravity)),
        ("https://example.com/plugin.json", Some(Format::Antigravity)),
        (SCHEMA, Some(Format::AgentPlugins)),
        (&SCHEMA.replace("1.0.0", "1.1.0"), None),
    ] {
        let manifest = format!(r#"{{"$schema": "{schema}"}}"#);
        let found = loaded(&manifest).map(|plugin| plugin.servers);
        assert_eq!(found, servers, "{schema}");
    }
}

// spec(MCP under Antigravity): Antigravity sorts these paths as a `file` URL has them, with `%20` for a space, so `/srv/a b/.agents` comes before `/srv/a-b/.agents`, which comes before `/srv/a/.agents`.
#[test]
fn paths_sort_as_antigravity_sorts_them() {
    // The order that Antigravity 1.5.30 ran servers of the same name in, from
    // directories whose names differ in this character.
    let observed = "$ !\"#%'()*<>?[\\]^`{|}é日&+,-.0:;=@A_a~";
    let paths = observed.chars().map(|c| format!("/srv/q{c}z/.agents"));
    let paths: Vec<String> = paths.collect();
    let mut sorted = paths.clone();
    sorted.sort();
    assert_ne!(sorted, paths);
    sorted.sort_by_key(|path| session::url_order(path.as_bytes()));
    assert_eq!(sorted, paths);
    let slash = ["/srv/a b/.agents", "/srv/a-b/.agents", "/srv/a/.agents"];
    assert!(slash.is_sorted_by_key(|path| session::url_order(path.as_bytes())));
}

#[test]
fn only_a_plugin_whose_enabled_is_false_is_off() {
    let config = br#"{"plugins": {"off": {"enabled": false}, "on": {"enabled": true},
        "text": {"enabled": "false"}, "zero": {"enabled": 0}, "none": {}, "odd": false}}"#;
    assert_eq!(session::plugins_off(config), ["off"]);
    assert_eq!(session::plugins_off(b"{}"), Vec::<String>::new());
}

// spec(ap acp under Antigravity): Antigravity writes the question of its `ask_question` tool as text in the turn, which then ends, and the next prompt answers it.
#[test]
fn pass_through_offers_no_forms_forwards_question_text_and_next_prompt() {
    // Real Antigravity proves `ask_question`'s behavior in T2. This checks the
    // pass-through driver's part: `initialize` advertises no form or
    // elicitation capabilities, and the question's text, turn end, and
    // follow-up prompt pass through cleanly.
    let (mut driver, sent) = PassThrough::new("/work", PassThroughConfig::default());
    let [Out::Harness(init_line)] = &sent[..] else {
        panic!("{sent:?}");
    };
    let init_text = std::str::from_utf8(init_line).unwrap();
    assert!(
        !init_text.contains("clientCapabilities"),
        "pass-through must not advertise form or elicitation capabilities: {init_text}"
    );
    driver.harness_output(&result(0, r#"{"protocolVersion":1}"#));
    driver.harness_output(&result(1, r#"{"sessionId":"harness"}"#));

    // Turn 1: harness writes the question as agent text and ends the turn.
    let sent = driver.host_message(&prompt(10, "run", "Ask me which format to use."));
    assert_eq!(sent.len(), 1, "{sent:?}");
    let question_chunk = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"\nWhich format?\n- [1] JSON\n- [2] CSV\n"}}}}"#;
    let turn1_end = result(10, r#"{"stopReason":"end_turn"}"#);
    let mut turn1_out = format!("{question_chunk}\n").into_bytes();
    turn1_out.extend_from_slice(&turn1_end);
    assert_eq!(
        driver.harness_output(&turn1_out),
        [
            Out::Host(question_chunk.as_bytes().to_vec()),
            Out::Host(turn1_end[..turn1_end.len() - 1].to_vec()),
        ]
    );

    // Turn 2: host sends the answer as the next prompt, which reaches the
    // harness under its session ID and returns the final reply.
    let sent = driver.host_message(&prompt(11, "run", "Use CSV."));
    assert_eq!(
        sent.iter().map(line).collect::<Vec<_>>(),
        [Message::Request {
            id: Id::Number(11),
            request: Request::Prompt {
                session_id: "harness".to_owned(),
                prompt: vec![Content::Text("Use CSV.".to_owned())],
            },
        }]
    );
    let reply_chunk = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"harness","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}"#;
    let turn2_end = result(11, r#"{"stopReason":"end_turn"}"#);
    let mut turn2_out = format!("{reply_chunk}\n").into_bytes();
    turn2_out.extend_from_slice(&turn2_end);
    assert_eq!(
        driver.harness_output(&turn2_out),
        [
            Out::Host(reply_chunk.as_bytes().to_vec()),
            Out::Host(turn2_end[..turn2_end.len() - 1].to_vec()),
        ]
    );
}

#[cfg(target_os = "linux")]
#[path = "../../t1/src/guest_binary.rs"]
#[allow(dead_code, reason = "the checks here build only the fake harness")]
mod guest_binary;
#[cfg(target_os = "linux")]
#[path = "../../t1/src/target.rs"]
mod target;

/// The guest agent runs the fake harness, which `t1` builds for the guest,
/// since only the harness's own package can name its binary, and `t1`
/// depends on this one.
#[cfg(target_os = "linux")]
mod harness {
    use acp::{
        Answer, Content, Id, Message, Notification, Outcome, Request, SessionUpdate, ToolContent,
        Value,
    };
    use guest::agent::{self, Split};
    use guest::protocol::{
        ConfigKey, ConfigSetting, Driver, MAX_BODY, PassThroughConfig, ProtocolError, Servers,
        ToGuest, ToHost,
    };
    use std::fs;
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::panic;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    /// A guard against a hang, far past the slowest run.
    const HANG: Duration = Duration::from_secs(60);

    /// Tests run on threads of one process, and a running session reaps any
    /// child of it, a build's too, so they take turns, each with the fake
    /// harness.
    fn turn() -> (MutexGuard<'static, ()>, PathBuf) {
        static TURN: Mutex<()> = Mutex::new(());
        let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        (turn, super::guest_binary::fake_harness())
    }

    /// The guest's end of the channel.
    struct Guest(UnixStream);

    impl Read for Guest {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Write for Guest {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Split for Guest {
        fn split_reader(&mut self) -> io::Result<Box<dyn Read + Send>> {
            Ok(Box::new(self.0.try_clone()?))
        }
    }

    /// The host's end, while the guest agent runs a session of the fake
    /// harness.
    struct Host {
        channel: UnixStream,
        reports: Receiver<ToHost>,
        guest: Option<JoinHandle<Result<(), ProtocolError>>>,
        sent: i64,
    }

    impl Host {
        /// Runs a session of the harness at `harness` in `directory`, as the
        /// adapter whose harness `driver` drives starts its harness in its
        /// structured mode: Claude Code's, or else Codex's.
        fn start(harness: &Path, directory: &Path, driver: Driver) -> Host {
            Host::start_with_env(harness, directory, driver, &[])
        }

        fn start_with_env(
            harness: &Path,
            directory: &Path,
            driver: Driver,
            env: &[(&str, &std::ffi::OsStr)],
        ) -> Host {
            let (channel, guest) = UnixStream::pair().unwrap();
            let mut command = Command::new(harness);
            command.current_dir(directory).env_clear();
            match &driver {
                Driver::Claude => command
                    .args(["-p", "--input-format", "stream-json", "--"])
                    .env("CLAUDE_CONFIG_DIR", directory.join("configuration")),
                Driver::PassThrough(_) | Driver::Codex => command
                    .args(["app-server", "--"])
                    .env("CODEX_HOME", directory.join("configuration")),
            };
            for (key, value) in env {
                command.env(key, value);
            }
            let cwd = directory.as_os_str().as_encoded_bytes().to_vec();
            let projects = [directory.to_owned()];
            let guest = thread::spawn(move || {
                agent::session(command, &cwd, &projects, driver, &mut Guest(guest), None)
            });
            let mut reader = channel.try_clone().unwrap();
            let (sender, reports) = mpsc::channel();
            thread::spawn(move || {
                while let Ok(Some(report)) = ToHost::read(&mut reader) {
                    if sender.send(report).is_err() {
                        return;
                    }
                }
            });
            Host {
                channel,
                reports,
                guest: Some(guest),
                sent: 0,
            }
        }

        fn send(&mut self, message: &Message) {
            let bytes = message.write().unwrap().into_bytes();
            ToGuest::Acp(bytes).write(&mut self.channel).unwrap();
        }

        fn prompt(&mut self, text: &str) -> Id {
            self.sent += 1;
            let id = Id::Number(self.sent);
            let prompt = Request::Prompt {
                session_id: "run".to_string(),
                prompt: vec![Content::Text(text.to_string())],
            };
            self.send(&Message::Request {
                id: id.clone(),
                request: prompt,
            });
            id
        }

        fn next(&self) -> ToHost {
            (self.reports.recv_timeout(HANG)).expect("the guest should report")
        }

        /// The next message of the session. Anything else fails the test.
        fn message(&self) -> Message {
            match self.next() {
                ToHost::Acp(message) => acp::read(&message).unwrap(),
                other => panic!("{other:?}"),
            }
        }

        /// What the session sends until it answers `prompt`: its updates,
        /// and the prompt's result, after `answer` answers each question.
        fn turn(
            &mut self,
            prompt: &Id,
            answer: impl FnMut() -> Outcome,
        ) -> (Vec<SessionUpdate>, Value) {
            let (updates, result) = self.ended(prompt, answer);
            (updates, result.unwrap())
        }

        /// What [`Host::turn`] gives, with the prompt's error if it has one.
        fn ended(
            &mut self,
            prompt: &Id,
            mut answer: impl FnMut() -> Outcome,
        ) -> (Vec<SessionUpdate>, Result<Value, acp::Error>) {
            let mut updates = Vec::new();
            loop {
                match self.message() {
                    Message::Notification(Notification::Update { update, .. }) => {
                        updates.push(update);
                    }
                    Message::Request {
                        id,
                        request: Request::RequestPermission(_),
                    } => {
                        let result = Ok(Answer::RequestPermission(answer()).value());
                        self.send(&Message::Response { id, result });
                    }
                    Message::Response { id, result } if id == *prompt => {
                        return (updates, result);
                    }
                    other => panic!("{other:?} after {updates:?}"),
                }
            }
        }

        /// Ends the host's input, and returns what the guest reports until
        /// the harness has ended, with nothing between.
        fn end(mut self) -> Vec<ToHost> {
            ToGuest::EndOfInput.write(&mut self.channel).unwrap();
            let mut reports = vec![self.next()];
            while !matches!(reports.last(), Some(ToHost::Exited(_) | ToHost::Failed(_))) {
                reports.push(self.next());
            }
            let guest = self.guest.take().unwrap();
            let ended = joined(guest).expect("the guest should end");
            ended
                .unwrap_or_else(|panic| panic::resume_unwind(panic))
                .unwrap();
            reports
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // The guest ends once its input does, and the harness with it. One
            // that doesn't is left behind, in a test that fails anyway, and
            // can fail the next.
            let _ = self.channel.shutdown(Shutdown::Both);
            if let Some(guest) = self.guest.take() {
                let _ = joined(guest);
            }
        }
    }

    /// How the guest ended, unless it hangs.
    fn joined(
        guest: JoinHandle<Result<(), ProtocolError>>,
    ) -> Option<thread::Result<Result<(), ProtocolError>>> {
        let (sender, ended) = mpsc::channel();
        thread::spawn(move || sender.send(guest.join()));
        ended.recv_timeout(HANG).ok()
    }

    fn empty_directory(name: &str) -> PathBuf {
        let directory = super::target::tmp().join("session").join(name);
        if directory.exists() {
            fs::remove_dir_all(&directory).unwrap();
        }
        fs::create_dir_all(&directory).unwrap();
        // As the harness's working directory reports it, whatever the target
        // directory's path holds.
        directory.canonicalize().unwrap()
    }

    /// The text of each tool call's updates, in order.
    fn said(updates: &[SessionUpdate]) -> Vec<String> {
        let texts = updates.iter().filter_map(|update| match update {
            SessionUpdate::ToolCallUpdate(update) => match update.content.as_deref() {
                Some([ToolContent::Content(Content::Text(text))]) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        });
        texts.collect()
    }

    fn stop_reason(result: &Value) -> &str {
        result.get("stopReason").and_then(Value::as_str).unwrap()
    }

    #[test]
    fn the_host_gets_a_turn_s_updates_questions_and_answer_and_the_harness_s_exit() {
        let (_turn, harness) = turn();
        let directory = empty_directory("turn");
        let mut host = Host::start(
            &harness,
            &directory,
            Driver::PassThrough(Default::default()),
        );
        // The prompt may come before the harness's session opens, and then
        // waits for it.
        let prompt = host.prompt("ask to write it\nput it.txt yes\nask again");
        let mut answers = ["allow", "reject"].into_iter();
        let (updates, result) = host.turn(&prompt, || {
            Outcome::Selected(answers.next().expect("two questions").to_string())
        });
        assert_eq!(stop_reason(&result), "end_turn");
        assert_eq!(answers.next(), None);
        // The report, which names the session's directory, then each step.
        let Some(SessionUpdate::AgentMessage(Content::Text(report))) = updates.first() else {
            panic!("{updates:?}");
        };
        let shown = format!("\"directory\":\"{}\"", directory.display());
        assert!(report.contains(&shown), "{report}");
        assert_eq!(
            said(&updates),
            ["allowed to write it\n", "rejected again\n"]
        );
        assert!(directory.join("it.txt").exists());

        // The session takes another turn in the same harness.
        let prompt = host.prompt("put two.txt yes");
        let (_, result) = host.turn(&prompt, || panic!("no question"));
        assert_eq!(stop_reason(&result), "end_turn");
        assert!(directory.join("two.txt").exists());
        assert_eq!(host.end(), [ToHost::Exited(0)]);
    }

    #[test]
    fn a_prompt_sent_with_the_end_of_the_host_s_input_is_answered_before_the_harness_ends() {
        let (_turn, harness) = turn();
        let directory = empty_directory("end");
        let mut host = Host::start(
            &harness,
            &directory,
            Driver::PassThrough(Default::default()),
        );
        // The end may come before the harness's session opens, and then
        // waits for the prompt to reach it.
        let prompt = host.prompt("put it.txt yes");
        let reports = host.end();
        let Some((ToHost::Exited(0), sent)) = reports.split_last() else {
            panic!("{reports:?}");
        };
        let answers: Vec<_> = (sent.iter())
            .filter_map(|report| match report {
                ToHost::Acp(message) => match acp::read(message).unwrap() {
                    Message::Response { id, result } => Some((id, result.unwrap())),
                    _ => None,
                },
                other => panic!("{other:?}"),
            })
            .collect();
        let [(id, result)] = &answers[..] else {
            panic!("{reports:?}");
        };
        assert_eq!((id, stop_reason(result)), (&prompt, "end_turn"));
        assert!(directory.join("it.txt").exists());
    }

    #[test]
    fn the_harness_s_requests_for_files_terminals_and_anything_else_never_reach_the_host() {
        let (_turn, harness) = turn();
        let directory = empty_directory("refused");
        let mut host = Host::start(
            &harness,
            &directory,
            Driver::PassThrough(Default::default()),
        );
        let requests = [
            r#"fs/read_text_file {"sessionId":"fake-1","path":"/etc/hostname"}"#,
            r#"fs/write_text_file {"sessionId":"fake-1","path":"it.txt","content":"no"}"#,
            r#"terminal/create {"sessionId":"fake-1","command":"true"}"#,
            "x/unknown {}",
        ];
        let lines: Vec<_> = requests.iter().map(|r| format!("request {r}")).collect();
        let prompt = host.prompt(&lines.join("\n"));
        // `turn` fails on any message but an update, a question, and the
        // prompt's answer.
        let (updates, result) = host.turn(&prompt, || panic!("no question"));
        assert_eq!(stop_reason(&result), "end_turn");
        let refused: Vec<_> = (requests.iter())
            .map(|request| {
                let method = request.split_once(' ').unwrap().0;
                format!(
                    "refused {method} {{\"code\":-32601,\"message\":\"ap doesn't answer {method}\"}}\n"
                )
            })
            .collect();
        assert_eq!(said(&updates), refused);
        assert!(!directory.join("it.txt").exists());
        assert_eq!(host.end(), [ToHost::Exited(0)]);
    }

    /// Claude Code's driver, with the fake harness in Claude Code's
    /// structured mode, which speaks `stream-json`.
    #[test]
    fn claude_code_s_driver_takes_turns_of_a_harness_that_speaks_stream_json() {
        let (_turn, harness) = turn();
        let directory = empty_directory("claude");
        let mut host = Host::start(&harness, &directory, Driver::Claude);
        let prompt = host.prompt("ask to write it\nput it.txt yes\nask again");
        let mut answers = ["allow_once", "reject_once"].into_iter();
        let (updates, result) = host.turn(&prompt, || {
            Outcome::Selected(answers.next().expect("two questions").to_string())
        });
        assert_eq!(stop_reason(&result), "end_turn");
        assert_eq!(answers.next(), None);
        let Some(SessionUpdate::AgentMessage(Content::Text(report))) = updates.first() else {
            panic!("{updates:?}");
        };
        let shown = format!("\"directory\":\"{}\"", directory.display());
        assert!(report.contains(&shown), "{report}");
        assert_eq!(
            said(&updates),
            ["allowed to write it\n", "", "rejected again\n"]
        );
        assert!(directory.join("it.txt").exists());

        // A step that fails ends the turn with the harness's error, and the
        // session takes the next prompt.
        let prompt = host.prompt("delete absent.txt");
        let (_, result) = host.ended(&prompt, || panic!("no question"));
        let failed = result.unwrap_err().message;
        assert!(failed.contains("couldn't delete absent.txt"), "{failed}");
        let prompt = host.prompt("put two.txt yes");
        let (_, result) = host.turn(&prompt, || panic!("no question"));
        assert_eq!(stop_reason(&result), "end_turn");
        assert!(directory.join("two.txt").exists());
        assert_eq!(host.end(), [ToHost::Exited(0)]);
    }

    #[test]
    fn pass_through_carries_the_fake_harness_model_to_the_host_and_moves_with_its_file() {
        let (_turn, harness) = turn();
        let directory = empty_directory("model");
        let model_file = directory.join("model.txt");
        for expected in ["fake-model-1", "fake-model-2"] {
            fs::write(&model_file, format!("{expected}\n")).unwrap();
            let mut host = Host::start_with_env(
                &harness,
                &directory,
                Driver::PassThrough(Default::default()),
                &[("FAKE_HARNESS_MODEL_FILE", model_file.as_os_str())],
            );
            let prompt = host.prompt("put ok.txt yes");
            assert_eq!(host.next(), ToHost::Model(expected.as_bytes().to_vec()));
            let (_, result) = host.turn(&prompt, || panic!("no question"));
            assert_eq!(stop_reason(&result), "end_turn");
            assert_eq!(host.end(), [ToHost::Exited(0)]);
        }
    }

    #[test]
    fn pass_through_sets_auth_mode_and_options_and_reports_final_model_before_first_prompt() {
        let (_turn, harness) = turn();
        let directory = empty_directory("pass-through-setup");
        let config = PassThroughConfig {
            auth_method: Some("api-key".to_owned()),
            mode: Some("auto".to_owned()),
            config_options: vec![
                ConfigSetting {
                    key: ConfigKey::Category("model".to_owned()),
                    value: "alias".to_owned(),
                },
                ConfigSetting {
                    key: ConfigKey::Id("effort".to_owned()),
                    value: "high".to_owned(),
                },
                // An option the harness does not offer is skipped.
                ConfigSetting {
                    key: ConfigKey::Category("unoffered".to_owned()),
                    value: "ignored".to_owned(),
                },
            ],
            reject_permissions: false,
            servers: None,
            signed_out_error: None,
        };
        let mut host = Host::start_with_env(
            &harness,
            &directory,
            Driver::PassThrough(config),
            &[
                ("FAKE_HARNESS_AUTH_METHODS", "api-key".as_ref()),
                ("FAKE_HARNESS_AUTH_REQUIRED", "api-key".as_ref()),
                ("FAKE_HARNESS_MODES", "default,auto".as_ref()),
                (
                    "FAKE_HARNESS_CONFIG_OPTIONS",
                    "model:model=default-model,alias=>resolved-model;effort:thought_level=medium,high"
                        .as_ref(),
                ),
            ],
        );
        let prompt = host.prompt("put ok.txt yes");
        // Model report arrives before any turn update, with the resolved model
        // after all adapter options were set.
        assert_eq!(host.next(), ToHost::Model(b"resolved-model".to_vec()));
        let (updates, result) = host.turn(&prompt, || panic!("no question"));
        assert_eq!(stop_reason(&result), "end_turn");
        let Some(SessionUpdate::AgentMessage(Content::Text(report))) = updates.first() else {
            panic!("{updates:?}");
        };
        assert!(
            report.contains(
                r#""session":{"auth":"api-key","mode":"auto","config":{"model":"resolved-model","effort":"high"}}"#
            ),
            "{report}"
        );
        assert_eq!(host.end(), [ToHost::Exited(0)]);
    }

    // spec(MCP under Antigravity): Antigravity starts these only once it takes a prompt, so `ap` lists them in `~/.gemini/config/mcp_config.json` while Antigravity starts, and takes them out before the first prompt.
    #[test]
    fn the_first_prompt_comes_after_the_project_s_servers_are_taken_out() {
        let (_turn, harness) = turn();
        let directory = empty_directory("project-servers");
        for made in ["config", ".agents", ".git", "mcp/proj"] {
            fs::create_dir_all(directory.join(made)).unwrap();
        }
        fs::write(directory.join(".git/HEAD"), "").unwrap();
        fs::write(
            directory.join(".agents/mcp_config.json"),
            r#"{"mcpServers": {"proj": {"command": "x"}}}"#,
        )
        .unwrap();
        let in_directory = |name: &str| directory.join(name).to_str().unwrap().to_owned();
        let config = PassThroughConfig {
            servers: Some(Servers {
                config: in_directory("config"),
                started: in_directory("mcp"),
            }),
            ..PassThroughConfig::default()
        };
        let mut host = Host::start(&harness, &directory, Driver::PassThrough(config));
        // Only the project's servers make the file, so once they are taken
        // out, the turn finds none to delete.
        let prompt = host.prompt("delete config/mcp_config.json");
        let (_, result) = host.ended(&prompt, || panic!("no question"));
        let failed = result.unwrap_err().message;
        let absent = "couldn't delete config/mcp_config.json";
        assert!(failed.contains(absent), "{failed}");
        assert_eq!(host.end(), [ToHost::Exited(0)]);
    }

    #[test]
    fn pass_through_ends_with_harness_error_when_auth_mode_or_option_is_refused() {
        let (_turn, harness) = turn();
        for (name, config, env, expected_error) in [
            (
                "refused-auth",
                PassThroughConfig {
                    auth_method: Some("bad-auth".to_owned()),
                    ..PassThroughConfig::default()
                },
                vec![
                    ("FAKE_HARNESS_AUTH_METHODS", "bad-auth"),
                    ("FAKE_HARNESS_AUTH_REQUIRED", "good-auth"),
                ],
                "unsupported auth method: bad-auth",
            ),
            (
                "refused-mode",
                PassThroughConfig {
                    mode: Some("auto".to_owned()),
                    ..PassThroughConfig::default()
                },
                vec![
                    ("FAKE_HARNESS_MODES", "default,auto"),
                    ("FAKE_HARNESS_REFUSE_MODES", "auto"),
                ],
                "mode auto is not available",
            ),
            (
                "refused-option",
                PassThroughConfig {
                    config_options: vec![ConfigSetting {
                        key: ConfigKey::Category("model".to_owned()),
                        value: "missing-model".to_owned(),
                    }],
                    ..PassThroughConfig::default()
                },
                vec![("FAKE_HARNESS_CONFIG_OPTIONS", "model:model=base")],
                "unsupported value missing-model for model",
            ),
        ] {
            let directory = empty_directory(name);
            let env_os: Vec<(&str, &std::ffi::OsStr)> = env
                .iter()
                .map(|(k, v)| (*k, std::ffi::OsStr::new(v)))
                .collect();
            let mut host =
                Host::start_with_env(&harness, &directory, Driver::PassThrough(config), &env_os);
            let _ = host.prompt("put never.txt no");
            let reports = host.end();
            let Some(ToHost::Failed(reason)) = reports.last() else {
                panic!("{name}: {reports:?}");
            };
            let reason = String::from_utf8_lossy(reason);
            assert!(
                reason.contains(expected_error),
                "{name}: expected {expected_error:?} in {reason:?}"
            );
            assert!(
                !reports.iter().any(|r| matches!(r, ToHost::Model(_))),
                "{name}: model should not be reported on failed setup: {reports:?}"
            );
            assert!(!directory.join("never.txt").exists());
        }
    }

    // spec(Sessions): When a harness refuses to open a session with a message longer than 64 KiB, the run's error has only the start of that message.
    #[test]
    fn a_setup_error_too_long_for_a_frame_reaches_the_host_cut_between_two_characters() {
        let (_turn, harness) = turn();
        let directory = empty_directory("long-refusal");
        // The harness's error names the mode that it refuses.
        let mode = "\u{20ac}".repeat(MAX_BODY / 2);
        let config = PassThroughConfig {
            mode: Some(mode.clone()),
            ..PassThroughConfig::default()
        };
        let env = [
            ("FAKE_HARNESS_MODES", mode.as_ref()),
            ("FAKE_HARNESS_REFUSE_MODES", mode.as_ref()),
        ];
        let host = Host::start_with_env(&harness, &directory, Driver::PassThrough(config), &env);
        let reports = host.end();
        let Some(ToHost::Failed(reason)) = reports.last() else {
            panic!("{reports:?}");
        };
        let reason = str::from_utf8(reason).expect("a cut between two characters");
        let start = reason
            .strip_prefix("the harness refused session/set_mode: mode ")
            .expect("the start of the harness's message");
        assert!(mode.starts_with(start));
        // A frame holds its tag too, and the last character that fits ends
        // before the frame does.
        let most = MAX_BODY - 1;
        assert!((most - 2..most).contains(&reason.len()), "{}", reason.len());
    }

    #[test]
    fn pass_through_reports_auth_required_as_not_signed_in_against_fake_harness() {
        let (_turn, harness) = turn();
        let directory = empty_directory("auth-required");
        let mut host = Host::start_with_env(
            &harness,
            &directory,
            Driver::PassThrough(PassThroughConfig::default()),
            &[("FAKE_HARNESS_AUTH_REQUIRED", "api-key".as_ref())],
        );
        let prompt = host.prompt("put never.txt no");
        let (updates, result) = host.ended(&prompt, || panic!("no question"));
        assert!(updates.is_empty(), "{updates:?}");
        let err = result.unwrap_err();
        assert_eq!(err.code, acp::Error::AUTH_REQUIRED);
        assert!(err.message.contains("Authentication required"), "{err:?}");
        let reports = host.end();
        assert!(
            matches!(reports.last(), Some(ToHost::Failed(_))),
            "{reports:?}"
        );
        assert!(!directory.join("never.txt").exists());
    }

    #[test]
    fn pass_through_rejects_permissions_with_reject_once_without_forwarding_to_host() {
        let (_turn, harness) = turn();
        let directory = empty_directory("reject-permissions");
        let config = PassThroughConfig {
            reject_permissions: true,
            ..PassThroughConfig::default()
        };
        let mut host = Host::start(&harness, &directory, Driver::PassThrough(config));
        let prompt = host.prompt("ask to write it\nask again");
        // `turn` panics if any permission request reaches the host.
        let (updates, result) = host.turn(&prompt, || {
            panic!("permission request must not reach the host")
        });
        assert_eq!(stop_reason(&result), "end_turn");
        assert_eq!(
            said(&updates),
            ["rejected to write it\n", "rejected again\n"]
        );
        assert_eq!(host.end(), [ToHost::Exited(0)]);
    }
}
