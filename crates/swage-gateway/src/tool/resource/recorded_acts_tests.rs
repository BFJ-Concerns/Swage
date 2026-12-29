//! Each thing an agent does through a person's route leaves one record that
//! names the agent and its conversation, and is found from that
//! conversation and from the one acted on.

use serde_json::{Value, json};
use swage_storage::{AuditEvent, AuditEventFilter};
use uuid::Uuid;

use super::tests::{context, persons_conversation, resource_tool, sqlite_state_replying};
use crate::state::AppState;

/// Call `kind`'s tool as the agent in `session`.
async fn call(state: &AppState, session: Uuid, kind: &str, call: Value) -> Value {
    resource_tool(kind)
        .execute(call.clone(), &context(state, session))
        .await
        .unwrap_or_else(|error| panic!("{call}: {error}"))
}

/// What the audit view shows for a conversation.
async fn involving(state: &AppState, session: Uuid) -> Vec<AuditEvent> {
    state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            involving_session: Some(session),
            limit: 1000,
            ..Default::default()
        })
        .await
        .unwrap()
}

/// The one record of `action` or `event_kind`, as found from `session`.
async fn the_record(state: &AppState, session: Uuid, name: &str) -> AuditEvent {
    let mut found: Vec<_> = involving(state, session)
        .await
        .into_iter()
        .filter(|event| event.metadata["action"] == name || event.event_kind == name)
        .collect();
    assert_eq!(found.len(), 1, "{name} from {session}: {found:?}");
    found.remove(0)
}

/// `name` is recorded once as the act of the agent in `agent`, found from
/// there and from each of `also`.
async fn assert_recorded(state: &AppState, agent: Uuid, name: &str, also: &[Uuid]) {
    let record = the_record(state, agent, name).await;
    assert_eq!(record.metadata["agent_id"], "gateway", "{record:?}");
    assert_eq!(
        record.metadata["agent_session_id"],
        json!(agent),
        "{record:?}"
    );
    assert_eq!(
        record.metadata["agent_turn_id"],
        json!(super::tests::CALLING_TURN),
        "{record:?}"
    );
    for session in also {
        assert_eq!(the_record(state, *session, name).await.id, record.id);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_topic_made_and_deleted_is_recorded_as_the_agents() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let topic = call(
        &state,
        agent,
        "topic",
        json!({"operation": "create_topic", "body": {"name": "Garden"}}),
    )
    .await;
    call(
        &state,
        agent,
        "topic",
        json!({"operation": "delete_topic", "path": {"id": topic["id"]}}),
    )
    .await;

    for action in ["create_topic", "delete_topic"] {
        assert_recorded(&state, agent, action, &[]).await;
        assert_eq!(
            the_record(&state, agent, action).await.entity_id,
            topic["id"].as_str().unwrap()
        );
    }
    // The agent's own conversation going takes none of it.
    state.storage.delete_session(agent).await.unwrap();
    assert_recorded(&state, agent, "delete_topic", &[]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_deleted_is_recorded_as_the_agents_and_outlasts_it() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    call(
        &state,
        agent,
        "conversation",
        json!({"operation": "delete_conversation", "path": {"id": other}}),
    )
    .await;

    assert_recorded(&state, agent, "delete_conversation", &[other]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn material_attached_and_archived_is_recorded_as_the_agents() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let material = call(
        &state,
        agent,
        "conversation",
        json!({"operation": "create_material", "body": {
            "scope_kind": "session",
            "session_id": other,
            "title": "Notes",
            "relative_path": "notes.md",
            "content_text": "The meeting moved to Friday.",
        }}),
    )
    .await;
    call(
        &state,
        agent,
        "conversation",
        json!({"operation": "archive_material", "path": {"id": material["id"]}}),
    )
    .await;

    for action in ["create_material", "archive_material"] {
        assert_recorded(&state, agent, action, &[other]).await;
        let record = the_record(&state, agent, action).await;
        assert_eq!(record.metadata["new_state"]["session_id"], json!(other));
        assert!(!record.metadata.to_string().contains("moved to Friday"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_export_is_recorded_by_what_it_counts() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let export = call(
        &state,
        agent,
        "recovery_export",
        json!({"operation": "create_recovery_export"}),
    )
    .await;

    assert_recorded(&state, agent, "capture_gateway_recovery_export", &[]).await;
    let record = the_record(&state, agent, "capture_gateway_recovery_export").await;
    assert_eq!(record.entity_id, export["id"].as_str().unwrap());
    assert_eq!(record.metadata["new_state"]["sessions"], export["sessions"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_made_and_set_aside_names_the_agent() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let main = state.storage.list_by_session(other).await.unwrap()[0].id;
    let message = state
        .storage
        .create_message(swage_storage::fixtures::new_message(
            main,
            swage_core::Role::User,
            "When is it?",
            0,
        ))
        .await
        .unwrap();
    let branch = call(
        &state,
        agent,
        "conversation",
        json!({"operation": "create_conversation_branch", "path": {"id": other}, "body": {
            "thread_id": main, "from_message_id": message.id,
        }}),
    )
    .await;
    call(
        &state,
        agent,
        "conversation",
        json!({"operation": "abandon_thread", "path": {"id": branch["child_thread_id"]}}),
    )
    .await;

    for event_kind in ["thread_branched", "thread_abandoned"] {
        assert_recorded(&state, agent, event_kind, &[other]).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_surface_made_and_a_note_edited_name_the_agent_that_did_each() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let surface = call(
        &state,
        agent,
        "surface",
        json!({"operation": "create_surface", "path": {"session_id": other}, "body": {"title": "Plan"}}),
    )
    .await;
    assert_recorded(&state, agent, "surface_created", &[other]).await;

    let surface_id: Uuid = surface["id"].as_str().unwrap().parse().unwrap();
    let written = call(
        &state,
        agent,
        "surface",
        json!({"operation": "write_surface_module", "path": {"surface_id": surface_id},
               "body": {"kind": "document", "source": "# Plan"}}),
    )
    .await;
    // The person's note, edited by the agent.
    let crate::error::Json(note) = crate::surface::create_surface_annotation_handler(
        axum::extract::State(state.clone()),
        crate::config_change::RouteCaller::PERSON,
        crate::error::Path(surface_id),
        crate::error::Json(
            serde_json::from_value(
                json!({"module_id": written["module"]["id"], "body": "Check the dates"}),
            )
            .unwrap(),
        ),
    )
    .await
    .unwrap_or_else(|error| panic!("the person leaves a note: {}", error.message()));
    let note = json!(note);
    assert_eq!(note["author"], "user");
    assert_eq!(note["edited_by"], Value::Null);
    let edited = call(
        &state,
        agent,
        "surface",
        json!({"operation": "update_surface_annotation", "path": {"annotation_id": note["id"]},
               "body": {"body": "Dates checked"}}),
    )
    .await;
    assert_eq!(edited["author"], "user", "{edited}");
    assert_eq!(edited["edited_by"], "gateway", "{edited}");
    assert_recorded(&state, agent, "surface_annotation_updated", &[other]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_entry_retagged_names_the_agent_that_did_it() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let surface = call(
        &state,
        agent,
        "surface",
        json!({"operation": "create_surface", "path": {"session_id": other}, "body": {"title": "Plan"}}),
    )
    .await;
    let saved = call(
        &state,
        agent,
        "surface",
        json!({"operation": "save_surface_to_library", "path": {"surface_id": surface["id"]},
               "body": {"name": "Plan", "description": "A plan to work from."}}),
    )
    .await;

    let retagged = call(
        &state,
        agent,
        "surface",
        json!({"operation": "update_library_entry", "path": {"entry_id": saved["id"]},
               "body": {"tags": ["Planning"]}}),
    )
    .await;
    assert_eq!(retagged["id"], saved["id"], "the entry is changed in place");
    assert_eq!(retagged["tags"], json!(["planning"]), "{retagged}");

    assert_recorded(&state, agent, "surface_library_entry_updated", &[]).await;
    let record = the_record(&state, agent, "surface_library_entry_updated").await;
    assert_eq!(record.entity_id, saved["id"].as_str().unwrap());
    assert_eq!(record.metadata["author"], "gateway", "{record:?}");
    assert_eq!(record.metadata["prior"]["tags"], json!([]), "{record:?}");
    assert_eq!(record.metadata["tags"], json!(["planning"]), "{record:?}");
}

/// The record of a reading names the conversation that asked for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_validated_is_an_access_of_the_agents() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let secret = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "service-token".into(),
            material_kind: "api_key".into(),
            owner_kind: crate::secret::PERSON_OWNER.into(),
            backend_kind: crate::secret::MANAGED_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("the-stored-value".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let answer = call(
        &state,
        agent,
        "secret",
        json!({"operation": "validate_secret", "path": {"id": secret.id}}),
    )
    .await;
    assert_eq!(answer["valid"], true, "{answer}");

    let record = the_record(&state, agent, "accessed").await;
    assert_eq!(record.session_id, Some(agent));
    let named = record.metadata.to_string();
    assert!(named.contains("gateway"), "{named}");
}

/// An answer remembered for one conversation and forgotten from another is
/// found from both.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_forgotten_is_found_from_where_it_was_forgotten() {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};

    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let answer = state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::ToolCall {
                    tool: "shell".into(),
                    action: None,
                },
                remembered_for: RememberedFor::Session { session_id: other },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    call(
        &state,
        agent,
        "remembered_answer",
        json!({"operation": "forget_remembered_answer", "path": {"id": answer.id}}),
    )
    .await;

    assert_recorded(&state, agent, "answer_forgotten", &[other]).await;
}

/// The questions a stopped turn was waiting on are withdrawn as the agent's
/// doing, and the stop itself is the agent's act.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_an_agent_stops_says_which_agent_stopped_it() {
    use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
    use swage_storage::{NewApprovalRequest, NewTurn, TurnState};

    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let thread = state.storage.list_by_session(other).await.unwrap()[0].id;
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread,
            agent_id: "gateway".into(),
            state: TurnState::AwaitingApproval,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let _held = state
        .turn_ownership
        .session(other)
        .claim()
        .await
        .expect("the conversation is free")
        .start(turn.id, tokio_util::sync::CancellationToken::new());
    let question = state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: QuestionOwner::Turn(turn.id),
            agent_id: "gateway".into(),
            subject: QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
            offered: vec![AnswerScope::Once],
            tool_name: Some("shell".into()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Run it?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .unwrap();
    call(
        &state,
        agent,
        "conversation",
        json!({"operation": "cancel_conversation_turn", "path": {"id": other}}),
    )
    .await;

    assert_recorded(&state, agent, "cancel_conversation_turn", &[other]).await;
    let question = state
        .storage
        .get_approval(question.id)
        .await
        .unwrap()
        .unwrap();
    let settled = format!("{question:?}");
    assert!(
        settled.contains("stopped by gateway, from another conversation"),
        "{settled}"
    );
}

/// A conversation's material brought back or moved out to its topic is found
/// from the conversation, whoever does it.
#[tokio::test(flavor = "multi_thread")]
async fn material_restored_or_moved_out_is_found_from_its_conversation() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let topic = state.topic_store.general_scope().await.unwrap().id;
    let material = call(
        &state,
        agent,
        "conversation",
        json!({"operation": "create_material", "body": {
            "scope_kind": "session",
            "session_id": other,
            "title": "Notes",
            "relative_path": "notes.md",
            "content_text": "The meeting moved to Friday.",
        }}),
    )
    .await;
    let id = material["id"].as_str().unwrap().parse().unwrap();
    let person = crate::config_change::RouteCaller::PERSON;
    crate::material::archive_material(&state, &person, id)
        .await
        .unwrap();
    crate::material::restore_material(&state, &person, id)
        .await
        .unwrap();
    crate::material::promote_material(
        &state,
        &person,
        id,
        serde_json::from_value(json!({
            "scope_kind": "topic",
            "topic_id": topic,
            "relative_path": "notes.md",
        }))
        .unwrap(),
    )
    .await
    .unwrap();

    for action in ["restore_material", "promote_material"] {
        the_record(&state, other, action).await;
    }
}

/// A run an agent stops is found from the conversation that started it,
/// where that started the run it was composed from as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_run_stopped_is_found_from_the_conversation_that_started_it() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let topic = state.topic_store.general_scope().await.unwrap().id;
    for composed in [false, true] {
        let other = persons_conversation(&state).await;
        let mut stopped = None;
        for step in 0..=usize::from(composed) {
            let run = state
                .storage
                .create_workflow_run(swage_storage::NewWorkflowRun {
                    dispatching_session_id: (step == 0).then_some(other),
                    parent_run_id: stopped,
                    parent_seq: stopped.map(|_| 1),
                    ..swage_storage::fixtures::new_workflow_run(topic)
                })
                .await
                .unwrap();
            stopped = Some(run.id);
        }
        let stopped = stopped.unwrap();
        state
            .storage
            .update_workflow_run_state(stopped, "parked", None, None, None)
            .await
            .unwrap();
        call(
            &state,
            agent,
            "workflow",
            json!({"operation": "cancel_workflow_run", "path": {"id": stopped}}),
        )
        .await;

        let record = the_record(&state, other, "cancellation_requested").await;
        assert_eq!(record.entity_id, stopped.to_string());
        assert_eq!(record.metadata["agent_id"], "gateway");
        assert!(
            involving(&state, agent)
                .await
                .iter()
                .any(|event| event.id == record.id)
        );
    }
}

/// What an agent does to a schedule that goes on with another conversation
/// is found from that conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_changed_or_run_is_found_from_the_conversation_it_goes_on_with() {
    use swage_tool::tool::Tool;

    let (state, agent) = sqlite_state_replying(vec![]).await;
    let other = persons_conversation(&state).await;
    let schedule = crate::schedule::create_schedule(
        &state,
        serde_json::from_value(json!({
            "message": "Look again",
            "spec": {"kind": "interval", "every": "every 1 hour"},
            "session": {"policy": "continuation", "session_id": other},
        }))
        .unwrap(),
        swage_storage::ScheduleCreator::User,
    )
    .await
    .unwrap();
    for action in ["pause", "resume", "run_now", "remove"] {
        crate::tool::schedule::ScheduleTool
            .execute(
                json!({"action": action, "schedule_id": schedule.id}),
                &context(&state, agent),
            )
            .await
            .unwrap_or_else(|error| panic!("{action}: {error}"));
    }

    for action in [
        "create_schedule",
        "pause_schedule",
        "resume_schedule",
        "trigger_schedule",
        "delete_schedule",
    ] {
        let record = the_record(&state, other, action).await;
        if action != "create_schedule" {
            assert_eq!(the_record(&state, agent, action).await.id, record.id);
        }
    }
}

/// A folder attached as another conversation's own is found from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_attached_for_a_conversation_is_found_from_it() {
    let (state, agent) = sqlite_state_replying(vec![]).await;
    let folder = tempfile::tempdir().unwrap();
    let topic = call(
        &state,
        agent,
        "topic",
        json!({"operation": "create_topic", "body": {"name": "Garden"}}),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let other = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic))
        .await
        .unwrap()
        .id;
    call(
        &state,
        agent,
        "topic",
        json!({"operation": "attach_topic_workspace", "path": {"id": topic}, "body": {
            "path": folder.path(),
            "active_session_id": other,
        }}),
    )
    .await;

    let record = the_record(&state, other, "attach_workspace").await;
    assert_eq!(
        the_record(&state, agent, "attach_workspace").await.id,
        record.id
    );
}
