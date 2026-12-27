//! Transcript `_meta` rules (`ap/time`, `ap/usage`, `ap/model`) and JSON `\u`
//! escaping of control characters and bidirectional overrides, as
//! `SPEC.md#ap-trace` specifies.

use acp::{
    Answer, Content, Error, Id, Message, Method, NewSession, Notification, Refusal, Request,
    SessionUpdate, StopReason, ToolCall, ToolKind, ToolStatus, TranscriptMeta, TurnUsage, Value,
    is_rfc3339_utc, read_with_meta,
};

fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

// spec(ap trace): A transcript writes each control character and bidirectional override in a string as a JSON `\u` escape, so `ap trace --json` prints none of them inside a message.
#[test]
fn transcript_writes_control_characters_and_bidirectional_overrides_as_json_unicode_escapes() {
    let mut payload = String::from("head");
    for ch in ('\u{0000}'..='\u{001f}')
        .chain('\u{007f}'..='\u{009f}')
        .chain(['\u{061c}', '\u{200e}', '\u{200f}'])
        .chain('\u{202a}'..='\u{202e}')
        .chain('\u{2066}'..='\u{2069}')
    {
        payload.push(ch);
    }
    payload.push_str("tail");

    let messages = [
        (
            Message::Request {
                id: Id::Number(1),
                request: Request::Prompt {
                    session_id: "run1".to_string(),
                    prompt: vec![Content::Text(payload.clone())],
                },
            },
            TranscriptMeta::at("2026-12-01T10:00:00Z"),
        ),
        (
            Message::Notification(Notification::Update {
                session_id: "run1".to_string(),
                update: SessionUpdate::ToolCall(ToolCall {
                    id: "c1".to_string(),
                    title: payload.clone(),
                    kind: ToolKind::Execute,
                    status: ToolStatus::Completed,
                    content: Vec::new(),
                    locations: Vec::new(),
                    raw_input: Some(Value::String(payload.clone())),
                    raw_output: None,
                }),
            }),
            TranscriptMeta::at("2026-12-01T10:00:01Z"),
        ),
        (
            Message::Response {
                id: Id::Number(1),
                result: Ok(Answer::Prompt {
                    stop_reason: StopReason::EndTurn,
                }
                .value()),
            },
            TranscriptMeta {
                time: Some("2026-12-01T10:00:02Z".to_string()),
                usage: None,
                model: Some(payload.clone()),
            },
        ),
    ];

    for (message, meta) in messages {
        let line = message.write_with_meta(&meta).unwrap();
        for ch in line.chars() {
            assert!(
                !ch.is_control() && !is_bidi(ch),
                "raw control or bidi char U+{:04X} in {line}",
                u32::from(ch)
            );
        }
        assert!(line.contains(r"\u0000"), "{line}");
        assert!(line.contains(r"\u001b"), "{line}");
        assert!(line.contains(r"\u000a"), "{line}");
        assert!(line.contains(r"\u007f"), "{line}");
        assert!(line.contains(r"\u0085"), "{line}");
        assert!(line.contains(r"\u061c"), "{line}");
        assert!(line.contains(r"\u200e"), "{line}");
        assert!(line.contains(r"\u200f"), "{line}");
        assert!(line.contains(r"\u202a"), "{line}");
        assert!(line.contains(r"\u202e"), "{line}");
        assert!(line.contains(r"\u2066"), "{line}");
        assert!(line.contains(r"\u2069"), "{line}");
        let (parsed, parsed_meta) = read_with_meta(line.as_bytes()).unwrap();
        assert_eq!(parsed_meta, meta);
        if !matches!(message, Message::Response { .. }) {
            assert_eq!(parsed, message);
        }
    }
}

// spec(ap trace): A transcript's messages have three keys of `ap`'s own, for what ACP's stable version can't say: `ap/time`, `ap/usage`, and `ap/model`.
// spec(ap trace): They are in the `_meta` of a message's `params`, or of its `result` for an answer.
#[test]
fn transcript_meta_keys_live_in_params_meta_and_result_meta() {
    let time = "2026-12-01T10:00:00Z";
    let prompt = Message::Request {
        id: Id::Number(1),
        request: Request::Prompt {
            session_id: "r1".to_string(),
            prompt: vec![Content::Text("hi".to_string())],
        },
    };
    let prompt_line = prompt.write_with_meta(&TranscriptMeta::at(time)).unwrap();
    let prompt_json: serde_json::Value = serde_json::from_str(&prompt_line).unwrap();
    assert_eq!(prompt_json.get("_meta"), None);
    assert_eq!(
        prompt_json["params"]["_meta"],
        serde_json::json!({"ap/time": time})
    );

    let update = Message::Notification(Notification::Update {
        session_id: "r1".to_string(),
        update: SessionUpdate::AgentMessage(Content::Text("hello".to_string())),
    });
    let update_line = update.write_with_meta(&TranscriptMeta::at(time)).unwrap();
    let update_json: serde_json::Value = serde_json::from_str(&update_line).unwrap();
    assert_eq!(update_json.get("_meta"), None);
    assert_eq!(update_json["params"]["update"].get("_meta"), None);
    assert_eq!(
        update_json["params"]["_meta"],
        serde_json::json!({"ap/time": time})
    );

    let usage = TurnUsage {
        input_tokens: Some(48210),
        cached_read_tokens: Some(12000),
        cached_write_tokens: Some(500),
        output_tokens: Some(912),
        thought_tokens: Some(200),
    };
    let answer_meta = TranscriptMeta {
        time: Some("2026-12-01T10:00:02Z".to_string()),
        usage: Some(usage),
        model: Some("claude-opus-5-5".to_string()),
    };
    let answer = Answer::Prompt {
        stop_reason: StopReason::EndTurn,
    };
    let result_value = answer.value_with_meta(&answer_meta).unwrap();
    let answer_line = Message::Response {
        id: Id::Number(1),
        result: Ok(result_value),
    }
    .write()
    .unwrap();
    let answer_json: serde_json::Value = serde_json::from_str(&answer_line).unwrap();
    assert_eq!(answer_json.get("_meta"), None);
    let result_meta = answer_json["result"]["_meta"].as_object().unwrap();
    let mut keys: Vec<&str> = result_meta.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["ap/model", "ap/time", "ap/usage"]);
    assert_eq!(result_meta["ap/time"], "2026-12-01T10:00:02Z");
    assert_eq!(result_meta["ap/model"], "claude-opus-5-5");
    assert_eq!(
        result_meta["ap/usage"],
        serde_json::json!({
            "inputTokens": 48210,
            "cachedReadTokens": 12000,
            "cachedWriteTokens": 500,
            "outputTokens": 912,
            "thoughtTokens": 200,
            "totalTokens": 49122,
        })
    );

    let (parsed, line_meta) = read_with_meta(answer_line.as_bytes()).unwrap();
    assert_eq!(line_meta, answer_meta);
    let Message::Response {
        result: Ok(parsed_result),
        ..
    } = parsed
    else {
        panic!("expected response");
    };
    let (parsed_answer, parsed_meta) =
        Answer::read_with_meta(Method::Prompt, &parsed_result).unwrap();
    assert_eq!(parsed_answer, answer);
    assert_eq!(parsed_meta, answer_meta);

    // Merging `ap/time` into `session/new` preserves existing `_meta` keys.
    let new = Message::Request {
        id: Id::Number(2),
        request: Request::NewSession(NewSession {
            cwd: "/work".to_string(),
            mcp_servers: Vec::new(),
            additional_directories: Vec::new(),
            system_prompt: None,
            agent: Some("coder".to_string()),
            network: Vec::new(),
            share: true,
        }),
    };
    let merged = new.write_with_meta(&TranscriptMeta::at(time)).unwrap();
    let (parsed_new, parsed_new_meta) = read_with_meta(merged.as_bytes()).unwrap();
    assert_eq!(parsed_new, new);
    assert_eq!(parsed_new_meta, TranscriptMeta::at(time));
}

// spec(ap trace): `ap/time` holds when `ap` kept the message, in RFC 3339 format, in UTC.
#[test]
fn ap_time_requires_rfc3339_utc() {
    for valid in [
        "1970-01-01T00:00:00Z",
        "2024-02-29T23:59:59Z",
        "2000-02-29T12:34:56.789Z",
        "2026-12-01T10:00:00.123456789Z",
        "2016-12-31T23:59:60Z",
    ] {
        assert!(is_rfc3339_utc(valid), "should accept {valid}");
        let msg = Message::Notification(Notification::Update {
            session_id: "r1".to_string(),
            update: SessionUpdate::AgentMessage(Content::Text("ok".to_string())),
        });
        let line = msg.write_with_meta(&TranscriptMeta::at(valid)).unwrap();
        let (_, meta) = read_with_meta(line.as_bytes()).unwrap();
        assert_eq!(meta.time.as_deref(), Some(valid));
    }

    for invalid in [
        "",
        "2026-12-01",
        "2026/12-01T10:00:00Z",
        "2026-12/01T10:00:00Z",
        "2026-12-01 10:00:00Z",
        "2026-12-01t10:00:00Z",
        "2026-12-01T10.00:00Z",
        "2026-12-01T10:00.00Z",
        "2026-12-01T10:00:00z",
        "2026-12-01T10:00:00+00:00",
        "2026-12-01T12:00:00+02:00",
        "2026-12-01T05:00:00-05:00",
        "2026-12-01T10:00:00.Z",
        "2026-02-29T00:00:00Z",
        "2100-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-00-01T00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-12-01T24:00:00Z",
        "2026-12-01T10:60:00Z",
        "2026-12-01T10:00:61Z",
    ] {
        assert!(!is_rfc3339_utc(invalid), "should reject {invalid}");
        let msg = Message::Notification(Notification::Update {
            session_id: "r1".to_string(),
            update: SessionUpdate::AgentMessage(Content::Text("no".to_string())),
        });
        assert!(
            matches!(
                msg.write_with_meta(&TranscriptMeta::at(invalid)),
                Err(Refusal::Invalid { .. })
            ),
            "write should reject {invalid}"
        );
        let raw = format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"r1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"no"}}}},"_meta":{{"ap/time":"{invalid}"}}}}}}"#
        );
        assert!(
            matches!(read_with_meta(raw.as_bytes()), Err(Refusal::Invalid { .. })),
            "read should reject {invalid}"
        );
    }
}

// spec(ap trace): `ap/time` is on every message but an answer that is an error, because ACP gives an error no `_meta`.
#[test]
fn ap_time_is_allowed_on_non_error_messages_and_refused_on_error_responses() {
    let time = TranscriptMeta::at("2026-12-01T10:00:00Z");

    let prompt = Message::Request {
        id: Id::Number(1),
        request: Request::Prompt {
            session_id: "r1".to_string(),
            prompt: vec![Content::Text("hi".to_string())],
        },
    };
    assert!(prompt.write_with_meta(&time).is_ok());

    let update = Message::Notification(Notification::Update {
        session_id: "r1".to_string(),
        update: SessionUpdate::AgentMessage(Content::Text("hi".to_string())),
    });
    assert!(update.write_with_meta(&time).is_ok());

    let ok_answer = Message::Response {
        id: Id::Number(1),
        result: Ok(Answer::Prompt {
            stop_reason: StopReason::EndTurn,
        }
        .value()),
    };
    let ok_line = ok_answer.write_with_meta(&time).unwrap();
    let ok_json: serde_json::Value = serde_json::from_str(&ok_line).unwrap();
    assert_eq!(
        ok_json["result"]["_meta"]["ap/time"],
        "2026-12-01T10:00:00Z"
    );

    let err_answer = Message::Response {
        id: Id::Number(1),
        result: Err(Error {
            code: Error::INTERNAL,
            message: "run ended".to_string(),
            data: None,
        }),
    };
    // Empty metadata writes the error cleanly with no `_meta`.
    let err_line = err_answer
        .write_with_meta(&TranscriptMeta::default())
        .unwrap();
    let err_json: serde_json::Value = serde_json::from_str(&err_line).unwrap();
    assert_eq!(err_json["error"].get("_meta"), None);
    assert_eq!(err_json.get("_meta"), None);

    // Attaching `ap/time` to an error response is refused on write.
    assert_eq!(err_answer.write_with_meta(&time), Err(Refusal::NotMessage));

    // Reading an error response that carries `_meta` is refused.
    let err_with_meta = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"run ended","_meta":{"ap/time":"2026-12-01T10:00:00Z"}}}"#;
    assert_eq!(
        read_with_meta(err_with_meta.as_bytes()),
        Err(Refusal::NotMessage)
    );
}

// spec(ap trace): `ap/usage` and `ap/model` are only on a turn's answer, and never on one that is an error.
#[test]
fn ap_usage_and_ap_model_are_only_on_a_turn_s_successful_answer() {
    let usage = TurnUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        ..TurnUsage::default()
    };
    let with_usage = TranscriptMeta {
        time: Some("2026-12-01T10:00:00Z".to_string()),
        usage: Some(usage),
        model: None,
    };
    let with_model = TranscriptMeta {
        time: Some("2026-12-01T10:00:00Z".to_string()),
        usage: None,
        model: Some("claude-opus-5-5".to_string()),
    };

    // Allowed on a turn's successful answer (`Answer::Prompt`).
    let turn_answer = Answer::Prompt {
        stop_reason: StopReason::EndTurn,
    };
    assert!(turn_answer.value_with_meta(&with_usage).is_ok());
    assert!(turn_answer.value_with_meta(&with_model).is_ok());

    // Refused on a `session/prompt` request and on a `session/update` notification.
    let prompt_req = Message::Request {
        id: Id::Number(1),
        request: Request::Prompt {
            session_id: "r1".to_string(),
            prompt: vec![Content::Text("hi".to_string())],
        },
    };
    let update_notif = Message::Notification(Notification::Update {
        session_id: "r1".to_string(),
        update: SessionUpdate::AgentMessage(Content::Text("hi".to_string())),
    });
    for meta in [&with_usage, &with_model] {
        assert!(matches!(
            prompt_req.write_with_meta(meta),
            Err(Refusal::Invalid { .. })
        ));
        assert!(matches!(
            update_notif.write_with_meta(meta),
            Err(Refusal::Invalid { .. })
        ));
    }

    // Refused on non-turn answers (e.g. `session/new`, `session/load`).
    let non_turn_answers = [
        Answer::NewSession {
            session_id: "r1".to_string(),
            modes: None,
            config_options: Vec::new(),
        },
        Answer::LoadSession {
            modes: None,
            config_options: Vec::new(),
        },
    ];
    for answer in &non_turn_answers {
        for meta in [&with_usage, &with_model] {
            assert!(answer.value_with_meta(meta).is_err());
            let raw = Message::Response {
                id: Id::Number(1),
                result: Ok(answer.value()),
            };
            assert_eq!(raw.write_with_meta(meta), Err(Refusal::NotMessage));
        }
    }

    // Malformed `stopReason` values are not treated as turn answers.
    for fake_turn in [
        Value::Object(vec![("stopReason".to_string(), Value::Null)]),
        Value::Object(vec![(
            "stopReason".to_string(),
            Value::String("not_a_stop_reason".to_string()),
        )]),
    ] {
        let raw = Message::Response {
            id: Id::Number(1),
            result: Ok(fake_turn),
        };
        for meta in [&with_usage, &with_model] {
            assert_eq!(raw.write_with_meta(meta), Err(Refusal::NotMessage));
        }
    }

    // Refused on an error response.
    let err_answer = Message::Response {
        id: Id::Number(1),
        result: Err(Error {
            code: Error::INTERNAL,
            message: "failed".to_string(),
            data: None,
        }),
    };
    for meta in [&with_usage, &with_model] {
        assert_eq!(err_answer.write_with_meta(meta), Err(Refusal::NotMessage));
    }

    // Refused when reading `ap/usage` or `ap/model` on requests, notifications,
    // non-turn answers, or errors.
    for bad in [
        r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"r1","prompt":[],"_meta":{"ap/usage":{"inputTokens":1}}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"r1","prompt":[],"_meta":{"ap/model":"m"}}}"#,
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"r1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}},"_meta":{"ap/usage":{"inputTokens":1}}}}"#,
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"r1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}},"_meta":{"ap/model":"m"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":null,"_meta":{"ap/model":"m"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"bogus","_meta":{"ap/usage":{"inputTokens":1}}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"r1","_meta":{"ap/time":"not-utc"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"fail","_meta":{"ap/usage":{"inputTokens":1},"ap/model":"m"}}}"#,
    ] {
        assert!(
            read_with_meta(bad.as_bytes()).is_err(),
            "should refuse {bad}"
        );
    }
    for (method, result) in [
        (
            Method::NewSession,
            r#"{"sessionId":"r1","_meta":{"ap/usage":{"inputTokens":1}}}"#,
        ),
        (
            Method::LoadSession,
            r#"{"_meta":{"ap/model":"claude-opus-5-5"}}"#,
        ),
    ] {
        let value = extensions::json::parse(result).unwrap();
        assert!(Answer::read_with_meta(method, &value).is_err());
    }
}

#[test]
fn an_empty_ap_model_is_refused_on_write_and_on_read() {
    let answer = Answer::Prompt {
        stop_reason: StopReason::EndTurn,
    };
    let empty = TranscriptMeta {
        model: Some(String::new()),
        ..TranscriptMeta::default()
    };
    let read = extensions::json::parse(r#"{"stopReason":"end_turn","_meta":{"ap/model":""}}"#);
    for refusal in [
        answer.value_with_meta(&empty).unwrap_err(),
        Answer::read_with_meta(Method::Prompt, &read.unwrap()).unwrap_err(),
    ] {
        assert_eq!(refusal.0, "result._meta.ap/model is empty");
    }
}

// spec(ap trace): | `totalTokens` | `inputTokens` and `outputTokens` added together, and absent when either is |
#[test]
fn total_tokens_is_input_plus_output_and_absent_when_either_is() {
    let both = TurnUsage {
        input_tokens: Some(48210),
        output_tokens: Some(912),
        ..TurnUsage::default()
    };
    assert_eq!(both.total_tokens(), Some(49122));
    let both_val = both.value().unwrap();
    assert_eq!(
        both_val.get("totalTokens"),
        Some(&Value::Number("49122".to_string()))
    );
    assert_eq!(TurnUsage::read(&both_val, "ap/usage"), Ok(both));

    let only_input = TurnUsage {
        input_tokens: Some(100),
        cached_read_tokens: Some(40),
        ..TurnUsage::default()
    };
    assert_eq!(only_input.total_tokens(), None);
    let only_input_val = only_input.value().unwrap();
    assert_eq!(only_input_val.get("totalTokens"), None);
    assert_eq!(TurnUsage::read(&only_input_val, "ap/usage"), Ok(only_input));

    let only_output = TurnUsage {
        output_tokens: Some(50),
        thought_tokens: Some(10),
        ..TurnUsage::default()
    };
    assert_eq!(only_output.total_tokens(), None);
    let only_output_val = only_output.value().unwrap();
    assert_eq!(only_output_val.get("totalTokens"), None);
    assert_eq!(
        TurnUsage::read(&only_output_val, "ap/usage"),
        Ok(only_output)
    );

    // Mismatched, missing, or spurious `totalTokens` is refused on read.
    for bad in [
        r#"{"inputTokens":10,"outputTokens":5,"totalTokens":16}"#,
        r#"{"inputTokens":10,"outputTokens":5}"#,
        r#"{"inputTokens":10,"totalTokens":10}"#,
        r#"{"outputTokens":5,"totalTokens":5}"#,
        r#"{"totalTokens":5}"#,
    ] {
        let value = extensions::json::parse(bad).unwrap();
        assert!(TurnUsage::read(&value, "ap/usage").is_err(), "{bad}");
    }
}

// spec(ap trace): A member that the harness didn't report in full is absent, and is never 0 or a part of its count.
#[test]
fn unreported_or_partially_reported_usage_members_are_absent_never_zero_or_partial() {
    // Explicit zero is kept; unreported (`None`) is absent in JSON.
    let partial = TurnUsage {
        input_tokens: Some(100),
        cached_read_tokens: Some(0),
        cached_write_tokens: None,
        output_tokens: Some(25),
        thought_tokens: None,
    };
    let val = partial.value().unwrap();
    let json = extensions::json::line(&val).unwrap();
    assert_eq!(
        json,
        r#"{"inputTokens":100,"cachedReadTokens":0,"outputTokens":25,"totalTokens":125}"#
    );
    assert_eq!(val.get("cachedWriteTokens"), None);
    assert_eq!(val.get("thoughtTokens"), None);

    // Summing across multiple model requests drops any member missing from any request
    // rather than substituting 0 or keeping only the partial sum.
    let req1 = TurnUsage {
        input_tokens: Some(100),
        cached_read_tokens: Some(30),
        cached_write_tokens: Some(10),
        output_tokens: Some(20),
        thought_tokens: Some(5),
    };
    let req2 = TurnUsage {
        input_tokens: Some(50),
        cached_read_tokens: None,
        cached_write_tokens: Some(0),
        output_tokens: Some(10),
        thought_tokens: None,
    };
    let summed = TurnUsage::sum(&[req1, req2]).unwrap();
    assert_eq!(
        summed,
        TurnUsage {
            input_tokens: Some(150),
            cached_read_tokens: None,
            cached_write_tokens: Some(10),
            output_tokens: Some(30),
            thought_tokens: None,
        }
    );
    assert_eq!(summed.total_tokens(), Some(180));
    let summed_val = summed.value().unwrap();
    assert_eq!(summed_val.get("cachedReadTokens"), None);
    assert_eq!(summed_val.get("thoughtTokens"), None);

    // Missing `output_tokens` in one request makes both `outputTokens` and `totalTokens` absent.
    let missing_output = TurnUsage {
        input_tokens: Some(40),
        ..TurnUsage::default()
    };
    let no_total = TurnUsage::sum(&[req1, missing_output]).unwrap();
    assert_eq!(
        no_total,
        TurnUsage {
            input_tokens: Some(140),
            ..TurnUsage::default()
        }
    );
    assert_eq!(no_total.total_tokens(), None);
    let no_total_val = no_total.value().unwrap();
    assert_eq!(no_total_val.get("outputTokens"), None);
    assert_eq!(no_total_val.get("totalTokens"), None);

    // When no member is reported in full, `sum` returns `None` and `{}` is refused.
    assert_eq!(TurnUsage::sum(&[]), None);
    assert_eq!(TurnUsage::sum(&[TurnUsage::default()]), None);
    assert!(TurnUsage::default().value().is_err());
    let empty = extensions::json::parse("{}").unwrap();
    assert!(TurnUsage::read(&empty, "ap/usage").is_err());
}
