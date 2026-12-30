use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use swage_core::{StorageError, StreamChunk, ToolError, ToolReplayPart};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewMessage, NewThread, NewToolCall, NewTurn, TurnState};
use swage_storage::store::{
    MessageStore, SessionStore, ThreadStore, ToolCallStore, TopicStore, TurnStore,
};
use swage_tool::tool::Tool;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{CapturingProvider, MultiRoundMockProvider, echo_tool};
use crate::turn::process_turn;

#[tokio::test(flavor = "multi_thread")]
async fn later_turn_rebuilds_tool_replay_from_persisted_compact_rows() {
    let (state, session_id) = start_result_turn("first".into(), Arc::new(echo_tool())).await;

    let (second_provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "second complete".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    state.replace_runtime(
        state.active_config(),
        Arc::new(second_provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Continue".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("second turn should complete");

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("second provider request should be captured");
    let assistant_tool_message = captured
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::Assistant
                && message.tool_replay().is_some_and(|replay| {
                    replay
                        .iter()
                        .any(|part| matches!(part, swage_core::ToolReplayPart::ToolCall { .. }))
                })
        })
        .expect("later turn should include assistant tool-use replay");
    let tool_use = assistant_tool_message
        .tool_replay()
        .unwrap()
        .iter()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolCall {
                call_id,
                name,
                arguments,
            } => Some((call_id, name, arguments)),
            _ => None,
        })
        .expect("tool-use replay");
    assert_eq!(tool_use.0, "c1");
    assert_eq!(tool_use.1, "echo");
    assert_eq!(tool_use.2, &serde_json::json!({"text": "first"}));

    let tool_result_message = captured
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::User
                && message.tool_replay().is_some_and(|replay| {
                    replay
                        .iter()
                        .any(|part| matches!(part, swage_core::ToolReplayPart::ToolResult { .. }))
                })
        })
        .expect("later turn should include user tool-result replay");
    let tool_result = tool_result_message
        .tool_replay()
        .unwrap()
        .iter()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult {
                call_id, content, ..
            } => Some((call_id, content)),
            _ => None,
        })
        .expect("tool-result replay");
    assert_eq!(tool_result.0, "c1");
    let envelope: swage_core::CompactToolReplay = serde_json::from_str(tool_result.1)
        .expect("tool result content should be compact replay JSON");
    assert_eq!(envelope.kind, "tool_result");
    assert_eq!(envelope.preview, r#"{"output":"first"}"#);
    assert!(
        envelope
            .full_result_ref
            .as_deref()
            .and_then(swage_core::parse_tool_result_reference)
            .is_some_and(|reference| reference.call_id == "c1" && reference.record_id.is_some()),
        "persisted replay should include a durable full-result reference"
    );
    assert_eq!(envelope.is_error, Some(false));
}

/// A tool that returns a screenshot held in memory, after a field long
/// enough that the stored preview of its result ends before the image.
struct ScreenshotMockTool;

#[async_trait]
impl crate::tool::Tool for ScreenshotMockTool {
    fn name(&self) -> &str {
        "screenshot"
    }
    fn description(&self) -> &str {
        "Take a screenshot"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"text": {"type": "string"}}})
    }
    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        use base64::Engine as _;
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03".to_vec();
        png.extend([0; 8]);
        Ok(serde_json::json!({
            "log": "page loaded ".repeat(400),
            "images": [{
                "data": base64::engine::general_purpose::STANDARD.encode(png),
                "media_type": "image/png",
            }],
        }))
    }
}

/// An image a tool saved on one turn reaches the first request of the next
/// turn as an image, for a model that reads images, and the replayed result
/// names where it is saved even though its stored preview ends before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_tool_image_reaches_the_first_request_of_a_later_turn() {
    let (state, session_id) = start_result_turn("first".into(), Arc::new(ScreenshotMockTool)).await;

    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "openai".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            ..Default::default()
        },
    );
    config.models.default = "gpt".into();
    config.models.entries.insert(
        "gpt".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "openai".into(),
            model_id: "gpt-4o".into(),
            ..Default::default()
        },
    );
    let (second_provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "second complete".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    state.replace_runtime(
        config,
        Arc::new(second_provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(ScreenshotMockTool) as Arc<dyn crate::tool::Tool>
        ]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Continue".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("second turn should complete");

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("second provider request should be captured");
    let (content, images) = captured
        .messages
        .iter()
        .filter_map(|message| message.tool_replay())
        .flatten()
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                content, images, ..
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .expect("the later turn replays the tool result");
    assert_eq!(images.len(), 1, "{images:?}");
    assert!(
        images[0].path.ends_with("/image-0.png") && images[0].path.contains("/c1/"),
        "{}",
        images[0].path
    );
    assert_eq!(images[0].media_type, "image/png");
    assert!(images[0].data.is_some(), "the image is sent with its bytes");
    assert!(
        content.starts_with(&format!("Images this result saved: {}\n", images[0].path)),
        "{content}"
    );
}

/// `text` as the preview string of a replay envelope.
fn json_preview(text: &str) -> serde_json::Value {
    serde_json::json!({ "preview": text })
}

/// Every saved image the replayed text leaves out is named, including one
/// whose path the text holds only within a longer path; one the text quotes
/// whole, plainly or within a replay's preview, is not named again.
#[test]
fn a_replay_names_each_saved_path_its_text_leaves_out() {
    let image = |path: &str| swage_core::ToolResultImage {
        path: path.into(),
        media_type: "image/png".into(),
        width: None,
        height: None,
        data: None,
    };
    let images = [
        image("/out/shot.png"),
        image("/out/second.png"),
        image("/out/kept.png"),
    ];
    let text = r#"{"images":[{"path":"/out/shot.png.backup"},{"path":"/out/kept.png"}"#;

    assert_eq!(
        with_image_paths(text.into(), &images),
        format!("Images this result saved: /out/shot.png, /out/second.png\n{text}")
    );
    assert_eq!(with_image_paths(text.into(), &images[2..]), text);

    let envelope =
        serde_json::to_string(&json_preview(r#"{"images":[{"path":"/out/shot.png"}]}"#)).unwrap();
    assert_eq!(
        with_image_paths(envelope.clone(), &images[..1]),
        envelope,
        "a path quoted inside a replay's preview is named"
    );

    for longer in [
        "/cache/out/shot.png",
        "/out/shot.png+copy",
        "/out/shot.png (copy)",
        "backup/out/shot.png",
    ] {
        let text = format!(r#"{{"images":[{{"path":"{longer}"}}]}}"#);
        assert_eq!(
            with_image_paths(text.clone(), &images[..1]),
            format!("Images this result saved: /out/shot.png\n{text}"),
            "{longer} is not /out/shot.png"
        );
    }
}

/// A replayed result carries its saved images by reference, except where
/// the result itself is withheld for want of secret redaction or of a
/// verified complete text, and leaves
/// out an image whose path now holds a registered secret.
#[test]
fn a_replay_withholds_images_a_secret_would_expose() {
    let secret = "registered-fixture-secret-directory-name";
    let mut record = complete_replay_record("shot");
    record.tool = "browser".into();
    record.result = Some(
        serde_json::json!({"images": [
            {"path": "/out/kept.png", "media_type": "image/png"},
            {"path": format!("/out/{secret}/shot.png"), "media_type": "image/png"},
        ]})
        .to_string(),
    );
    let replay_of = |record: &ToolCallRecord, secret_values: Option<&[String]>| {
        let messages = compact_tool_replay_messages_with_retrieval(
            std::slice::from_ref(record),
            None,
            secret_values,
            &swage_core::DeliveredMaterialFrame::authored(),
            RoundReplies {
                reasoning: &std::collections::BTreeMap::new(),
                text: &std::collections::BTreeMap::new(),
                reply: None,
            },
        )
        .unwrap();
        let paths: Vec<String> = messages
            .iter()
            .flat_map(|message| message.result_images())
            .map(|image| image.path.clone())
            .collect();
        let text = format!("{messages:?}");
        (paths, text)
    };
    let replay = |secret_values: Option<&[String]>| replay_of(&record, secret_values);

    let (paths, _) = replay(Some(&[]));
    assert_eq!(paths.len(), 2, "{paths:?}");

    let (paths, text) = replay(Some(&[secret.to_owned()]));
    assert_eq!(paths, ["/out/kept.png"]);
    assert!(!text.contains(secret), "{text}");

    let (paths, _) = replay(None);
    assert!(
        paths.is_empty(),
        "a withheld result carries no images: {paths:?}"
    );

    // A cut-off result whose complete text cannot be verified is withheld
    // even where the secrets are known, and carries no images either.
    let mut unverifiable = record.clone();
    let mut envelope: swage_core::CompactToolReplay =
        serde_json::from_str(unverifiable.model_result.as_deref().unwrap()).unwrap();
    envelope.truncated = true;
    envelope.sha384 = "0".repeat(96);
    unverifiable.model_result = Some(serde_json::to_string(&envelope).unwrap());
    let (paths, text) = replay_of(&unverifiable, Some(&[secret.to_owned()]));
    assert!(text.contains(REDACTED_SECRET), "{text}");
    assert!(
        paths.is_empty(),
        "a withheld result carries no images: {paths:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn later_snapshot_masks_registered_secret_before_tool_replay_compaction() {
    let _guard = crate::secret::tests::with_secret_env().await;
    let secret = "unique-long-fixture-material-\n".repeat(110);
    let text = format!("prefix {secret}");
    let (state, session_id) = start_result_turn(text, Arc::new(echo_tool())).await;
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Long provider key".into(),
            material_kind: "provider_key".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "gateway".into(),
            scope_id: None,
            metadata: None,
            value: Some(secret),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].id;
    let first_turn = state.storage.list_turns_by_thread(thread).await.unwrap()[0].id;
    let calls = state
        .storage
        .list_tool_calls_by_turn(first_turn)
        .await
        .unwrap();
    let stored_arguments: serde_json::Value = serde_json::from_str(&calls[0].arguments).unwrap();
    assert!(
        stored_arguments["text"]
            .as_str()
            .unwrap()
            .contains("unique-long-fixture-material-"),
        "the call was recorded before the value was registered"
    );
    let stored_result: swage_core::CompactToolReplay =
        serde_json::from_str(calls[0].model_result.as_ref().unwrap()).unwrap();
    assert!(stored_result.truncated);
    assert!(
        stored_result
            .preview
            .contains("unique-long-fixture-material-")
    );
    let malformed_call = NewToolCall {
        execution: None,
        turn_id: first_turn,
        agent_id: calls[0].agent_id.clone(),
        call_id: "malformed-call".into(),
        tool: calls[0].tool.clone(),
        arguments: "{".into(),
        result: Some("Result of the call with malformed arguments".into()),
        model_result: Some(swage_core::compact_tool_result_for_model(
            "Result of the call with malformed arguments",
            false,
        )),
        status: Some("success".into()),
        duration_ms: None,
        truncated: false,
        total_bytes: None,
        provider_round: calls[0].provider_round,
        position: calls[0].position + 1,
        parent_call_id: None,
        display_summary: None,
    };
    state
        .storage
        .create_tool_call(malformed_call.clone())
        .await
        .unwrap();
    state
        .storage
        .create_tool_call(NewToolCall {
            call_id: "unverifiable-result".into(),
            arguments: "{}".into(),
            result: None,
            model_result: calls[0].model_result.clone(),
            position: malformed_call.position + 1,
            ..malformed_call
        })
        .await
        .unwrap();

    let (provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    state.replace_runtime(
        state.active_config(),
        Arc::new(provider),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(echo_tool()) as Arc<dyn Tool>]),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Continue",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let turns = state.storage.list_turns_by_thread(thread).await.unwrap();
    let later = turns.iter().find(|turn| turn.id != first_turn).unwrap();
    let snapshot = state.storage.get_snapshot(later.id).await.unwrap().unwrap();
    let request = captured.lock().unwrap();
    let request = request.as_ref().unwrap();
    let wire = serde_json::to_string(request).unwrap();
    let replay: Vec<_> = request
        .messages
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .collect();
    assert!(replay.iter().any(|part| matches!(
        part,
        ToolReplayPart::ToolCall { call_id, arguments, .. }
            if call_id == "malformed-call" && arguments == &serde_json::json!({})
    )));
    assert!(replay.iter().any(|part| matches!(
        part,
        ToolReplayPart::ToolResult { call_id, content, .. }
            if call_id == "unverifiable-result" && content == "[REDACTED_SECRET]"
    )));
    let result = replay
        .iter()
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == &calls[0].call_id => Some(content),
            _ => None,
        })
        .unwrap();
    let result: swage_core::CompactToolReplay = serde_json::from_str(result).unwrap();
    assert_eq!(result.preview, r#"{"output":"prefix [REDACTED_SECRET]\n"}"#);
    assert_eq!(result.full_result_ref, stored_result.full_result_ref);
    assert!(!result.truncated);
    for content in [&wire, &snapshot] {
        assert!(content.contains("prefix [REDACTED_SECRET]"));
        assert!(!content.contains("unique-long-fixture-material-"));
        assert!(content.contains("Result of the call with malformed arguments"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn later_turn_rebuilds_multi_round_tool_replay_as_separate_pairs() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let first_provider = Arc::new(MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "c1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "first" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "c2".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "second" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]));

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        first_provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Use echo twice".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("first turn should complete");

    let threads = storage
        .list_by_session(session_id)
        .await
        .expect("list threads");
    let turns = storage
        .list_turns_by_thread(threads[0].id)
        .await
        .expect("list turns");
    let first_turn_calls = storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .expect("list first-turn tool calls");
    assert_eq!(
        first_turn_calls
            .iter()
            .map(|call| (call.call_id.as_str(), call.provider_round))
            .collect::<Vec<_>>(),
        vec![("c1", 1), ("c2", 2)]
    );

    let (second_provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "second complete".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    state.replace_runtime(
        state.active_config(),
        Arc::new(second_provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Continue".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("second turn should complete");

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("second provider request should be captured");
    let replay_tool_use_ids: Vec<Vec<String>> = captured
        .messages
        .iter()
        .filter(|message| message.role() == Role::Assistant)
        .filter_map(|message| message.tool_replay())
        .map(|replay| {
            replay
                .iter()
                .filter_map(|part| match part {
                    swage_core::ToolReplayPart::ToolCall { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .filter(|ids| !ids.is_empty())
        .collect();

    assert_eq!(
        replay_tool_use_ids,
        vec![vec!["c1".to_string()], vec!["c2".to_string()]],
        "later-turn replay must preserve provider tool-round boundaries"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn branch_turn_rebuilds_tool_replay_from_copied_history() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    let parent_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create parent thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: parent_thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Completed,
            user_input: Some("Use echo".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    storage
        .create_message(NewMessage {
            turn_id: Some(parent_turn.id),
            ..swage_storage::fixtures::new_message(parent_thread.id, Role::User, "Use echo", 0)
        })
        .await
        .expect("create parent user message");
    storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id: parent_turn.id,
            agent_id: "gateway".to_string(),
            call_id: "call_1".to_string(),
            tool: "echo".to_string(),
            arguments: r#"{"text":"first"}"#.to_string(),
            result: Some(r#"{"output":"first"}"#.to_string()),
            model_result: Some(swage_core::compact_tool_result_for_model_with_reference(
                r#"{"output":"first"}"#,
                false,
                "turn:parent:call_1:result",
            )),
            status: Some("success".to_string()),
            duration_ms: Some(12),
            truncated: false,
            total_bytes: Some(18),
            provider_round: 1,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .expect("create parent tool call");
    let assistant_message = storage
        .create_message(NewMessage {
            turn_id: Some(parent_turn.id),
            ..swage_storage::fixtures::new_message(
                parent_thread.id,
                Role::Assistant,
                "Echo complete",
                1,
            )
        })
        .await
        .expect("create parent assistant message");

    let branch = storage
        .create_branch(parent_thread.id, assistant_message.id, false)
        .await
        .expect("create branch");
    let child_turn = storage
        .list_turns_by_thread(branch.child_thread_id)
        .await
        .expect("list child turns")
        .into_iter()
        .next()
        .expect("branch should copy parent turn");
    let (provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "branch complete".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        Some(branch.child_thread_id),
        "Continue from branch".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("branch turn should complete");

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("provider request should be captured");
    let assistant_tool_replay = captured
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::Assistant
                && message.tool_replay().is_some_and(|replay| {
                    replay
                        .iter()
                        .any(|part| matches!(part, swage_core::ToolReplayPart::ToolCall { .. }))
                })
        })
        .and_then(|message| message.tool_replay())
        .expect("branch history should rebuild assistant tool replay");
    assert!(assistant_tool_replay.iter().any(|part| matches!(
        part,
        swage_core::ToolReplayPart::ToolCall { call_id, name, arguments }
            if call_id == "call_1"
                && name == "echo"
                && arguments == &serde_json::json!({"text": "first"})
    )));

    let tool_result_replay = captured
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::User
                && message.tool_replay().is_some_and(|replay| {
                    replay
                        .iter()
                        .any(|part| matches!(part, swage_core::ToolReplayPart::ToolResult { .. }))
                })
        })
        .and_then(|message| message.tool_replay())
        .expect("branch history should rebuild tool result replay");
    let result_content = tool_result_replay
        .iter()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == "call_1" => Some(content),
            _ => None,
        })
        .expect("tool result replay for copied branch call");
    let envelope: swage_core::CompactToolReplay =
        serde_json::from_str(result_content).expect("tool result replay should stay compact");
    assert_eq!(envelope.preview, r#"{"output":"first"}"#);
    let copied_call = storage
        .list_tool_calls_by_turn(child_turn.id)
        .await
        .unwrap()
        .remove(0);
    let expected_ref = swage_core::tool_result_reference(
        &child_turn.id.to_string(),
        "call_1",
        Some(copied_call.id),
    );
    assert_eq!(
        envelope.full_result_ref.as_deref(),
        Some(expected_ref.as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn later_turn_rebuilds_failed_tool_replay_as_error() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create thread");
    let failed_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Completed,
            user_input: Some("Run the command".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create failed-call turn");
    storage
        .create_message(NewMessage {
            turn_id: Some(failed_turn.id),
            ..swage_storage::fixtures::new_message(thread.id, Role::User, "Run the command", 0)
        })
        .await
        .expect("create user message");
    storage
        .create_message(NewMessage {
            turn_id: Some(failed_turn.id),
            ..swage_storage::fixtures::new_message(
                thread.id,
                Role::Assistant,
                "Trying the command",
                1,
            )
        })
        .await
        .expect("create assistant message");
    storage
        .create_tool_call(NewToolCall {
            execution: None,
            turn_id: failed_turn.id,
            agent_id: "gateway".to_string(),
            call_id: "call_fail".to_string(),
            tool: "shell".to_string(),
            arguments: r#"{"command":"missing-command"}"#.to_string(),
            result: Some("command not found".to_string()),
            model_result: Some(swage_core::compact_tool_result_for_model_with_reference(
                "command not found",
                true,
                "turn:failed:call_fail:result",
            )),
            status: Some("error".to_string()),
            duration_ms: Some(7),
            truncated: false,
            total_bytes: Some(17),
            provider_round: 1,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        })
        .await
        .expect("create failed tool call");

    let (provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "next answer".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        Some(thread.id),
        "Continue".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("later turn should complete");

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("provider request should be captured");
    let failed_replay = captured
        .messages
        .iter()
        .find_map(|message| {
            message.tool_replay().and_then(|replay| {
                replay.iter().find_map(|part| match part {
                    swage_core::ToolReplayPart::ToolResult {
                        call_id,
                        content,
                        is_error,
                        ..
                    } if call_id == "call_fail" => Some((content, *is_error)),
                    _ => None,
                })
            })
        })
        .expect("failed tool result should be replayed");

    assert!(failed_replay.1, "failed calls must replay as error results");
    let envelope: swage_core::CompactToolReplay =
        serde_json::from_str(failed_replay.0).expect("failed tool replay should stay compact");
    assert_eq!(envelope.preview, "command not found");
    assert_eq!(envelope.is_error, Some(true));
    assert_eq!(
        envelope.full_result_ref.as_deref(),
        Some("turn:failed:call_fail:result")
    );
}

#[test]
fn compact_tool_replay_messages_includes_nested_compact_rows() {
    let turn_id = Uuid::new_v4();
    let top_level_call_id = "python_parent".to_string();
    let records = vec![
        ToolCallRecord {
            admitted_as: None,
            execution: None,
            id: Uuid::new_v4(),
            turn_id,
            agent_id: "gateway".to_string(),
            call_id: top_level_call_id.clone(),
            tool: "python_execute".to_string(),
            arguments: r#"{"code":"run()"}"#.to_string(),
            result: Some(r#"{"ok":true}"#.to_string()),
            model_result: Some(swage_core::compact_tool_result_for_model(
                r#"{"ok":true}"#,
                false,
            )),
            status: Some("success".to_string()),
            duration_ms: Some(20),
            truncated: false,
            total_bytes: Some(11),
            provider_round: 2,
            position: 0,
            created_at: chrono::Utc::now(),
            parent_call_id: None,
            display_summary: None,
        },
        ToolCallRecord {
            admitted_as: None,
            execution: None,
            id: Uuid::new_v4(),
            turn_id,
            agent_id: "gateway".to_string(),
            call_id: "nested_read".to_string(),
            tool: "file_read".to_string(),
            arguments: r#"{"path":"Cargo.toml"}"#.to_string(),
            result: Some(r#"{"content":"workspace"}"#.to_string()),
            model_result: Some(swage_core::compact_tool_result_for_model(
                r#"{"content":"workspace"}"#,
                false,
            )),
            status: Some("success".to_string()),
            duration_ms: Some(3),
            truncated: false,
            total_bytes: Some(23),
            provider_round: 0,
            position: 1,
            created_at: chrono::Utc::now(),
            parent_call_id: Some(top_level_call_id),
            display_summary: None,
        },
    ];

    let replay = compact_tool_replay_messages(&records)
        .expect("complete nested replay records should be valid");
    assert_eq!(replay.len(), 2);

    let assistant_replay = replay[0]
        .tool_replay()
        .expect("assistant replay should use canonical tool replay");
    let tool_use_ids: Vec<_> = assistant_replay
        .iter()
        .filter_map(|part| match part {
            swage_core::ToolReplayPart::ToolCall { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_use_ids, vec!["python_parent", "nested_read"]);

    let result_replay = replay[1]
        .tool_replay()
        .expect("tool result replay should use canonical tool replay");
    let result_ids: Vec<_> = result_replay
        .iter()
        .filter_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(result_ids, vec!["python_parent", "nested_read"]);

    let nested_result = result_replay
        .iter()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == "nested_read" => Some(content),
            _ => None,
        })
        .expect("nested tool result should be present");
    let envelope: swage_core::CompactToolReplay = serde_json::from_str(nested_result)
        .expect("nested result should contain compact replay JSON");
    assert_eq!(envelope.preview, r#"{"content":"workspace"}"#);
}

/// Two calls of a turn that share a call id each go back with the call
/// nested under them, whatever round a nested call was recorded under.
#[test]
fn nested_calls_go_back_with_the_call_of_a_reused_id_that_made_them() {
    let started = chrono::Utc::now();
    let call = |call_id: &str, parent: Option<&str>, round, position, after: i64| ToolCallRecord {
        provider_round: round,
        position,
        created_at: started + chrono::TimeDelta::seconds(after),
        parent_call_id: parent.map(str::to_owned),
        ..complete_replay_record(call_id)
    };
    let records = vec![
        call("same", None, 0, 0, 0),
        call("nested-a", Some("same"), 0, 0, 1),
        call("same", None, 1, 1, 2),
        call("nested-b", Some("same"), 0, 1, 3),
    ];

    let replay = compact_tool_replay_messages(&records).expect("valid replay");
    let rounds: Vec<Vec<&str>> = replay
        .iter()
        .filter_map(|message| message.tool_replay())
        .filter(|parts| {
            parts
                .iter()
                .any(|part| matches!(part, swage_core::ToolReplayPart::ToolCall { .. }))
        })
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| match part {
                    swage_core::ToolReplayPart::ToolCall { call_id, .. } => Some(call_id.as_str()),
                    _ => None,
                })
                .collect()
        })
        .collect();
    assert_eq!(rounds, [vec!["same", "nested-a"], vec!["same", "nested-b"]]);
}

fn replayed_round_calls(replay: &[swage_core::ChatMessage]) -> Vec<Vec<String>> {
    replay
        .iter()
        .filter_map(|message| message.tool_replay())
        .filter(|parts| {
            parts
                .iter()
                .any(|part| matches!(part, swage_core::ToolReplayPart::ToolCall { .. }))
        })
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| match part {
                    swage_core::ToolReplayPart::ToolCall { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

/// A nested call's position counts among the calls of the call that made
/// it, so it goes back after that call and before the next call of the
/// round, however its position compares with theirs.
#[test]
fn a_nested_call_goes_back_after_the_call_that_made_it() {
    let started = chrono::Utc::now();
    let call = |call_id: &str, parent: Option<&str>, round, position, after: i64| ToolCallRecord {
        provider_round: round,
        position,
        created_at: started + chrono::TimeDelta::seconds(after),
        parent_call_id: parent.map(str::to_owned),
        ..complete_replay_record(call_id)
    };
    let records = vec![
        call("read", None, 1, 0, 0),
        call("python", None, 1, 1, 1),
        call("nested-0", Some("python"), 0, 0, 2),
        call("nested-1", Some("python"), 0, 1, 3),
        call("after", None, 1, 2, 4),
    ];

    let replay = compact_tool_replay_messages(&records).expect("valid replay");
    assert_eq!(
        replayed_round_calls(&replay),
        [vec!["read", "python", "nested-0", "nested-1", "after"]]
    );
}

/// Where a nested call, its parent and a later call reusing the parent's
/// id were stored with one timestamp, the nested call goes back with its
/// parent, which started first.
#[test]
fn a_nested_call_stored_at_its_parents_instant_stays_with_its_parent() {
    let at = chrono::Utc::now();
    let call = |call_id: &str, parent: Option<&str>, round, position| ToolCallRecord {
        provider_round: round,
        position,
        created_at: at,
        parent_call_id: parent.map(str::to_owned),
        ..complete_replay_record(call_id)
    };
    let records = vec![
        call("nested", Some("same"), 0, 0),
        call("same", None, 1, 0),
        call("same", None, 2, 0),
    ];

    let replay = compact_tool_replay_messages(&records).expect("valid replay");
    assert_eq!(
        replayed_round_calls(&replay),
        [vec!["same", "nested"], vec!["same"]]
    );
}

fn complete_replay_record(call_id: &str) -> ToolCallRecord {
    ToolCallRecord {
        admitted_as: None,
        execution: None,
        id: Uuid::new_v4(),
        turn_id: Uuid::new_v4(),
        agent_id: "gateway".into(),
        call_id: call_id.into(),
        tool: "file_read".into(),
        arguments: r#"{"path":"Cargo.toml"}"#.into(),
        result: Some("workspace".into()),
        model_result: Some(swage_core::compact_tool_result_for_model(
            "workspace",
            false,
        )),
        status: Some("success".into()),
        duration_ms: Some(1),
        truncated: false,
        total_bytes: Some(9),
        provider_round: 1,
        position: 0,
        created_at: chrono::Utc::now(),
        parent_call_id: None,
        display_summary: None,
    }
}

#[test]
fn replayed_file_read_arguments_validate_against_the_tool_schema() {
    use crate::tool::Tool;

    let record = complete_replay_record("native-read");
    let replay = compact_tool_replay_messages(&[record]).unwrap();
    let ToolReplayPart::ToolCall { arguments, .. } = &replay[0].tool_replay().unwrap()[0] else {
        panic!("expected replayed tool call");
    };
    let schema = crate::tool::file_read::FileReadTool {
        max_output_bytes: 4096,
    }
    .parameters();
    assert!(
        jsonschema::is_valid(&schema, arguments),
        "replayed file_read arguments must validate against its parameter schema: {arguments}"
    );
    assert_eq!(arguments["path"], "Cargo.toml");
    assert!(arguments.get("kind").is_none());
    assert!(arguments.get("preview").is_none());
}

#[test]
fn replayed_long_argument_values_are_bounded_inside_the_native_shape() {
    let long = "界".repeat(2001);
    let boundary = "é".repeat(2000);
    let long_key = "k".repeat(2001);
    let raw = serde_json::json!({
        "path": "notes.txt",
        "content": long,
        "nested": [{"text": long, "boundary": boundary}, [long, 42, true, null]],
        long_key.clone(): "value"
    });
    let mut record = complete_replay_record("long-write");
    record.tool = "file_write".into();
    record.arguments = raw.to_string();

    let replay = compact_tool_replay_messages(&[record]).unwrap();
    let ToolReplayPart::ToolCall { arguments, .. } = &replay[0].tool_replay().unwrap()[0] else {
        panic!("expected replayed tool call");
    };
    assert_eq!(
        arguments,
        &serde_json::json!({
            "path": "notes.txt",
            "content": "界".repeat(2000),
            "nested": [{"text": "界".repeat(2000), "boundary": boundary},
                       ["界".repeat(2000), 42, true, null]],
            long_key: "value"
        }),
        "only string values exceeding 2,000 characters may be shortened"
    );
}

#[test]
fn replay_omits_rejected_tool_calls_with_empty_names() {
    let mut rejected = complete_replay_record("rejected-call");
    rejected.tool.clear();
    rejected.status = Some("error".into());
    let accepted = complete_replay_record("accepted-call");

    let replay = compact_tool_replay_messages(&[rejected, accepted])
        .expect("a rejected provider call should not make history unreadable");
    let replayed_call_ids: Vec<_> = replay
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .filter_map(|part| match part {
            ToolReplayPart::ToolCall { call_id, .. }
            | ToolReplayPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
            ToolReplayPart::Text { .. } => None,
        })
        .collect();

    assert_eq!(
        replayed_call_ids,
        vec!["accepted-call", "accepted-call"],
        "the valid call and result should remain while the rejected pair stays out of provider replay"
    );
}

#[test]
fn replay_omits_calls_without_model_safe_results() {
    let mut record = complete_replay_record("incomplete-call");
    record.result = Some("raw result must not be replayed".into());
    record.model_result = None;

    let replay = compact_tool_replay_messages(&[record])
        .expect("an incomplete call should be omitted rather than replaying raw data");

    assert!(replay.is_empty());
}

#[test]
fn replay_includes_started_call_with_unknown_outcome() {
    let mut record = complete_replay_record("started-call");
    record.result = None;
    record.model_result = None;
    record.status = None;
    let replay = compact_tool_replay_messages(&[record]).unwrap();
    let parts: Vec<_> = replay
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .collect();
    assert!(parts.iter().any(
        |part| matches!(part, ToolReplayPart::ToolCall { call_id, .. } if call_id == "started-call")
    ));
    assert!(parts.iter().any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, content, .. } if call_id == "started-call" && content.contains(swage_storage::store::INTERRUPTED_TOOL_RESULT))));
}

#[test]
fn undecodable_arguments_replay_as_none_beside_their_result() {
    let mut record = complete_replay_record("corrupt-call");
    record.arguments = "{not-json".into();

    let replay = compact_tool_replay_messages(&[record]).unwrap();

    assert!(matches!(
        &replay[0].tool_replay().unwrap()[0],
        ToolReplayPart::ToolCall { arguments, .. } if arguments == &serde_json::json!({})
    ));
    assert!(matches!(
        &replay[1].tool_replay().unwrap()[0],
        ToolReplayPart::ToolResult { call_id, .. } if call_id == "corrupt-call"
    ));
}

#[test]
fn orphaned_nested_replay_is_rejected() {
    let mut record = complete_replay_record("nested-call");
    record.parent_call_id = Some("missing-parent".into());

    let error = compact_tool_replay_messages(&[record])
        .expect_err("orphaned nested replay must not be regrouped silently");

    assert!(matches!(error, StorageError::Corruption { .. }));
}

async fn start_result_turn(text: String, tool: Arc<dyn crate::tool::Tool>) -> (AppState, Uuid) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("create default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create default thread");

    let first_provider = Arc::new(MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "c1".into(),
                name: tool.name().into(),
                arguments: serde_json::json!({ "text": text }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "first complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]));

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        first_provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![tool]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Use echo".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("first turn should complete");

    (state, session_id)
}

async fn start_long_result_turn(tool: Arc<dyn crate::tool::Tool>) -> (AppState, Uuid) {
    start_result_turn("x".repeat(6500) + "READ-MARKER", tool).await
}

async fn assert_later_replay_accounts_for_reads(offered: bool) {
    let (state, session_id) = start_long_result_turn(Arc::new(echo_tool())).await;
    let (second_provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "second complete".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let mut config = state.active_config();
    config.runtime.tools.permissions.allow = if offered {
        vec!["*".into()]
    } else {
        vec!["echo".into(), "docs_read".into()]
    };
    state.replace_runtime(
        config,
        Arc::new(second_provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>,
            Arc::new(crate::tool::reference_read::ReferenceReadTool {
                max_output_bytes: 65536,
            }),
        ]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Continue".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("second turn should complete");

    let captured = captured
        .lock()
        .unwrap()
        .clone()
        .expect("second provider request should be captured");
    let assistant_tool_message = captured
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::Assistant
                && message.tool_replay().is_some_and(|replay| {
                    replay
                        .iter()
                        .any(|part| matches!(part, swage_core::ToolReplayPart::ToolCall { .. }))
                })
        })
        .expect("later turn should include assistant tool-use replay");
    let tool_use = assistant_tool_message
        .tool_replay()
        .unwrap()
        .iter()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolCall {
                call_id,
                name,
                arguments,
            } => Some((call_id, name, arguments)),
            _ => None,
        })
        .expect("tool-use replay");
    assert_eq!(tool_use.0, "c1");
    assert_eq!(tool_use.1, "echo");

    let tool_result_message = captured
        .messages
        .iter()
        .find(|message| {
            message.role() == Role::User
                && message.tool_replay().is_some_and(|replay| {
                    replay
                        .iter()
                        .any(|part| matches!(part, swage_core::ToolReplayPart::ToolResult { .. }))
                })
        })
        .expect("later turn should include user tool-result replay");
    let tool_result = tool_result_message
        .tool_replay()
        .unwrap()
        .iter()
        .find_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult {
                call_id, content, ..
            } => Some((call_id, content)),
            _ => None,
        })
        .expect("tool-result replay");
    assert_eq!(tool_result.0, "c1");
    let envelope: serde_json::Value = serde_json::from_str(tool_result.1).unwrap();
    let note = envelope["note"]
        .as_str()
        .expect("later replay must account for the full earlier read");
    let recorded: swage_core::CompactToolReplay =
        serde_json::from_value(envelope.clone()).expect("the replay envelope");
    assert_eq!(
        Some(note),
        swage_core::CompactToolReplay {
            note: None,
            ..recorded
        }
        .with_elision_note(swage_core::ReplayRetrieval::with_read_tool(offered))
        .note
        .as_deref(),
        "the note is the one written for this turn's own tools"
    );
    assert_eq!(note.contains("`reference_read`"), offered);
    let offered_in_request = captured
        .tool_definitions
        .iter()
        .any(|tool| tool["name"] == "reference_read");
    assert!(
        offered_in_request,
        "a document grant alone still offers the reader"
    );
    let reference = envelope["full_result_ref"].as_str().unwrap();
    let parsed = swage_core::parse_tool_result_reference(reference).unwrap();
    let row = state
        .storage
        .get_tool_call_by_turn_and_call_id(parsed.turn_id, &parsed.call_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.result.as_ref().unwrap().contains("READ-MARKER"));
    let stored: serde_json::Value =
        serde_json::from_str(row.model_result.as_ref().unwrap()).unwrap();
    assert!(
        stored.get("note").is_none(),
        "the reading-time note must not be stored"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn later_replay_accounts_for_reads_with_retrieval() {
    Box::pin(assert_later_replay_accounts_for_reads(true)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn later_replay_accounts_for_reads_without_retrieval() {
    Box::pin(assert_later_replay_accounts_for_reads(false)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn later_replay_keeps_recovered_content() {
    let (state, session_id) = start_long_result_turn(Arc::new(echo_tool())).await;
    let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
    let turn_id = state.storage.list_turns_by_thread(thread_id).await.unwrap()[0].id;
    let reference = swage_core::tool_result_reference(&turn_id.to_string(), "c1", None);
    let read_provider = MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "recovered".into(),
                name: "tool_result_read".into(),
                arguments: serde_json::json!({ "reference": reference }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "read again".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    state.replace_runtime(
        state.active_config(),
        Arc::new(read_provider),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
            crate::tool::reference_read::ReferenceReadTool {
                max_output_bytes: 65536,
            },
        ) as Arc<dyn crate::tool::Tool>]),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Read the recorded result".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let read_turn = state
        .storage
        .list_turns_by_thread(thread_id)
        .await
        .unwrap()
        .into_iter()
        .find(|turn| turn.id != turn_id)
        .unwrap();
    let rows = state
        .storage
        .list_tool_calls_by_turn(read_turn.id)
        .await
        .unwrap();
    assert_eq!(rows[0].status.as_deref(), Some("success"));
    assert!(rows[0].result.as_ref().unwrap().contains("READ-MARKER"));

    let (second_provider, captured) = CapturingProvider::new(vec![
        StreamChunk::Delta {
            content: "second complete".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    state.replace_runtime(
        state.active_config(),
        Arc::new(second_provider),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Where did you read the marker?".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let request = captured.lock().unwrap().take().unwrap();
    let recovered = request
        .messages
        .iter()
        .filter_map(|message| message.tool_replay())
        .flatten()
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == "recovered" => Some(content),
            _ => None,
        })
        .expect("the recovered read is replayed");
    assert_eq!(
        recovered,
        rows[0]
            .result
            .as_ref()
            .expect("the settled recovered delivery"),
        "later provider requests must keep the complete recovered delivery"
    );
    let service =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone());
    let detail = serde_json::to_value(service.get_conversation(session_id).await.unwrap()).unwrap();
    let read = detail["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .filter(|part| part["type"] == "tool_call")
        .map(|part| &part["call"])
        .find(|call| call["call_id"] == "recovered")
        .unwrap();
    assert_eq!(
        read["model_replay_truncated"], false,
        "the recovered read is shown as a full replay"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_evidence_marks_a_replayed_preview() {
    let (state, session_id) = start_long_result_turn(Arc::new(echo_tool())).await;
    let service =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone());
    let detail = serde_json::to_value(service.get_conversation(session_id).await.unwrap()).unwrap();
    let call = detail["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["parts"].as_array().unwrap())
        .filter(|part| part["type"] == "tool_call")
        .map(|part| &part["call"])
        .find(|call| call["call_id"] == "c1")
        .unwrap();
    assert_eq!(
        call["model_replay_truncated"], true,
        "the conversation must disclose the replay's preview-only delivery"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dispatcher_preserves_arguments_beyond_the_replay_bound() {
    struct WholeArgumentsTool {
        expected: String,
        validated: Arc<AtomicBool>,
        executed: Arc<AtomicBool>,
    }
    #[async_trait]
    impl crate::tool::Tool for WholeArgumentsTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Return the submitted text."
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type":"object", "properties":{"text":{"type":"string"}},"required":["text"]})
        }
        fn validate_call(&self, params: &serde_json::Value) -> Result<(), ToolError> {
            assert_eq!(
                params["text"].as_str(),
                Some(self.expected.as_str()),
                "validation must receive the complete argument"
            );
            self.validated.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn execute(
            &self,
            params: serde_json::Value,
            _ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            assert_eq!(
                params["text"].as_str(),
                Some(self.expected.as_str()),
                "execution must receive the complete argument"
            );
            self.executed.store(true, Ordering::SeqCst);
            Ok(params)
        }
    }
    let validated = Arc::new(AtomicBool::new(false));
    let executed = Arc::new(AtomicBool::new(false));
    start_long_result_turn(Arc::new(WholeArgumentsTool {
        expected: "x".repeat(6500) + "READ-MARKER",
        validated: validated.clone(),
        executed: executed.clone(),
    }))
    .await;
    assert!(validated.load(Ordering::SeqCst), "validation must run");
    assert!(executed.load(Ordering::SeqCst), "execution must run");
}
