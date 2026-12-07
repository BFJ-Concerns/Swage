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

struct RewriteReply;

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
async fn streams_the_reply_rewritten_by_the_finished_response_hook() {
    assert_stream_matches_record(
        &["Original ", "reply."],
        None,
        Some(RewriteReply),
        "Rewritten reply.",
        None,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_the_same_registered_secret_redaction_as_the_record() {
    assert_stream_matches_record(
        &[r#"{"pin":7391"#, "8264}"],
        Some("73918264"),
        None,
        r#"{"pin":"[REDACTED_SECRET]"}"#,
        None,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registered_secret_does_not_delay_safe_text_until_provider_finishes() {
    assert_stream_matches_record(
        &["Here is the reply. Key: 7391", "8264."],
        Some("73918264"),
        None,
        "Here is the reply. Key: [REDACTED_SECRET].",
        Some("Here is the reply. Key: "),
    )
    .await;
}

async fn assert_stream_matches_record(
    chunks: &[&str],
    registered_secret: Option<&str>,
    hook: Option<RewriteReply>,
    expected: &str,
    first_token: Option<&str>,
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
        let mut events = Vec::new();
        for (index, &content) in chunks.iter().enumerate() {
            tx.send(StreamChunk::Delta {
                content: content.into(),
            })
            .await
            .unwrap();
            if index == 0
                && let Some(expected) = first_token
            {
                events = ws_collect_until(&mut stream, "token", Duration::from_secs(10)).await;
                assert_eq!(events.last().unwrap()["content"], expected);
            }
        }
        tx.send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .unwrap();
        events.extend(ws_collect_through(&mut stream, "turn_complete").await);
        let streamed: String = events
            .iter()
            .filter(|event| event["type"] == "token")
            .map(|event| event["content"].as_str().unwrap())
            .collect();

        let (_, conversation) =
            live_http_json(gateway.address, reqwest::Method::GET, &path, None).await;
        let reply = conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "assistant")
            .unwrap();
        assert_eq!(reply["content"], expected);
        assert_eq!(streamed, expected);
    })
    .await;
}
