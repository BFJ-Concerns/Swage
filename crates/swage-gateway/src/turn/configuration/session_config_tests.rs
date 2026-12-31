use std::sync::Arc;

use swage_core::StreamChunk;
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::NewThread;
use swage_storage::store::{
    AgentDefinitionStore, ContextSnapshotStore, SessionStore, ThreadStore, TopicStore, TurnStore,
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
                    checked: Default::default(),
                    missing_from_listing: false,
                    offered: true,
                    from_listing: false,
                    served_api: None,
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
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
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
                        checked: Default::default(),
                        missing_from_listing: false,
                        offered: true,
                        from_listing: false,
                        served_api: None,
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
fn effective_session_config_does_not_resolve_a_stored_key_as_an_alias() {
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

    assert_eq!(effective.models.default, "friendly-conversation");
    assert!(effective.models.default_model().is_none());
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
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        None,
        // A request reaches the turn by the key its name resolved to.
        Some("alternate".to_string()),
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
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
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
    let error = process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        "hello after a catalogue change".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        None,
        None,
    )
    .await
    .expect_err("a conversation whose model has left the catalogue is refused");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason)
            if reason.contains("'removed-model'") && reason.contains("Choose another model")),
        "{error}"
    );
    let turns_after = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns");
    assert_eq!(
        turns_after.len(),
        turns.len(),
        "the refused message starts no turn on another model"
    );
}

/// Run one message on a session of `storage` under `config`, returning the
/// outcome and whether the provider was asked anything.
async fn send_under<S>(
    storage: Arc<S>,
    session_id: uuid::Uuid,
    config: swage_config::ResolvedConfig,
) -> (Result<(), GatewayError>, bool)
where
    S: swage_storage::store::Storage + swage_storage::store::TopicStore + 'static,
{
    send_input_under(storage, session_id, config, TurnInput::from("hello")).await
}

/// Run `input` on a session of `storage` under `config`, as [`send_under`].
async fn send_input_under<S>(
    storage: Arc<S>,
    session_id: uuid::Uuid,
    config: swage_config::ResolvedConfig,
    input: TurnInput,
) -> (Result<(), GatewayError>, bool)
where
    S: swage_storage::store::Storage + swage_storage::store::TopicStore + 'static,
{
    let (provider, captured_request) = CapturingProvider::new(vec![StreamChunk::Done {
        finish_reason: None,
    }]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        storage as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let outcome = process_turn(
        &state,
        session_id,
        None,
        input,
        mpsc::unbounded_channel().0,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .map(|_| ());
    let asked = captured_request.lock().expect("capture lock").is_some();
    (outcome, asked)
}

fn catalogue_with_switched_off_model() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "default".to_string();
    config.models.entries.insert(
        "default".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "default-wire".to_string(),
            ..Default::default()
        },
    );
    config.models.withheld.insert(
        "switched-off".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "switched-off-wire".to_string(),
            offered: false,
            ..Default::default()
        },
    );
    config
}

/// A conversation whose model the owner switched off is told so, and its
/// message reaches no other model.
#[tokio::test]
async fn a_conversation_on_a_switched_off_model_is_told_so() {
    let (storage, session_id) = make_storage_with_session().await;
    storage
        .set_session_selected_model(session_id, Some("switched-off".to_string()))
        .await
        .expect("select the conversation's model");

    let (outcome, asked) =
        send_under(storage, session_id, catalogue_with_switched_off_model()).await;

    let error = outcome.expect_err("the turn is refused");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason)
            if reason.contains("'switched-off'") && reason.contains("switched off in Settings")),
        "{error}"
    );
    assert!(!asked, "no provider is asked in its place");
}

/// A conversation with no model of its own, whose agent's definition
/// chooses one the catalogue no longer offers, is refused in words naming
/// the agent and the model rather than run on the default.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_whose_chosen_model_has_gone_is_not_run_on_the_default() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "reviewer".into(),
            topic_id: None,
            display_name: "Agent".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: Some("gone".into()),
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store the definition");

    let root = tempfile::tempdir().unwrap();
    let config = catalogue_with_switched_off_model();
    let session = crate::service::ConversationService::new(storage.clone(), storage.clone())
        .with_config(config.clone(), root.path().into())
        .create_conversation_from_request(
            swage_protocol::client::conversation::CreateConversationRequest {
                agent_id: Some("reviewer".into()),
                ..Default::default()
            },
        )
        .await
        .expect("create an unpinned conversation");
    assert!(session.selected_model_id.is_none());
    let (outcome, asked) = send_under(storage, session.id, config).await;

    let error = outcome.expect_err("the turn is refused");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason)
            if reason.contains("'gone'") && reason.contains("reviewer")
                && reason.contains("no longer offered")),
        "{error}"
    );
    assert!(!asked, "the default model is not asked in its place");
}

/// A conversation whose scope switched off every model it had has no
/// default to run on, and is refused rather than sent to the installation's
/// provider.
#[tokio::test]
async fn a_scope_with_every_model_switched_off_is_refused() {
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = catalogue_with_switched_off_model();
    let default = config.models.entries.remove("default").unwrap();
    config.models.withheld.insert(
        "default".into(),
        swage_config::ModelEndpointConfig {
            offered: false,
            ..default
        },
    );
    config.models.default = String::new();

    let (outcome, asked) = send_under(storage, session_id, config).await;

    let error = outcome.expect_err("the turn is refused");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason)
            if reason.contains("No model is offered") && reason.contains("switched off")),
        "{error}"
    );
    assert!(!asked, "no provider is asked");
}

#[tokio::test]
async fn a_withdrawn_configured_default_cannot_send_a_first_turn_to_an_alias() {
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = catalogue_with_switched_off_model();
    config.models.default = "withdrawn".into();
    config.models.entries.get_mut("default").unwrap().aliases = vec!["withdrawn".into()];

    let (outcome, asked) = send_under(storage, session_id, config).await;
    assert!(matches!(outcome,
        Err(GatewayError::ValidationError(reason)) if reason.contains("'withdrawn'") && reason.contains("no longer offered")
    ));
    assert!(!asked);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unmatched_carried_choice_requires_explicit_reselection() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_conversation_session(swage_storage::fixtures::new_session(topic.id), None)
        .await
        .unwrap();
    let id = session.id;
    storage
        .with_conn(move |conn| {
            conn.execute(
                "UPDATE sessions SET unmatched_model_choice = 'legacy' WHERE id = ?1",
                [id.to_string()],
            )
        })
        .await
        .unwrap();
    let mut config = catalogue_with_switched_off_model();
    config.models.entries.get_mut("default").unwrap().aliases = vec!["legacy".into()];

    let service = crate::service::ConversationService::new(storage.clone(), storage.clone());
    let detail = service.get_conversation(id).await.unwrap();
    assert_eq!(detail.unmatched_model_choice.as_deref(), Some("legacy"));
    let (outcome, asked) = send_under(Arc::clone(&storage), id, config.clone()).await;
    assert!(matches!(outcome, Err(GatewayError::ValidationError(reason))
        if reason.contains("'legacy'") && reason.contains("could not be matched during upgrade")));
    assert!(!asked);

    storage
        .set_session_selected_model(id, Some("default".into()))
        .await
        .unwrap();
    let (outcome, asked) = send_under(storage, id, config).await;
    outcome.unwrap();
    assert!(asked);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_definition_read_failure_refuses_the_turn() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let general = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::NewSession {
            topic_id: general.id,
            agent_id: "reviewer".into(),
            origin: swage_storage::SessionOrigin::Direct,
            metadata: None,
            active_workspace_attachment_id: None,
        })
        .await
        .unwrap();
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    storage
        .with_conn(|conn| {
            conn.execute_batch("ALTER TABLE agent_definitions RENAME TO unavailable_definitions")
        })
        .await
        .unwrap();

    let (outcome, asked) =
        send_under(storage, session.id, catalogue_with_switched_off_model()).await;
    assert!(
        matches!(outcome, Err(GatewayError::Storage(_))),
        "{outcome:?}"
    );
    assert!(!asked);
}

/// A conversation started with no model of its own keeps the one its first
/// turn ran on: once that model leaves the catalogue, its next message is
/// refused rather than sent to the model that became the default.
#[tokio::test]
async fn a_conversation_without_a_chosen_model_keeps_the_one_it_started_on() {
    let (storage, session_id) = make_storage_with_session().await;
    let first = catalogue_with_switched_off_model();

    let (outcome, asked) = send_under(Arc::clone(&storage), session_id, first.clone()).await;
    outcome.expect("the first turn runs on the default");
    assert!(asked);
    let session = storage
        .get_session(session_id)
        .await
        .expect("read session")
        .expect("session exists");
    assert_eq!(session.selected_model_id.as_deref(), Some("default"));

    let mut later = first;
    later.models.entries.remove("default");
    later.models.default = "replacement".to_string();
    later.models.entries.insert(
        "replacement".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "replacement-wire".to_string(),
            aliases: vec!["default".into()],
            ..Default::default()
        },
    );
    let (outcome, asked) = send_under(storage, session_id, later).await;
    let error = outcome.expect_err("the next turn is refused");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason) if reason.contains("'default'")),
        "{error}"
    );
    assert!(!asked, "the new default is not asked in its place");
}

/// A model chosen with a message becomes the conversation's as its turn
/// runs, and the turn runs on it.
#[tokio::test]
async fn a_model_chosen_with_a_message_serves_it_and_stays() {
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = catalogue_with_switched_off_model();
    config.models.entries.insert(
        "chosen".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "chosen-wire".to_string(),
            ..Default::default()
        },
    );

    let (outcome, asked) = send_input_under(
        Arc::clone(&storage),
        session_id,
        config,
        TurnInput::from("hello").with_model_choice(Some("chosen".into())),
    )
    .await;

    outcome.expect("the turn runs on the chosen model");
    assert!(asked);
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(session.selected_model_id.as_deref(), Some("chosen"));
}

/// A model chosen with a message that does not take the conversation's
/// chosen effort returns it to the model's default as the turn takes the
/// model, so the turn does not ask the new model for a level it lacks.
#[tokio::test]
async fn a_model_chosen_with_a_message_clears_an_effort_it_does_not_take() {
    let (storage, session_id) = make_storage_with_session().await;
    storage
        .set_session_metadata_key(session_id, "effort", serde_json::json!("max"))
        .await
        .unwrap();
    let mut config = catalogue_with_switched_off_model();
    config.models.entries.insert(
        "chosen".to_string(),
        swage_config::ModelEndpointConfig {
            model_id: "chosen-wire".to_string(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                effort: Some(swage_core::EffortCapability::Levels {
                    levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                    can_disable: false,
                }),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let (outcome, _) = send_input_under(
        Arc::clone(&storage),
        session_id,
        config,
        TurnInput::from("hello").with_model_choice(Some("chosen".into())),
    )
    .await;

    outcome.expect("the turn runs on the chosen model");
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(session.selected_model_id.as_deref(), Some("chosen"));
    let metadata = session.metadata.unwrap_or_default();
    assert!(metadata.get("effort").is_none(), "{metadata}");
}

/// A key chosen for the conversation names the model it named when it was
/// chosen: once that model has gone and another answers to the key as an
/// alias, the message is refused rather than sent to the other model.
#[tokio::test]
async fn a_chosen_key_that_became_an_alias_reaches_no_other_model() {
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = catalogue_with_switched_off_model();
    config.models.entries.get_mut("default").unwrap().aliases = vec!["chosen".into()];

    let (outcome, asked) = send_input_under(
        Arc::clone(&storage),
        session_id,
        config,
        TurnInput::from("hello").with_model_choice(Some("chosen".into())),
    )
    .await;

    let error = outcome.expect_err("the choice is refused");
    assert!(
        matches!(&error, GatewayError::ValidationError(reason)
            if reason.contains("'chosen'") && reason.contains("alias")),
        "{error}"
    );
    assert!(!asked, "the aliased model is not asked in its place");
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(session.selected_model_id, None);
}

/// A first turn whose record cannot be written leaves the conversation's
/// model unset with it, and ends as it ended rather than as a failure; the
/// next turn sets the model with its record.
#[tokio::test]
async fn a_first_turn_sets_its_model_only_with_its_record() {
    let (storage, session_id) = make_storage_with_session().await;
    storage.fail_snapshot_writes();

    let (outcome, asked) = send_under(
        Arc::clone(&storage),
        session_id,
        catalogue_with_switched_off_model(),
    )
    .await;
    outcome.expect("the turn ends as it ended");
    assert!(asked);
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    assert_eq!(session.selected_model_id, None);
    let thread = ThreadStore::list_by_session(storage.as_ref(), session_id)
        .await
        .unwrap()
        .remove(0);
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_ne!(turns[0].state, swage_storage::TurnState::Failed);
    assert!(storage.get_snapshot(turns[0].id).await.unwrap().is_none());
}

#[test]
fn a_key_resolves_by_itself_and_a_name_by_key_or_alias() {
    let mut config = catalogue_with_switched_off_model();
    config.models.entries.get_mut("default").unwrap().aliases = vec!["friendly".into()];

    assert_eq!(
        resolve_offered_model_key(&config, "default").unwrap(),
        "default"
    );
    for (key, expected) in [
        ("friendly", "only an alias"),
        ("switched-off", "switched off in Settings"),
        ("gone", "is not offered"),
    ] {
        let error = resolve_offered_model_key(&config, key).unwrap_err();
        assert!(error.to_string().contains(expected), "{key}: {error}");
    }
    assert_eq!(
        resolve_requested_turn_model(&config, "friendly").unwrap(),
        "default"
    );
}

/// The refusal of a conversation whose model has gone tells the person what
/// to do in words true of what they tried.
#[test]
fn a_model_refusal_names_a_remedy_for_what_was_tried() {
    let config = catalogue_with_switched_off_model();
    let session = swage_storage::Session {
        selected_model_id: Some("gone".into()),
        ..swage_storage::fixtures::session(uuid::Uuid::new_v4())
    };
    for (model_use, remedy) in [
        (ModelUse::Message, "send the message again"),
        (ModelUse::Image, "then attach the image again"),
        (ModelUse::ReplyControl, "then use the control again"),
    ] {
        let error = conversation_model_config(config.clone(), &session, model_use).unwrap_err();
        assert!(error.to_string().contains(remedy), "{error}");
    }
}

/// While every model is switched off, no model can be chosen, so every
/// refusal says to switch one on: whether the conversation kept a model, an
/// upgrade could not match its choice, or it made no choice, and whichever
/// model a message names.
#[test]
fn with_every_model_switched_off_each_refusal_says_to_switch_one_on() {
    let mut config = catalogue_with_switched_off_model();
    let mut default = config.models.entries.remove("default").unwrap();
    default.offered = false;
    config.models.withheld.insert("default".into(), default);
    let fresh = || swage_storage::fixtures::session(uuid::Uuid::new_v4());
    let sessions = [
        swage_storage::Session {
            selected_model_id: Some("switched-off".into()),
            ..fresh()
        },
        swage_storage::Session {
            unmatched_model_choice: Some("old-choice".into()),
            ..fresh()
        },
        fresh(),
    ];
    for default_key in ["default", ""] {
        config.models.default = default_key.into();
        for session in &sessions {
            for (model_use, retry) in [
                (ModelUse::Message, "send the message again"),
                (ModelUse::Image, "attach the image again"),
                (ModelUse::ReplyControl, "use the control again"),
            ] {
                let error = conversation_model_config(config.clone(), session, model_use)
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains(&format!("Switch one on and {retry}.")),
                    "{default_key:?} {:?}: {error}",
                    session.selected_model_id
                );
            }
        }
        for key in ["switched-off", "default", "gone"] {
            for error in [
                resolve_offered_model_key(&config, key).unwrap_err(),
                resolve_requested_turn_model(&config, key).unwrap_err(),
            ] {
                assert!(
                    error.to_string().contains("Switch one on"),
                    "{key}: {error}"
                );
            }
        }
    }
}

/// A request that waited for its turn runs on the key it was admitted with:
/// when that model has gone and another answers to the key as an alias,
/// the turn is refused rather than run on the other model.
#[tokio::test]
async fn a_waiting_request_runs_on_its_admitted_key_or_not_at_all() {
    let (provider, captured_request) = CapturingProvider::new(vec![StreamChunk::Done {
        finish_reason: None,
    }]);
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = catalogue_with_switched_off_model();
    config.models.entries.get_mut("default").unwrap().aliases = vec!["admitted".into()];
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let error = process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        "queued".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Unattended,
        None,
        Some("admitted".to_string()),
    )
    .await
    .expect_err("the request is refused");
    assert!(error.to_string().contains("'admitted'"), "{error}");
    assert!(captured_request.lock().expect("capture lock").is_none());
}

/// A turn that a narrowing switch stops while its admission waits ends
/// stopped, not failed on the model refusal admission meets afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_stopped_by_an_authority_change_during_admission_ends_stopped() {
    let (storage, session_id) = make_storage_with_session().await;
    storage
        .set_session_selected_model(session_id, Some("switched-off".into()))
        .await
        .unwrap();
    let (provider, _) = CapturingProvider::new(vec![]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(catalogue_with_switched_off_model()),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let thread = ThreadStore::list_by_session(storage.as_ref(), session_id)
        .await
        .unwrap()
        .remove(0);

    // Admission waits on the settings while the switch stops the turn.
    let settings = Arc::clone(&state.config_updates).lock_owned().await;
    let turn = tokio::spawn({
        let state = state.clone();
        async move {
            crate::turn::process_person_turn(&state, session_id, None, TurnInput::from("hello"))
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the turn is claimed");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let switch = tokio::spawn({
        let state = state.clone();
        async move {
            let mut transition = state.session_authority.transition(session_id).await;
            transition
                .stop_and_drain(
                    crate::session_authority::AuthorityChange::Permissions,
                    &state.active_helpers,
                )
                .await;
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    drop(settings);

    assert!(turn.await.unwrap().is_err());
    switch.await.unwrap();
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, swage_storage::TurnState::Cancelled);
    assert_eq!(
        turns[0].failure_message.as_deref(),
        Some(crate::permission_preset::STOPPED_BY_SWITCH)
    );
    let messages =
        swage_storage::MessageStore::list_messages_by_thread(storage.as_ref(), thread.id)
            .await
            .unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, "hello");
    assert_eq!(
        messages[0].history,
        swage_storage::MessageHistory::TranscriptOnly
    );
    assert_eq!(messages[0].turn_id, Some(turns[0].id));
}
