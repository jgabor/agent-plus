//! The ACP project's own client drives the server on a socket, so a client
//! that we didn't write reads what the server writes, and writes what the
//! server reads.

mod fake;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CloseSessionRequest, ContentBlock, InitializeRequest, ListSessionsRequest, NewSessionRequest,
    PermissionOptionKind, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionNotification, SessionUpdate,
    StopReason, TextContent, ToolCallContent,
};
use agent_client_protocol::{Agent, Client, Lines, UntypedMessage};
use control::Share;
use fake::{Fake, PATIENCE, said, update};
use futures::StreamExt;
use serde_json::json;
use std::future::Future;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Instant;

/// Runs `future` to its end on this thread, which sleeps until the future
/// wakes it. `ap` has no async runtime, so the test holds these few lines of
/// one.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "the client waited {PATIENCE:?}");
        thread::park_timeout(left);
    }
}

/// The ACP project's line transport on one end of a socket, with the server
/// on a thread at the other end.
fn connect(
    fake: Arc<Fake>,
) -> Lines<
    impl futures::Sink<String, Error = io::Error>,
    impl futures::Stream<Item = io::Result<String>>,
> {
    let (ours, theirs) = UnixStream::pair().unwrap();
    thread::spawn(move || {
        let input = theirs.try_clone().unwrap();
        control::serve(&*fake, None, input, theirs);
    });
    let (lines, incoming) = futures::channel::mpsc::unbounded();
    let reader = BufReader::new(ours.try_clone().unwrap());
    thread::spawn(move || {
        for line in reader.lines() {
            let Ok(line) = line else { return };
            if lines.unbounded_send(line).is_err() {
                return;
            }
        }
    });
    let outgoing = futures::sink::unfold(ours, async |mut ours: UnixStream, line: String| {
        ours.write_all(format!("{line}\n").as_bytes())?;
        Ok::<_, io::Error>(ours)
    });
    Lines::new(outgoing, incoming.map(Ok))
}

#[test]
fn the_acp_project_s_client_takes_a_turn_with_a_question_in_a_session() {
    let fake = Arc::new(Fake {
        shares: vec![Share {
            guest: "/home/agent/project".into(),
            host: "/home/me/project".into(),
        }],
        ..Fake::new()
    });
    // The guest says something, edits a file, asks whether it may run a
    // command, and ends its turn once it has the answer.
    let guest = {
        let fake = fake.clone();
        thread::spawn(move || {
            let (_, run) = fake.run(0);
            let turn = run.sent(0);
            let edit = json!({
                "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Edit main.rs",
                "kind": "edit", "status": "completed",
                "locations": [{"path": "/home/agent/project/main.rs"}, {"path": "/etc/passwd"}],
                "content": [{"type": "diff", "path": "/home/agent/project/main.rs", "newText": "fn main() {}"}],
            });
            run.guest(update("the harness's", said("Editing")));
            run.guest(update("the harness's", edit));
            run.guest(json!({
                "jsonrpc": "2.0", "id": "q", "method": "session/request_permission",
                "params": {
                    "sessionId": "the harness's",
                    "toolCall": {"toolCallId": "c2", "title": "Run `cargo test`", "kind": "execute"},
                    "options": [
                        {"optionId": "always", "name": "Always", "kind": "allow_always"},
                        {"optionId": "once", "name": "Once", "kind": "allow_once"},
                        {"optionId": "no", "name": "No", "kind": "reject_once"},
                    ],
                },
            }));
            let answered = run.sent(1);
            run.guest(
                json!({"jsonrpc": "2.0", "id": turn["id"], "result": {"stopReason": "end_turn"}}),
            );
            run.wait_stopped();
            (turn, answered)
        })
    };
    let updates = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (seen, questions) = (updates.clone(), asked.clone());
    let client = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _connection| {
                seen.lock().unwrap().push(notification);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _connection| {
                let once = (request.options.iter())
                    .find(|option| option.kind == PermissionOptionKind::AllowOnce)
                    .map(|option| option.option_id.clone())
                    .unwrap();
                questions.lock().unwrap().push(request);
                let chosen = SelectedPermissionOutcome::new(once);
                responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Selected(chosen),
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            connect(fake.clone()),
            async |connection: ConnectionTo<Agent>| {
                let initialized = connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert_eq!(initialized.protocol_version, ProtocolVersion::V1);
                let offered = initialized.agent_capabilities;
                assert!(!offered.load_session);
                assert!(offered.prompt_capabilities.embedded_context);
                assert!(!offered.prompt_capabilities.image && !offered.prompt_capabilities.audio);
                assert!(offered.session_capabilities.list.is_some());
                assert!(offered.session_capabilities.close.is_some());
                let meta = offered.meta.unwrap();
                assert_eq!(
                    (meta["ap/agents"].clone(), meta["ap/runs"].clone()),
                    (json!(true), json!(true))
                );
                assert!(initialized.auth_methods.is_empty());

                let agents = connection
                    .send_request(UntypedMessage::new("_ap/agents", json!({}))?)
                    .block_task()
                    .await?;
                assert_eq!(agents, json!({"agents": []}));

                let mut meta = serde_json::Map::new();
                meta.insert("ap/agent".into(), json!("coder"));
                let new = NewSessionRequest::new("/home/me/project").meta(meta);
                let session = connection.send_request(new).block_task().await?;
                assert_eq!(session.session_id.to_string(), "coder1");

                let text = ContentBlock::Text(TextContent::new("fix main.rs"));
                let prompt = PromptRequest::new(session.session_id.clone(), vec![text]);
                let ended = connection.send_request(prompt).block_task().await?;
                assert_eq!(ended.stop_reason, StopReason::EndTurn);

                let listed = connection
                    .send_request(ListSessionsRequest::new())
                    .block_task()
                    .await?;
                let listed: Vec<(String, String)> = (listed.sessions.iter())
                    .map(|info| (info.session_id.to_string(), info.cwd.display().to_string()))
                    .collect();
                assert_eq!(
                    listed,
                    [("coder1".to_string(), "/home/me/project".to_string())]
                );

                let close = CloseSessionRequest::new(session.session_id);
                connection.send_request(close).block_task().await?;
                Ok(())
            },
        );
    block_on(client).unwrap();

    let (turn, answered) = guest.join().unwrap();
    assert_eq!(
        turn["params"]["prompt"],
        json!([{"type": "text", "text": "fix main.rs"}])
    );
    let chosen = json!({"outcome": {"outcome": "selected", "optionId": "once"}});
    assert_eq!(
        answered,
        json!({"jsonrpc": "2.0", "id": "q", "result": chosen})
    );

    let updates = updates.lock().unwrap();
    assert_eq!(updates.len(), 2, "{updates:?}");
    assert!(
        updates
            .iter()
            .all(|update| update.session_id.to_string() == "coder1")
    );
    let SessionUpdate::ToolCall(edit) = &updates[1].update else {
        panic!("{:?}", updates[1]);
    };
    let paths: Vec<String> = (edit.locations.iter())
        .map(|location| location.path.display().to_string())
        .collect();
    assert_eq!(paths, ["/home/me/project/main.rs"]);
    let [ToolCallContent::Diff(diff)] = &edit.content[..] else {
        panic!("{:?}", edit.content);
    };
    assert_eq!(diff.path.display().to_string(), "/home/me/project/main.rs");

    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].session_id.to_string(), "coder1");
    assert_eq!(
        asked[0].tool_call.fields.title.as_deref(),
        Some("Run `cargo test`")
    );
}
