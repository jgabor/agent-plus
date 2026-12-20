//! Checks `crates/mcp` against the official MCP Rust SDK (`rmcp`) as an
//! oracle, driving our server with `rmcp`'s client in both the `2026-07-28`
//! stateless lifecycle (`server/discover` + per-request `_meta`) and the
//! legacy `initialize` handshake (`2025-11-25` and `2025-06-18`).

use mcp::{Carried, Offered, Point, Tool, Window};
use rmcp::RoleClient;
use rmcp::model::{
    CacheScope, CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, ErrorCode,
    Implementation, ProtocolVersion, ServerCapabilities,
};
use rmcp::service::{ClientInitializeError, ClientLifecycleMode, ClientServiceExt, RunningService};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

const BOTH: Offered = Offered {
    computer: true,
    agents: true,
};

fn fake_host(tool: &Tool) -> Result<Carried, String> {
    match tool {
        Tool::Screenshot => Ok(Carried::Png(b"\x89PNG".to_vec())),
        Tool::PointerMove(Point { x: 1280.., .. }) => {
            Err("(1280, 0) is outside the 1280 by 800 screen".to_owned())
        }
        Tool::Windows => Ok(Carried::Windows(vec![Window {
            id: 1,
            title: "Demo".to_owned(),
            app_id: "org.example".to_owned(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            focused: true,
        }])),
        Tool::ListAgents => Ok(Carried::Agents(vec!["reviewer".to_owned()])),
        Tool::StopAgent { .. } => Ok(Carried::Stopped),
        Tool::StartAgent { .. } | Tool::MessageAgent { .. } | Tool::WaitAgent { .. } => {
            Ok(Carried::Turn {
                run: "ab12cd34".to_owned(),
                stop: Some("end_turn".to_owned()),
                text: "Done.".to_owned(),
            })
        }
        Tool::Launch(_) => Ok(Carried::Opened {
            window: 2,
            settled: true,
        }),
        Tool::Capture(_) => Ok(Carried::Png(b"\x89PNG win".to_vec())),
        Tool::UiTree(_) => Ok(Carried::Tree(r#"{"id":"/a","children":[]}"#.to_owned())),
        _ => Ok(Carried::Settled),
    }
}

/// Spawns our `mcp::answer` server over an in-memory newline-delimited stream
/// and returns the client half.
fn spawn_server(offered: Offered) -> DuplexStream {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server_io);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.is_empty() {
                continue;
            }
            if let Some(answer) = mcp::answer(line.as_bytes(), offered, &fake_host) {
                let frame = format!("{}\n", answer.json());
                if write.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
                if write.flush().await.is_err() {
                    break;
                }
            }
        }
    });
    client_io
}

fn client_config(version: ProtocolVersion) -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("oracle-client", "0.0.0"),
    )
    .with_protocol_version(version)
}

fn assert_tools_only_capability(capabilities: &ServerCapabilities) {
    assert!(capabilities.tools.is_some(), "{capabilities:?}");
    assert!(capabilities.experimental.is_none(), "{capabilities:?}");
    assert!(capabilities.extensions.is_none(), "{capabilities:?}");
    assert!(capabilities.logging.is_none(), "{capabilities:?}");
    assert!(capabilities.completions.is_none(), "{capabilities:?}");
    assert!(capabilities.prompts.is_none(), "{capabilities:?}");
    assert!(capabilities.resources.is_none(), "{capabilities:?}");
    assert!(capabilities.extra.is_empty(), "{capabilities:?}");
}

async fn exercise_session(
    service: RunningService<RoleClient, ClientConfig>,
    expected_version: ProtocolVersion,
) {
    let info = service.peer_info().expect("peer info");
    assert_eq!(info.protocol_version, expected_version);
    assert_eq!(
        info.server_info.as_ref().map(|s| s.name.as_str()),
        Some(mcp::NAME)
    );
    assert_tools_only_capability(&info.capabilities);

    let listed = service.list_tools(None).await.expect("tools/list");
    assert_eq!(listed.tools.len(), 21);
    assert!(listed.tools.iter().any(|tool| tool.name == "screenshot"));
    assert!(listed.tools.iter().any(|tool| tool.name == "list_agents"));
    if expected_version == ProtocolVersion::V_2026_07_28 {
        assert_eq!(listed.ttl_ms, Some(0));
        assert_eq!(listed.cache_scope, Some(CacheScope::Private));
    } else {
        assert_eq!(listed.ttl_ms, None);
        assert_eq!(listed.cache_scope, None);
    }

    let shot = service
        .call_tool(CallToolRequestParams::new("screenshot"))
        .await
        .expect("screenshot");
    assert_ne!(shot.is_error, Some(true));
    match &shot.content[0] {
        ContentBlock::Image(img) => {
            assert_eq!(img.mime_type, "image/png");
            assert_eq!(img.data, "iVBORw==");
        }
        other => panic!("expected image content, got {other:?}"),
    }

    let moved = service
        .call_tool(
            CallToolRequestParams::new("pointer_move")
                .with_arguments(json!({"x": 1280, "y": 0}).as_object().unwrap().clone()),
        )
        .await
        .expect("pointer_move refusal");
    assert_eq!(moved.is_error, Some(true));
    match &moved.content[0] {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "(1280, 0) is outside the 1280 by 800 screen");
        }
        other => panic!("expected text content, got {other:?}"),
    }

    let batched = service
        .call_tool(
            CallToolRequestParams::new("batch").with_arguments(
                json!({"steps": [{"name": "windows"}, {"name": "screenshot"}]})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("batch");
    assert_ne!(batched.is_error, Some(true));
    assert_eq!(batched.content.len(), 2);

    service.cancel().await.expect("clean shutdown");
}

#[test]
fn error_codes_and_versions_match_rmcp() {
    assert_eq!(mcp::HEADER_MISMATCH, ErrorCode::HEADER_MISMATCH.0);
    assert_eq!(
        mcp::UNSUPPORTED_PROTOCOL_VERSION,
        ErrorCode::UNSUPPORTED_PROTOCOL_VERSION.0
    );
    assert_eq!(
        mcp::VERSIONS,
        [
            ProtocolVersion::V_2026_07_28.as_str(),
            ProtocolVersion::V_2025_11_25.as_str(),
            ProtocolVersion::V_2025_06_18.as_str(),
        ]
    );
}

#[tokio::test]
async fn rmcp_client_drives_server_in_2026_07_28_discover_and_auto_modes() {
    let client = client_config(ProtocolVersion::V_2026_07_28)
        .serve_with_lifecycle(
            spawn_server(BOTH),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("2026-07-28 discover handshake");
    exercise_session(client, ProtocolVersion::V_2026_07_28).await;

    let client = client_config(ProtocolVersion::V_2026_07_28)
        .serve_with_lifecycle(
            spawn_server(BOTH),
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        )
        .await
        .expect("auto mode prefers 2026-07-28");
    exercise_session(client, ProtocolVersion::V_2026_07_28).await;
}

#[tokio::test]
async fn rmcp_client_negotiates_past_unsupported_version_and_fails_when_none_matches() {
    let future: ProtocolVersion = serde_json::from_str("\"2099-01-01\"").unwrap();

    // Client prefers an unknown future version, then 2026-07-28: our
    // UnsupportedProtocolVersionError (-32022) lets rmcp retry with 2026-07-28.
    let client = client_config(future.clone())
        .serve_with_lifecycle(
            spawn_server(BOTH),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![future.clone(), ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("fallback to 2026-07-28 after UnsupportedProtocolVersionError");
    exercise_session(client, ProtocolVersion::V_2026_07_28).await;

    // Client offers only an unsupported version: rmcp sees supported=["2026-07-28"].
    let err = client_config(future.clone())
        .serve_with_lifecycle(
            spawn_server(BOTH),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![future],
            },
        )
        .await
        .expect_err("no compatible version");
    match err {
        ClientInitializeError::NoCompatibleProtocolVersion {
            server_supported, ..
        } => {
            assert_eq!(server_supported, vec![ProtocolVersion::V_2026_07_28]);
        }
        other => panic!("expected NoCompatibleProtocolVersion, got {other:?}"),
    }
}

#[tokio::test]
async fn rmcp_client_drives_server_in_legacy_initialize_handshake() {
    for (asked, expected) in [
        (ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2025_11_25),
        (ProtocolVersion::V_2025_06_18, ProtocolVersion::V_2025_06_18),
        // 2025-03-26 is no longer offered; initialize responds with 2025-11-25.
        (ProtocolVersion::V_2025_03_26, ProtocolVersion::V_2025_11_25),
    ] {
        let client = client_config(asked)
            .serve_with_lifecycle(spawn_server(BOTH), ClientLifecycleMode::Initialize)
            .await
            .expect("legacy initialize handshake");
        exercise_session(client, expected).await;
    }
}
