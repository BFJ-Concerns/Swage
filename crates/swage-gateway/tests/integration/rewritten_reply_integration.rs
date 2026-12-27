#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::json;
use swage_config::ResolvedConfig;
use swage_core::{FinishReason, StreamChunk};
use swage_gateway::{
    fixtures::ChannelProvider, server::build_router, state::AppState, tool::ToolDispatcher,
};
use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
use swage_storage::SqliteStorage;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::support::{
    LiveTestGateway, journey, live_http_json, scratch_tempdir, ws_collect_through, ws_collect_until,
};

pub(crate) struct RewriteReply;

#[async_trait::async_trait]
impl Hook for RewriteReply {
    fn name(&self) -> &str {
        "rewrite-reply"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        match event {
            HookEvent::AfterResponse { .. } => {
                HookOutcome::ContinueModified(Box::new(HookEvent::AfterResponse {
                    content: "Rewritten reply.".into(),
                }))
            }
            _ => HookOutcome::Continue,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_a_hook_rewrites_is_shown_as_written_and_then_as_recorded() {
    assert_shown_then_recorded(
        &[("Original ", "Original "), ("reply.", "reply.")],
        None,
        Some(RewriteReply),
        "Rewritten reply.",
    )
    .await;
}

/// The reply opens like a document, which masking can only judge whole, and
/// the value is cut across its pieces. Only the masked document can be sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registered_secret_is_masked_before_the_view_or_record_gets_it() {
    assert_shown_then_recorded(
        &[
            (r#"{"pin":7391"#, ""),
            ("8264}", r#"{"pin":"[REDACTED_SECRET]"}"#),
        ],
        Some("73918264"),
        None,
        r#"{"pin":"[REDACTED_SECRET]"}"#,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_quoted_reply_is_masked_as_it_arrives_and_when_reopened() {
    assert_shown_then_recorded(
        &[
            (r"fruit Autumn\", "fruit "),
            (r"'s\ pears done", "[REDACTED_SECRET] done"),
        ],
        Some("Autumn's pears"),
        None,
        "fruit [REDACTED_SECRET] done",
    )
    .await;
}

/// Each safe passage reaches the view before the model writes the next.
/// Once the turn has ended the view is sent the reply the record holds.
async fn assert_shown_then_recorded(
    chunks: &[(&str, &str)],
    registered_secret: Option<&str>,
    hook: Option<RewriteReply>,
    recorded: &str,
) {
    journey(async {
        let root = scratch_tempdir();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let registry = hook.map(|hook| {
            let mut registry = HookRegistry::new();
            registry.register(HookRegistration::new(Arc::new(hook)));
            Arc::new(registry)
        });
        let (tx, rx) = mpsc::channel(chunks.len() + 1);
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(ChannelProvider::new("test-model", vec![rx])),
            ResolvedConfig::default(),
            ToolDispatcher::allow_all(vec![]),
            registry,
            root.path().to_owned(),
        );
        let secret_file = root.path().join("fixture-token");
        if let Some(value) = registered_secret {
            std::fs::write(&secret_file, value).unwrap();
        }
        let gateway = LiveTestGateway::start(build_router(state), root).await;
        if registered_secret.is_some() {
            let (status, _) = live_http_json(
                gateway.address,
                reqwest::Method::POST,
                "/api/secrets",
                Some(json!({
                    "name": "Fixture token",
                    "material_kind": "oauth_access_token",
                    "owner_kind": "harness",
                    "backend_kind": "file",
                    "scope_kind": "provider",
                    "scope_id": "test-model",
                    "external_reference": secret_file,
                })),
            )
            .await;
            assert_eq!(status, reqwest::StatusCode::CREATED);
        }
        let (_, conversation) = live_http_json(
            gateway.address,
            reqwest::Method::POST,
            "/api/conversations",
            None,
        )
        .await;
        let id = conversation["id"].as_str().unwrap();
        let path = format!("/api/conversations/{id}");
        let url = format!("ws://{}{path}/ws", gateway.address);
        let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let (mut sink, mut stream) = socket.split();

        sink.send(Message::Text(
            json!({"type": "send_message", "content": "Reply"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        for &(content, expected) in chunks {
            tx.send(StreamChunk::Delta {
                content: content.into(),
            })
            .await
            .unwrap();
            if expected.is_empty() {
                continue;
            }
            let events = ws_collect_until(&mut stream, "token", Duration::from_secs(10)).await;
            assert_eq!(events.last().unwrap()["content"], expected);
        }
        tx.send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .unwrap();
        let mut events = ws_collect_through(&mut stream, "turn_complete").await;
        events.extend(
            ws_collect_until(&mut stream, "message_appended", Duration::from_secs(10)).await,
        );
        assert!(events.iter().all(|event| event["type"] != "token"));
        assert_eq!(events.last().unwrap()["message"]["content"], recorded);

        let (_, conversation) =
            live_http_json(gateway.address, reqwest::Method::GET, &path, None).await;
        let reply = conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "assistant")
            .unwrap();
        assert_eq!(reply["content"], recorded);
    })
    .await;
}
