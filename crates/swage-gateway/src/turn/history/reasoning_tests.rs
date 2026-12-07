use std::sync::Arc;

use swage_core::{NativeReasoning, NativeReasoningFormat, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingMultiRoundProvider, EchoMockTool};
use crate::turn::process_turn;

fn kept(signature: &str) -> NativeReasoning {
    NativeReasoning {
        format: NativeReasoningFormat::AnthropicMessages,
        model: "claude-test".into(),
        item: serde_json::json!({"type": "thinking", "thinking": "", "signature": signature}),
    }
}

/// The reasoning a model returned is sent back to it on the request straight
/// after its tool round, and again on the next turn's first request: there
/// with the tool round it led to, and with the reply the turn ended on.
#[tokio::test(flavor = "multi_thread")]
async fn earlier_reasoning_is_sent_back_after_a_tool_round_and_on_the_next_turn() {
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
            StreamChunk::NativeReasoning(kept("before-call")),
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
            StreamChunk::NativeReasoning(kept("before-reply")),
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
        swage_config::ResolvedConfig::default(),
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

    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "two rounds, then the next turn's first");
    let reasoning_of = |request: &swage_core::CompletionRequest| -> Vec<(Vec<String>, String)> {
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
    };

    assert_eq!(
        reasoning_of(&requests[1]),
        [(vec!["before-call".to_owned()], "tool round".to_owned())]
    );
    assert_eq!(
        reasoning_of(&requests[2]),
        [
            (vec!["before-call".to_owned()], "tool round".to_owned()),
            (vec!["before-reply".to_owned()], "first complete".to_owned()),
        ]
    );
}
