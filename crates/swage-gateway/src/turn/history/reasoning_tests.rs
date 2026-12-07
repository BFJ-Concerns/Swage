use std::sync::Arc;

use swage_core::{NativeReasoning, NativeReasoningFormat, ReasoningReplay, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingMultiRoundProvider, EchoMockTool};
use crate::turn::process_turn;

fn kept(provider: &str, signature: &str) -> NativeReasoning {
    NativeReasoning {
        format: NativeReasoningFormat::AnthropicMessages,
        provider: provider.into(),
        model: "claude-test".into(),
        item: serde_json::json!({"type": "thinking", "thinking": "", "signature": signature}),
    }
}

/// A conversation on `claude-test` served by the Anthropic provider
/// `house`, its reasoning sent back as `replay` sets.
fn house_config(replay: Option<ReasoningReplay>) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "house:claude".into();
    config.models.entries.insert(
        "house:claude".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "house".into(),
            model_id: "claude-test".into(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                reasoning_replay: replay,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "house".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Anthropic,
            base_url: Some("http://house.invalid".into()),
            ..Default::default()
        },
    );
    config
}

/// The reasoning a model returned is sent back to it as far as the model is
/// set to have it sent. Unset, it goes back on the request straight after
/// its tool round, and again on the next turn's first request: there with
/// the tool round it led to, and with the reply the turn ended on, but not
/// what another provider returned. Within a turn only, the next turn's first
/// request carries none; off, no request does.
#[tokio::test(flavor = "multi_thread")]
async fn earlier_reasoning_is_sent_back_as_far_as_the_model_is_set_to() {
    for replay in [
        None,
        Some(ReasoningReplay::ToolRounds),
        Some(ReasoningReplay::Off),
    ] {
        let requests = two_turns(house_config(replay)).await;
        assert_eq!(requests.len(), 3, "two rounds, then the next turn's first");
        let tool_round = |signatures: &[&str]| {
            (
                signatures.iter().map(|&s| s.to_owned()).collect::<Vec<_>>(),
                "tool round".to_owned(),
            )
        };
        let reply = |signatures: &[&str]| {
            (
                signatures.iter().map(|&s| s.to_owned()).collect::<Vec<_>>(),
                "first complete".to_owned(),
            )
        };
        let (after_tool, next_turn) = match replay {
            None => (
                vec![tool_round(&["before-call"])],
                vec![tool_round(&["before-call"]), reply(&["before-reply"])],
            ),
            Some(ReasoningReplay::ToolRounds) => (
                vec![tool_round(&["before-call"])],
                vec![tool_round(&[]), reply(&[])],
            ),
            Some(_) => (vec![tool_round(&[])], vec![tool_round(&[]), reply(&[])]),
        };
        assert_eq!(reasoning_of(&requests[1]), after_tool, "{replay:?}");
        assert_eq!(reasoning_of(&requests[2]), next_turn, "{replay:?}");
    }
}

fn reasoning_of(request: &swage_core::CompletionRequest) -> Vec<(Vec<String>, String)> {
    request
        .messages
        .iter()
        .filter(|message| message.role() == Role::Assistant)
        .map(|message| {
            (
                message
                    .reasoning()
                    .iter()
                    .map(|kept| kept.item["signature"].as_str().unwrap().to_owned())
                    .collect(),
                if message.tool_replay().is_some() {
                    "tool round".to_owned()
                } else {
                    message.text_content()
                },
            )
        })
        .collect()
}

/// Two turns under `config`: a tool round and a reply, each returning
/// reasoning, then a reply. The requests the provider was sent.
async fn two_turns(config: swage_config::ResolvedConfig) -> Vec<swage_core::CompletionRequest> {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let session_id = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session")
        .id;
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let tool: Arc<dyn crate::tool::Tool> = Arc::new(EchoMockTool);
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::NativeReasoning(kept("house", "before-call")),
            StreamChunk::ToolUse {
                call_id: "c1".into(),
                name: tool.name().into(),
                arguments: serde_json::json!({ "text": "hi" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::NativeReasoning(kept("house", "before-reply")),
            StreamChunk::NativeReasoning(kept("mirror", "from-mirror")),
            StreamChunk::Delta {
                content: "first complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "second complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![tool]),
        None,
    );

    for input in ["Use echo", "Continue"] {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            input.to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("turn should complete");
    }
    captured.lock().unwrap().clone()
}
