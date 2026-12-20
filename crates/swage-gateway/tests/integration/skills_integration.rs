//! Integration tests for the skills system.
//!
//! These tests verify interactions between multiple tasks' outputs — behaviour
//! that emerges only when skill discovery (swage-config), the SkillsElement
//! (swage-context), activation persistence (swage-storage), and gateway
//! integration (WebSocket events, slash commands, turn assembly) are all
//! working together.

#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::support::{
    WsStream, sandboxed_config_with_approvals, start_live_server, ws_collect_until,
    ws_collect_until_with,
};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite;
use tower::ServiceExt;

use swage_core::{FinishReason, StreamChunk, TokenUsage};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;

const WEBSOCKET_EVENT_DEADLINE: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------------------
// Mock provider — streams tokens with usage metadata
// ---------------------------------------------------------------------------

fn fixed_response_provider(text: &str) -> crate::support::CapturingProvider {
    crate::support::CapturingProvider::repeating(
        "mock-skills-model",
        vec![
            StreamChunk::Delta {
                content: text.to_string(),
            },
            StreamChunk::Usage(TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
            }),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    )
    .0
}

fn fixed_response_provider_with_capture(
    text: &str,
) -> (
    crate::support::CapturingProvider,
    Arc<std::sync::Mutex<Vec<swage_core::CompletionRequest>>>,
) {
    crate::support::CapturingProvider::repeating(
        "mock-skills-model",
        vec![
            StreamChunk::Delta {
                content: text.to_string(),
            },
            StreamChunk::Usage(TokenUsage {
                input_tokens: 100,
                output_tokens: 50,
            }),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_root_lists_orients_and_activates_a_shipped_skill() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    let (provider, requests) = fixed_response_provider_with_capture("Commission ready.");
    let (router, addr, storage) =
        start_test_server_with_config(root, provider, sandboxed_config_with_approvals(vec![]))
            .await;
    let topic = swage_storage::store::TopicStore::general_scope(storage.as_ref())
        .await
        .unwrap();

    let (status, catalogue) = http(
        &router,
        "GET",
        &format!("/api/skills?topic_id={}", topic.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalogue["skills"].as_array().unwrap().len(), 7);
    assert!(
        catalogue["skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|skill| skill["shipped"] == true)
    );
    // A fresh install leaves the skills for building Swage itself off.
    let switched_off = catalogue["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|skill| skill["switched_on"] == false)
        .map(|skill| skill["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        switched_off,
        ["assembly", "commission", "maestro", "shakedown"]
    );

    let (status, switched) = http_with_body(
        &router,
        "PUT",
        "/api/skills/commission/switch",
        Some(json!({"switched_on": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert_eq!(switched, json!({"name": "commission", "switched_on": true}));

    let (status, conversation) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let conversation_id = conversation["id"].as_str().unwrap();
    let (mut sink, mut stream) = connect_ws(addr, conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "/commission shape this project"}),
    )
    .await;
    let activated =
        ws_wait_for_event(&mut stream, "skill_activated", WEBSOCKET_EVENT_DEADLINE).await;
    assert_eq!(activated["name"], "commission");
    ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;

    let captured = requests.lock().unwrap();
    let prompt = captured[0]
        .messages
        .iter()
        .map(|message| message.text_content())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(prompt.contains("commission —"));
    assert!(prompt.contains("research —"));
    assert!(
        !prompt.contains("assembly —"),
        "assembly is still off: {prompt}"
    );
    assert!(!prompt.contains("(shipped)"));
    assert!(
        prompt.contains("Planning is building joint understanding between the user and the model")
    );
    let projected_dir = root.join("generated/shipped-skills/commission");
    assert!(prompt.contains("Active skill: commission."), "{prompt}");
    assert!(
        prompt.contains(&projected_dir.display().to_string()),
        "the skill's own directory is named: {prompt}"
    );
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// Create a skill directory with a SKILL.md at the given path.
/// A topic whose slug matches a `topics/<slug>/` fixture directory, so the
/// gateway resolves that directory as the topic's scope layer.
async fn create_topic(storage: &Arc<SqliteStorage>, slug: &str) -> uuid::Uuid {
    use swage_storage::store::TopicStore;
    storage
        .create(swage_storage::model::NewTopic {
            name: slug.to_string(),
            slug: slug.into(),
        })
        .await
        .expect("create topic")
        .id
}

fn create_skill(base: &std::path::Path, name: &str, description: &str, instructions: &str) {
    let skill_dir = base.join("skills").join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\ndescription: {description}\n---\n\n{instructions}"),
    )
    .unwrap();
}

/// Create a skill with a display name and tool requirements.
fn create_skill_with_tools(
    base: &std::path::Path,
    name: &str,
    display_name: &str,
    description: &str,
    tools: &[&str],
    instructions: &str,
) {
    let skill_dir = base.join("skills").join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();

    let tools_yaml = tools
        .iter()
        .map(|t| format!("  - {t}"))
        .collect::<Vec<_>>()
        .join("\n");

    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: {display_name}\ndescription: {description}\ntools:\n{tools_yaml}\n---\n\n{instructions}"
        ),
    )
    .unwrap();
}

async fn start_test_server_with_config(
    root: &std::path::Path,
    provider: impl LlmProvider + 'static,
    config: swage_config::ResolvedConfig,
) -> (Router, SocketAddr, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.to_path_buf(),
    );
    let router = build_router(state);

    let (addr, _server) = start_live_server(router.clone()).await;

    (router, addr, storage)
}

async fn http(router: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    http_with_body(router, method, uri, None).await
}

async fn http_with_body(
    router: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    };
    let resp = router.clone().oneshot(request.unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;

async fn connect_ws(addr: SocketAddr, conversation_id: &str) -> (WsSink, WsStream) {
    let url = format!("ws://{addr}/api/conversations/{conversation_id}/ws");
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("WebSocket connection should succeed");
    ws.split()
}

async fn ws_send(sink: &mut WsSink, payload: Value) {
    sink.send(tungstenite::Message::Text(payload.to_string().into()))
        .await
        .expect("ws send should succeed");
}

/// Wait for a specific event type, ignoring interleaved stream events.
async fn ws_wait_for_event(stream: &mut WsStream, event_type: &str, timeout: Duration) -> Value {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout_at(deadline, ws_recv_lenient(stream))
            .await
            .unwrap_or_else(|_| {
                panic!("timed out waiting for {event_type} event; recently saw {seen:#?}")
            })
            .unwrap_or_else(|| panic!("WebSocket closed while waiting for {event_type} event"));

        if event.get("type").and_then(|t| t.as_str()) == Some(event_type) {
            return event;
        }
        seen.push(event);
        if seen.len() > 12 {
            seen.remove(0);
        }
    }
}

/// Like ws_recv but returns None on close instead of panicking.
async fn ws_recv_lenient(stream: &mut WsStream) -> Option<Value> {
    loop {
        match stream.next().await {
            Some(Ok(tungstenite::Message::Text(text))) => {
                return Some(serde_json::from_str(&text).unwrap_or(Value::Null));
            }
            Some(Ok(tungstenite::Message::Close(_))) | None => return None,
            Some(Err(_)) => return None,
            _ => continue,
        }
    }
}

// ---------------------------------------------------------------------------
// Integration tests
// ---------------------------------------------------------------------------

/// Proof scenario 1: Slash command → assembly report.
///
/// Creates a topic-level skill with distinctive instructions, invokes it
/// via `/skill-name` in a conversation, and verifies the assembly report
/// includes the skill's content as a skills element with a token count
/// and the skill's name in provenance.
///
/// Spans: skill discovery (config) + activation persistence (storage) +
/// SkillsElement (context) + slash command parsing (gateway) + turn
/// assembly wiring (gateway) + assembly report delivery (gateway).
#[tokio::test(flavor = "multi_thread")]
async fn slash_command_activates_skill_and_appears_in_assembly_report() {
    // Set up a temp directory with a topic-level skill.
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    // Create the Swage config hierarchy: a topic named "research" with a
    // distinctive topic-level skill.
    std::fs::create_dir_all(root.join("topics/research/agents/gateway")).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();
    let topic_dir = root.join("topics/research");
    create_skill(
        &topic_dir,
        "code-review",
        "Structured code review with checklist",
        "Review the code change systematically:\n\n1. Correctness\n2. Edge cases\n3. Clarity",
    );

    let config = sandboxed_config_with_approvals(vec![]);
    let (router, addr, storage) = start_test_server_with_config(
        root,
        fixed_response_provider("I'll review the code."),
        config,
    )
    .await;

    // Create a conversation in that topic.
    let topic_id = create_topic(&storage, "research").await;
    let (status, body) = http(&router, "POST", &format!("/api/topics/{topic_id}/sessions")).await;
    assert_eq!(status, StatusCode::CREATED);
    let conversation_id = body["id"].as_str().unwrap().to_string();

    // Connect WebSocket and subscribe to context events.
    let (mut sink, mut stream) = connect_ws(addr, &conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "subscribe", "channels": ["context"]}),
    )
    .await;

    // Send a slash command to activate the skill and start a turn.
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "/code-review check main.rs"}),
    )
    .await;

    // Collect events — expecting SkillActivated, ContextAssembled, Token(s), TurnComplete.
    let events = ws_collect_until_with(
        &mut stream,
        "turn_complete",
        WEBSOCKET_EVENT_DEADLINE,
        |stream| Box::pin(ws_recv_lenient(stream)),
    )
    .await;

    // Verify SkillActivated event was sent.
    let skill_activated = events
        .iter()
        .find(|e| e["type"] == "skill_activated")
        .expect("expected a skill_activated event");
    assert_eq!(skill_activated["name"], "code-review");
    assert_eq!(
        skill_activated["description"],
        "Structured code review with checklist"
    );
    assert!(
        skill_activated["token_count"].as_u64().unwrap() > 0,
        "skill should have a non-zero token count"
    );

    // Verify assembly report includes the skills element.
    let context_assembled = events
        .iter()
        .find(|e| e["type"] == "context_assembled")
        .expect("expected a context_assembled event");
    let report = &context_assembled["report"];
    let skills_element = report["elements"]
        .as_array()
        .expect("report should have elements")
        .iter()
        .find(|e| e["name"] == "skills")
        .expect("report should include a skills element");

    // The skills element should have a non-zero token count.
    assert!(
        skills_element["token_count"].as_u64().unwrap() > 0,
        "skills element should have tokens when a skill is active"
    );

    // Provenance should mention the skill name.
    let source = skills_element["source"].as_str().unwrap_or("");
    assert!(
        source.contains("code-review"),
        "skills element source should include skill name, got: {source}"
    );
}

/// Proof scenario 2: Agent-level skill auto-activation.
///
/// Creates an agent-level skill, starts a new conversation without any
/// invocation, and verifies the skill's content appears in the assembly
/// report on the first turn.
///
/// Spans: skill discovery (config) + auto-activation on session
/// creation (storage/manager) + SkillsElement (context) + turn assembly
/// wiring (gateway) + assembly report delivery (gateway).
#[tokio::test(flavor = "multi_thread")]
async fn agent_level_skill_appears_in_assembly_without_invocation() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    // Create the config hierarchy with an agent-level skill.
    let agent_dir = root.join("general/agents/gateway");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();

    // Agent-level skill — always active, cannot be deactivated.
    create_skill(
        &agent_dir,
        "persona",
        "Core agent personality and behaviour",
        "You are a helpful coding assistant. Be precise and concise.",
    );

    let config = sandboxed_config_with_approvals(vec![]);
    let (router, addr, _storage) = start_test_server_with_config(
        root,
        fixed_response_provider("Hello! How can I help?"),
        config,
    )
    .await;

    // Create a conversation — agent-level skills should auto-activate.
    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let conversation_id = body["id"].as_str().unwrap().to_string();

    // Connect and subscribe to context events.
    let (mut sink, mut stream) = connect_ws(addr, &conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "subscribe", "channels": ["context"]}),
    )
    .await;

    // Send a plain message — no slash command, no skill invocation.
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "Hello"}),
    )
    .await;

    let events = ws_collect_until_with(
        &mut stream,
        "turn_complete",
        WEBSOCKET_EVENT_DEADLINE,
        |stream| Box::pin(ws_recv_lenient(stream)),
    )
    .await;

    // Assembly report should include the agent-level skill without explicit activation.
    let context_assembled = events
        .iter()
        .find(|e| e["type"] == "context_assembled")
        .expect("expected a context_assembled event");
    let report = &context_assembled["report"];
    let skills_element = report["elements"]
        .as_array()
        .expect("report should have elements")
        .iter()
        .find(|e| e["name"] == "skills")
        .expect("report should include a skills element");

    assert!(
        skills_element["token_count"].as_u64().unwrap() > 0,
        "agent-level skill should contribute tokens on the first turn"
    );

    let source = skills_element["source"].as_str().unwrap_or("");
    assert!(
        source.contains("persona"),
        "skills element source should include agent skill name, got: {source}"
    );
}

/// Proof scenario 3: Cross-turn persistence.
///
/// Activates a skill via slash command, then sends three subsequent messages.
/// Verifies the skill appears in all three assembly reports with consistent
/// content and token count.
///
/// Spans: activation persistence (storage survives across turns) +
/// SkillsElement (context, consistent across assemblies) + turn assembly
/// wiring (gateway reads storage on each turn).
#[tokio::test(flavor = "multi_thread")]
async fn activated_skill_persists_across_multiple_turns() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    std::fs::create_dir_all(root.join("topics/research/agents/gateway")).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();

    let topic_dir = root.join("topics/research");
    create_skill(
        &topic_dir,
        "debug-helper",
        "Debugging assistance",
        "Help the user debug issues step by step.",
    );

    let config = sandboxed_config_with_approvals(vec![]);
    let (provider, requests) = fixed_response_provider_with_capture("Let me help.");
    let (router, addr, storage) = start_test_server_with_config(root, provider, config).await;

    let topic_id = create_topic(&storage, "research").await;
    let (status, body) = http(&router, "POST", &format!("/api/topics/{topic_id}/sessions")).await;
    assert_eq!(status, StatusCode::CREATED);
    let conversation_id = body["id"].as_str().unwrap().to_string();

    let (mut sink, mut stream) = connect_ws(addr, &conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "subscribe", "channels": ["context"]}),
    )
    .await;

    // Turn 1: a bare command activates the skill and remains a real user turn.
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "/debug-helper"}),
    )
    .await;

    // Expect SkillActivated. Use an event-driven wait so a loaded workspace
    // does not turn a slow activation into a false missing-event failure.
    let activated =
        ws_wait_for_event(&mut stream, "skill_activated", WEBSOCKET_EVENT_DEADLINE).await;
    assert_eq!(activated["name"], "debug-helper");

    ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;

    let (status, conversation) = http(
        &router,
        "GET",
        &format!("/api/conversations/{conversation_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == "/debug-helper" }),
        "bare command should be persisted as a user message"
    );
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "bare command should reach the provider"
    );

    // Turns 2–4: send three regular messages. Skill should persist.
    let mut skill_token_counts: Vec<u64> = Vec::new();

    for i in 1..=3 {
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": format!("Message {i}")}),
        )
        .await;

        let events = ws_collect_until(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;
        let context_assembled = events
            .iter()
            .find(|event| event["type"] == "context_assembled")
            .unwrap_or_else(|| panic!("missing assembly on turn {i}: {events:#?}"));
        assert_eq!(
            context_assembled["turn_id"],
            events.last().unwrap()["turn_id"]
        );

        let skills_element = context_assembled["report"]["elements"]
            .as_array()
            .expect("report should have elements")
            .iter()
            .find(|e| e["name"] == "skills")
            .unwrap_or_else(|| panic!("skills element should be present on turn {i}"));

        let token_count = skills_element["token_count"].as_u64().unwrap();
        assert!(
            token_count > 0,
            "skill should contribute tokens on turn {i}"
        );
        skill_token_counts.push(token_count);

        // Verify the skill name persists in provenance.
        let source = skills_element["source"].as_str().unwrap_or("");
        assert!(
            source.contains("debug-helper"),
            "skill should persist in provenance across turns, turn {i}: {source}"
        );
    }

    // Token counts should be consistent across turns (same skill, same content).
    assert_eq!(
        skill_token_counts[0], skill_token_counts[1],
        "skill token count should be consistent between turns 1 and 2"
    );
    assert_eq!(
        skill_token_counts[1], skill_token_counts[2],
        "skill token count should be consistent between turns 2 and 3"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscribed_connection_receives_queued_skill_context_and_usage() {
    let events = observe_queued_skill_turn(true).await;
    let context = events
        .iter()
        .find(|event| event["type"] == "context_assembled")
        .unwrap_or_else(|| panic!("subscribed view missed recorded queued context: {events:#?}"));
    let completed = events.last().unwrap();
    assert_eq!(context["turn_id"], completed["turn_id"]);
    assert!(
        context["report"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|element| element["name"] == "skills"
                && element["source"]
                    .as_str()
                    .unwrap_or("")
                    .contains("debug-helper"))
    );
    assert_eq!(completed["input_tokens"], 100);
    assert_eq!(completed["output_tokens"], 50);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsubscribed_connection_receives_queued_completion_without_observability() {
    let events = observe_queued_skill_turn(false).await;
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "context_assembled"),
        "an unsubscribed view must not receive successful assembly reports: {events:#?}"
    );
    let completed = events.last().unwrap();
    assert!(completed["input_tokens"].is_null());
    assert!(completed["output_tokens"].is_null());
    assert!(completed["cost_microcents"].is_null());
}

async fn observe_queued_skill_turn(subscribe_to_context: bool) -> Vec<Value> {
    let root = tempfile::TempDir::new().unwrap();
    create_skill(
        root.path(),
        "debug-helper",
        "Debugging assistance",
        "Help the user debug issues step by step.",
    );
    let (first_chunks, first_round) = tokio::sync::mpsc::channel(4);
    let (queued_chunks, queued_round) = tokio::sync::mpsc::channel(4);
    let provider = swage_gateway::fixtures::ChannelProvider::new(
        "mock-skills-model",
        vec![first_round, queued_round],
    );
    let mut config = sandboxed_config_with_approvals(vec![]);
    config.runtime.observability.force_on = false;
    let (router, addr, storage) =
        start_test_server_with_config(root.path(), provider, config).await;
    let (status, conversation) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let (mut sink, mut stream) = connect_ws(addr, conversation["id"].as_str().unwrap()).await;
    if subscribe_to_context {
        ws_send(
            &mut sink,
            json!({"type": "subscribe", "channels": ["context"]}),
        )
        .await;
    }
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "/debug-helper"}),
    )
    .await;
    let activated =
        ws_wait_for_event(&mut stream, "skill_activated", WEBSOCKET_EVENT_DEADLINE).await;
    assert_eq!(activated["name"], "debug-helper");
    first_chunks
        .send(StreamChunk::Delta {
            content: "Let me help.".into(),
        })
        .await
        .unwrap();
    ws_wait_for_event(&mut stream, "token", WEBSOCKET_EVENT_DEADLINE).await;

    // Hold the first round open until the socket confirms the follow-up is queued.
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "How do I start?"}),
    )
    .await;
    let queued = ws_wait_for_event(&mut stream, "message_queued", WEBSOCKET_EVENT_DEADLINE).await;
    assert_eq!(queued["queued"]["content"], "How do I start?");
    let queued_id = &queued["queued"]["id"];
    queued_chunks
        .send(StreamChunk::Delta {
            content: "Start by describing the error.".into(),
        })
        .await
        .unwrap();
    queued_chunks
        .send(StreamChunk::Usage(TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
        }))
        .await
        .unwrap();
    for chunks in [first_chunks, queued_chunks] {
        chunks
            .send(StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            })
            .await
            .unwrap();
    }

    let first = ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;
    let events = ws_collect_until(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;
    let drained = events
        .iter()
        .find(|event| event["type"] == "queue_drained")
        .expect("queued input is served by the drain");
    assert_eq!(drained["queued_ids"], json!([queued_id]));
    let completed = events.last().unwrap();
    assert_eq!(completed["turn_id"], drained["turn_id"]);
    assert_ne!(first["turn_id"], completed["turn_id"]);
    let turn_id = completed["turn_id"].as_str().unwrap().parse().unwrap();
    assert!(
        swage_storage::store::ContextSnapshotStore::get_snapshot(storage.as_ref(), turn_id)
            .await
            .unwrap()
            .is_some(),
        "the queued turn assembled and recorded its context"
    );
    events
}

/// A follow-up that names a skill while a turn runs waits for its own turn:
/// the skill is not active while the message is queued, the running turn
/// never assembles it, and the turn that admits the message does.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_message_activates_its_skill_in_its_own_turn() {
    use swage_storage::SkillActivationStore;

    let root = tempfile::TempDir::new().unwrap();
    create_skill(
        root.path(),
        "debug-helper",
        "Debugging assistance",
        "Help the user debug issues step by step.",
    );
    let (first_chunks, first_round) = tokio::sync::mpsc::channel(4);
    let (queued_chunks, queued_round) = tokio::sync::mpsc::channel(4);
    let provider = swage_gateway::fixtures::ChannelProvider::new(
        "mock-skills-model",
        vec![first_round, queued_round],
    );
    let config = sandboxed_config_with_approvals(vec![]);
    let (router, addr, storage) =
        start_test_server_with_config(root.path(), provider, config).await;
    let (status, conversation) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let conversation_id: uuid::Uuid = conversation["id"].as_str().unwrap().parse().unwrap();
    let (mut sink, mut stream) = connect_ws(addr, conversation["id"].as_str().unwrap()).await;
    ws_send(
        &mut sink,
        json!({"type": "subscribe", "channels": ["context"]}),
    )
    .await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "Look at this."}),
    )
    .await;
    first_chunks
        .send(StreamChunk::Delta {
            content: "Looking.".into(),
        })
        .await
        .unwrap();
    ws_wait_for_event(&mut stream, "token", WEBSOCKET_EVENT_DEADLINE).await;

    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "/debug-helper what next?"}),
    )
    .await;
    let queued = ws_wait_for_event(&mut stream, "message_queued", WEBSOCKET_EVENT_DEADLINE).await;
    assert_eq!(queued["queued"]["content"], "/debug-helper what next?");
    assert!(
        storage
            .list_active_skills(conversation_id)
            .await
            .unwrap()
            .is_empty(),
        "a queued message's skill waits for its turn"
    );

    first_chunks
        .send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .unwrap();
    let first = ws_collect_until(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;
    let carries_skill = |events: &[Value]| {
        events.iter().any(|event| {
            event["type"] == "context_assembled"
                && event["report"]["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|element| {
                        element["name"] == "skills"
                            && element["source"]
                                .as_str()
                                .unwrap_or("")
                                .contains("debug-helper")
                    })
        })
    };
    assert!(
        !carries_skill(&first),
        "the running turn never loads it: {first:#?}"
    );

    queued_chunks
        .send(StreamChunk::Delta {
            content: "Describe the error.".into(),
        })
        .await
        .unwrap();
    queued_chunks
        .send(StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        })
        .await
        .unwrap();
    let second = ws_collect_until(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE).await;
    assert!(
        second
            .iter()
            .any(|event| event["type"] == "skill_activated" && event["name"] == "debug-helper"),
        "the queued message's turn activates its skill: {second:#?}"
    );
    assert!(carries_skill(&second), "and assembles it: {second:#?}");
}

/// Deactivation of agent-level skills is rejected.
///
/// Spans: skill discovery (config, agent-level detection) + activation
/// state (storage) + WebSocket dispatch (gateway error handling).
#[tokio::test(flavor = "multi_thread")]
async fn deactivating_agent_level_skill_returns_error() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    let agent_dir = root.join("general/agents/gateway");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();

    create_skill(
        &agent_dir,
        "identity",
        "Agent identity skill",
        "You are a code assistant.",
    );

    let config = sandboxed_config_with_approvals(vec![]);
    let (router, addr, _storage) =
        start_test_server_with_config(root, fixed_response_provider("ok"), config).await;

    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let conversation_id = body["id"].as_str().unwrap().to_string();

    let (mut sink, mut stream) = connect_ws(addr, &conversation_id).await;

    // Try to deactivate the agent-level skill.
    ws_send(
        &mut sink,
        json!({"type": "deactivate_skill", "name": "identity"}),
    )
    .await;

    let events = ws_collect_until_with(&mut stream, "error", WEBSOCKET_EVENT_DEADLINE, |stream| {
        Box::pin(ws_recv_lenient(stream))
    })
    .await;
    let error = events
        .iter()
        .find(|e| e["type"] == "error")
        .expect("expected an error event when deactivating agent-level skill");
    let message = error["message"].as_str().unwrap_or("");
    assert!(
        message.contains("agent-level") || message.contains("Cannot deactivate"),
        "error should explain that agent-level skills cannot be deactivated, got: {message}"
    );
}

/// Skills listing endpoint returns available skills with hierarchy resolution.
///
/// Spans: skill discovery (config, multi-level resolution) + skills
/// endpoint (gateway handler) + hierarchy override (same-name shadowing).
#[tokio::test(flavor = "multi_thread")]
async fn skills_listing_shows_resolved_skills_with_override() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();

    std::fs::create_dir_all(root.join("topics/research/agents/gateway")).unwrap();
    std::fs::write(root.join("config.toml"), "").unwrap();

    // Global skill.
    create_skill_with_tools(
        root,
        "code-review",
        "Code Review",
        "Global code review skill",
        &["read_file"],
        "Review code globally.",
    );

    // Topic skill with the same name — should shadow the global one.
    let topic_base = root.join("topics/research");
    create_skill_with_tools(
        &topic_base,
        "code-review",
        "Topic Code Review",
        "Topic-specific code review",
        &["read_file", "search_files"],
        "Review code for this topic.",
    );

    // A second global skill that should not be shadowed.
    create_skill(
        root,
        "formatting",
        "Code formatting assistance",
        "Format code according to topic standards.",
    );

    let config = sandboxed_config_with_approvals(vec![]);
    let (router, _addr, storage) =
        start_test_server_with_config(root, fixed_response_provider("ok"), config).await;

    let topic_id = create_topic(&storage, "research").await;

    let (status, body) = http(&router, "GET", &format!("/api/skills?topic_id={topic_id}")).await;
    assert_eq!(status, StatusCode::OK);

    let skills = body["skills"]
        .as_array()
        .expect("response should have skills array");

    // code-review should appear topic shadows global.
    let code_reviews: Vec<&Value> = skills
        .iter()
        .filter(|s| s["name"] == "code-review")
        .collect();
    assert_eq!(
        code_reviews.len(),
        1,
        "same-name skill should appear once after override resolution"
    );
    assert_eq!(
        code_reviews[0]["level"], "topic",
        "topic-level skill should shadow global"
    );
    assert_eq!(code_reviews[0]["description"], "Topic-specific code review",);

    // Tool requirements should be present.
    let tools = code_reviews[0]["tools"]
        .as_array()
        .expect("tools should be an array");
    assert!(tools.contains(&json!("read_file")));
    assert!(tools.contains(&json!("search_files")));

    // formatting skill should still be present (no override).
    let formatting = skills
        .iter()
        .find(|s| s["name"] == "formatting")
        .expect("formatting skill should be in the listing");
    assert_eq!(formatting["level"], "global");
}
