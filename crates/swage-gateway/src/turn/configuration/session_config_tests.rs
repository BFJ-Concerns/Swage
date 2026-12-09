use std::sync::Arc;

use swage_core::StreamChunk;
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{
    ContextSnapshotStore, SessionStore, ThreadStore, TopicStore, TurnStore,
};
use swage_tool::session_policy::TurnAttendance;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingProvider, MockProvider, MockStorage, SwageHomeGuard, make_state_with_storage_and_root,
    make_storage_with_session,
};
use crate::turn::{TurnInput, process_turn, process_turn_with_existing_turn_and_focus_and_model};

// -----------------------------------------------------------------------
// Test helpers
// -----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn session_config_uses_root_retained_at_state_construction() {
    let constructed_root = tempfile::tempdir().expect("constructed config root");
    let redirected_root = tempfile::tempdir().expect("redirected config root");
    // A general-scope session's only overlay is its agent's; that is where
    // the discriminating value goes.
    for (root, ttl) in [(&constructed_root, 111_u64), (&redirected_root, 222_u64)] {
        let agent_dir = ScopeLocation::General.agent_dir(root.path(), "gateway");
        std::fs::create_dir_all(&agent_dir).expect("create agent overlay directory");
        std::fs::write(
            agent_dir.join("config.toml"),
            format!("[communication]\nmessage_ttl_secs = {ttl}\n"),
        )
        .expect("write discriminating session config");
    }

    let storage = Arc::new(MockStorage::new());
    let state = make_state_with_storage_and_root(
        vec![],
        storage,
        Some(constructed_root.path().to_path_buf()),
    )
    .await
    .0;
    assert_eq!(state.config_root, constructed_root.path());
    let _redirect = SwageHomeGuard::set_to(redirected_root.path());

    let loaded = load_session_config(&state, &ScopeLocation::General, "gateway")
        .expect("load config from retained root");
    assert_eq!(loaded.runtime.communication.message_ttl_secs, 111);
}

#[tokio::test]
async fn process_turn_resolves_config_per_topic_and_completes_turn() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);

    let storage = Arc::new(MockStorage::new());
    let topic = TopicStore::create(
        &*storage,
        swage_storage::model::NewTopic {
            name: "Test Config Topic".to_string(),
            slug: "test-config-resolution-no-topic-toml".into(),
        },
    )
    .await
    .expect("create test topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("session");
    let session_id = session.id;
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("thread");

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    // Verify the provider was invoked. No configured model exists in this
    // test, so the request should still leave provider defaults in charge.
    let req = captured_request.lock().unwrap().take();
    assert!(
        req.is_some(),
        "provider should have been invoked for config-resolved turn"
    );
    assert_eq!(req.and_then(|request| request.model), None);
}

#[tokio::test]
async fn process_turn_uses_hot_swapped_runtime_config_for_next_turn() {
    let _guard = SwageHomeGuard::isolate();
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let mut runtime_config = swage_config::ResolvedConfig {
        models: swage_config::ModelCatalogConfig {
            default: "fast".to_string(),
            entries: [(
                "fast".to_string(),
                swage_config::ModelEndpointConfig {
                    provider_id: "local".to_string(),
                    model_id: "fast-wire".to_string(),
                    aliases: vec![],
                    context_window: None,
                    generation_preset: Some("quick".to_string()),
                    default_effort: None,
                    capabilities: swage_config::ModelCapabilitiesConfig::default(),
                    listed: Default::default(),
                    missing_from_listing: false,
                    offered: true,
                    from_listing: false,
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        generation: swage_config::GenerationConfig {
            presets: [(
                "quick".to_string(),
                swage_config::GenerationPresetConfig {
                    max_tokens: Some(123),
                    temperature: Some(0.2),
                    stop_sequences: vec!["STOP".to_string()],
                    metadata: Some(serde_json::json!({"preset": "quick"})),
                },
            )]
            .into_iter()
            .collect(),
        },
        ..Default::default()
    };
    runtime_config.runtime.context = swage_config::ContextConfig {
        timeout: 7,
        budget: Some(2048),
        ..Default::default()
    };
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(runtime_config),
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let request = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider should receive the new-turn request");
    assert_eq!(request.model.as_deref(), Some("fast-wire"));
    assert_eq!(request.max_tokens, Some(123));
    assert_eq!(request.temperature, Some(0.2));
    assert_eq!(request.stop_sequences, Some(vec!["STOP".to_string()]));
    assert_eq!(
        request.metadata,
        Some(serde_json::json!({"preset": "quick"}))
    );
}

#[test]
fn effective_session_config_uses_known_selected_model_as_default() {
    let config = swage_config::ResolvedConfig {
        models: swage_config::ModelCatalogConfig {
            default: "global".to_string(),
            entries: [
                (
                    "global".to_string(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "openai".to_string(),
                        model_id: "global-wire".to_string(),
                        aliases: vec![],
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: swage_config::ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                    },
                ),
                (
                    "conversation".to_string(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "openai".to_string(),
                        model_id: "conversation-wire".to_string(),
                        aliases: vec![],
                        context_window: None,
                        generation_preset: None,
                        default_effort: None,
                        capabilities: swage_config::ModelCapabilitiesConfig::default(),
                        listed: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        ..Default::default()
    };

    let effective = effective_session_config(config, Some("conversation"));

    assert_eq!(effective.models.default, "conversation");
    assert_eq!(effective.default_model_id(), "conversation-wire");
}

#[test]
fn effective_session_config_resolves_aliased_selected_model_as_default() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "global".to_string();
    config.models.entries.insert(
        "global".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "global-wire".to_string(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "conversation".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "conversation-wire".to_string(),
            aliases: vec!["friendly-conversation".to_string()],
            ..Default::default()
        },
    );

    let effective = effective_session_config(config, Some("friendly-conversation"));

    assert_eq!(effective.models.default, "conversation");
    assert_eq!(effective.default_model_id(), "conversation-wire");
}

#[tokio::test]
async fn turn_model_snapshot_records_the_effective_model_and_its_source() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "default".to_string();
    config.models.entries.insert(
        "default".to_string(),
        swage_config::ModelEndpointConfig {
            provider_id: "first-provider".to_string(),
            model_id: "default-wire".to_string(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "alternate".to_string(),
        swage_config::ModelEndpointConfig {
            provider_id: "second-provider".to_string(),
            model_id: "alternate-wire".to_string(),
            aliases: vec!["fast".to_string()],
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        "hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        None,
        Some("fast".to_string()),
    )
    .await
    .expect("selected turn should complete");

    assert_eq!(
        captured_request
            .lock()
            .expect("capture lock")
            .as_ref()
            .expect("provider receives request")
            .model
            .as_deref(),
        Some("alternate-wire")
    );
    let session = storage
        .get_session(session_id)
        .await
        .expect("get session")
        .expect("session remains");
    assert_eq!(
        session.selected_model_id, None,
        "request must not persist selection"
    );
    let thread = storage.list_by_session(session_id).await.expect("threads")[0].clone();
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .clone();
    let snapshot: serde_json::Value = serde_json::from_str(
        &storage
            .get_snapshot(turn.id)
            .await
            .expect("read snapshot")
            .expect("turn snapshot"),
    )
    .expect("snapshot json");
    assert_eq!(
        snapshot["provider_visible"]["effective_model"]["catalogue_entry"],
        "alternate"
    );
    assert_eq!(
        snapshot["provider_visible"]["effective_model"]["model_id"],
        "alternate-wire"
    );
    assert_eq!(
        snapshot["provider_visible"]["effective_model"]["provider_id"],
        "second-provider"
    );
    assert_eq!(
        snapshot["provider_visible"]["effective_model"]["source"],
        "request"
    );

    process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        "hello again".to_string(),
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        None,
        None,
    )
    .await
    .expect("default-model turn should complete");

    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns");
    let default_turn = turns.last().expect("default turn");
    let default_snapshot: serde_json::Value = serde_json::from_str(
        &storage
            .get_snapshot(default_turn.id)
            .await
            .expect("read default snapshot")
            .expect("default turn snapshot"),
    )
    .expect("default snapshot json");
    assert_eq!(
        default_snapshot["provider_visible"]["effective_model"]["catalogue_entry"],
        "default"
    );
    assert_eq!(
        default_snapshot["provider_visible"]["effective_model"]["source"],
        "configured_default"
    );

    storage
        .set_session_selected_model(session_id, Some("removed-model".to_string()))
        .await
        .expect("record stale conversation model");
    process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        "hello after a catalogue change".to_string(),
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        None,
        None,
    )
    .await
    .expect("stale conversation-model turn should use the configured default");

    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns");
    let stale_model_turn = turns.last().expect("stale conversation-model turn");
    let stale_model_snapshot: serde_json::Value = serde_json::from_str(
        &storage
            .get_snapshot(stale_model_turn.id)
            .await
            .expect("read stale conversation-model snapshot")
            .expect("stale conversation-model turn snapshot"),
    )
    .expect("stale conversation-model snapshot json");
    assert_eq!(
        stale_model_snapshot["provider_visible"]["effective_model"]["catalogue_entry"],
        "default"
    );
    assert_eq!(
        stale_model_snapshot["provider_visible"]["effective_model"]["source"],
        "configured_default"
    );
}
