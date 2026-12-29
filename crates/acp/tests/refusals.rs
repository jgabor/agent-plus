//! The reader refuses what is too long, too deep, ambiguous, or unknown, and
//! keeps a request's ID where the refusal can be answered.

use acp::{
    Content, Cost, Error, Id, Message, Method, Notification, Refusal, Request, SessionUpdate,
    ToolCallUpdate, ToolContent, UsageUpdate, Value, read,
};

/// A prompt whose text is `text`, which the reader takes.
fn prompt(text: &str) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{{"sessionId":"s","prompt":[{{"type":"text","text":"{text}"}}]}}}}"#
    )
}

#[test]
fn a_message_longer_than_the_limit_is_refused() {
    let shell = prompt("").len();
    let longest = prompt(&"a".repeat(acp::MAX_MESSAGE - shell));
    assert_eq!(longest.len(), acp::MAX_MESSAGE);
    let Ok(Message::Request { request, .. }) = read(longest.as_bytes()) else {
        panic!("the longest message is refused");
    };
    let Request::Prompt { prompt: blocks, .. } = request else {
        panic!("{request:?}");
    };
    assert_eq!(
        blocks,
        [Content::Text("a".repeat(acp::MAX_MESSAGE - shell))]
    );
    let longer = prompt(&"a".repeat(acp::MAX_MESSAGE - shell + 1));
    assert_eq!(read(longer.as_bytes()), Err(Refusal::TooLong));
}

/// The update of a tool call whose input is `depth` arrays, one inside the
/// next, inside the message's three objects.
fn nested(depth: usize) -> String {
    let input = "[".repeat(depth) + &"]".repeat(depth);
    format!(
        r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"tool_call","toolCallId":"c","title":"t","rawInput":{input}}}}}}}"#
    )
}

/// The JSON reader takes 64 arrays and objects, one inside the next.
#[test]
fn a_message_nested_past_the_limit_is_refused() {
    let Ok(Message::Notification(Notification::Update { .. })) = read(nested(61).as_bytes()) else {
        panic!("a message 64 deep is refused");
    };
    assert_eq!(read(nested(62).as_bytes()), Err(Refusal::NotJson));
}

#[test]
fn a_member_named_twice_is_refused_wherever_it_is() {
    for (message, repeated) in [
        (
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"_ap/runs"}"#,
            "id",
        ),
        (
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"a","sessionId":"b"}}"#,
            "params.sessionId",
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"result":{"outcome":{"outcome":"selected","optionId":"yes","optionId":"no"}}}"#,
            "result.outcome.optionId",
        ),
    ] {
        assert_eq!(
            read(message.as_bytes()),
            Err(Refusal::Repeated(repeated.to_string())),
            "{message}"
        );
    }
}

#[test]
fn a_method_ap_does_not_know_is_refused_with_the_request_s_id() {
    let resume = r#"{"jsonrpc":"2.0","id":"resume","method":"session/resume","params":{"sessionId":"s","cwd":"/","mcpServers":[]}}"#;
    let refusal = read(resume.as_bytes()).unwrap_err();
    assert_eq!(
        refusal,
        Refusal::UnknownMethod {
            id: Some(Id::String("resume".to_string())),
            method: "session/resume".to_string(),
        }
    );
    assert_eq!(refusal.code(), Error::METHOD_NOT_FOUND);
    let cancel = r#"{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":1}}"#;
    assert_eq!(
        read(cancel.as_bytes()),
        Err(Refusal::UnknownMethod {
            id: None,
            method: "$/cancel_request".to_string(),
        })
    );
}

#[test]
fn members_a_method_does_not_take_are_refused_with_the_request_s_id() {
    let image = r#"{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"s","prompt":[{"type":"image","data":"AA==","mimeType":"image/png"}]}}"#;
    let refusal = read(image.as_bytes()).unwrap_err();
    let Refusal::Invalid { id, method, why } = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!((id, method), (&Some(Id::Number(4)), &Method::Prompt));
    assert_eq!(why.0, r#"params.prompt[0].type can't be "image""#);
    assert_eq!(refusal.code(), Error::INVALID_PARAMS);
}

#[test]
fn a_member_of_the_wrong_type_or_out_of_range_is_refused() {
    for (params, why) in [
        (
            r#""session/prompt","params":{"sessionId":7,"prompt":[]}"#,
            "params.sessionId is not a string",
        ),
        (
            r#""session/prompt","params":{"sessionId":"s","prompt":{}}"#,
            "params.prompt is not an array",
        ),
        (
            r#""session/prompt","params":{"sessionId":"s","prompt":[{"type":"text","text":null}]}"#,
            "params.prompt[0].text is missing",
        ),
        (
            r#""initialize","params":{"protocolVersion":65536}"#,
            "params.protocolVersion is not a whole number from 0 to 65535",
        ),
        (
            r#""initialize","params":{"protocolVersion":1.0}"#,
            "params.protocolVersion is not a whole number from 0 to 65535",
        ),
        (
            r#""session/new","params":{"cwd":"/","mcpServers":[],"_meta":{"ap/share":"no"}}"#,
            "params._meta.ap/share is not true or false",
        ),
        (
            r#""session/new","params":{"cwd":"/","mcpServers":[{"command":"x"}]}"#,
            "params.mcpServers[0].name is missing",
        ),
        (
            r#""session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c","locations":[{"path":"/a","line":-1}]},"options":[]}"#,
            "params.toolCall.locations[0].line is not a whole number from 0 to 4294967295",
        ),
        (
            r#""session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"c"},"options":[{"optionId":"o","name":"n","kind":"maybe"}]}"#,
            r#"params.options[0].kind can't be "maybe""#,
        ),
    ] {
        let message = format!(r#"{{"jsonrpc":"2.0","id":1,"method":{params}}}"#);
        match read(message.as_bytes()) {
            Err(Refusal::Invalid { why: found, .. }) => assert_eq!(found.0, why, "{message}"),
            other => panic!("{message} read as {other:?}"),
        }
    }
}

/// A tool call that has content of a kind that `ap` doesn't pass on is read
/// without it, and one whose content is malformed is refused.
#[test]
fn a_tool_call_is_read_without_the_kinds_of_content_ap_does_not_pass_on() {
    let ask = |content: &str| {
        let message = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{{"sessionId":"s","toolCall":{{"toolCallId":"c","content":{content}}},"options":[]}}}}"#
        );
        match read(message.as_bytes()) {
            Ok(Message::Request {
                request: Request::RequestPermission(asked),
                ..
            }) => Ok(asked.tool_call.content),
            Err(Refusal::Invalid { why, .. }) => Err(why.0),
            other => panic!("{message} read as {other:?}"),
        }
    };
    let image =
        r#"{"type":"content","content":{"type":"image","data":"AA==","mimeType":"image/png"}}"#;
    let text = r#"{"type":"content","content":{"type":"text","text":"t"}}"#;
    let terminal = r#"{"type":"terminal","terminalId":"t1"}"#;
    assert_eq!(
        ask(&format!("[{image},{text},{terminal}]")),
        Ok(Some(vec![ToolContent::Content(Content::Text(
            "t".to_string()
        ))]))
    );
    assert_eq!(ask(&format!("[{image}]")), Ok(Some(Vec::new())));
    for (content, why) in [
        (
            r#"[{"type":"content"}]"#,
            "params.toolCall.content[0].content is missing",
        ),
        (
            r#"[{"type":"content","content":{}}]"#,
            "params.toolCall.content[0].content.type is missing",
        ),
        (r#"[{}]"#, "params.toolCall.content[0].type is missing"),
    ] {
        assert_eq!(ask(content), Err(why.to_string()));
    }
}

#[test]
fn what_is_not_a_json_rpc_message_is_refused() {
    for message in [
        "[]",
        r#"{"jsonrpc":"1.0","id":1,"method":"_ap/runs"}"#,
        r#"{"id":1,"method":"_ap/runs"}"#,
        r#"{"jsonrpc":"2.0","id":1.5,"method":"_ap/runs"}"#,
        r#"{"jsonrpc":"2.0","id":{},"method":"_ap/runs"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":7}"#,
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"m"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":"1","message":"m"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":2147483648,"message":"m"}}"#,
    ] {
        assert_eq!(
            read(message.as_bytes()),
            Err(Refusal::NotMessage),
            "{message}"
        );
    }
    let Err(Refusal::Invalid {
        id: None, method, ..
    }) = read(br#"{"jsonrpc":"2.0","method":"_ap/runs"}"#)
    else {
        panic!("a request with no ID is read");
    };
    assert_eq!(method, Method::Runs);
    assert_eq!(read(b"{"), Err(Refusal::NotJson));
    assert_eq!(read(b"{\"a\":\xff}"), Err(Refusal::NotJson));
}

/// ACP's transport ends a message at a line feed, so a message written with
/// one in its text, or a character that some readers take as a line's end,
/// stays on one line.
#[test]
fn a_message_is_written_on_one_line() {
    let text = "one\ntwo\r\u{85}\u{2028}three";
    let message = Message::Request {
        id: Id::Number(1),
        request: Request::Prompt {
            session_id: "s".to_string(),
            prompt: vec![Content::Text(text.to_string())],
        },
    };
    let written = message.write().unwrap();
    assert!(!written.contains(['\n', '\r', '\u{85}']), "{written}");
    assert_eq!(read(written.as_bytes()), Ok(message));
}

/// An update of a tool call, whose input is `depth` arrays, one inside the
/// next, and whose new text is `text`.
fn update(depth: usize, text: &str) -> Message {
    let mut input = Value::Array(Vec::new());
    for _ in 1..depth {
        input = Value::Array(vec![input]);
    }
    Message::Notification(Notification::Update {
        session_id: "s".to_string(),
        update: SessionUpdate::ToolCallUpdate(ToolCallUpdate {
            id: "c".to_string(),
            content: Some(vec![ToolContent::Diff {
                path: "/a".to_string(),
                old_text: None,
                new_text: text.to_string(),
            }]),
            raw_input: Some(input),
            ..ToolCallUpdate::default()
        }),
    })
}

/// The writer refuses what the reader would, so that the other end of a
/// connection never gets a message that it refuses.
#[test]
fn a_message_the_reader_would_refuse_is_not_written() {
    let written = update(61, "").write().unwrap();
    assert_eq!(read(written.as_bytes()), Ok(update(61, "")));
    assert_eq!(update(62, "").write(), Err(Refusal::NotJson));
    let shell = written.len();
    let longest = update(61, &"a".repeat(acp::MAX_MESSAGE - shell));
    let written = longest.write().unwrap();
    assert_eq!(written.len(), acp::MAX_MESSAGE);
    assert_eq!(read(written.as_bytes()), Ok(longest));
    let longer = update(61, &"a".repeat(acp::MAX_MESSAGE - shell + 1));
    assert_eq!(longer.write(), Err(Refusal::TooLong));
}

#[test]
fn config_options_refuse_invalid_kinds_and_values() {
    for (result, expected) in [
        (
            r#"{"sessionId":"s","configOptions":"bad"}"#,
            "result.configOptions is not an array",
        ),
        (
            r#"{"sessionId":"s","configOptions":[{"id":"m","name":"M","type":"number","currentValue":1}]}"#,
            r#"result.configOptions[0].type can't be "number""#,
        ),
        (
            r#"{"sessionId":"s","configOptions":[{"id":"m","name":"M","type":"select","currentValue":1,"options":[]}]}"#,
            "result.configOptions[0].currentValue is not a string",
        ),
        (
            r#"{"sessionId":"s","configOptions":[{"id":"m","name":"M","type":"boolean","currentValue":"yes"}]}"#,
            "result.configOptions[0].currentValue is not true or false",
        ),
        (
            r#"{"sessionId":"s","configOptions":[{"id":"m","name":"M","type":"select","currentValue":"a","options":[{"group":"g","name":"G","options":[]},{"value":"a","name":"A"}]}]}"#,
            "result.configOptions[0].options[1].group is missing",
        ),
    ] {
        let value = extensions::json::parse(result).unwrap();
        let error = acp::Answer::read(Method::NewSession, &value).unwrap_err();
        assert_eq!(error.0, expected, "{result}");
    }
}

#[test]
fn auth_mode_and_config_option_messages_refuse_invalid_members() {
    for (params, why) in [
        (
            r#""authenticate","params":{}"#,
            "params.methodId is missing",
        ),
        (
            r#""authenticate","params":{"methodId":1}"#,
            "params.methodId is not a string",
        ),
        (
            r#""session/set_mode","params":{"sessionId":"s"}"#,
            "params.modeId is missing",
        ),
        (
            r#""session/set_config_option","params":{"sessionId":"s","configId":"m","value":true}"#,
            "params.value is not a string",
        ),
        (
            r#""session/set_config_option","params":{"sessionId":"s","configId":"m","type":"boolean","value":"yes"}"#,
            "params.value is not true or false",
        ),
    ] {
        let message = format!(r#"{{"jsonrpc":"2.0","id":1,"method":{params}}}"#);
        match read(message.as_bytes()) {
            Err(Refusal::Invalid { why: found, .. }) => assert_eq!(found.0, why, "{message}"),
            other => panic!("{message} read as {other:?}"),
        }
    }
    for (method, result, expected) in [
        (
            Method::Initialize,
            r#"{"protocolVersion":1,"authMethods":[{"id":"a"}]}"#,
            "result.authMethods[0].name is missing",
        ),
        (
            Method::Initialize,
            r#"{"protocolVersion":1,"authMethods":[{"id":"a","name":"A","type":1}]}"#,
            "result.authMethods[0].type is not a string",
        ),
        (
            Method::NewSession,
            r#"{"sessionId":"s","modes":{"currentModeId":"default"}}"#,
            "result.modes.availableModes is missing",
        ),
        (
            Method::NewSession,
            r#"{"sessionId":"s","modes":{"currentModeId":"default","availableModes":[{"id":"default"}]}}"#,
            "result.modes.availableModes[0].name is missing",
        ),
        (
            Method::SetConfigOption,
            r#"{}"#,
            "result.configOptions is missing",
        ),
    ] {
        let value = extensions::json::parse(result).unwrap();
        let error = acp::Answer::read(method, &value).unwrap_err();
        assert_eq!(error.0, expected, "{result}");
    }
}

#[test]
fn usage_update_user_message_and_load_session_refuse_invalid_members() {
    for (params, why) in [
        (
            r#""session/load","params":{"cwd":"/","mcpServers":[]}"#,
            "params.sessionId is missing",
        ),
        (
            r#""session/load","params":{"sessionId":"s","mcpServers":[]}"#,
            "params.cwd is missing",
        ),
        (
            r#""session/load","params":{"sessionId":"s","cwd":"/"}"#,
            "params.mcpServers is missing",
        ),
        (
            r#""session/load","params":{"sessionId":"s","cwd":"/","mcpServers":[{"command":"x"}]}"#,
            "params.mcpServers[0].name is missing",
        ),
        (
            r#""session/load","params":{"sessionId":"s","cwd":"/","mcpServers":[],"systemPrompt":"bad"}"#,
            "params.systemPrompt is not an object",
        ),
    ] {
        let message = format!(r#"{{"jsonrpc":"2.0","id":1,"method":{params}}}"#);
        match read(message.as_bytes()) {
            Err(Refusal::Invalid { why: found, .. }) => assert_eq!(found.0, why, "{message}"),
            other => panic!("{message} read as {other:?}"),
        }
    }
    for (update, why) in [
        (
            r#"{"sessionUpdate":"usage_update","size":10}"#,
            "params.update.used is missing",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":10}"#,
            "params.update.size is missing",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":-1,"size":10}"#,
            "params.update.used is not a non-negative whole number",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":1.5,"size":10}"#,
            "params.update.used is not a non-negative whole number",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":1e1,"size":10}"#,
            "params.update.used is not a non-negative whole number",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":-0,"size":10}"#,
            "params.update.used is not a non-negative whole number",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":1,"size":10,"cost":{"currency":"USD"}}"#,
            "params.update.cost.amount is missing",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":1,"size":10,"cost":{"amount":1e400,"currency":"USD"}}"#,
            "params.update.cost.amount is not a finite number",
        ),
        (
            r#"{"sessionUpdate":"usage_update","used":1,"size":10,"cost":{"amount":0.5}}"#,
            "params.update.cost.currency is missing",
        ),
        (
            r#"{"sessionUpdate":"user_message_chunk"}"#,
            "params.update.content is missing",
        ),
        (
            r#"{"sessionUpdate":"user_message_chunk","content":{"type":"image","data":"AA==","mimeType":"image/png"}}"#,
            r#"params.update.content.type can't be "image""#,
        ),
    ] {
        let message = format!(
            r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{update}}}}}"#
        );
        match read(message.as_bytes()) {
            Err(Refusal::Invalid { why: found, .. }) => assert_eq!(found.0, why, "{message}"),
            other => panic!("{message} read as {other:?}"),
        }
    }
    for amount in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let bad = Message::Notification(Notification::Update {
            session_id: "s".to_string(),
            update: SessionUpdate::UsageUpdate(UsageUpdate {
                used: 1,
                size: 10,
                cost: Some(Cost {
                    amount,
                    currency: "USD".to_string(),
                }),
            }),
        });
        assert_eq!(bad.write(), Err(Refusal::NotJson));
    }
    let bad_load_result = extensions::json::parse(r#"{"modes":{"currentModeId":"a"}}"#).unwrap();
    assert_eq!(
        acp::Answer::read(Method::LoadSession, &bad_load_result)
            .unwrap_err()
            .0,
        "result.modes.availableModes is missing"
    );
}
