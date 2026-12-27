use std::sync::atomic::Ordering;

use swage_core::{DispatchContextComposition, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, TurnState};
use swage_storage::store::{
    AuditStore, SessionStore, TaskDefinitionStore, ThreadStore, TopicStore, TurnStore,
};
use swage_tool::session_policy::TurnAttendance;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingProvider, MockStorage, MultiRoundMockProvider, SwageHomeGuard,
    make_state_with_session, make_state_with_storage, make_storage_with_session,
};
use crate::turn::{TurnInput, process_turn, process_turn_with_composition};

#[tokio::test]
async fn invalid_call_scoped_assembly_is_rejected_before_provider_dispatch() {
    let _guard = SwageHomeGuard::isolate();
    let (provider, captured_request) = CapturingProvider::new(vec![]);
    let (storage, session_id) = make_storage_with_session().await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    let error = process_turn_with_composition(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        DispatchContextComposition {
            assembly: Some("../../outside".into()),
            ..Default::default()
        },
        None,
    )
    .await
    .expect_err("unsafe call-scoped assembly must fail the turn");

    assert!(error.to_string().contains("invalid context assembly name"));
    assert!(
        captured_request.lock().unwrap().is_none(),
        "the provider must not run for an unsafe assembly override"
    );
}

#[tokio::test]
async fn unknown_forced_context_assembly_rejects_call_scoped_override() {
    let _guard = SwageHomeGuard::isolate();
    let (provider, captured_request) = CapturingProvider::new(vec![]);
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = swage_config::ResolvedConfig::default();
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_CONTEXT_ASSEMBLY.to_owned(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("missing".to_owned()),
        },
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    let error = process_turn_with_composition(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Attended,
        DispatchContextComposition {
            assembly: Some("default".into()),
            ..Default::default()
        },
        None,
    )
    .await
    .expect_err("unknown forced assembly must fail the turn");

    assert_eq!(
        error.to_string(),
        "config error: experimentation location 'context.assembly' forced unknown variant 'missing'; available variants: [\"default\"]"
    );
    assert!(
        captured_request.lock().unwrap().is_none(),
        "the provider must not run for a rejected force"
    );
    let audit = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .expect("list audit events");
    assert!(
        !audit.iter().any(|event| {
            event.entity_id == crate::experimentation::LOCATION_CONTEXT_ASSEMBLY
                && event.event_kind == "variant_selected"
        }),
        "a rejected force must not create a phantom selection"
    );
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
    assert!(
        !state.session_is_occupied(session_id).await,
        "context-assembly selection failure must release the turn guard"
    );
}

#[tokio::test]
async fn the_delivered_material_frame_draw_follows_the_turns_own_configuration() {
    let storage = Arc::new(MockStorage::new());
    let (state, _) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let session_id = Uuid::from_u128(7);
    let mut config = swage_config::ResolvedConfig::default();
    config.experimentation.enabled = false;

    crate::experimentation::select_delivered_material_frame(
        &state,
        &config.experimentation,
        session_id,
        None,
    )
    .await
    .expect("the authored frame serves");

    let audit = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    assert!(audit.iter().any(|event| {
        event.entity_id == crate::experimentation::LOCATION_DELIVERED_MATERIAL_FRAME
            && event.metadata["reason"] == serde_json::json!("disabled")
    }));
}

#[tokio::test]
async fn a_session_that_drew_no_frame_reads_back_under_the_authored_frame_and_draws_none() {
    let storage = Arc::new(MockStorage::new());
    let (state, _) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let session_id = Uuid::from_u128(8);

    let frame = crate::experimentation::served_delivered_material_frame(&state, session_id).await;

    assert_eq!(frame, swage_core::DeliveredMaterialFrame::authored());
    assert!(
        state
            .storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .is_empty(),
        "reading the served frame must not draw one"
    );
}

#[tokio::test]
async fn session_variant_registered_context_assembly_alternative_can_be_selected_and_is_audited() {
    let storage = Arc::new(MockStorage::new());
    let (state, _) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let session_id = Uuid::from_u128(1);
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.context.alternatives = vec!["candidate".to_owned()];

    let choices = select_context_assembly(&state, &config, session_id, Uuid::nil(), None)
        .await
        .expect("registered alternative should be selectable");

    assert_eq!(choices.assembly_name, "candidate");
    let audit = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    assert!(audit.iter().any(|event| {
        event.entity_id == crate::experimentation::LOCATION_CONTEXT_ASSEMBLY
            && event.metadata["variant"] == serde_json::json!("candidate")
            && event.metadata["reason"] == serde_json::json!("drawn")
    }));
}

#[tokio::test]
async fn forced_default_context_assembly_runs_and_records_forced_reason() {
    let _guard = SwageHomeGuard::isolate();
    let chunks = vec![StreamChunk::Done {
        finish_reason: None,
    }];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = swage_config::ResolvedConfig::default();
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_CONTEXT_ASSEMBLY.to_owned(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("default".to_owned()),
        },
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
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
    .expect("forcing the registered default should succeed");

    assert!(
        captured_request.lock().unwrap().is_some(),
        "the provider should run for a valid force"
    );
    let audit = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .expect("list audit events");
    assert!(audit.iter().any(|event| {
        event.entity_id == crate::experimentation::LOCATION_CONTEXT_ASSEMBLY
            && event.event_kind == "variant_selected"
            && event.metadata["variant"] == serde_json::json!("default")
            && event.metadata["reason"] == serde_json::json!("forced")
    }));
}

#[tokio::test]
async fn session_variant_working_norms_honours_disabled_forced_and_seeded_choices() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let mut config = swage_config::ResolvedConfig::default();
    config.experimentation.enabled = false;
    let first = select_context_assembly(&state, &config, session_id, Uuid::nil(), None)
        .await
        .unwrap();
    assert_eq!(
        first.working_norms_scaffold,
        swage_context::working_norms::WorkingNormsScaffold::Native
    );
    config.experimentation.enabled = true;
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_WORKING_NORMS.to_owned(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some(WORKING_NORMS_FAMILY_FALLBACK.to_owned()),
        },
    );
    let reused = select_context_assembly(&state, &config, session_id, Uuid::from_u128(1), None)
        .await
        .unwrap();
    assert_eq!(
        reused.working_norms_scaffold, first.working_norms_scaffold,
        "a force must not redraw an existing session"
    );
    let fresh = select_context_assembly(&state, &config, Uuid::new_v4(), Uuid::nil(), None)
        .await
        .unwrap();
    assert_eq!(
        fresh.working_norms_scaffold,
        swage_context::working_norms::WorkingNormsScaffold::FamilyFallback
    );
    config
        .experimentation
        .locations
        .get_mut(crate::experimentation::LOCATION_WORKING_NORMS)
        .unwrap()
        .forced_variant = None;
    let native = select_context_assembly(
        &state,
        &config,
        Uuid::from_u128(0),
        Uuid::from_u128(1),
        None,
    )
    .await
    .unwrap();
    let fallback = select_context_assembly(
        &state,
        &config,
        Uuid::from_u128(1),
        Uuid::from_u128(0),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        native.working_norms_scaffold,
        swage_context::working_norms::WorkingNormsScaffold::Native
    );
    assert_eq!(
        fallback.working_norms_scaffold,
        swage_context::working_norms::WorkingNormsScaffold::FamilyFallback
    );
    let audit = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    assert_eq!(
        audit
            .iter()
            .filter(|e| e.entity_id == crate::experimentation::LOCATION_WORKING_NORMS)
            .count(),
        1,
        "reuse must not record a second selection"
    );
}

#[tokio::test]
async fn session_variant_context_assembly_survives_control_and_candidate_changes() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.context.alternatives = vec!["candidate".into()];
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_CONTEXT_ASSEMBLY.to_owned(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("candidate".into()),
        },
    );
    let first_turn = Uuid::new_v4();
    let first = select_context_assembly(&state, &config, session_id, first_turn, None)
        .await
        .unwrap();
    assert_eq!(first.assembly_name, "candidate");
    config
        .experimentation
        .locations
        .get_mut(crate::experimentation::LOCATION_CONTEXT_ASSEMBLY)
        .unwrap()
        .enabled = false;
    let location_disabled =
        select_context_assembly(&state, &config, session_id, Uuid::new_v4(), None)
            .await
            .unwrap();
    assert_eq!(
        location_disabled.assembly_name, "candidate",
        "location disable must preserve the session's choice"
    );

    config.experimentation.enabled = false;
    config.runtime.context.alternatives.clear();
    config
        .experimentation
        .locations
        .get_mut(crate::experimentation::LOCATION_CONTEXT_ASSEMBLY)
        .unwrap()
        .forced_variant = Some("unregistered".into());
    let reused = select_context_assembly(&state, &config, session_id, Uuid::new_v4(), None)
        .await
        .unwrap();
    assert_eq!(
        reused.assembly_name, "candidate",
        "disabled experimentation must preserve the session's choice"
    );
    let fresh = select_context_assembly(&state, &config, Uuid::new_v4(), Uuid::new_v4(), None)
        .await
        .unwrap();
    assert_eq!(fresh.assembly_name, "default");
    let events = state
        .storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    let draws: Vec<_> = events
        .iter()
        .filter(|e| e.entity_id == crate::experimentation::LOCATION_CONTEXT_ASSEMBLY)
        .collect();
    assert_eq!(draws.len(), 1);
    assert_eq!(draws[0].metadata["turn_id"], serde_json::json!(first_turn));
    assert_eq!(draws[0].metadata["reason"], "forced");
}

#[tokio::test]
async fn session_variant_lookup_failure_serves_default_without_recording_a_draw() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    storage.fail_audit_reads.store(true, Ordering::SeqCst);
    let mut config = swage_config::ResolvedConfig::default();
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_WORKING_NORMS.to_owned(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some(WORKING_NORMS_FAMILY_FALLBACK.to_owned()),
        },
    );
    let choices = select_context_assembly(&state, &config, session_id, Uuid::new_v4(), None)
        .await
        .unwrap();
    assert_eq!(
        choices.working_norms_scaffold,
        swage_context::working_norms::WorkingNormsScaffold::Native,
        "lookup failure must not serve a new forced draw"
    );
    assert!(
        state
            .storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .is_empty(),
        "a failed lookup must not write a replacement selection"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_prompt_variants_are_recorded_at_the_start_of_the_first_turn() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "session-task".into(),
            instructions: "Answer briefly.".into(),
            model_id: None,
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let session = storage
        .create_session_with_dispatch_bounds(
            new_session(topic.id),
            swage_storage::SessionDispatchBounds {
                task_definition_id: Some("session-task".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![
            vec![
                StreamChunk::Delta {
                    content: "First reply".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Second reply".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    for text in ["first", "second"] {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session.id,
            None,
            TurnInput::text(text),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
    }
    let threads = ThreadStore::list_by_session(storage.as_ref(), session.id)
        .await
        .unwrap();
    let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
    assert_eq!(turns.len(), 2);
    let events = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    let first_turn = turns
        .iter()
        .find(|turn| turn.user_input.as_deref() == Some("first"))
        .unwrap();
    for location in [
        crate::experimentation::LOCATION_TASK_PROMPT,
        crate::experimentation::LOCATION_CLOSING_ACCOUNT_REQUEST,
        crate::experimentation::LOCATION_REASONING_REPLAY_DEFAULT,
        crate::experimentation::LOCATION_SHORT_REPLIES_DEFAULT,
        crate::experimentation::LOCATION_DELIVERED_MATERIAL_FRAME,
    ] {
        let draws: Vec<_> = events.iter().filter(|e| e.entity_id == location).collect();
        assert_eq!(draws.len(), 1, "{location} must have one session draw");
        assert_eq!(
            draws[0].metadata["turn_id"],
            serde_json::json!(first_turn.id),
            "{location} must bind when the session starts its first turn"
        );
    }
}

#[tokio::test]
async fn unrecorded_working_norms_draw_falls_back_before_content_is_chosen() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    storage.fail_audit_writes();
    let mut config = swage_config::ResolvedConfig::default();
    config.experimentation.enabled = true;
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_WORKING_NORMS.to_owned(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some(WORKING_NORMS_FAMILY_FALLBACK.to_owned()),
        },
    );

    let choices = select_context_assembly(&state, &config, session_id, Uuid::new_v4(), None)
        .await
        .expect("record failure should fail closed to the default content");

    assert_eq!(
        choices.working_norms_scaffold,
        swage_context::working_norms::WorkingNormsScaffold::Native
    );
}

#[tokio::test]
async fn inspector_records_real_norms_content_for_each_scaffold_without_exposing_its_assignment() {
    use swage_context::working_norms::{WorkingNormsElement, WorkingNormsScaffold};
    let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-6.1-sol");
    let mut records = Vec::new();
    for scaffold in [
        WorkingNormsScaffold::FamilyFallback,
        WorkingNormsScaffold::Native,
    ] {
        let norms = WorkingNormsElement::for_model("gpt-6.1-sol", scaffold);
        let expected = norms.content()[0].text_content();
        let output = swage_context::assembly::default_assembly(
            &[Box::new(norms)],
            &Default::default(),
            &tokeniser,
        );
        let record = serde_json::to_value(&output.report.elements[0]).unwrap();
        assert_eq!(record["full_text"], expected);
        assert_eq!(record["token_count"], output.report.total_tokens);
        assert_eq!(record["source"], "built-in working norms (GPT family)");
        assert!(record.get("variant_id").is_none());
        records.push(record);
    }
    assert_ne!(records[0]["full_text"], records[1]["full_text"]);
    assert_ne!(records[0]["token_count"], records[1]["token_count"]);
}
