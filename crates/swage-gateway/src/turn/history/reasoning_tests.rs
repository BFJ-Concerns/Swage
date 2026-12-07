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
    served_by_house(swage_config::Protocol::Anthropic, "claude-test", replay)
}

/// A conversation on `model` served by the provider `house` over `protocol`,
/// its reasoning sent back as `replay` sets.
fn served_by_house(
    protocol: swage_config::Protocol,
    model: &str,
    replay: Option<ReasoningReplay>,
) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "house:model".into();
    config.models.entries.insert(
        "house:model".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "house".into(),
            model_id: model.into(),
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
            protocol,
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
/// request carries none; off, no request does. Whatever the setting, the
/// tool round goes back with the text it came with, as on the request
/// straight after it, and the reply with its own.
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
                "tool round: Checking. ".to_owned(),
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
                match message.tool_replay() {
                    Some(parts) => format!(
                        "tool round: {}",
                        parts
                            .iter()
                            .filter_map(|part| match part {
                                swage_core::ToolReplayPart::Text { text } => Some(text.as_str()),
                                _ => None,
                            })
                            .collect::<String>()
                    ),
                    None => message.text_content(),
                },
            )
        })
        .collect()
}

/// Two turns under `config`: a tool round and a reply, each returning
/// reasoning, then a reply. The requests the provider was sent.
async fn two_turns(config: swage_config::ResolvedConfig) -> Vec<swage_core::CompletionRequest> {
    two_turns_returning(
        config,
        vec![vec![
            StreamChunk::NativeReasoning(kept("house", "before-call")),
            StreamChunk::Delta {
                content: "Checking. ".into(),
            },
        ]],
        vec![
            StreamChunk::NativeReasoning(kept("house", "before-reply")),
            StreamChunk::NativeReasoning(kept("mirror", "from-mirror")),
            StreamChunk::Delta {
                content: "first complete".into(),
            },
        ],
    )
    .await
}

/// A Gemini model's tool round that came as two signed text parts and a
/// call goes back on the next turn as it came: each text part with its own
/// signature, ahead of the call, then the next tool round, which returned no
/// signature, with its own text, and the reply after them.
#[tokio::test(flavor = "multi_thread")]
async fn a_gemini_tool_round_goes_back_on_the_next_turn_as_its_signed_parts() {
    let signed = |signature: &str, item: serde_json::Value| NativeReasoning {
        format: NativeReasoningFormat::GoogleGenerateContent,
        provider: "house".into(),
        model: "gemini-test".into(),
        item: {
            let mut item = item;
            item["thoughtSignature"] = signature.into();
            item
        },
    };
    let requests = two_turns_returning(
        served_by_house(swage_config::Protocol::Google, "gemini-test", None),
        vec![
            vec![
                StreamChunk::Delta {
                    content: "Checking.".into(),
                },
                StreamChunk::Delta {
                    content: "More checking.".into(),
                },
                StreamChunk::NativeReasoning(signed(
                    "signed-call",
                    serde_json::json!({"call_id": "c1"}),
                )),
                StreamChunk::NativeReasoning(signed(
                    "signed-checking",
                    serde_json::json!({"text": "Checking.", "text_from_end": 23}),
                )),
                StreamChunk::NativeReasoning(signed(
                    "signed-more",
                    serde_json::json!({"text": "More checking.", "text_from_end": 14}),
                )),
            ],
            vec![StreamChunk::Delta {
                content: "Again.".into(),
            }],
        ],
        vec![StreamChunk::Delta {
            content: "Done.".into(),
        }],
    )
    .await;
    assert_eq!(
        requests.len(),
        4,
        "three rounds, then the next turn's first"
    );

    let gemini = swage_provider::google::GoogleProvider::from_config(
        swage_provider::ProviderConfig::new("key", "gemini-test", "http://house.invalid")
            .with_provider_id("house"),
    );
    for (request, when) in [
        (&requests[1], "after the call"),
        (&requests[3], "next turn"),
    ] {
        let wire = gemini.provider_request_snapshot(request, true);
        let model_turns: Vec<&serde_json::Value> = wire["body"]["contents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|content| content["role"] == "model")
            .collect();
        assert_eq!(
            model_turns[0]["parts"],
            serde_json::json!([
                {"text": "Checking.", "thoughtSignature": "signed-checking"},
                {"text": "More checking.", "thoughtSignature": "signed-more"},
                {
                    "functionCall": {"id": "c1", "name": "echo", "args": {"text": "hi"}},
                    "thoughtSignature": "signed-call"
                },
            ]),
            "{when}"
        );
        if when == "next turn" {
            assert_eq!(
                model_turns[1]["parts"][0],
                serde_json::json!({"text": "Again."})
            );
            assert_eq!(model_turns[1]["parts"][1]["functionCall"]["id"], "c2");
            assert_eq!(
                model_turns[2]["parts"],
                serde_json::json!([{"text": "Done."}])
            );
        }
    }
}

/// Two turns under `config`: tool rounds each returning one of
/// `tool_rounds` before its call to the echo tool (`c1`, `c2`, ...), and a
/// reply returning `reply`; then a reply. The requests the provider was
/// sent.
async fn two_turns_returning(
    config: swage_config::ResolvedConfig,
    tool_rounds: Vec<Vec<StreamChunk>>,
    reply: Vec<StreamChunk>,
) -> Vec<swage_core::CompletionRequest> {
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
    let done = || StreamChunk::Done {
        finish_reason: None,
    };
    let mut rounds: Vec<Vec<StreamChunk>> = tool_rounds
        .into_iter()
        .enumerate()
        .map(|(index, chunks)| {
            chunks
                .into_iter()
                .chain([
                    StreamChunk::ToolUse {
                        call_id: format!("c{}", index + 1),
                        name: tool.name().into(),
                        arguments: serde_json::json!({ "text": "hi" }),
                    },
                    done(),
                ])
                .collect()
        })
        .collect();
    rounds.extend([
        reply.into_iter().chain([done()]).collect(),
        vec![
            StreamChunk::Delta {
                content: "second complete".into(),
            },
            done(),
        ],
    ]);
    let (provider, captured) = CapturingMultiRoundProvider::new(rounds);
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
