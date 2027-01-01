use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, WorkflowBudget, WorkflowCallUsage, WorkflowJournalEntryKind,
    WorkflowRouteBudget, WorkflowWorkerPlacementRecord, WorkflowWorkerTermination,
};
use swage_storage::{
    AgentDefinitionStore, AuditStore, ContextSnapshotStore, NewWorkflowRun, SessionStore,
    SqliteStorage, Storage, TaskDefinitionStore, ThreadStore, TopicStore, TurnStore, WorkflowStore,
};
use swage_workflow::{
    AgentCallRequest, AgentSessionRef, ResolvedWorkerPlacement, WorkflowHostError,
};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    BARE_WORKFLOW_AGENT_ID, classify_agent_call_failure, run_ephemeral_agent_call,
    session_agent_display_name,
};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::test_support::{ASKS_BEFORE_CHANGES, NamedTool, SendsAHelper};
use crate::workflow::cancellation::cancel_run;
use crate::workflow::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands};
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::host::HostCommand;
use crate::workflow::journal::journal_wire;
use crate::workflow::resumption::resume_run;
use crate::workflow::run_projection::get_run;
use crate::workflow::staged_pauses::{PAUSE_BEFORE_AGENT_CALL_DEADLINE, workflow_pause_test_hook};
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    ScriptedRecordingProvider, WorkflowTestApi, fallback_test_config, fallback_test_state,
    fallback_test_state_with_tools, grant_workspace, journalled_agent_call, only_agent_call,
    scripted_state, scripted_text_output, scripted_text_output_with_usage, send_worker_call,
    spawn_worker_call_host, stored_worker_liveness, wait_for_provider_requests, wait_for_run_state,
    wait_for_terminal, wait_for_worker_turn_cancelled, worker_call_record_fixture,
    worker_call_request, workflow_journey, workflow_test_config, workflow_test_state,
};

#[test]
fn schema_exhaustion_marker_is_decoded_only_for_replayed_failures() {
    let marker =
        WorkflowHostError::Message("SchemaExhaustedError: recorded schema failure".to_string());

    let live = classify_agent_call_failure(marker.clone(), "live-call".into(), false);
    assert!(matches!(live, WorkflowHostError::AgentCall { .. }));

    let replayed = classify_agent_call_failure(marker, "replayed-call".into(), true);
    assert!(matches!(
        replayed,
        WorkflowHostError::SchemaExhausted { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continued_worker_uses_the_dispatching_conversations_current_preset() {
    use swage_protocol::client::permission::PermissionPreset;

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(
        &storage,
        vec![
            scripted_text_output("first"),
            scripted_text_output("second"),
        ],
    );
    let parent = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    storage
        .set_session_permission_preset(parent.id, PermissionPreset::Unrestricted.into())
        .await
        .unwrap();
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            dispatching_session_id: Some(parent.id),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    let (tx, task) = spawn_worker_call_host(state, &run);

    let first = send_worker_call(&tx, worker_call_request("first"), None)
        .await
        .unwrap();
    let session_id = first.session_id.unwrap();
    let thread_id = first.thread_id.unwrap();
    assert_eq!(
        storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .permission_choice(),
        Some(PermissionPreset::Unrestricted.into()),
    );

    storage
        .set_session_permission_preset(parent.id, ASKS_BEFORE_CHANGES)
        .await
        .unwrap();
    let second = send_worker_call(
        &tx,
        AgentCallRequest {
            session: Some(AgentSessionRef {
                session_id,
                thread_id,
            }),
            ..swage_workflow::fixtures::agent_call_request("second".into())
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(second.session_id, Some(session_id));
    assert_eq!(
        storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .permission_choice(),
        Some(ASKS_BEFORE_CHANGES),
    );
    drop(tx);
    task.await.unwrap();
}

/// A worker whose own conversation the person has switched keeps their
/// choice, whatever the conversation that dispatched it runs under.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_the_person_switched_keeps_their_choice() {
    use swage_protocol::client::permission::{PermissionPreset, SwitchPermissionPresetRequest};

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(
        &storage,
        vec![
            scripted_text_output("first"),
            scripted_text_output("second"),
        ],
    );
    let parent = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    storage
        .set_session_permission_preset(parent.id, PermissionPreset::Unrestricted.into())
        .await
        .unwrap();
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            dispatching_session_id: Some(parent.id),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    let (tx, task) = spawn_worker_call_host(state.clone(), &run);
    let first = send_worker_call(&tx, worker_call_request("first"), None)
        .await
        .unwrap();
    let session_id = first.session_id.unwrap();

    crate::permission_preset::switch(
        &state,
        &crate::config_change::RouteCaller::PERSON,
        session_id,
        SwitchPermissionPresetRequest {
            preset: PermissionPreset::Workspace,
            ask_before_changes: Some(true),
        },
    )
    .await
    .map(drop)
    .expect("switched");
    send_worker_call(
        &tx,
        AgentCallRequest {
            session: Some(AgentSessionRef {
                session_id,
                thread_id: first.thread_id.unwrap(),
            }),
            ..swage_workflow::fixtures::agent_call_request("second".into())
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap()
            .permission_choice(),
        Some(ASKS_BEFORE_CHANGES),
    );
    drop(tx);
    task.await.unwrap();
}

/// A run dispatched by a turn that is itself held to another agent's preset
/// gives its workers that preset, not the freer one of the conversation the
/// turn ran in.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_is_held_to_what_the_dispatching_turn_was_held_to() {
    use swage_protocol::client::permission::PermissionPreset;
    use swage_storage::{NewThread, NewTurn, TurnState};

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.unwrap();
    let (state, _) = scripted_state(&storage, vec![scripted_text_output("first")]);
    let mut sessions = Vec::new();
    for choice in [ASKS_BEFORE_CHANGES, PermissionPreset::Unrestricted.into()] {
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        storage
            .set_session_permission_preset(session.id, choice)
            .await
            .unwrap();
        sessions.push(session);
    }
    let [sender, dispatching] = sessions.as_slice() else {
        unreachable!("two conversations");
    };
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: dispatching.id,
            agent_id: dispatching.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: dispatching.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let sent = crate::work_behind::of_session(&state, sender.id)
        .await
        .unwrap();
    crate::work_behind::keep(
        &state,
        Some(dispatching.id),
        crate::work_behind::TURN,
        turn.id,
        &sent,
    )
    .await
    .unwrap();
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            dispatching_session_id: Some(dispatching.id),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .unwrap();
    crate::work_behind::keep_as_dispatched(&state, &run).await;

    let (tx, task) = spawn_worker_call_host(state, &run);
    let first = send_worker_call(&tx, worker_call_request("first"), None)
        .await
        .unwrap();
    assert_eq!(
        storage
            .get_session(first.session_id.unwrap())
            .await
            .unwrap()
            .unwrap()
            .permission_choice(),
        Some(ASKS_BEFORE_CHANGES),
    );
    drop(tx);
    task.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_exhaustion_masks_the_whole_final_reply_before_taking_its_suffix() {
    let secret = "final-credential-0123456789";
    let tail = format!("{} end", "é".repeat(1018));
    let reply = format!("beginning {}{secret}{tail}", ".".repeat(80));
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, _provider) = scripted_state(&storage, vec![scripted_text_output(&reply)]);
    let credentials = tempfile::tempdir().unwrap();
    for (name, value) in [("short", "final-credential"), ("long", secret)] {
        let path = credentials.path().join(name);
        std::fs::write(&path, value).unwrap();
        state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: name.into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "file".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some(path.to_string_lossy().into_owned()),
                details: Default::default(),
            })
            .await
            .unwrap();
    }
    let topic = storage.general_scope().await.unwrap();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"return await agent("reply", {
                schema: {type: "object"}, maxAttempts: 1, identity: true, label: "worker"
            });"#
                .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .unwrap();
    wait_for_terminal(&state, started.id).await;
    let result = storage
        .get_workflow_run(started.id)
        .await
        .unwrap()
        .unwrap()
        .final_output
        .unwrap();
    let diagnostic = result["failure"]["message"]
        .as_str()
        .unwrap()
        .split_once("\nFinal reply:\n")
        .unwrap()
        .1;
    assert!(diagnostic.starts_with("[…]"));
    assert!(diagnostic.len() <= super::SCHEMA_REPLY_SUFFIX_BYTES + "[…]".len());
    assert!(diagnostic.ends_with(&tail));
    assert!(!diagnostic.contains("23456789"));
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_run_reapplies_its_persisted_dispatch_bound_after_a_grant_change() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let swage_home = crate::test_support::SwageHomeGuard::new();
    let lead_dir = swage_home.path().join("general/agents/lead");
    std::fs::create_dir_all(&lead_dir).expect("create lead definition");
    let lead_config = lead_dir.join("config.toml");
    std::fs::write(
        &lead_config,
        "[tools]\nallow = [\"shell\"]\ndeny = []\nbundles = {}\n",
    )
    .expect("write original grant");
    let source =
        r#"return await agent("continue bounded work", {agent: "gateway", maxAttempts: 1});"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            dispatch_bound_agent_ids: vec!["lead".into()],
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt run");

    std::fs::write(
        &lead_config,
        "[tools]\nallow = [\"knowledge_search\"]\ndeny = []\nbundles = {}\n",
    )
    .expect("change dispatching grant");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            scripted_text_output("bounded work completed"),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        swage_home.path().to_path_buf(),
    );

    let Json(resumed) = resume_run(State(state.clone()), Path(run.id))
        .await
        .expect("resume bounded run");
    wait_for_terminal(&state, resumed.id).await;
    let persisted = storage
        .get_workflow_run(run.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(persisted.dispatch_bound_agent_ids, vec!["lead"]);
    assert_eq!(
        persisted.state, "completed",
        "run error: {:?}",
        persisted.error_message
    );
    let requests = provider.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .tool_definitions
            .iter()
            .all(|definition| definition["name"] != "shell"),
        "the resumed request must honour the changed dispatching grant"
    );
}

mod answers;

#[tokio::test(flavor = "multi_thread")]
async fn workflow_agent_call_records_requested_skills_in_its_child_report() {
    let swage_home = tempfile::TempDir::new().expect("temp swage home");
    let skill_dir = swage_home.path().join("skills/workflow-specialist");
    std::fs::create_dir_all(&skill_dir).expect("create workflow skill directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: Workflow specialist\n---\nUse the workflow specialist skill.\n",
    )
    .expect("write workflow skill");
    let _guard = crate::test_support::SwageHomeGuard::set_to(swage_home.path());

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    crate::test_support::register_test_agent(storage.as_ref(), "workflow-worker").await;
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![
            swage_core::StreamChunk::Delta {
                content: "specialist result".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let request = |skills| AgentCallRequest {
        agent: Some("workflow-worker".into()),
        skills,
        ..swage_workflow::fixtures::agent_call_request("Use the requested skill".into())
    };

    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let result = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        request(Some(vec!["workflow-specialist".into()])),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("workflow agent call");

    let snapshot = storage
        .get_snapshot(result.turn_id.expect("workflow child turn"))
        .await
        .expect("read child report")
        .expect("workflow child report should be persisted");
    let snapshot: Value = serde_json::from_str(&snapshot).expect("child report JSON");
    let skills = snapshot["elements"]
        .as_array()
        .expect("child report elements")
        .iter()
        .find(|element| element["name"] == "skills")
        .expect("workflow child report should record requested skills");
    assert!(
        skills["source"]
            .as_str()
            .is_some_and(|source| source.contains("workflow-specialist")),
        "workflow child report should name the requested skill: {skills}"
    );

    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let error = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        request(Some(vec!["missing-workflow-skill".into()])),
        None,
        CancellationToken::new(),
    )
    .await
    .expect_err("unavailable workflow skill must refuse the dispatch");
    assert!(
        error.to_string().contains("missing-workflow-skill"),
        "error was: {error}"
    );
    assert_eq!(
        storage
            .list_sessions_by_agent_id("workflow-worker")
            .await
            .unwrap()
            .len(),
        1,
        "failed skill admission must not create a child session"
    );
}

/// A shipped workflow's roles are bare dispatches: a fresh topic holds no
/// definition for them, and the role's whole grant rides the call's
/// `tools` list, narrowed further by a later call the same way.
#[tokio::test(flavor = "multi_thread")]
async fn fresh_topic_workflow_call_grants_a_role_through_its_call_scoped_tools() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output("gathered"),
            scripted_text_output("scoped"),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.search = Some(
        serde_json::from_value(serde_json::json!({
            "provider_type": "searxng",
            "base_url": "http://localhost:8080",
        }))
        .unwrap(),
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all([
            Arc::new(NamedTool::new("knowledge_record")) as Arc<dyn crate::tool::Tool>,
            Arc::new(NamedTool::new("web_search")) as Arc<dyn crate::tool::Tool>,
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>,
            Arc::new(NamedTool::new("config_apply")) as Arc<dyn crate::tool::Tool>,
        ]),
        None,
    );
    assert!(
        crate::service::resolve_effective_agent_definition(
            storage.as_ref(),
            "researcher",
            topic.id
        )
        .await
        .unwrap()
        .is_none(),
        "a workflow role is not a definition"
    );

    let (gather_run_id, journal_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let gather = |prompt: &str, tools: Vec<&str>| AgentCallRequest {
        tools: Some(tools.into_iter().map(String::from).collect()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    let result = run_ephemeral_agent_call(
        &state,
        gather_run_id,
        topic.id,
        &[],
        &[],
        journal_entry_id,
        gather(
            "Record gathered source material in the knowledge base.\n\nGather the selected source",
            vec!["web_search", "knowledge_record"],
        ),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("bare role workflow call");

    assert_eq!(result.output, Value::String("gathered".into()));
    {
        let requests = provider.requests.lock().expect("requests");
        let advertised_tools = requests[0]
            .tool_definitions
            .iter()
            .map(|definition| definition["name"].as_str().expect("tool name"))
            .collect::<Vec<_>>();
        assert_eq!(advertised_tools, vec!["knowledge_record", "web_search"]);
        let context = requests[0]
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(context.contains("Record gathered source material in the knowledge base"));
    }

    // The worker session carries its journalled call's identity, so its
    // knowledge captures dedup across an interrupted call's re-run.
    let session = storage
        .list_sessions_by_agent_id(BARE_WORKFLOW_AGENT_ID)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("worker session");
    assert_eq!(
        crate::turn::agent_call_scope(session.metadata.as_ref()).as_deref(),
        Some(journal_entry_id.to_string().as_str())
    );

    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let scoped = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        gather("Scope sources without recording", vec!["web_search"]),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("narrower bare role workflow call");
    assert_eq!(scoped.output, Value::String("scoped".into()));
    let requests = provider.requests.lock().expect("requests");
    let advertised_tools = requests[1]
        .tool_definitions
        .iter()
        .map(|definition| definition["name"].as_str().expect("tool name"))
        .collect::<Vec<_>>();
    assert_eq!(advertised_tools, vec!["web_search"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_journal_preserves_and_recomposes_call_scoped_context() {
    let swage_home = tempfile::tempdir().expect("temporary gateway root");
    std::fs::create_dir_all(swage_home.path().join("assemblies"))
        .expect("create assemblies directory");
    std::fs::create_dir_all(swage_home.path().join("elements")).expect("create elements directory");
    std::fs::write(
        swage_home.path().join("assemblies/focused.js"),
        "for (const element of elements) add(typeof element.render === 'function' ? element.render() : element);",
    )
    .expect("write named assembly");
    std::fs::write(
        swage_home.path().join("elements/current-work.md"),
        "Owner: {{owner}}",
    )
    .expect("write selected element");
    std::fs::write(
        swage_home.path().join("elements/unrequested.md"),
        "Must not reach the child",
    )
    .expect("write unrequested element");

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output("first child result"),
            scripted_text_output("resumed child result"),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: None,
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: None,
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        elements: Some(vec!["current-work".into()]),
        variables: Some(std::collections::BTreeMap::from([(
            "owner".into(),
            "journal owner".into(),
        )])),
        assembly: Some("focused".into()),
        ..swage_workflow::fixtures::agent_call_request("Use the briefing".into())
    };
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: request.clone(),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("send initial agent call");
    let first_result = receive
        .await
        .expect("receive initial agent result")
        .expect("initial agent call");

    let initial_journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("read initial journal");
    assert_eq!(initial_journal.len(), 1);
    let expected = serde_json::to_value(&request).expect("serialise expected request");
    let replayed_request: AgentCallRequest =
        serde_json::from_value(initial_journal[0].request.clone())
            .expect("reconstruct agent request from journal");

    assert_eq!(serde_json::to_value(&replayed_request).unwrap(), expected);

    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: replayed_request,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("send replayed agent call");
    let replayed_result = receive
        .await
        .expect("receive replayed agent result")
        .expect("replayed agent call");
    drop(tx);
    task.await.expect("host loop");

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("read journal");
    assert_eq!(journal.len(), 2);
    for entry in &journal {
        let journalled: AgentCallRequest = serde_json::from_value(entry.request.clone()).unwrap();
        assert_eq!(serde_json::to_value(journalled).unwrap(), expected);
    }

    let mut reports = Vec::new();
    let mut tool_roots = Vec::new();
    for result in [&first_result, &replayed_result] {
        let report = storage
            .get_snapshot(result.turn_id.expect("turn id"))
            .await
            .expect("read snapshot")
            .expect("workflow child assembly report");
        let mut report: Value = serde_json::from_str(&report).expect("report JSON");
        assert_eq!(report["assembly_name"], "focused");
        assert!(
            report["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|element| element["name"] == "current-work")
        );
        assert!(
            report["elements"]
                .as_array()
                .unwrap()
                .iter()
                .all(|element| element["name"] != "unrequested")
        );
        report.as_object_mut().unwrap().remove("duration");
        report.as_object_mut().unwrap().remove("provider_visible");
        report.as_object_mut().unwrap().remove("total_tokens");
        tool_roots.push(
            report["tool_scope"]["effective_root"]
                .as_str()
                .expect("effective tool root")
                .to_owned(),
        );
        report.as_object_mut().unwrap().remove("tool_scope");
        // Names the call's own turn, which first sent it.
        assert_eq!(report["opening"]["opened_for"], "first");
        report.as_object_mut().unwrap().remove("opening");
        let session = storage
            .get_session(result.session_id.expect("session id"))
            .await
            .expect("read call session")
            .expect("call session");
        let started = format!(
            "Session started: {}",
            session.created_at.format("%Y-%m-%d %H:%M UTC")
        );
        let orientation = report["elements"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|element| element["name"] == "orientation")
            .expect("orientation element");
        let orientation = orientation.as_object_mut().unwrap();
        orientation.remove("token_count");
        let root = tool_roots.last().expect("effective tool root");
        let text = orientation["full_text"].as_str().expect("orientation text");
        assert!(text.lines().any(|line| line == started), "{text}");
        orientation.insert(
            "full_text".into(),
            Value::String(text.replace(root.as_str(), "<call tool root>").replacen(
                &started,
                "Session started: <call session start>",
                1,
            )),
        );
        // Each call's turn begins at its own time, which its opening
        // message carries, so the two calls' times may differ by a second.
        let history = report["elements"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|element| element["name"] == "history")
            .expect("history element");
        let thread = storage
            .list_by_session(result.session_id.expect("session id"))
            .await
            .expect("call threads")
            .remove(0);
        let turn = storage
            .list_turns_by_thread(thread.id)
            .await
            .expect("call turns")
            .remove(0);
        let time = swage_context::turn_time::turn_time_text(turn.created_at);
        let text = history["full_text"].as_str().expect("history text");
        assert!(
            text.contains(&time),
            "the call's opening carries its time: {text}"
        );
        history["full_text"] = Value::String(text.replace(&time, "<call time>"));
        reports.push(report);
    }
    assert_ne!(
        tool_roots[0], tool_roots[1],
        "separate workflow calls must receive separate managed scratch roots"
    );
    for (result, root) in [&first_result, &replayed_result]
        .into_iter()
        .zip(tool_roots)
    {
        assert!(
            root.ends_with(&format!(
                "/sessions/{}",
                result.session_id.expect("session id")
            )),
            "effective tool root must belong to the workflow call's session: {root}"
        );
    }
    assert_eq!(reports[0], reports[1]);
    let requests = provider.requests.lock().expect("provider requests");
    assert!(requests.iter().all(|request| {
        request
            .messages
            .iter()
            .any(|message| message.text_content().contains("Owner: journal owner"))
    }));
}

struct PendingWithoutEvidenceProvider {
    pending: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for PendingWithoutEvidenceProvider {
    fn model_id(&self) -> &str {
        "pending-without-evidence"
    }

    async fn complete(
        &self,
        _: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    fn stream(
        &self,
        _: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        self.pending.notify_one();
        Box::pin(futures::stream::pending())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continued_call_lands_on_the_same_worker_session_with_history() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let worker_directory = tempfile::tempdir().expect("worker directory");
    grant_workspace(&storage, topic.id, worker_directory.path()).await;
    let swage_home = crate::test_support::SwageHomeGuard::new();
    let skill_dir = swage_home.path().join("skills/workflow-specialist");
    std::fs::create_dir_all(&skill_dir).expect("create workflow skill directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: Workflow specialist\n---\nUse the persisted workflow specialist skill.\n",
    )
    .expect("write workflow skill");
    for (agent, allow) in [("lead", "shell"), ("worker", "shell")] {
        crate::test_support::register_test_agent(storage.as_ref(), agent).await;
        let agent_dir = swage_home.path().join("general/agents").join(agent);
        std::fs::create_dir_all(&agent_dir).expect("create agent config directory");
        std::fs::write(
            agent_dir.join("config.toml"),
            format!("[tools]\nallow = [\"{allow}\"]\ndeny = []\nbundles = {{}}\n"),
        )
        .expect("write agent config");
    }
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            dispatch_bound_agent_ids: vec!["lead".into()],
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            vec![
                swage_core::StreamChunk::ToolUse {
                    call_id: "continued-history-tool".into(),
                    name: "shell".into(),
                    arguments: serde_json::json!({}),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                swage_core::StreamChunk::Delta {
                    content: "restated: gather the sources".into(),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                swage_core::StreamChunk::Delta {
                    content: "the work is done".into(),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig {
            default_agent: Some("worker".into()),
            ..Default::default()
        },
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        swage_home.path().to_path_buf(),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec!["lead".into()],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: None,
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: None,
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));

    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::DispatchAgent {
        request: AgentCallRequest {
            cwd: Some(worker_directory.path().to_string_lossy().into_owned()),
            agent: Some("default".into()),
            skills: Some(vec!["workflow-specialist".into()]),
            ..swage_workflow::fixtures::agent_call_request("restate the brief".into())
        },
        cancellation: CancellationToken::new(),
        reply: first_reply,
    })
    .expect("first call");
    let first = first_receive
        .await
        .expect("first reply")
        .expect("first result");
    assert_eq!(
        first.working_directory.as_deref(),
        Some(worker_directory.path().to_string_lossy().as_ref()),
        "the first call reports its resolved worker directory"
    );
    let token = AgentSessionRef {
        session_id: first.session_id.expect("session id"),
        thread_id: first.thread_id.expect("thread id"),
    };

    // The worker session records its dispatching-context lineage, which
    // the turn path reads back on every start to intersect grants.
    let worker_session = storage
        .get_session(token.session_id)
        .await
        .expect("session query")
        .expect("worker session");
    assert_eq!(worker_session.agent_id, "worker");
    assert_eq!(worker_session.dispatch_bounds.agent_ids, ["lead"]);
    assert_eq!(
        worker_session
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("workflow_call_skills")),
        Some(&serde_json::json!(["workflow-specialist"])),
    );

    // Revoke shell after the first worker turn. The continuation must
    // re-resolve this changed bound rather than retaining the authority
    // it had when the worker session was created.
    let lead_config = swage_home.path().join("general/agents/lead/config.toml");
    std::fs::write(
        lead_config,
        "[tools]\nallow = [\"knowledge_search\"]\ndeny = []\nbundles = {}\n",
    )
    .expect("revoke lead shell grant");

    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::DispatchAgent {
        request: AgentCallRequest {
            agent: Some("default".into()),
            session: Some(token.clone()),
            ..swage_workflow::fixtures::agent_call_request("now do the work".into())
        },
        cancellation: CancellationToken::new(),
        reply: second_reply,
    })
    .expect("second call");
    let second = second_receive
        .await
        .expect("second reply")
        .expect("second result");
    assert_eq!(
        second.working_directory.as_deref(),
        first.working_directory.as_deref(),
        "a continuation reports the immutable directory of its existing worker"
    );

    let second_entry_id = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .into_iter()
        .filter(|entry| entry.kind == "agent_call" && entry.status == "completed")
        .max_by_key(|entry| entry.seq)
        .expect("continued agent call entry")
        .id;
    let continued_session = storage
        .get_session(token.session_id)
        .await
        .expect("session query")
        .expect("continued worker session");
    assert_eq!(
        crate::turn::agent_call_scope(continued_session.metadata.as_ref()).as_deref(),
        Some(second_entry_id.to_string().as_str()),
        "a continuation carries its own journalled call scope"
    );

    let (replacement_reply, replacement_receive) = oneshot::channel();
    tx.send(HostCommand::DispatchAgent {
        request: AgentCallRequest {
            cwd: Some("/unused-replacement".into()),
            isolation: Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            agent: Some("worker".into()),
            session: Some(token.clone()),
            ..swage_workflow::fixtures::agent_call_request("move the continued worker".into())
        },
        cancellation: CancellationToken::new(),
        reply: replacement_reply,
    })
    .expect("replacement call");
    assert_eq!(
        replacement_receive
            .await
            .expect("replacement reply")
            .expect_err("continued placement must be immutable"),
        "WorkerPlacementError: a continued worker keeps its original placement; cwd and isolation cannot be supplied with session".into()
    );
    assert_eq!(
        storage
            .list_workflow_journal(run.id)
            .await
            .expect("journal")
            .iter()
            .filter(|entry| entry.kind == "worker_placement")
            .count(),
        1,
        "a rejected continuation must not provision or journal an unused worktree"
    );

    // Same session, same thread: the restating worker IS the working one.
    assert_eq!(second.session_id, Some(token.session_id));
    assert_eq!(second.thread_id, Some(token.thread_id));
    assert_eq!(second.output, Value::String("the work is done".into()));
    let continued_result = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .into_iter()
        .filter(|entry| entry.kind == "agent_call" && entry.status == "completed")
        .max_by_key(|entry| entry.seq)
        .and_then(|entry| entry.result)
        .expect("continued agent call result");
    assert_eq!(
        continued_result["working_directory"],
        worker_directory.path().to_string_lossy().as_ref(),
        "the continued call journals its known worker directory"
    );
    let turns = storage
        .list_turns_by_thread(token.thread_id)
        .await
        .expect("turns");
    assert_eq!(turns.len(), 2, "both turns live on the one thread");

    // The continued turn met its own history: the second provider request
    // carries the first exchange, not a fresh context.
    let requests = provider.requests.lock().expect("requests").clone();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[0]
            .tool_definitions
            .iter()
            .any(|definition| definition["name"] == "shell"),
        "shell is available while the lead still grants it"
    );
    assert_eq!(
        requests[2].tool_definitions, requests[0].tool_definitions,
        "the continued turn opens as the worker's first did"
    );
    let told = requests[2]
        .messages
        .iter()
        .rfind(|message| message.is_from_person())
        .expect("the continued turn's brief")
        .text_content();
    assert!(
        told.contains("not yours to call: shell"),
        "the continued turn must observe the lead's revoked shell grant: {told}"
    );
    let second_request = &requests[2];
    let anthropic = swage_provider::anthropic::AnthropicProvider::new("test-key", "claude-test");
    let outbound =
        swage_provider::LlmProvider::provider_request_snapshot(&anthropic, second_request, true);
    if let Some(path) = std::env::var_os("SWAGE_PROVIDER_REQUEST_CAPTURE") {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&outbound["body"])
                .expect("serialise outbound provider request"),
        )
        .expect("write outbound provider request capture");
    }
    let second_request_text = second_request
        .messages
        .iter()
        .map(swage_core::ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(second_request_text.contains("restate the brief"));
    assert!(second_request_text.contains("restated: gather the sources"));
    assert!(
        second_request_text.contains("Use the persisted workflow specialist skill."),
        "the continued turn must compose the persisted skill selection: {second_request_text}"
    );
    let replayed_tool_names = second_request
        .messages
        .iter()
        .filter_map(swage_core::ChatMessage::tool_replay)
        .flat_map(|replay| replay.iter())
        .filter_map(|part| match part {
            swage_core::ToolReplayPart::ToolCall { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(replayed_tool_names, vec!["shell"]);
    assert!(
        replayed_tool_names
            .iter()
            .all(|name| !name.trim().is_empty()),
        "every replayed tool_use entry in the continued provider request must carry its name"
    );
    let outbound_tool_names = outbound["body"]["messages"]
        .as_array()
        .expect("Anthropic request messages")
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_use")
        .map(|block| block["name"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(outbound_tool_names, vec!["shell"]);
    assert!(
        outbound_tool_names
            .iter()
            .all(|name| !name.trim().is_empty()),
        "every tool_use in the Anthropic outbound body must carry its persisted name"
    );

    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_worker_completes_with_dispatch_bounded_tools_and_an_agentless_journal() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let swage_home = crate::test_support::SwageHomeGuard::new();
    let lead_dir = swage_home.path().join("general/agents/lead");
    std::fs::create_dir_all(&lead_dir).expect("create lead config directory");
    std::fs::write(
        lead_dir.join("config.toml"),
        "[tools]\nallow = [\"knowledge_search\"]\ndeny = []\nbundles = {}\n",
    )
    .expect("write bounded lead config");
    let source = "return await agent('bounded work');";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            dispatch_bound_agent_ids: vec!["lead".into()],
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "bounded work completed",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        swage_home.path().to_path_buf(),
    );
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch bare workflow run");
    wait_for_terminal(&state, run.id).await;
    let completed_run = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("completed run");
    assert_eq!(completed_run.state, "completed");
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let agent_call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("bare agent call");
    assert_eq!(agent_call.status, "completed");
    assert!(agent_call.request.get("agent").is_none());
    assert_eq!(
        journal_wire(agent_call.clone(), None)
            .expect("journal wire projection")
            .agent_call
            .expect("agent-call detail")
            .agent_definition_id,
        None,
        "a bare call must not project an invented agent definition identity"
    );
    assert_eq!(agent_call.request["prompt"], "bounded work");
    assert_eq!(
        agent_call.result.as_ref().unwrap()["output"],
        "bounded work completed"
    );
    let session_id = agent_call.result.as_ref().unwrap()["session_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("journalled worker session id");
    let session = storage
        .get_session(session_id)
        .await
        .expect("session query")
        .expect("bare worker session");
    assert_eq!(session.agent_id, BARE_WORKFLOW_AGENT_ID);
    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].tool_definitions.is_empty(),
            "shell must be absent because the dispatching lead does not grant it"
        );
    }

    storage
        .update_workflow_run_state(run.id, "running", None, None, None)
        .await
        .expect("mark replay running");
    let replay_record = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("replay run");
    launch_existing_run(state.clone(), replay_record, source.into(), None)
        .await
        .expect("replay completed workflow run");
    wait_for_terminal(&state, run.id).await;
    let replayed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("replayed run");
    assert_eq!(replayed.state, "completed");
    assert_eq!(
        replayed.final_output,
        Some(Value::String("bounded work completed".into()))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn identified_schema_exhaustion_returns_its_failure_envelope_and_replays_without_a_new_agent_call()
 {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output_with_usage("not JSON", 3, 1),
            scripted_text_output_with_usage("still not JSON", 4, 2),
            scripted_text_output_with_usage("next worker", 0, 0),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        fallback_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"const failed = await agent("return a JSON object", {
        model: "pinned", fallbackModel: "fallback",
        schema: {type: "object", required: ["answer"]}, maxAttempts: 2,
        identity: true, label: "schema leg", phase: "fan-in"
    });
    const spent = budget.spent();
    const snapshot = await budgetSnapshot();
    const next = await agent("continue below the token ceiling", {model: "pinned"});
    return {...failed, spent, budget: snapshot, next};"#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(swage_protocol::client::workflow::WorkflowBudget {
                max_total_tokens: Some(100),
                ..Default::default()
            }),
        }),
    )
    .await
    .expect("start schema-constrained run");
    wait_for_terminal(&state, started.id).await;

    let completed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(completed.state, "completed");
    let output = completed.final_output.as_ref().expect("workflow output");
    assert_eq!(output["spent"], 10);
    assert_eq!(output["budget"]["spent"], 10);
    assert_eq!(output["budget"]["usage_unavailable_calls"], 0);
    assert_eq!(output["budget"]["remaining"], 90);
    assert_eq!(output["next"], "next worker");
    assert_eq!(
        completed
            .final_output
            .as_ref()
            .and_then(|value| value.get("label")),
        Some(&Value::String("schema leg".into()))
    );
    assert_eq!(
        completed
            .final_output
            .as_ref()
            .and_then(|value| value.get("phase")),
        Some(&Value::String("fan-in".into()))
    );
    assert_eq!(
        completed
            .final_output
            .as_ref()
            .and_then(|value| value.get("output")),
        Some(&Value::Null)
    );
    assert!(
        completed
            .final_output
            .as_ref()
            .and_then(|value| value["failure"]["message"].as_str())
            .is_some_and(|message| message.starts_with("SchemaExhaustedError: agent turn "))
    );
    let message = completed.final_output.as_ref().unwrap()["failure"]["message"]
        .as_str()
        .unwrap();
    assert!(
        message.ends_with("\nFinal reply:\nstill not JSON"),
        "{message}"
    );
    assert!(!message.contains("[…]"), "{message}");
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert_eq!(journal.len(), 4);
    let agent_call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("failed schema-constrained agent call");
    assert_eq!(agent_call.status, "failed");
    assert!(
        agent_call
            .error_message
            .as_deref()
            .is_some_and(|error| error.starts_with("SchemaExhaustedError:"))
    );
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .and_then(|entry| entry.result.as_ref())
        .expect("terminal budget reading");
    assert_eq!(terminal["spent"], 10);
    assert_eq!(terminal["usage_unavailable_calls"], 0);
    let reconstructed = super::super::budget::terminal_budget_accounting_from_journal(
        &journal,
        &WorkflowBudget::default(),
    );
    assert_eq!(reconstructed.spent, 10);
    assert_eq!(reconstructed.usage_unavailable_calls, 0);
    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(requests.len(), 3);
        assert!(
            requests
                .iter()
                .all(|request| request.model.as_deref() == Some("pinned-wire"))
        );
    }

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("replay schema-constrained run");
    wait_for_terminal(&state, started.id).await;

    let replayed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(replayed.state, "completed");
    assert_eq!(replayed.final_output, completed.final_output);
    let replayed_journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert_eq!(replayed_journal.len(), 4);
    assert_eq!(
        replayed_journal
            .iter()
            .filter(|entry| entry.kind == "agent_call" && entry.dispatch_attempts.is_some())
            .count(),
        2
    );
    assert_eq!(
        replayed_journal
            .iter()
            .filter(|entry| entry.kind == "terminal_budget")
            .count(),
        1
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_dispatch_re_resolves_and_applies_named_tasks() {
    let _guard = crate::test_support::SwageHomeGuard::new();
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "review".into(),
            instructions: "First workflow task instruction.".into(),
            model_id: Some("first".into()),
            tool_permissions: Some(serde_json::json!({
                "allow": [], "deny": [], "bundles": {}, "require_approval": []
            })),
            output_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["result"],
                "properties": {"result": {"type": "string"}}
            })),
            output_max_retries: Some(1),
        })
        .await
        .expect("store first definition");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output("not valid JSON"),
            scripted_text_output(r#"{"call_level_override":true}"#),
            scripted_text_output(r#"{"call_level_override":true}"#),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let config = swage_config::ResolvedConfig {
        instructions: "Base worker instruction.".into(),
        models: swage_config::ModelCatalogConfig {
            default: "first".into(),
            entries: [
                (
                    "first".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "test".into(),
                        model_id: "first-wire".into(),
                        ..Default::default()
                    },
                ),
                (
                    "second".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "test".into(),
                        model_id: "second-wire".into(),
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        runtime: swage_protocol::client::runtime_settings::RuntimeSettings {
            tools: swage_config::ToolConfig {
                permissions: swage_config::ToolPermissionConfig {
                    allow: vec!["shell".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(NamedTool::new("shell")) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );
    let request = || AgentCallRequest {
        task: Some("review".into()),
        // A call-level schema governs this invocation, while the named
        // task still supplies its configured retry count.
        schema: Some(serde_json::json!({
            "type": "object",
            "required": ["call_level_override"],
            "properties": {"call_level_override": {"const": true}}
        })),
        ..swage_workflow::fixtures::agent_call_request("Use the current review contract".into())
    };

    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let first = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        request(),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("first named dispatch");
    assert_eq!(
        first.output,
        serde_json::json!({"call_level_override":true})
    );
    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(
            requests.len(),
            2,
            "the task's one retry must apply even though the call requested one total attempt"
        );
        let text = requests[0]
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("First workflow task instruction."));
        assert!(
            text.contains("call_level_override"),
            "the provider contract must contain the call-level schema: {text}"
        );
        assert_eq!(requests[0].model.as_deref(), Some("first-wire"));
        assert!(
            requests[0].tool_definitions.is_empty(),
            "the task's empty allow-set must narrow the base shell grant"
        );
    }
    assert!(
        storage
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .any(|event| {
                event.event_kind == "variant_selected"
                    && event.entity_id == crate::experimentation::LOCATION_TASK_PROMPT
            })
    );

    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "review".into(),
            instructions: "Edited workflow task instruction.".into(),
            model_id: Some("second".into()),
            tool_permissions: Some(serde_json::json!({
                "allow": [], "deny": [], "bundles": {}, "require_approval": []
            })),
            output_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["updated"],
                "properties": {"updated": {"const": true}}
            })),
            output_max_retries: Some(0),
        })
        .await
        .expect("edit definition");
    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let second = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        request(),
        None,
        CancellationToken::new(),
    )
    .await
    .expect("redispatch edited definition");
    assert_eq!(
        second.output,
        serde_json::json!({"call_level_override":true})
    );
    {
        let requests = provider.requests.lock().expect("requests");
        let edited = &requests[2];
        let edited_text = edited
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(edited_text.contains("Edited workflow task instruction."));
        assert!(!edited_text.contains("First workflow task instruction."));
        assert_eq!(edited.model.as_deref(), Some("second-wire"));
    }

    let missing = AgentCallRequest {
        task: Some("missing".into()),
        ..request()
    };
    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let error = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        missing,
        None,
        CancellationToken::new(),
    )
    .await
    .expect_err("missing task must fail before provider dispatch");
    assert!(
        error
            .to_string()
            .contains("no task definition 'missing' exists"),
        "unexpected missing-task error: {error}"
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_out_agent_call_is_cancelled_journalled_and_replayed_without_reinvocation() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"return await agent("slow work", {
        effort: "high", timeoutMs: 1000, maxAttempts: 1
    });"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    // Let the worker reach the provider before starting its real deadline.
    // The provider holds the request open until the call is cancelled. The
    // call must be held at its deadline, or the timing is not the one staged.
    let deadline = workflow_pause_test_hook::install(PAUSE_BEFORE_AGENT_CALL_DEADLINE, run.id);
    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch timed workflow run");
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        deadline.entered.acquire(),
    )
    .await
    .expect("the call reaches its deadline")
    .expect("the deadline pause stays open")
    .forget();
    wait_for_provider_requests(&provider, 1).await;
    deadline.release.add_permits(1);
    wait_for_terminal(&state, run.id).await;

    let failed_run = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("failed run");
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal read-back");
    assert_eq!(failed_run.state, "failed");
    let agent_call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("timed-out agent call");
    assert_eq!(agent_call.status, "failed");
    assert_eq!(agent_call.request["effort"], "high");
    assert_eq!(agent_call.request["timeout_ms"], 1000);
    assert!(
        agent_call
            .error_message
            .as_deref()
            .is_some_and(|error| error.starts_with("AgentCallTimeoutError:"))
    );
    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].effort.as_ref().map(|effort| effort.requested),
            Some(swage_core::Effort::High)
        );
    }
    wait_for_worker_turn_cancelled(&storage).await;
    assert!(
        state.occupied_sessions().await.is_empty(),
        "timed-out worker must release its active-turn registration"
    );

    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let replay_record = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("replay run");
    storage
        .update_workflow_run_state(run.id, "running", None, None, None)
        .await
        .expect("mark replay running");
    launch_existing_run(state.clone(), replay_record, source.into(), None)
        .await
        .expect("replay timed workflow run");
    wait_for_terminal(&state, run.id).await;
    let replayed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("replayed run");
    assert_eq!(replayed.state, "failed");
    assert!(
        replayed
            .error_message
            .as_deref()
            .is_some_and(|error| error.contains("AgentCallTimeoutError:"))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn parent_cancellation_wins_over_a_configured_agent_call_timeout() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"return await agent("cancelled work", {
        timeoutMs: 60000, maxAttempts: 1
    });"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget {
                max_agent_calls: Some(1),
                per_route: Default::default(),
                max_total_tokens: Some(10),
                reserved_closing_tokens: Some(4),
                max_concurrent_agent_calls: Some(1),
            })
            .expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch cancellable workflow run");
    wait_for_provider_requests(&provider, 1).await;
    let Json(cancel_requested) = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await
    .expect("cancel running workflow");
    assert_eq!(cancel_requested.id, run.id);
    wait_for_terminal(&state, run.id).await;

    let cancelled_run = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("cancelled run");
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal read-back");
    assert_eq!(cancelled_run.state, "cancelled");
    let agent_call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("cancelled agent call");
    assert_eq!(agent_call.status, "failed");
    assert_eq!(
        agent_call.error_message.as_deref(),
        Some("WorkflowCancelledError: run cancelled")
    );
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .expect("terminal budget entry");
    assert_eq!(terminal.status, "completed");
    let reading = terminal.result.as_ref().expect("terminal budget reading");
    assert_eq!(reading["spent"], 0);
    assert_eq!(reading["usage_unavailable_calls"], 1);
    assert_eq!(reading["remaining"], Value::Null);
    assert_eq!(reading["closing_remaining"], Value::Null);
    assert_eq!(
        journal
            .iter()
            .filter(|entry| entry.kind == "terminal_budget")
            .count(),
        1
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
    wait_for_worker_turn_cancelled(&storage).await;
    assert!(
        state.occupied_sessions().await.is_empty(),
        "cancelled worker must release its active-turn registration"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continuation_token_the_run_does_not_own_is_refused() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    // A real session in the same topic, but created outside this run —
    // exactly what a token must not be able to reach.
    let foreign_session = storage
        .create_session(swage_storage::NewSession {
            agent_id: "interactive".into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("foreign session");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: None,
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: None,
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: AgentCallRequest {
            agent: Some("worker".into()),
            session: Some(AgentSessionRef {
                session_id: foreign_session.id,
                thread_id: Uuid::new_v4(),
            }),
            ..swage_workflow::fixtures::agent_call_request("hijack".into())
        },
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("call");
    let error = receive.await.expect("reply").expect_err("refused");
    assert!(
        error.to_string().contains("was not created by this run"),
        "unexpected error: {error}"
    );
    // The refusal settles durably, so replay repeats it instead of
    // re-attempting the hijack.
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0].status, "failed");
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_continuation_cannot_change_its_task_definition() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let (fixture_run_id, fixture_entry_id) = journalled_agent_call(&storage, topic.id).await;
    let error = run_ephemeral_agent_call(
        &state,
        fixture_run_id,
        topic.id,
        &[],
        &[],
        fixture_entry_id,
        AgentCallRequest {
            task: Some("review".into()),
            session: Some(AgentSessionRef {
                session_id: Uuid::new_v4(),
                thread_id: Uuid::new_v4(),
            }),
            ..swage_workflow::fixtures::agent_call_request("continue".into())
        },
        None,
        CancellationToken::new(),
    )
    .await
    .expect_err("continued calls must not silently ignore a task selector");

    assert!(
        error
            .to_string()
            .contains("cannot be selected on a continued session")
    );
}

async fn run_declared_fallback(state: &AppState, topic_id: Uuid, model: &str) -> Uuid {
    let source = format!(
        r#"return await agent("answer", {{ agent: "gateway", model: {model:?}, fallbackModel: "fallback" }});"#
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source,
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(state, started.id).await;
    started.id
}

/// A call that declares the least effort it accepts is refused, before any
/// worker exists and with the refusal journalled, where the model would serve
/// it below that — a clamp, or no effort set — and served where it would not.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_below_its_effort_floor_is_refused_and_journalled() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let mut config = fallback_test_config();
    config
        .models
        .entries
        .get_mut("pinned")
        .expect("pinned model")
        .capabilities
        .effort = Some(swage_core::EffortCapability::Levels {
        levels: vec![
            swage_core::Effort::Low,
            swage_core::Effort::Medium,
            swage_core::Effort::High,
        ],
        can_disable: false,
    });
    // A model whose only control is a switch reasons at its own depth when
    // switched on, which serves no named level.
    let switched = &mut config
        .models
        .entries
        .get_mut("fallback")
        .expect("fallback model")
        .capabilities;
    switched.effort = Some(swage_core::EffortCapability::Switch);
    switched.effort_parameters = Some(swage_config::EffortParameters {
        level: None,
        switch: Some(swage_protocol::client::settings::RequestParameter {
            key: "enable_thinking".into(),
            placement: swage_protocol::client::settings::ParameterPlacement::ChatTemplateKwargs,
        }),
        off_level: None,
    });
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(
            vec![
                scripted_text_output("switched"),
                scripted_text_output("served"),
            ]
            .into(),
        ),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        const refusals = [];
        for (const options of [
            { model: "pinned", effort: "max", minEffort: "xhigh" },
            { model: "pinned", minEffort: "low" },
            { model: "fallback", effort: "high", minEffort: "low" },
        ]) {
            try {
                await agent("answer", { agent: "gateway", ...options });
            } catch (error) {
                refusals.push(`${error.name}: ${error.message}`);
            }
        }
        // Nothing is below `off`, so that floor admits a switch.
        const switched = await agent("answer", {
            agent: "gateway", model: "fallback", effort: "high", minEffort: "off",
        });
        const answer = await agent("answer", {
            agent: "gateway", model: "pinned", effort: "high", minEffort: "medium",
        });
        return { refusals, switched, answer };
    "#;
    let api = WorkflowTestApi::start(state.clone()).await;
    let started = api
        .start_inline(
            topic.id,
            StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: Some(WorkflowBudget {
                    max_agent_calls: Some(2),
                    ..Default::default()
                }),
            },
        )
        .await;
    wait_for_terminal(&state, started.id).await;
    let detail = api.detail(started.id).await;
    let calls = detail
        .journal
        .iter()
        .filter(|entry| entry.kind == WorkflowJournalEntryKind::AgentCall)
        .collect::<Vec<_>>();
    let account = detail.run.terminal_account.expect("terminal detail");
    let worker_details = calls
        .iter()
        .map(|call| call.agent_call.is_some())
        .collect::<Vec<_>>();
    assert_eq!(
        (
            detail.run.final_output,
            worker_details,
            account.workers.done.len(),
            account.workers.failed.len()
        ),
        (
            Some(serde_json::json!({
                "refusals": [
                    "EffortFloorError: the call accepts no effort below xhigh (minEffort), but model 'pinned' would serve max as high",
                    "EffortFloorError: the call accepts no effort below low (minEffort), but no effort is set for the call and model 'pinned' has no default effort",
                    "EffortFloorError: the call accepts no effort below low (minEffort), but model 'fallback' takes no effort level: high switches its reasoning on at its own depth",
                ],
                "switched": "switched",
                "answer": "served",
            })),
            vec![false, false, false, true, true],
            2,
            0
        ),
        "effort refusals must leave the call allowance for the workers that actually run"
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        2,
        "a refused call must make no provider request"
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let refused = journal
        .iter()
        .filter(|entry| entry.kind == "agent_call")
        .filter_map(|entry| entry.error_message.as_deref())
        .filter(|error| error.contains("EffortFloorError"))
        .count();
    assert_eq!(refused, 3, "each refusal is journalled with its call");
    assert_eq!(
        storage
            .list_sessions_by_agent_id("gateway")
            .await
            .expect("worker sessions")
            .len(),
        2,
        "a refused call must leave no worker behind"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn successful_agent_calls_journal_the_effective_catalogue_model() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        scripted_text_output("pinned answer"),
        scripted_text_output("default answer"),
        scripted_text_output("task answer"),
    ])
    .await;
    let mut config = fallback_test_config();
    config.models.default = "default".into();
    config.models.entries.insert(
        "default".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "scripted".into(),
            model_id: "default-wire".into(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "task-overlay".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "scripted".into(),
            model_id: "task-overlay-wire".into(),
            ..Default::default()
        },
    );
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(config),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "task-overlay".into(),
            instructions: "Use the task's model.".into(),
            model_id: Some("task-overlay".into()),
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store task overlay");

    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const pinned = await agent("pinned", { agent: "gateway", model: "pinned" });
                const defaultModel = await agent("default", { agent: "gateway" });
                const task = await agent("task", { agent: "gateway", task: "task-overlay" });
                return { pinned, defaultModel, task };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let calls = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal")
        .into_iter()
        .filter(|entry| entry.kind == "agent_call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls
            .iter()
            .map(|entry| {
                entry
                    .result
                    .as_ref()
                    .and_then(|result| result["served_model"].as_str())
            })
            .collect::<Vec<_>>(),
        vec![Some("pinned"), Some("default"), Some("task-overlay")],
        "each successful primary call must name the catalogue entry that actually served it"
    );
    assert_eq!(
        provider
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.model.as_deref())
            .collect::<Vec<_>>(),
        vec![
            Some("pinned-wire"),
            Some("default-wire"),
            Some("task-overlay-wire")
        ],
        "each call must complete on its primary model without a fallback"
    );
    for (call, expected_source) in
        calls
            .iter()
            .zip(["request", "configured_default", "configured_default"])
    {
        let turn_id =
            serde_json::from_value(call.result.as_ref().unwrap()["turn_id"].clone()).unwrap();
        let snapshot: Value =
            serde_json::from_str(&storage.get_snapshot(turn_id).await.unwrap().unwrap()).unwrap();
        assert_eq!(
            snapshot["provider_visible"]["effective_model"]["source"],
            expected_source
        );
    }
}

/// A settled call keeps the family of the model that answered it, read from
/// that turn's own record, and its run's detail shows it. A model whose name
/// says no family records none.
#[tokio::test(flavor = "multi_thread")]
async fn a_settled_call_records_the_family_of_the_model_that_answered() {
    let (state, storage, _provider, topic_id) = fallback_test_state(vec![
        scripted_text_output("first answer"),
        scripted_text_output("second answer"),
        scripted_text_output("third answer"),
    ])
    .await;
    let mut config = fallback_test_config();
    for (key, model_id) in [("opus", "claude-test"), ("sol", "gpt-test")] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "scripted".into(),
                model_id: model_id.into(),
                ..Default::default()
            },
        );
    }
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(config),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );

    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                await agent("first", { agent: "gateway", model: "opus" });
                await agent("second", { agent: "gateway", model: "sol" });
                await agent("third", { agent: "gateway", model: "pinned" });
                return null;
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let served = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal")
        .into_iter()
        .filter(|entry| entry.kind == "agent_call")
        .map(|entry| {
            let result = entry.result.expect("a settled call has a result");
            (
                result["served_model"].as_str().map(str::to_owned),
                result["served_family"].as_str().map(str::to_owned),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        served,
        vec![
            (Some("opus".to_owned()), Some("claude".to_owned())),
            (Some("sol".to_owned()), Some("gpt".to_owned())),
            (Some("pinned".to_owned()), None),
        ],
        "each call must record the family of the model that answered it"
    );
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("workflow detail");
    assert_eq!(
        detail
            .journal
            .iter()
            .filter_map(|entry| entry.agent_call.as_ref())
            .map(|call| call.served_family.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("claude"), Some("gpt"), None],
        "the run's detail must show the family that answered each call"
    );
}

/// A script learns who answered the calls it named as a role's work from the
/// turns that ran. Two roles answered by models of two families are found to
/// differ, and a role that names no model is reported with the model that
/// answered it, whose family here is not known.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_reads_who_answered_its_roles_from_the_turns_that_ran() {
    let (state, storage, _provider, topic_id) = fallback_test_state(vec![
        scripted_text_output("first answer"),
        scripted_text_output("second answer"),
        scripted_text_output("third answer"),
    ])
    .await;
    let mut config = fallback_test_config();
    for (key, model_id) in [("opus", "claude-test"), ("sol", "gpt-test")] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "scripted".into(),
                model_id: model_id.into(),
                ..Default::default()
            },
        );
    }
    state.replace_runtime(
        crate::test_support::with_mock_provider_entries(config),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );

    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                export const meta = {
                    modelRoles: {
                        "first": {"defaultModel": "opus"},
                        "second": {"defaultModel": "sol"},
                        "own": {}
                    }
                };
                const envelope = await agent("first", {
                    agent: "gateway", role: "first", identity: true, label: "first",
                });
                await agent("second", { agent: "gateway", role: "second" });
                await agent("third", { agent: "gateway", role: "own" });
                return {
                    started_with: workerModel("own"),
                    answered: envelope.answeredBy,
                    first: roleWork("first"),
                    second: roleWork("second"),
                    own: roleWork("own"),
                    differ: familiesDiffer("first", "second"),
                    own_differs: familiesDiffer("first", "own"),
                };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(serde_json::json!({
            "started_with": null,
            "answered": {"model": "opus", "family": "claude"},
            "first": {
                "calls": 1, "answered": 1, "models": ["opus"], "families": ["claude"],
                "model": "opus", "family": "claude",
            },
            "second": {
                "calls": 1, "answered": 1, "models": ["sol"], "families": ["gpt"],
                "model": "sol", "family": "gpt",
            },
            "own": {
                "calls": 1, "answered": 1, "models": ["pinned"], "families": [],
                "model": "pinned", "family": null,
            },
            "differ": true,
            "own_differs": false,
        }))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_model_retries_only_before_output_and_records_the_served_model() {
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output("fallback answer")]).await;
    let run_id = run_declared_fallback(&state, topic_id, "missing").await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.state, "completed",
        "an absent pinned model must use its declared fallback"
    );
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("agent call");
    assert_eq!(
        call.result
            .as_ref()
            .and_then(|result| result["served_model"].as_str()),
        Some("fallback")
    );
    assert_eq!(
        call.result
            .as_ref()
            .and_then(|result| result["provider_route"].as_str()),
        Some("fallback-route"),
        "the journal must retain the provider route that actually served"
    );
    let Json(detail) = get_run(State(state.clone()), Path(run_id))
        .await
        .expect("workflow detail");
    assert_eq!(
        detail
            .journal
            .iter()
            .find(|entry| entry.agent_call.is_some())
            .and_then(|entry| entry.agent_call.as_ref())
            .and_then(|call| call.served_model.as_deref()),
        Some("fallback"),
        "the workflow projection must expose the model that served"
    );
    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(
            requests.len(),
            1,
            "the unknown model must fail before a provider request"
        );
        assert_eq!(requests[0].model.as_deref(), Some("fallback-wire"));
        assert_eq!(
            requests[0]
                .messages
                .iter()
                .filter(|message| { crate::test_support::said(message) == "answer" })
                .count(),
            1,
            "an unknown primary must pass the original prompt to its fallback exactly once"
        );
    }

    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        vec![swage_core::StreamChunk::Error {
            message: "pinned refused".into(),
        }],
        scripted_text_output("fallback answer"),
    ])
    .await;
    let run_id = run_declared_fallback(&state, topic_id, "pinned").await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.state, "completed",
        "a pre-output provider failure must use the fallback"
    );
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("agent call");
    assert_eq!(
        call.result
            .as_ref()
            .and_then(|result| result["served_model"].as_str()),
        Some("fallback")
    );
    // The second attempt names the fallback as its cause and the primary's
    // failure; nothing on the record reads as an interruption.
    let attempts: Vec<swage_protocol::client::workflow::WorkflowAgentCallResolution> =
        serde_json::from_value(call.dispatch_attempts.clone().expect("attempts"))
            .expect("attempt records");
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        attempts[0].cause,
        swage_protocol::client::workflow::WorkflowAttemptCause::First
    );
    assert!(
        matches!(
            &attempts[1].cause,
            swage_protocol::client::workflow::WorkflowAttemptCause::ProviderFallback { primary_failure }
                if primary_failure.contains("pinned refused")
        ),
        "{:?}",
        attempts[1].cause
    );
    assert!(run.interruptions.is_empty());
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(run.terminal_account.clone().expect("terminal account"))
            .expect("account");
    assert!(account.workers.done[0].redispatch_causes.is_empty());
    // The rounds of the fallback's turn number as the record numbers the
    // attempts — the second — even when the primary's attempt never
    // resolved a turn.
    let Json(detail) = get_run(State(state.clone()), Path(run_id))
        .await
        .expect("workflow detail");
    let rounds = detail
        .journal
        .iter()
        .find(|entry| entry.agent_call.is_some())
        .and_then(|entry| entry.agent_call.as_ref())
        .and_then(|call| call.provider_rounds.clone())
        .expect("rounds");
    assert_eq!(
        rounds.iter().map(|round| round.attempt).collect::<Vec<_>>(),
        vec![1, 2],
        "the primary's round is attempt 1, the fallback's attempt 2"
    );
    {
        let requests = provider.requests.lock().expect("requests");
        assert_eq!(
            requests
                .iter()
                .map(|request| request.model.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("pinned-wire"), Some("fallback-wire")]
        );
        assert_eq!(
            requests[1]
                .messages
                .iter()
                .filter(|message| { crate::test_support::said(message) == "answer" })
                .count(),
            1,
            "the fallback must reuse the primary prompt rather than append it again"
        );
    }

    let (state, storage, provider, topic_id) = fallback_test_state(vec![vec![
        swage_core::StreamChunk::Delta {
            content: "partial".into(),
        },
        swage_core::StreamChunk::Error {
            message: "failed after output".into(),
        },
    ]])
    .await;
    let run_id = run_declared_fallback(&state, topic_id, "pinned").await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.state, "failed",
        "a failure after output must preserve the worker failure"
    );
    assert!(
        run.error_message
            .as_deref()
            .unwrap()
            .contains("failed after output")
    );
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("agent call");
    assert!(
        call.error_message
            .as_deref()
            .unwrap()
            .contains("failed after output")
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "a partial response must not trigger fallback"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_reports_spend_from_both_attempts() {
    let (state, storage, _provider, topic_id) = fallback_test_state(vec![
        vec![
            swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(3, 0)),
            swage_core::StreamChunk::Error {
                message: "primary refused".into(),
            },
        ],
        scripted_text_output_with_usage("fallback answer", 2, 0),
    ])
    .await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "per_route": {
            "primary-route": {"max_total_tokens": 7},
            "fallback-route": {"max_total_tokens": 3}
        }
    }))
    .expect("route budget");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"return await agent("answer", { agent: "gateway", model: "pinned", fallbackModel: "fallback" });"#.into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .and_then(|entry| entry.result.as_ref())
        .expect("terminal budget result");
    assert_eq!(terminal["per_route"]["primary-route"]["spent"], 3);
    assert_eq!(terminal["per_route"]["fallback-route"]["spent"], 2);
    assert_eq!(
        terminal["per_route"]["fallback-route"]["usage_unavailable_calls"],
        0
    );
    assert_eq!(
        terminal["per_route"]["primary-route"]["usage_unavailable_calls"],
        0
    );
    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(
        detail
            .journal
            .iter()
            .find_map(|entry| entry.agent_call.as_ref())
            .unwrap()
            .usage,
        WorkflowCallUsage::RecordedSpend {
            tokens: 5,
            incomplete: false
        },
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_refuses_an_exhausted_provider_route_before_dispatch() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        vec![swage_core::StreamChunk::Error {
            message: "primary refused".into(),
        }],
        scripted_text_output("must not run"),
    ])
    .await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "per_route": {
            "primary-route": {"max_total_tokens": 7},
            "fallback-route": {"max_total_tokens": 0}
        }
    }))
    .expect("route budget");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try {
                    await agent("answer", {
                        agent: "gateway", model: "pinned", fallbackModel: "fallback"
                    });
                } catch (error) {
                    return error.name;
                }
            "#
            .into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.final_output,
        Some(Value::String("AgentCallError".into()))
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "the exhausted fallback route must refuse before its provider request"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_on_an_unconfigured_route_uses_the_fallback_ledger() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        vec![swage_core::StreamChunk::Error {
            message: "primary refused".into(),
        }],
        scripted_text_output("must not run"),
    ])
    .await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_total_tokens": 0,
        "per_route": {
            "primary-route": {"max_total_tokens": 7}
        }
    }))
    .expect("route budget");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try {
                    await agent("answer", {
                        agent: "gateway", model: "pinned", fallbackModel: "fallback"
                    });
                } catch (error) {
                    return error.name;
                }
            "#
            .into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.final_output,
        Some(Value::String("AgentCallError".into()))
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "the exhausted fallback ledger must refuse before the fallback provider request"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_does_not_retry_a_call_rejected_before_dispatch() {
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output("fallback answer")]).await;
    let source = r#"return await agent("answer", {
        agent: "gateway", model: "pinned", fallbackModel: "fallback",
        schema: {type: 17}
    });"#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "failed");
    assert!(
        run.error_message
            .as_deref()
            .is_some_and(|error| error.contains("agent schema is invalid")),
        "the rejection must name the defect it found: {:?}",
        run.error_message
    );
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        0,
        "a call that never dispatched must not issue a fallback provider request"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_does_not_retry_after_a_tool_only_turn_fails() {
    let (state, _, requests) = crate::test_support::make_state_with_capturing_tools(vec![
        vec![
            swage_core::StreamChunk::ToolUse {
                call_id: "echo-1".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "work"}),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![swage_core::StreamChunk::Error {
            message: "failed after tool".into(),
        }],
        scripted_text_output("must not be used"),
    ])
    .await;
    state.replace_runtime(
        fallback_test_config(),
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(crate::test_support::NamedTool::new(
            "echo",
        )) as Arc<dyn crate::tool::Tool>]),
    );
    let error = run_ephemeral_agent_call(
        &state,
        Uuid::new_v4(),
        state.topic_store.general_scope().await.expect("topic").id,
        &[],
        &[],
        Uuid::new_v4(),
        AgentCallRequest {
            agent: Some("gateway".into()),
            tools: Some(vec!["echo".into()]),
            model: Some("pinned".into()),
            fallback_model: Some("fallback".into()),
            ..swage_workflow::fixtures::agent_call_request("answer".into())
        },
        None,
        CancellationToken::new(),
    )
    .await
    .expect_err("the tool-only primary failure must not use the fallback");
    assert!(error.to_string().contains("AgentCallError"));
    assert_eq!(
        requests.lock().expect("requests").len(),
        2,
        "the failure after a tool dispatch must not start a fallback turn"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_fallback_retries_a_pre_output_failure_with_tools_configured() {
    let (state, storage, provider, topic_id) = fallback_test_state_with_tools(
        vec![
            vec![swage_core::StreamChunk::Error {
                message: "pinned refused".into(),
            }],
            scripted_text_output("fallback answer"),
        ],
        vec![Arc::new(crate::test_support::NamedTool::new("echo")) as Arc<dyn crate::tool::Tool>],
    )
    .await;
    let source = r#"return await agent("answer", {
        agent: "gateway", model: "pinned", fallbackModel: "fallback", tools: ["echo"]
    });"#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    assert_eq!(
        storage
            .get_workflow_run(started.id)
            .await
            .expect("run")
            .expect("present")
            .state,
        "completed"
    );
    assert_eq!(
        provider
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.model.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("pinned-wire"), Some("fallback-wire")],
        "configured tools do not count as a dispatched tool"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unbounded_workflow_allows_fallback_after_a_failed_dispatch() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        vec![swage_core::StreamChunk::Error {
            message: "first worker failed without usage".into(),
        }],
        vec![swage_core::StreamChunk::Error {
            message: "primary failed before output".into(),
        }],
        scripted_text_output("fallback answer"),
    ])
    .await;
    let source = r#"
        try {
            await agent("return a JSON object", {
                model: "pinned", schema: {type: "object"}, maxAttempts: 1
            });
        } catch (error) {
            if (error.name !== "AgentCallError") throw error;
        }
        const snapshot = await budgetSnapshot();
        const answer = await agent("answer", {model: "pinned", fallbackModel: "fallback"});
        return {snapshot, answer, afterFallback: await budgetSnapshot()};
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.expect("workflow output");
    assert_eq!(output["snapshot"]["usage_unavailable_calls"], 1);
    assert_eq!(output["answer"], "fallback answer");
    assert_eq!(output["afterFallback"]["usage_unavailable_calls"], 2);
    let requests = provider.requests.lock().expect("requests");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].model.as_deref(), Some("fallback-wire"));
}

#[tokio::test(flavor = "multi_thread")]
async fn capped_workflow_distinguishes_failed_setup_from_failed_provider_usage() {
    for failed_in_setup in [true, false] {
        let replies = if failed_in_setup {
            vec![scripted_text_output_with_usage("second worker", 3, 2)]
        } else {
            vec![vec![swage_core::StreamChunk::Error {
                message: "provider error without usage".into(),
            }]]
        };
        let (state, storage, provider, topic_id) = fallback_test_state(replies).await;
        if failed_in_setup {
            state.fail_next_dispatcher_builds(1);
        }
        let api = WorkflowTestApi::start(state.clone()).await;
        let started = api
            .start_inline(
                topic_id,
                StartInlineWorkflowRunRequest {
                    source: r#"
                    let first = null;
                    try { await agent("first worker", {model: "pinned"}); }
                    catch (error) { first = error.message; }
                    const snapshot = await budgetSnapshot();
                    let second = null;
                    try { second = await agent("second worker", {model: "pinned"}); }
                    catch (error) { second = error.message; }
                    return {first, snapshot, second};
                "#
                    .into(),
                    args: Value::Null,
                    budget: Some(WorkflowBudget {
                        max_total_tokens: Some(100),
                        ..Default::default()
                    }),
                },
            )
            .await;
        let run = wait_for_run_state(&storage, started.id, "completed").await;
        let output = run.final_output.unwrap();
        let snapshot = &output["snapshot"];
        assert_eq!(snapshot["spent"], 0);
        if failed_in_setup {
            assert!(
                output["first"]
                    .as_str()
                    .unwrap()
                    .contains("injected dispatcher build failure"),
                "{output}"
            );
            assert_eq!(snapshot["usage_unavailable_calls"], 0);
            assert_eq!(snapshot["remaining"], 100);
            assert_eq!(output["second"], "second worker");
        } else {
            assert!(
                output["first"]
                    .as_str()
                    .unwrap()
                    .contains("provider error without usage"),
                "{output}"
            );
            assert_eq!(snapshot["usage_unavailable_calls"], 1);
            assert_eq!(snapshot["remaining"], Value::Null);
            assert!(
                output["second"]
                    .as_str()
                    .unwrap()
                    .contains("BudgetUsageUnavailableError: token usage unavailable for 1 call(s)"),
                "{output}"
            );
        }
        let detail = api.detail(started.id).await;
        let first = detail
            .journal
            .iter()
            .find_map(|entry| entry.agent_call.as_ref())
            .unwrap();
        assert_eq!(first.dispatch.as_ref().unwrap().attempts.len(), 1);
        assert_eq!(
            first.provider_rounds.as_ref().unwrap().is_empty(),
            failed_in_setup
        );
        assert_eq!(provider.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn continuation_ignores_declared_fallback_and_keeps_its_creation_model() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        scripted_text_output("created by pinned"),
        vec![swage_core::StreamChunk::Error {
            message: "pinned refused continuation".into(),
        }],
        scripted_text_output("fallback must not run"),
    ])
    .await;
    let source = r#"
        const worker = agentStart("create", { agent: "gateway", model: "pinned" });
        await worker.result;
        return await agent("continue", {
            agent: "gateway", session: worker.session, fallbackModel: "fallback"
        });
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    assert_eq!(
        storage
            .get_workflow_run(started.id)
            .await
            .expect("run")
            .expect("present")
            .state,
        "failed"
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let session_id = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .and_then(|entry| entry.result.as_ref())
        .and_then(|result| result["session_id"].as_str())
        .and_then(|id| Uuid::parse_str(id).ok())
        .expect("worker session id");
    assert_eq!(
        storage
            .get_session(session_id)
            .await
            .expect("session")
            .expect("worker session")
            .selected_model_id
            .as_deref(),
        Some("pinned")
    );
    assert_eq!(
        provider
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.model.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("pinned-wire"), Some("pinned-wire")],
        "the continuation must not run its declared fallback"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_with_a_withdrawn_agent_model_uses_only_a_declared_fallback() {
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output("fallback answer")]).await;
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "reviewer".into(),
            topic_id: Some(topic_id),
            display_name: "Reviewer".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: Some("withdrawn".into()),
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();

    for source in [
        r#"return await agent("answer", {agent: "reviewer"});"#,
        r#"const worker = await session({agent: "reviewer"}); return await send(worker, "answer");"#,
    ] {
        let Json(started) = start_inline_run(
            State(state.clone()),
            Path(topic_id),
            Json(StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: None,
            }),
        )
        .await
        .unwrap();
        wait_for_terminal(&state, started.id).await;

        let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
        assert_eq!(run.state, "failed");
        assert!(
            run.error_message.as_deref().is_some_and(|message| {
                message.contains("'withdrawn'") && message.contains("no longer offered")
            }),
            "{:?}",
            run.error_message
        );
    }
    assert!(
        storage
            .list_sessions_by_agent_id("reviewer")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(provider.requests.lock().unwrap().is_empty());

    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source:
                r#"return await agent("answer", {agent: "reviewer", fallbackModel: "fallback"});"#
                    .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .unwrap();
    wait_for_terminal(&state, started.id).await;
    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model.as_deref(), Some("fallback-wire"));
}

#[test]
fn a_held_workers_model_key_cannot_become_an_alias() {
    let mut config = fallback_test_config();
    config.models.entries.remove("pinned");
    config.models.entries.get_mut("fallback").unwrap().aliases = vec!["pinned".into()];

    let error = super::resolve_call_model(&config, "pinned", true).unwrap_err();
    assert!(error.to_string().contains("'pinned'"));
    assert_eq!(
        super::resolve_call_model(&config, "pinned", false).unwrap(),
        "fallback"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_worker_persists_liveness_after_live_overlay_is_evicted() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(ScriptedRecordingProvider {
            outputs: std::sync::Mutex::new(std::collections::VecDeque::from([vec![
                swage_core::StreamChunk::Error {
                    message: "provider failed".into(),
                },
            ]])),
            requests: std::sync::Mutex::new(vec![]),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return await agent('failing worker', { maxAttempts: 1 });".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start failing run");
    wait_for_terminal(&state, started.id).await;

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("failed journal");
    let failed = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("failed agent call");
    assert_eq!(failed.status, "failed");
    let stored_liveness = stored_worker_liveness(&storage, failed.id)
        .await
        .expect("failed call stores dispatch liveness");
    assert_eq!(
        stored_liveness.first_evidence_at, None,
        "a provider failure before output has no evidence stamp"
    );
    assert!(
        !state
            .active_workflow_workers
            .lock()
            .expect("workflow worker liveness")
            .contains_key(&failed.id),
        "failed call evicts its live overlay"
    );
    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("failed run detail");
    let detail_liveness = detail
        .journal
        .iter()
        .find(|entry| entry.id == failed.id)
        .and_then(|entry| entry.agent_call.as_ref())
        .and_then(|call| call.liveness.as_ref())
        .expect("failed run detail projects durable dispatch liveness");
    assert_eq!(detail_liveness.first_evidence_at, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_view_opened_on_a_worker_is_given_the_turn_so_far() {
    let (state, storage, _, topic_id) = fallback_test_state_with_tools(
        vec![],
        vec![Arc::new(NamedTool::new("echo")) as Arc<dyn crate::tool::Tool>],
    )
    .await;
    *state.runtime_provider.write().unwrap() = crate::test_support::half_written_turn("echo");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"return await agent("sort the entries", { tools: ["echo"] });"#.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start a run");
    let session_id = crate::test_support::observe_until(async || {
        storage
            .list_recent_sessions(swage_storage::SessionListing::default())
            .await
            .unwrap()
            .into_iter()
            .map(|activity| activity.session)
            .find(|session| {
                matches!(session.origin, swage_storage::SessionOrigin::WorkflowWorker { run_id } if run_id == started.id)
            })
            .map(|session| session.id)
    })
    .await
    .expect("the run opens a worker");

    crate::test_support::open_half_written_turn(&state, session_id).await;
    cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .unwrap();
    wait_for_run_state(&storage, started.id, "cancelled").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_start_is_worker_evidence_before_any_text() {
    let (state, storage, _, topic_id) = fallback_test_state_with_tools(
        vec![
            vec![
                swage_core::StreamChunk::ToolUse {
                    call_id: "echo-1".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text": "work"}),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![swage_core::StreamChunk::Error {
                message: "failed before text".into(),
            }],
        ],
        vec![Arc::new(crate::test_support::NamedTool::new("echo")) as Arc<dyn crate::tool::Tool>],
    )
    .await;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source:
                r#"return await agent("tool-only worker", { tools: ["echo"], maxAttempts: 1 });"#
                    .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start tool-only run");
    wait_for_terminal(&state, started.id).await;

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("tool-only journal");
    let failed = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("tool-only agent call");
    assert_eq!(failed.status, "failed");
    assert!(
        stored_worker_liveness(&storage, failed.id)
            .await
            .is_some_and(|stamp| stamp.first_evidence_at.is_some()),
        "ToolStart stamps evidence before any text is emitted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_worker_persists_liveness_after_live_overlay_is_evicted() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let pending = Arc::new(Notify::new());
        let root = tempfile::tempdir().expect("isolated workflow root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(PendingWithoutEvidenceProvider {
                pending: Arc::clone(&pending),
            }),
            workflow_test_config(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let api = WorkflowTestApi::start(state.clone()).await;
        let started = api
            .start_inline(
                topic.id,
                StartInlineWorkflowRunRequest {
                    source: "return await agent('cancelled worker');".into(),
                    args: Value::Null,
                    budget: None,
                },
            )
            .await;
        pending.notified().await;
        api.cancel(started.id).await;
        wait_for_run_state(&storage, started.id, "cancelled").await;

        let journal = storage
            .list_workflow_journal(started.id)
            .await
            .expect("cancelled journal");
        let cancelled = journal
            .iter()
            .find(|entry| entry.kind == "agent_call")
            .expect("cancelled agent call");
        assert_eq!(cancelled.status, "failed");
        let stored_liveness = stored_worker_liveness(&storage, cancelled.id)
            .await
            .expect("cancelled call stores dispatch liveness");
        assert_eq!(
            stored_liveness.first_evidence_at, None,
            "a worker cancelled before output has no evidence stamp"
        );
        assert!(
            !state
                .active_workflow_workers
                .lock()
                .expect("workflow worker liveness")
                .contains_key(&cancelled.id),
            "cancelled call evicts its live overlay"
        );
        let detail = api.detail(started.id).await;
        let detail_liveness = detail
            .journal
            .iter()
            .find(|entry| entry.id == cancelled.id)
            .and_then(|entry| entry.agent_call.as_ref())
            .and_then(|call| call.liveness.as_ref())
            .expect("cancelled run detail projects durable dispatch liveness");
        assert_eq!(detail_liveness.first_evidence_at, None);
    })
    .await;
}

/// A placement the topic actually authorises: the directory is attached
/// as a trusted workspace, so the worker's turn re-authorises it rather
/// than failing closed on a path nothing grants.
async fn granted_worker_placement(
    storage: &SqliteStorage,
    topic_id: Uuid,
    directory: &std::path::Path,
) -> ResolvedWorkerPlacement {
    let attachment_id = grant_workspace(storage, topic_id, directory).await;
    let path = directory
        .canonicalize()
        .expect("canonical placement path")
        .to_string_lossy()
        .into_owned();
    ResolvedWorkerPlacement {
        path: path.clone(),
        can_write: true,
        authority_path: path,
        authority_context_id: attachment_id,
        worktree_seq: None,
        worktree_base_commit: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dispatch_record_failure_prevents_the_provider_call() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "must not run",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (storage, state, run) = worker_call_record_fixture(Arc::clone(&provider)).await;
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_worker_dispatch_record
                 BEFORE UPDATE OF dispatch_json ON workflow_journal
                 BEGIN SELECT RAISE(FAIL, 'injected dispatch record failure'); END;",
            )
        })
        .await
        .expect("install dispatch-record failure trigger");
    let (_, entry_id) = journalled_agent_call(&storage, run.topic_id).await;

    let error = run_ephemeral_agent_call(
        &state,
        run.id,
        run.topic_id,
        &[],
        &[],
        entry_id,
        worker_call_request("must be recorded before execution"),
        None,
        CancellationToken::new(),
    )
    .await
    .expect_err("a worker without a dispatch record must not run");

    assert!(
        error
            .to_string()
            .contains("injected dispatch record failure"),
        "the constitutive write failure is returned: {error}"
    );
    assert!(
        provider.requests.lock().expect("requests").is_empty(),
        "no paid provider work begins before its dispatch account exists"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_call_records_what_it_was_dispatched_with_and_what_it_resolved() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output_with_usage("worker output", 11, 7),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (storage, state, run) = worker_call_record_fixture(provider).await;
    // The worker is placed where a real dispatch places one, so the
    // record is read back against a placement that was actually
    // resolved rather than against the absence of one.
    let placement_directory = tempfile::tempdir().expect("placement directory");
    let placement =
        granted_worker_placement(&storage, run.topic_id, placement_directory.path()).await;
    let (tx, task) = spawn_worker_call_host(state.clone(), &run);
    send_worker_call(
        &tx,
        worker_call_request("read the briefing"),
        Some(placement.clone()),
    )
    .await
    .expect("agent call");
    drop(tx);
    task.await.expect("host loop");

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    let call = only_agent_call(&detail);
    let dispatch = call.dispatch.as_ref().expect("dispatch record");
    assert_eq!(dispatch.prompt, "read the briefing");
    assert_eq!(dispatch.agent_definition_id.as_deref(), Some("gateway"));
    assert_eq!(
        dispatch.requested_effort,
        Some(swage_protocol::client::settings::Effort::Low)
    );
    assert_eq!(
        dispatch.grants.as_deref(),
        Some(["file_read".to_string()].as_slice())
    );
    assert_eq!(
        dispatch.placement,
        Some(WorkflowWorkerPlacementRecord {
            path: placement.path.clone(),
            can_write: true,
        }),
        "the record carries where the worker was actually placed"
    );
    assert_eq!(
        dispatch.attempts.len(),
        1,
        "one attempt ran, so one is recorded"
    );
    let resolved = dispatch.attempts.last().expect("attempt record");
    assert!(resolved.model.is_some(), "the resolved model is recorded");
    assert_eq!(resolved.effort, None, "the model takes no effort control");
    assert_eq!(resolved.turn_id, call.turn_id);
    assert_eq!(
        call.usage,
        WorkflowCallUsage::Known {
            input_tokens: 11,
            output_tokens: 7,
        }
    );
    assert_eq!(call.termination, WorkflowWorkerTermination::Settled);

    let rounds = call.provider_rounds.as_ref().expect("provider rounds");
    assert_eq!(rounds.len(), 1, "one provider request went out");
    assert!(
        rounds[0].completed_at.is_some(),
        "the round that came back is settled, not left outstanding"
    );
    assert_eq!(
        rounds[0].outcome,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Responded { tool_calls: 0 }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_provider_failure_records_a_settled_failed_round() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([vec![
            swage_core::StreamChunk::Error {
                message: "scripted provider failure".into(),
            },
        ]])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (_storage, state, run) = worker_call_record_fixture(provider).await;
    let (tx, task) = spawn_worker_call_host(state.clone(), &run);
    let error = send_worker_call(&tx, worker_call_request("exercise provider failure"), None)
        .await
        .expect_err("the provider failure must fail the worker call");
    assert!(error.to_string().contains("scripted provider failure"));
    drop(tx);
    task.await.expect("host loop");

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    let call = only_agent_call(&detail);
    assert_eq!(
        call.termination,
        WorkflowWorkerTermination::Failed {
            message: error.to_string(),
        }
    );
    let rounds = call.provider_rounds.as_ref().expect("provider rounds");
    assert_eq!(rounds.len(), 1, "one failed provider request was made");
    assert!(
        rounds[0].completed_at.is_some(),
        "the failed provider request must be settled"
    );
    assert_eq!(
        rounds[0].outcome,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Failed {
            message: "scripted provider failure".into(),
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_agent_names_cover_platform_and_topic_definitions() {
    let storage = SqliteStorage::in_memory().expect("storage");
    let first = TopicStore::create(
        &storage,
        swage_storage::NewTopic {
            name: "First".into(),
            slug: "first".into(),
        },
    )
    .await
    .expect("first topic");
    let second = TopicStore::create(
        &storage,
        swage_storage::NewTopic {
            name: "Second".into(),
            slug: "second".into(),
        },
    )
    .await
    .expect("second topic");
    for (topic_id, name) in [(first.id, "First reader"), (second.id, "Second reader")] {
        storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: "shared-reader".into(),
                topic_id: Some(topic_id),
                display_name: name.into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: None,
                skills: Vec::new(),
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .expect("definition");
        assert_eq!(
            session_agent_display_name(&storage, "shared-reader", topic_id)
                .await
                .expect("name"),
            name
        );
    }
    assert_eq!(
        session_agent_display_name(&storage, swage_config::RESERVED_WORKFLOW_AGENT_ID, first.id)
            .await
            .expect("worker name"),
        "Workflow worker"
    );
    assert_eq!(
        session_agent_display_name(&storage, "gateway", first.id)
            .await
            .expect("default name"),
        "Assistant"
    );
    assert_eq!(
        session_agent_display_name(&storage, crate::memory::MEMORY_CURATOR_AGENT_ID, first.id)
            .await
            .expect("curator name"),
        "Memory curator"
    );
    assert_eq!(
        session_agent_display_name(&storage, "removed", first.id)
            .await
            .expect("fallback"),
        "Unavailable agent"
    );
    let storage = Arc::new(storage);
    let conversations = crate::service::ConversationService::new(storage.clone(), storage.clone());
    for (agent_id, expected) in [
        (swage_config::RESERVED_WORKFLOW_AGENT_ID, "Workflow worker"),
        ("shared-reader", "Second reader"),
    ] {
        let created = conversations
            .create_session_in_topic_for_agent(
                second.id,
                agent_id,
                swage_storage::SessionOrigin::WorkflowWorker {
                    run_id: Uuid::new_v4(),
                },
                None,
            )
            .await
            .expect("session");
        assert_eq!(created.agent_display_name, expected);
        let loaded = conversations
            .get_conversation(created.id)
            .await
            .expect("reload");
        assert_eq!(loaded.agent_display_name, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_named_agent_call_admits_only_a_visible_selectable_agent() {
    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const refusals = [];
                for (const agentId of ["memory-curator", "../outside", "unregistered"]) {
                    try { await agent("must not run", { agent: agentId }); refusals.push(null); }
                    catch (error) { refusals.push(error.message); }
                }
                return refusals;
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    crate::workflow::test_support::wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    let refusals = run.final_output.expect("refusals");
    for (index, expected) in [
        "platform's own agent",
        "is not an agent id",
        "no agent definition named 'unregistered'",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            refusals[index]
                .as_str()
                .is_some_and(|message| message.contains(expected)),
            "call {index} is refused with {expected:?}: {refusals}"
        );
    }
    assert!(
        storage
            .list_sessions_by_agent_id("memory-curator")
            .await
            .expect("sessions")
            .is_empty(),
        "no worker session runs as the curator"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_named_agent_refusal_preserves_journal_replay() {
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output("recorded work")]).await;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try {
                    await agent("must not run", { agent: "memory-curator" });
                } catch (error) {
                    if (!error.message.includes("platform's own agent")) throw error;
                    return await agent("continue after the refusal", { model: "pinned" });
                }
                throw new Error("the named agent was admitted");
            "#
            .into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                per_route: [(
                    "primary-route".into(),
                    WorkflowRouteBudget {
                        max_total_tokens: Some(100),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(Value::String("recorded work".into()))
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart after the valid call was recorded");
    resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume workflow");
    wait_for_terminal(&state, started.id).await;

    let resumed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        resumed.state,
        "completed",
        "resume failed: {:?}. Original journal positions: {:?}",
        resumed.error_message,
        journal
            .iter()
            .map(|entry| (&entry.kind, entry.seq))
            .collect::<Vec<_>>()
    );
    assert_eq!(resumed.final_output, run.final_output);
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);

    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call" && entry.status == "completed")
        .expect("recorded valid call");
    assert_eq!(call.seq, 1);
    assert_eq!(call.status, "completed");
    assert_eq!(call.request["provider_route"], "primary-route");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_named_agent_refusal_replays_after_definition_creation() {
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        scripted_text_output("recorded fallback"),
        scripted_text_output("duplicate fallback"),
    ])
    .await;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try {
                    return await agent("primary", { agent: "created-later", model: "pinned" });
                } catch (error) {
                    return {
                        caught: error.name,
                        fallback: await agent("fallback", { model: "pinned" }),
                    };
                }
            "#
            .into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(2),
                ..Default::default()
            }),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let expected = serde_json::json!({
        "caught": "AgentCallError", "fallback": "recorded fallback"
    });
    let original = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let original_call_ids = original
        .iter()
        .filter(|entry| entry.kind == "agent_call")
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    for install_definition in [false, true] {
        if install_definition {
            storage
                .upsert_agent_definition(swage_storage::NewAgentDefinition {
                    light_work: false,
                    id: "created-later".into(),
                    topic_id: Some(topic_id),
                    display_name: "Created later".into(),
                    description: String::new(),
                    instructions: String::new(),
                    model_id: None,
                    tool_permissions: None,
                    skills: Vec::new(),
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .expect("create the previously missing agent definition");
        }
        storage
            .update_workflow_run_state(started.id, "interrupted", None, None, None)
            .await
            .expect("simulate interruption after the fallback completed");
        resume_run(State(state.clone()), Path(started.id))
            .await
            .expect("resume workflow");
        wait_for_terminal(&state, started.id).await;

        let run = storage
            .get_workflow_run(started.id)
            .await
            .expect("read workflow")
            .expect("workflow exists");
        assert_eq!(run.state, "completed", "{:?}", run.error_message);
        assert_eq!(run.final_output, Some(expected.clone()));
        assert_eq!(provider.requests.lock().expect("requests").len(), 1);

        let Json(detail) = get_run(State(state.clone()), Path(started.id))
            .await
            .expect("read workflow detail");
        let calls = detail
            .journal
            .iter()
            .filter(|entry| entry.kind == WorkflowJournalEntryKind::AgentCall)
            .collect::<Vec<_>>();
        assert_eq!(
            calls.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            original_call_ids
        );
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].seq, 0);
        assert!(
            calls[0]
                .error_message
                .as_deref()
                .is_some_and(|error| error.contains("no agent definition named 'created-later'"))
        );
        assert_eq!(calls[1].seq, 1);
        let workers = detail
            .run
            .terminal_account
            .expect("terminal account")
            .workers;
        assert!(
            workers.failed.is_empty(),
            "the refusal dispatched no worker"
        );
        assert_eq!(workers.done.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_named_agent_call_replays_after_definition_deletion() {
    Box::pin(assert_named_call_replays_after_definition_deletion(
        r#"return await agent("do the work", {agent: "replay-worker", model: "pinned"});"#,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_named_held_worker_call_replays_after_definition_deletion() {
    Box::pin(assert_named_call_replays_after_definition_deletion(
        r#"
            const worker = await session({agent: "replay-worker", model: "pinned"});
            const answer = await send(worker, "do the work");
            await close(worker);
            return answer;
        "#,
    ))
    .await;
}

async fn assert_named_call_replays_after_definition_deletion(source: &str) {
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output("recorded work")]).await;
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "replay-worker".into(),
            topic_id: Some(topic_id),
            display_name: "Replay worker".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: Vec::new(),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("create named agent");

    let start = || {
        start_inline_run(
            State(state.clone()),
            Path(topic_id),
            Json(StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: None,
            }),
        )
    };
    let Json(started) = start().await.expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let original = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(original.state, "completed", "{:?}", original.error_message);
    assert_eq!(
        original.final_output,
        Some(Value::String("recorded work".into()))
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("recorded call");
    assert_eq!(call.status, "completed");
    assert!(call.request.get("provider_route").is_none());
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate interruption after the call was recorded");
    crate::service::delete_agent_definition(
        &state,
        "replay-worker",
        Some(topic_id),
        "operator_http",
        None,
    )
    .await
    .expect("delete the named agent");

    resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume workflow");
    wait_for_terminal(&state, started.id).await;
    let resumed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        resumed.state, "completed",
        "resume failed: {:?}",
        resumed.error_message
    );
    assert_eq!(resumed.final_output, original.final_output);

    let Json(fresh) = start().await.expect("start a fresh workflow");
    wait_for_terminal(&state, fresh.id).await;
    let fresh = storage
        .get_workflow_run(fresh.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(fresh.state, "failed");
    assert!(
        fresh
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("no agent definition named 'replay-worker'")),
        "{:?}",
        fresh.error_message
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

mod refusals;

/// A workflow call in a scope that switches off every model it had is
/// refused, not sent to the installation's provider in their place.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_in_a_scope_with_every_model_switched_off_reaches_no_provider() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let mut config = fallback_test_config();
    for (key, model) in std::mem::take(&mut config.models.entries) {
        config.models.withheld.insert(
            key,
            swage_config::ModelEndpointConfig {
                offered: false,
                ..model
            },
        );
    }
    config.models.default = String::new();
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(vec![scripted_text_output("answer")].into()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    for source in [
        r#"return await agent("answer");"#,
        r#"const worker = await session({}); return await send(worker, "answer");"#,
    ] {
        let Json(started) = start_inline_run(
            State(state.clone()),
            Path(topic.id),
            Json(StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: None,
            }),
        )
        .await
        .unwrap();
        wait_for_terminal(&state, started.id).await;

        let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
        assert_eq!(run.state, "failed", "{source}");
        assert!(
            run.error_message
                .as_deref()
                .is_some_and(|message| message.contains("No model is offered")),
            "{source}: {:?}",
            run.error_message
        );
    }
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(
        storage
            .list_sessions_by_agent_id(BARE_WORKFLOW_AGENT_ID)
            .await
            .unwrap()
            .is_empty(),
        "no worker is opened for a call that cannot run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_uses_its_own_closing_allowance_and_preserves_a_refused_calls_failure() {
    let failed = |tokens, message: &str| {
        vec![
            swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(tokens, 0)),
            swage_core::StreamChunk::Error {
                message: message.into(),
            },
        ]
    };
    let (state, storage, provider, topic_id) = fallback_test_state(vec![
        scripted_text_output_with_usage("prime fallback route", 7, 0),
        failed(3, "first primary failure"),
        scripted_text_output_with_usage("closing answer", 3, 0),
        failed(1, "second primary failure"),
    ])
    .await;
    let budget = serde_json::from_value(serde_json::json!({
        "per_route": {
            "primary-route": {"max_total_tokens": 10},
            "fallback-route": {"max_total_tokens": 10, "reserved_closing_tokens": 3}
        }
    }))
    .unwrap();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const fallback = {agent: "gateway", model: "fallback", maxAttempts: 1};
                const primary = {...fallback, model: "pinned", fallbackModel: "fallback"};
                await agent("prime fallback route", fallback);
                try { await agent("wind down fallback route", fallback); }
                catch (error) { if (error.name !== "BudgetWindDownError") throw error; }
                const answer = await agent("use the closing reserve", primary);
                let refusal;
                try { await agent("reserve now exhausted", primary); }
                catch (error) { refusal = {name: error.name, message: error.message}; }
                return {answer, refusal, budget: await budgetSnapshot()};
            "#
            .into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;
    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    let output = run.final_output.unwrap();
    assert_eq!(output["answer"], "closing answer");
    assert_eq!(output["refusal"]["name"], "AgentCallError");
    let refusal = output["refusal"]["message"].as_str().unwrap();
    assert!(
        refusal.find("second primary failure").unwrap()
            < refusal.find("BudgetExceededError").unwrap()
    );
    let routes = &output["budget"]["per_route"];
    assert_eq!(routes["primary-route"]["spent"], 4);
    assert_eq!(routes["primary-route"]["usage_unavailable_calls"], 0);
    assert_eq!(routes["fallback-route"]["spent"], 10);
    assert_eq!(routes["fallback-route"]["closing_remaining"], 0);
    let journal = storage.list_workflow_journal(started.id).await.unwrap();
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .unwrap();
    assert_eq!(terminal.result.as_ref().unwrap()["per_route"], *routes);
    assert_eq!(provider.requests.lock().unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_completion_write_keeps_the_charge_in_live_and_replayed_budgets() {
    let (state, storage, provider, topic_id) =
        fallback_test_state(vec![scripted_text_output_with_usage("answer", 4, 0)]).await;
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_agent_completion
             BEFORE UPDATE OF status ON workflow_journal
             WHEN OLD.kind = 'agent_call' AND NEW.status = 'completed'
             BEGIN SELECT RAISE(FAIL, 'injected completion failure'); END;",
            )
        })
        .await
        .unwrap();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const route = {agent: "gateway", model: "pinned"};
                try { await agent("write fails", route); }
                catch (error) { if (!error.message.includes("injected completion failure")) throw error; }
                let refusal;
                try { await agent("no allowance left", route); }
                catch (error) { refusal = error.name; }
                return {refusal, budget: await budgetSnapshot()};
            "#.into(),
            args: Value::Null,
            budget: Some(serde_json::from_value(serde_json::json!({
                "per_route": {"primary-route": {"max_total_tokens": 4}}
            })).unwrap()),
        }),
    ).await.expect("start workflow");
    wait_for_terminal(&state, started.id).await;
    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    let output = run.final_output.unwrap();
    assert_eq!(output["refusal"], "BudgetExceededError");
    let routes = &output["budget"]["per_route"];
    assert_eq!(routes["primary-route"]["spent"], 4);
    assert_eq!(routes["primary-route"]["usage_unavailable_calls"], 0);
    let journal = storage.list_workflow_journal(started.id).await.unwrap();
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .unwrap();
    assert_eq!(terminal.result.as_ref().unwrap()["per_route"], *routes);
    let budget = serde_json::from_value(run.budget).unwrap();
    let recovered =
        super::super::budget::terminal_budget_accounting_from_journal(&journal, &budget);
    assert_eq!(recovered.ledgers["primary-route"].spent, 4);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

/// Reads the calling worker's recorded model when the worker calls it.
struct RecordedModelProbe {
    storage: Arc<SqliteStorage>,
    seen: Arc<std::sync::Mutex<Vec<Option<String>>>>,
}

#[async_trait::async_trait]
impl crate::tool::Tool for RecordedModelProbe {
    fn name(&self) -> &str {
        "probe"
    }

    fn description(&self) -> &str {
        "Test tool"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _arguments: Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        use swage_storage::SessionStore;
        let id: Uuid = ctx.session_id().parse().expect("session id");
        let session = self
            .storage
            .get_session(id)
            .await
            .expect("session")
            .expect("present");
        self.seen
            .lock()
            .expect("seen")
            .push(session.selected_model_id);
        Ok(serde_json::json!({ "ok": true }))
    }
}

/// While a worker runs on its fallback model, its session records that
/// model, so work its turn sets going (a delegation, a workflow) runs on it
/// rather than on the primary that failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_on_its_fallback_model_records_that_model_during_its_turn() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic_id = storage.general_scope().await.expect("topic").id;
    let probe = Arc::new(RecordedModelProbe {
        storage: Arc::clone(&storage),
        seen: Arc::clone(&seen),
    }) as Arc<dyn crate::tool::Tool>;
    let mut config = crate::workflow::test_support::fallback_test_config();
    config.runtime.tools.permissions.allow = vec!["probe".into()];
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(
            vec![
                vec![swage_core::StreamChunk::Error {
                    message: "pinned refused".into(),
                }],
                vec![
                    swage_core::StreamChunk::ToolUse {
                        call_id: "probe-call".into(),
                        name: "probe".into(),
                        arguments: serde_json::json!({}),
                    },
                    swage_core::StreamChunk::Done {
                        finish_reason: None,
                    },
                ],
                scripted_text_output("fallback answer"),
            ]
            .into(),
        ),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![probe]),
        None,
    );
    let source = r#"return await agent("answer", {
        agent: "gateway", model: "pinned", fallbackModel: "fallback", tools: ["probe"]
    });"#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    assert_eq!(
        *seen.lock().expect("seen"),
        vec![Some("fallback".to_owned())]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_waiting_for_a_place_never_dispatches() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let (state, provider) = scripted_state(&storage, vec![]);
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let host = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_concurrent_agent_calls: Some(1),
            ..Default::default()
        },
        vec![],
        Arc::default(),
        Arc::default(),
        Arc::default(),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let first = CancellationToken::new();
    let queued = CancellationToken::new();
    let dispatch = |prompt, cancellation| {
        let (reply, receiver) = oneshot::channel();
        tx.send(HostCommand::Agent {
            request: worker_call_request(prompt),
            resolved_working_directory: None,
            cancellation,
            reply,
        })
        .unwrap();
        receiver
    };
    let busy = dispatch("busy", first.clone());
    wait_for_provider_requests(&provider, 1).await;
    let waiting = dispatch("queued", queued.clone());
    queued.cancel();
    let result = tokio::time::timeout(crate::test_support::HANG_BOUND, waiting).await;
    first.cancel();
    drop(tx);
    host.await.unwrap();
    assert!(busy.await.unwrap().is_err());
    assert!(
        result
            .expect("Stop does not wait for a place")
            .unwrap()
            .is_err()
    );
    assert_eq!(
        storage.list_workflow_journal(run.id).await.unwrap().len(),
        1
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn board_delivery_uses_the_serving_models_tools_and_counts_its_request_once() {
    use crate::tool::workflows::{CONTROL, INSPECT};
    use swage_protocol::client::workflow::board::BoardDeliveryState;
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let mut config = fallback_test_config();
    config.runtime.tools.permissions.allow =
        vec!["workflow_board_read".into(), "workflow_board_post".into()];
    config
        .models
        .entries
        .get_mut("fallback")
        .unwrap()
        .capabilities
        .supports_tools = Some(false);
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(
            [
                vec![swage_core::StreamChunk::Error {
                    message: "primary refused".into(),
                }],
                scripted_text_output("acknowledged"),
                scripted_text_output("finished"),
            ]
            .into(),
        ),
        requests: Default::default(),
    });
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(INSPECT) as Arc<dyn crate::tool::Tool>,
            Arc::new(CONTROL),
        ]),
        None,
    );
    let source = r#"
        const writer = await session({model:"pinned", fallbackModel:"fallback", tools:["workflow_board_read", "workflow_board_post"]});
        await openBoard({workers:[{worker_id:writer.workerId, address:"writer", responsibility:"Copy"}]});
        await openDiscussion({title:"Cover", body:args.copy, followers:["writer"]});
        await send(writer, "Draft the cover");
        await send(writer, "Check the trim");
        await close(writer);
    "#;
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: serde_json::json!({"copy":format!("Print on linen. {}Fold twice.", "more ".repeat(4000))}),
            budget: None,
        }),
    )
    .await
    .unwrap();
    wait_for_terminal(&state, run.id).await;
    let board = storage.board_snapshot(run.id).await.unwrap();
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let input = |i: usize| {
        requests[i]
            .messages
            .iter()
            .rev()
            .find(|m| m.is_from_person())
            .unwrap()
            .text_content()
    };
    assert!(input(0).contains("Print on linen."));
    assert!(
        requests[0]
            .tool_definitions
            .iter()
            .any(|t| t["name"] == "workflow_inspect")
    );
    assert!(input(0).contains("workflow_inspect"));
    assert!(requests[1].tool_definitions.is_empty());
    assert!(input(1).contains("Print on linen."));
    assert!(input(1).contains("Draft the cover"));
    assert!(!input(1).contains("workflow_inspect") && !input(1).contains("workflow_control"));
    assert!(!input(2).contains("Print on linen."));
    assert!(input(2).contains("Check the trim"));
    let replay = requests[2]
        .messages
        .iter()
        .filter(|m| m.is_from_person())
        .map(|m| m.text_content())
        .find(|text| text.contains("Draft the cover"))
        .expect("the earlier task");
    assert_eq!(replay.matches("Print on linen.").count(), 1);
    assert_eq!(
        replay.matches("more ").count(),
        input(1).matches("more ").count()
    );
    assert!(!replay.contains("Fold twice."));
    assert!(!replay.contains("workflow_inspect") && !replay.contains("workflow_control"));
    assert!(board.ended);
    assert!(
        matches!(
            board.deliveries[0].delivery,
            BoardDeliveryState::Sent {
                notice_only: true,
                ..
            }
        ),
        "{:?}",
        board.deliveries
    );
}

/// A worker gives its caller one answer, so the call waits for a helper the
/// worker left at work and its answer has what the helper found.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_answers_with_what_its_helper_found() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    crate::test_support::register_test_agent(storage.as_ref(), "agent-b").await;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let model = SendsAHelper::default();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(model.clone()),
        workflow_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );
    let (commands, _host) = spawn_worker_call_host(state, &run);
    let request = AgentCallRequest {
        tools: Some(vec!["delegate".into()]),
        ..worker_call_request("Does the sample fit?")
    };
    let mut call = std::pin::pin!(send_worker_call(&commands, request, None));
    tokio::select! {
        early = &mut call => panic!("the worker answered without its helper: {early:?}"),
        () = async {
            model.replied.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        } => {}
    }
    model.helper_may_finish.notify_one();
    let answer = tokio::time::timeout(crate::test_support::HANG_BOUND, call)
        .await
        .expect("the worker answers")
        .expect("the call succeeds");
    let answer = answer.output.as_str().expect("a reply in words");
    assert!(answer.ends_with(SendsAHelper::ANSWER), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reasoning_only_primary_failure_leaves_board_post_for_fallback() {
    use crate::tool::workflows::{CONTROL, INSPECT};
    use swage_protocol::client::workflow::board::BoardDeliveryState;
    use swage_provider::retry::{RetryConfig, RetryProvider};

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let mut config = fallback_test_config();
    config.runtime.tools.permissions.allow =
        vec!["workflow_board_read".into(), "workflow_board_post".into()];
    let inner = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(
            [
                vec![
                    swage_core::StreamChunk::Reasoning {
                        content: "Considering the cover margins...".into(),
                        details: None,
                    },
                    swage_core::StreamChunk::Error {
                        message: "primary dropped after reasoning".into(),
                    },
                ],
                scripted_text_output("acknowledged by fallback"),
                scripted_text_output("finished"),
            ]
            .into(),
        ),
        requests: Default::default(),
    });
    struct ArcProvider(Arc<ScriptedRecordingProvider>);
    #[async_trait::async_trait]
    impl swage_provider::LlmProvider for ArcProvider {
        fn model_id(&self) -> &str {
            self.0.model_id()
        }
        async fn complete(
            &self,
            request: swage_core::CompletionRequest,
        ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
            self.0.complete(request).await
        }
        async fn complete_with_tools(
            &self,
            request: swage_core::ToolCompletionRequest,
        ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
            self.0.complete_with_tools(request).await
        }
        fn stream(
            &self,
            request: swage_core::CompletionRequest,
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>>
        {
            self.0.stream(request)
        }
    }
    let provider = Arc::new(RetryProvider::new(
        ArcProvider(inner.clone()),
        RetryConfig {
            max_retries: 0,
            ..RetryConfig::default()
        },
    ));
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(INSPECT) as Arc<dyn crate::tool::Tool>,
            Arc::new(CONTROL),
        ]),
        None,
    );
    let source = r#"
        const writer = await session({model:"pinned", fallbackModel:"fallback", tools:["workflow_board_read", "workflow_board_post"]});
        await openBoard({workers:[{worker_id:writer.workerId, address:"writer", responsibility:"Copy"}]});
        await openDiscussion({title:"Cover", body:"Print on cotton rag.", followers:["writer"]});
        await send(writer, "Draft the cover");
        await send(writer, "Check the trim");
        await close(writer);
    "#;
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: serde_json::json!({}),
            budget: None,
        }),
    )
    .await
    .unwrap();
    wait_for_terminal(&state, run.id).await;
    let board = storage.board_snapshot(run.id).await.unwrap();
    {
        let requests = inner.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let latest_input = |i: usize| {
            requests[i]
                .messages
                .iter()
                .rev()
                .find(|m| m.is_from_person())
                .unwrap()
                .text_content()
        };
        assert!(latest_input(0).contains("Print on cotton rag."));
        assert!(
            latest_input(1).contains("Print on cotton rag.")
                && latest_input(1).contains("workflow_inspect"),
            "fallback must receive the board post as waiting with its own board tool offers: {}",
            latest_input(1)
        );
        assert!(!latest_input(2).contains("Print on cotton rag."));
    }
    let BoardDeliveryState::Sent {
        turn_id,
        notice_only: false,
        ..
    } = board.deliveries[0].delivery
    else {
        panic!("expected full delivery, got {:?}", board.deliveries[0]);
    };
    let delivered_turn = storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(
        delivered_turn.state,
        swage_storage::TurnState::Completed,
        "delivery must point to the completed fallback turn, not the failed primary turn"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn secret_registered_later_does_not_shift_replayed_board_excerpt() {
    use crate::tool::workflows::{CONTROL, INSPECT};

    let _env = crate::secret::tests::with_secret_env().await;
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let mut config = fallback_test_config();
    config.runtime.tools.permissions.allow =
        vec!["workflow_board_read".into(), "workflow_board_post".into()];
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(
            [
                scripted_text_output("first reply"),
                scripted_text_output("second reply"),
            ]
            .into(),
        ),
        requests: Default::default(),
    });
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(INSPECT) as Arc<dyn crate::tool::Tool>,
            Arc::new(CONTROL),
        ]),
        None,
    );
    let secret = "SECRET_VALUE_THAT_IS_FORTY_CHARS_LONG_01";
    let before_marker = "END_OF_SHOWN_EXCERPT";
    let after_marker = "WITHHELD_AFTER_CUT";
    let pad_len = 16_384 - secret.len() - before_marker.len() - 2;
    let body = format!(
        "{secret} {} {before_marker}{after_marker}",
        "x".repeat(pad_len)
    );
    assert_eq!(body.find(after_marker), Some(16_384));

    let source = r#"
        const writer = await session({model:"pinned", tools:["workflow_board_read", "workflow_board_post"]});
        await openBoard({workers:[{worker_id:writer.workerId, address:"writer", responsibility:"Copy"}]});
        await openDiscussion({title:"Cover", body:args.copy, followers:["writer"]});
        await send(writer, "First task");
        await awaitEvent({kinds:["test.continue"]});
        await send(writer, "Second task");
        await close(writer);
    "#;
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: serde_json::json!({"copy": body}),
            budget: None,
        }),
    )
    .await
    .unwrap();
    wait_for_run_state(&storage, run.id, "parked").await;
    {
        let requests = provider.requests.lock().unwrap();
        let first_input = requests[0]
            .messages
            .iter()
            .rev()
            .find(|m| m.is_from_person())
            .unwrap()
            .text_content();
        assert!(first_input.contains(before_marker));
        assert!(!first_input.contains(after_marker));
    }
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "board_test_secret".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(secret.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    crate::workflow::post_external_run_event(
        &state,
        run.id,
        swage_protocol::client::workflow::PostWorkflowRunEventRequest {
            kind: "test.continue".into(),
            payload: serde_json::json!({}),
        },
        crate::workflow::RunEventSource {
            surface: "operator",
            agent_id: None,
            session_id: None,
            turn_id: None,
        },
        None,
        None,
    )
    .await
    .unwrap();
    wait_for_terminal(&state, run.id).await;
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let replayed = requests[1]
        .messages
        .iter()
        .filter(|m| m.is_from_person())
        .map(|m| m.text_content())
        .find(|text| text.contains("First task"))
        .expect("replayed first task");
    assert!(!replayed.contains(secret));
    assert!(replayed.contains(swage_core::secret_masking::REDACTED_SECRET));
    assert!(replayed.contains(before_marker));
    assert!(
        !replayed.contains(after_marker),
        "registering a secret must not shift the saved excerpt into withheld text"
    );
}
