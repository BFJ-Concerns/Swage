use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    CreateWorkflowScriptRequest, StartInlineWorkflowRunRequest, StartWorkflowRunRequest,
    UpdateWorkflowScriptRequest, WorkflowJournalEntryKind, WorkflowJournalEntryStatus,
    WorkflowRunState,
};
use swage_storage::{NewWorkflowScript, SqliteStorage, Storage, TopicStore, WorkflowStore};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::resumption::{resume_owed_workflow_runs, resume_run};
use crate::workflow::start::{source_hash, start_saved_run};
use crate::workflow::test_support::{
    GatedRoundProvider, WorkflowTestApi, research_sweep_id, research_sweep_source, scripted_state,
    scripted_text_output, wait_for_active_workflow_run_release, wait_for_terminal,
    workflow_test_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn workflow_composition_resolves_a_shipped_carried_child() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "return await workflow('research-sweep', {});".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent");

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start parent");
    wait_for_terminal(&state, started.id).await;
    let parent_run = storage
        .get_workflow_run(started.id)
        .await
        .expect("parent query")
        .expect("parent run");
    assert_eq!(parent_run.state, "failed");
    assert!(
        !parent_run
            .error_message
            .as_deref()
            .unwrap_or_default()
            .contains("was not found")
    );
    let child = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("runs")
        .into_iter()
        .find(|run| run.parent_run_id == Some(started.id))
        .expect("shipped child run");
    assert_eq!(child.engine_version, swage_workflow::engine_version());
    assert_eq!(child.script_id, Some(research_sweep_id(topic.id)));
    assert_eq!(child.script_name.as_deref(), Some("research-sweep"));
    assert_eq!(child.script_version, Some(1));
    assert_eq!(child.carrying_skill.as_deref(), Some("research"));
    assert_eq!(child.source.as_deref(), Some(research_sweep_source()));
    assert!(
        child
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("args.subject"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_composed_workflow_runs_its_roles_on_the_models_its_caller_names() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let mut config = swage_config::ResolvedConfig::default();
    config.models.entries.insert(
        "audit-worker".into(),
        swage_config::ModelEndpointConfig {
            provider_id: config.providers.default.clone(),
            model_id: "audit-worker".into(),
            aliases: vec!["audit-alias".into()],
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let save = async |name: &str, source: &str| {
        storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("saved workflow")
            .0
    };
    save(
        "audit",
        r#"export const meta = { modelRoles: {"sweep": {"overrideFrom": "/models/sweep"}} };
        return null;"#,
    )
    .await;
    let parent = save(
        "parent",
        r#"return await workflow('audit', {models: {sweep: "audit-alias"}});"#,
    )
    .await;

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start parent");
    wait_for_terminal(&state, started.id).await;
    let child = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("runs")
        .into_iter()
        .find(|run| run.parent_run_id == Some(started.id))
        .expect("child run");
    assert_eq!(child.models.roles["sweep"].as_deref(), Some("audit-worker"));
}

#[tokio::test(flavor = "multi_thread")]
async fn composed_run_executes_the_child_and_journals_its_output() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: "return { doubled: args.value * 2 };".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "const child = await workflow(\"child\", { value: 21 }); return child;".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed");
    assert_eq!(run.final_output, Some(serde_json::json!({"doubled": 42})));

    // The child is a real run carrying its parentage, and the parent's
    // journal holds a completed workflow_call entry with the child's
    // output — the provenance a resumed parent replays from.
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "workflow_call")
        .expect("workflow_call entry");
    assert_eq!(call.status, "completed");
    assert_eq!(call.result, Some(serde_json::json!({"doubled": 42})));
    let child = storage
        .find_child_workflow_run(started.id, call.seq)
        .await
        .expect("query")
        .expect("child run recorded");
    assert_eq!(child.state, "completed");
    assert_eq!(child.parent_run_id, Some(started.id));

    // A recorded call is replayed as recorded rather than revalidated as
    // a fresh call. This is the compatibility path for journals written
    // before pre-spawn validation existed.
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage
        .list_workflow_journal(started.id)
        .await
        .expect("replay journal");
    assert_eq!(
        replayed
            .iter()
            .filter(|entry| entry.kind == "workflow_call")
            .count(),
        1,
        "replay reuses the journalled child call instead of creating another"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_run_cannot_compose_further() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "grandchild".into(),
            description: String::new(),
            source: "return 1;".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("grandchild script");
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            // In a child run `workflow` must be absent entirely.
            source: "return typeof workflow;".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "return await workflow(\"child\");".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed");
    assert_eq!(run.final_output, Some(serde_json::json!("undefined")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_refuses_arguments_its_schema_rules_out_before_it_starts() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "needs-target".into(),
            description: String::new(),
            source: r#"export const meta = {"name": "needs-target", "argumentSchema": {"type": "object", "required": ["target"], "properties": {"target": {"type": "string"}}}};
return { got: args.target };"#
                .into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: r#"
                try {
                    await workflow("needs-target", {});
                    return "started";
                } catch (error) {
                    return { name: error.name, message: error.message };
                }
            "#
            .into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    let refusal = run.final_output.expect("the parent caught the refusal");
    assert_eq!(refusal["name"], "WorkflowArgumentsError", "{refusal}");
    assert!(
        refusal["message"]
            .as_str()
            .is_some_and(|message| message.contains("\"target\" is a required property")),
        "{refusal}"
    );
    assert!(
        storage
            .find_child_workflow_run(started.id, 0)
            .await
            .expect("query")
            .is_none(),
        "no child run is created for refused arguments"
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let call = journal
        .iter()
        .find(|entry| entry.kind == "workflow_call")
        .expect("the refusal occupies a journal position");
    assert_eq!((call.seq, call.status.as_str()), (0, "failed"));
    assert_eq!(
        call.error_message.as_deref(),
        Some(
            format!(
                "WorkflowArgumentsError: {}",
                refusal["message"].as_str().expect("message")
            )
            .as_str()
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caught_child_argument_refusal_replays_after_schema_change() {
    Box::pin(assert_child_refusal_replays_after_change(
        ChildRefusal::Arguments,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caught_missing_child_refusal_replays_after_installation() {
    Box::pin(assert_child_refusal_replays_after_change(
        ChildRefusal::Missing,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caught_child_role_refusal_replays_after_model_installation() {
    Box::pin(assert_child_refusal_replays_after_change(
        ChildRefusal::Model,
    ))
    .await;
}

enum ChildRefusal {
    Arguments,
    Missing,
    Model,
}

async fn assert_child_refusal_replays_after_change(refusal: ChildRefusal) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic").id;
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic);
    let strict_source = r#"export const meta = {"name": "primary", "argumentSchema": {"type": "object", "required": ["target"]}};
return "newly admitted";"#;
    let role_source = r#"export const meta = {modelRoles: {"reviewer": {"defaultModel": "review"}},
argumentSchema: {"type": "object"}};
return workerModel("reviewer");"#;
    let (primary_source, error_name, error_detail) = match refusal {
        ChildRefusal::Arguments => (
            Some(strict_source),
            "WorkflowArgumentsError",
            "\"target\" is a required property",
        ),
        ChildRefusal::Missing => (
            None,
            "WorkflowReferenceError",
            "workflow script \"primary\" was not found",
        ),
        ChildRefusal::Model => (
            Some(role_source),
            "WorkflowArgumentsError",
            "unknown model 'review'",
        ),
    };
    let primary_id = if let Some(source) = primary_source {
        let (primary, _) = storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic,
                name: "primary".into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("primary child");
        Some(primary.id)
    } else {
        None
    };
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic,
            name: "fallback".into(),
            description: String::new(),
            source: "return 'recorded fallback';".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("fallback child");

    let round_opened = Arc::new(tokio::sync::Notify::new());
    let stopping = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(GatedRoundProvider {
            round_opened: round_opened.clone(),
            release: Arc::new(tokio::sync::Notify::new()),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let api = WorkflowTestApi::start(stopping.clone()).await;
    let parent = StartInlineWorkflowRunRequest {
        source: r#"
            try {
                return await workflow("primary", args);
            } catch (error) {
                if (error.name !== "EXPECTED_ERROR") throw error;
                const fallback = await workflow("fallback");
                const answer = await agent("finish after the fallback");
                return { refusal: error.message, fallback, answer };
            }
        "#
        .replace("EXPECTED_ERROR", error_name),
        args: serde_json::json!({}),
        budget: None,
    };
    let started = api.start_inline(topic, parent.clone()).await;
    tokio::time::timeout(std::time::Duration::from_secs(15), round_opened.notified())
        .await
        .expect("parent reached the call after its fallback");
    let before = api.detail(started.id).await;

    drop(api);
    crate::shutdown::shutdown_active_turns(&stopping).await;
    wait_for_active_workflow_run_release(&stopping, started.id).await;
    storage
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .expect("record the gateway restart");
    let (restarted, provider) = scripted_state(&storage, vec![scripted_text_output("resumed")]);
    if matches!(refusal, ChildRefusal::Model) {
        let mut config = restarted.active_config();
        config.models.entries.insert(
            "review".into(),
            swage_config::ModelEndpointConfig {
                model_id: "review-wire".into(),
                ..Default::default()
            },
        );
        restarted.replace_runtime(
            config,
            restarted.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
    }
    let api = WorkflowTestApi::start(restarted.clone()).await;
    if !matches!(refusal, ChildRefusal::Model) {
        let client = reqwest::Client::new();
        let update = match primary_id {
            Some(id) => client
                .put(format!("http://{}/api/workflow-scripts/{id}", api.address))
                .json(&UpdateWorkflowScriptRequest {
                    source: Some(strict_source.replace(r#", "required": ["target"]"#, "")),
                    ..Default::default()
                }),
            None => client
                .post(format!(
                    "http://{}/api/topics/{topic}/workflow-scripts",
                    api.address
                ))
                .json(&CreateWorkflowScriptRequest {
                    name: "primary".into(),
                    description: String::new(),
                    source: "return 'newly admitted';".into(),
                    delivery_grant: None,
                    captured_sources_grant: None,
                }),
        };
        update
            .send()
            .await
            .expect("make the primary child available over HTTP")
            .error_for_status()
            .expect("the definition change succeeds");
    }

    assert_eq!(resume_owed_workflow_runs(&restarted).await, 1);
    wait_for_terminal(&restarted, started.id).await;
    let resumed = api.detail(started.id).await;
    let child_calls = |detail: &swage_protocol::client::workflow::WorkflowRunDetailResponse| {
        detail
            .journal
            .iter()
            .filter(|entry| entry.kind == WorkflowJournalEntryKind::WorkflowCall)
            .map(|entry| {
                (
                    entry.id,
                    entry.seq,
                    entry.status,
                    entry.error_message.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        resumed.run.state,
        WorkflowRunState::Completed,
        "recovery error: {:?}; original child call positions: {:?}",
        resumed.run.error_message,
        child_calls(&before)
    );
    let output = resumed.run.final_output.as_ref().expect("parent output");
    assert_eq!(output["fallback"], "recorded fallback");
    assert_eq!(output["answer"], "resumed");
    assert_eq!(resumed.run.args, started.args);
    assert_eq!(resumed.run.source_hash, started.source_hash);
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);

    let original = child_calls(&before);
    assert_eq!(child_calls(&resumed), original);
    let [
        (_, 0, WorkflowJournalEntryStatus::Failed, Some(error)),
        (_, 1, WorkflowJournalEntryStatus::Completed, None),
    ] = original.as_slice()
    else {
        panic!("expected the refusal and fallback at separate positions: {original:?}");
    };
    assert_eq!(
        error,
        &format!(
            "{error_name}: {}",
            output["refusal"].as_str().expect("refusal")
        )
    );
    assert!(error.contains(error_detail), "{error}");
    assert!(
        storage
            .find_child_workflow_run(started.id, 0)
            .await
            .expect("read refused position")
            .is_none(),
        "the refusal must not start a child during recovery"
    );
    let fresh = api.start_inline(topic, parent).await;
    wait_for_terminal(&restarted, fresh.id).await;
    assert_eq!(
        api.detail(fresh.id).await.run.final_output,
        Some(serde_json::json!(
            if matches!(refusal, ChildRefusal::Model) {
                "review"
            } else {
                "newly admitted"
            }
        )),
        "the available child accepts a fresh invocation with the same arguments"
    );
}

/// A child that parks is waited for, not reported to its parent as a
/// failure; and a parent's Stop ends the parked child in its record, so it
/// never wakes after its parent has stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_parked_child_is_waited_for_and_ends_with_its_stopped_parent() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: "return await wait({ timerMs: 120_000 });".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "return await workflow(\"child\", {});".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    let child = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let journal = storage.list_workflow_journal(started.id).await.unwrap();
            if let Some(call) = journal.iter().find(|entry| entry.kind == "workflow_call")
                && let Some(child) = storage
                    .find_child_workflow_run(started.id, call.seq)
                    .await
                    .unwrap()
                && child.state == "parked"
            {
                return child;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the child parks");
    // Long enough for the parent's wait to have seen the parked child.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let parent_run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(
        parent_run.state, "running",
        "the parent waits for its parked child: {:?}",
        parent_run.error_message
    );

    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("stop the parent");
    wait_for_terminal(&state, started.id).await;
    let child = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let child = storage.get_workflow_run(child.id).await.unwrap().unwrap();
            if child.state != "parked" {
                return child;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the child ends");
    assert_eq!(child.state, "cancelled");
    assert_eq!(child.wake_at, None);
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(child.terminal_account.expect("child account")).unwrap();
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some(crate::workflow::child_run::PARENT_CANCELLATION_SOURCE.into())
    );
}

/// A child the script started and did not wait for is finished before the
/// parent's ending is written: its result lands in the parent's journal
/// rather than arriving after the parent's ending and cutting across it.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_left_running_by_a_returned_parent_finishes_before_the_parent_ends() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: "await wait({ timerMs: 300 }); return 'child';".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "workflow(\"child\", {}); return 'parent';".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(run.final_output, Some(serde_json::json!("parent")));
    let journal = storage.list_workflow_journal(started.id).await.unwrap();
    let call = journal
        .iter()
        .find(|entry| entry.kind == "workflow_call")
        .expect("workflow_call entry");
    assert_eq!(call.status, "completed", "{:?}", call.error_message);
    assert_eq!(call.result, Some(serde_json::json!("child")));
}

/// A parent's Stop whose write to its parked child fails is tried again
/// until it is written: the parent's ending waits for it, and the child
/// ends in the parent's name without ever waking.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_whose_stop_fails_to_write_is_stopped_before_its_parent_ends() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: "await wait({ timerMs: 120_000 }); log('child woke'); return 'child woke';"
                .into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "return await workflow(\"child\", {});".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    let child = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let journal = storage.list_workflow_journal(started.id).await.unwrap();
            if let Some(call) = journal.iter().find(|entry| entry.kind == "workflow_call")
                && let Some(child) = storage
                    .find_child_workflow_run(started.id, call.seq)
                    .await
                    .unwrap()
                && child.state == "parked"
            {
                return child;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the child parks");
    // The child's engine has gone, so its Stop is written to its record.
    wait_for_active_workflow_run_release(&state, child.id).await;
    let child_id = child.id.to_string();
    storage
        .with_conn(move |connection| {
            connection.execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_child_ending
                 BEFORE UPDATE OF status ON workflow_journal
                 WHEN OLD.kind = 'terminal_budget' AND NEW.status = 'completed'
                     AND OLD.run_id = '{child_id}'
                 BEGIN SELECT RAISE(FAIL, 'injected child ending failure'); END;"
            ))
        })
        .await
        .expect("make the child's ending write fail");

    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("stop the parent");
    // Long enough for several of the child's failed endings.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let parent_run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(
        parent_run.state, "running",
        "the parent's ending waits for its child's"
    );
    let parked = storage.get_workflow_run(child.id).await.unwrap().unwrap();
    assert_eq!(
        parked.state, "parked",
        "the child's ending could not be written"
    );

    storage
        .with_conn(|connection| connection.execute_batch("DROP TRIGGER reject_child_ending"))
        .await
        .expect("restore durable writes");
    wait_for_terminal(&state, started.id).await;
    assert_eq!(
        storage
            .get_workflow_run(started.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "cancelled"
    );

    let ended = storage.get_workflow_run(child.id).await.unwrap().unwrap();
    assert_eq!(ended.state, "cancelled");
    assert_eq!(ended.final_output, None);
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(ended.terminal_account.expect("child account")).unwrap();
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some(crate::workflow::child_run::PARENT_CANCELLATION_SOURCE.into())
    );
    assert!(
        !storage
            .list_workflow_journal(child.id)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.kind == "log"),
        "the child never woke"
    );
}

async fn workflow_audit_kinds(storage: &SqliteStorage, run_id: uuid::Uuid) -> Vec<String> {
    use swage_storage::AuditStore;
    storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run_id.to_string()),
            limit: 100,
            ..Default::default()
        })
        .await
        .expect("audit events")
        .into_iter()
        .map(|event| event.event_kind)
        .collect()
}

/// A parent run and its child as the record holds them, for the wake pass.
async fn recorded_parent_and_child(
    storage: &SqliteStorage,
    parent_state: &str,
) -> (
    swage_storage::WorkflowRunRecord,
    swage_storage::WorkflowRunRecord,
) {
    let topic = storage.general_scope().await.expect("topic");
    let parent_source = "return await workflow('child', {});";
    let parent = storage
        .create_workflow_run(swage_storage::NewWorkflowRun {
            source: Some(parent_source.into()),
            source_hash: source_hash(parent_source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("parent");
    let child_source = "log('child ran'); return 'child';";
    let child = storage
        .create_workflow_run(swage_storage::NewWorkflowRun {
            source: Some(child_source.into()),
            source_hash: source_hash(child_source),
            parent_run_id: Some(parent.id),
            parent_seq: Some(0),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("child");
    storage
        .update_workflow_run_state(parent.id, parent_state, None, None, None)
        .await
        .unwrap();
    (parent, child)
}

fn assert_ended_for_its_parent(
    child: &swage_storage::WorkflowRunRecord,
    journal: &[swage_storage::WorkflowJournalRecord],
) {
    assert_eq!(child.state, "cancelled", "{:?}", child.error_message);
    assert_eq!(child.wake_at, None);
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(child.terminal_account.clone().expect("child account")).unwrap();
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some(crate::workflow::child_run::PARENT_CANCELLATION_SOURCE.into())
    );
    assert!(
        !journal.iter().any(|entry| entry.kind == "log"),
        "the child's script never ran"
    );
}

/// A parent stopped but not yet ended — its ending still being written —
/// owes its interrupted child a cancellation: the wake pass ends the child
/// rather than replaying it, and leaves the parent to its own ending. That
/// holds whichever record says the parent was done with its child: a Stop
/// before its script returned, a Stop while its work drained, or an ending
/// it reached and could not write.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_child_of_a_stopped_parent_still_ending_is_ended_not_resumed() {
    for parent_record in [
        "cancellation_requested",
        "drain_stop_requested",
        "ending_reached",
    ] {
        let (state, storage) = workflow_test_state();
        let (parent, child) = recorded_parent_and_child(&storage, "running").await;
        let stop = swage_protocol::client::workflow::WorkflowRunCancellation {
            source: "API request".into(),
            session_id: None,
            actor: None,
            requested_at: chrono::Utc::now(),
        };
        let request =
            crate::workflow::cancellation::cancellation_request_event(parent.id, None, &stop);
        let event = match parent_record {
            "cancellation_requested" => request,
            "drain_stop_requested" => swage_storage::NewAuditEvent {
                event_kind: "drain_stop_requested".into(),
                ..request
            },
            _ => crate::workflow::reached_ending::reached_ending_event(
                parent.id,
                &crate::workflow::ending::WorkflowRunOutcome {
                    expected_state: "running",
                    state: "completed",
                    output: Some(serde_json::json!("parent")),
                    handover: None,
                    error: None,
                    cancellation: None,
                    events: Vec::new(),
                },
            ),
        };
        {
            use swage_storage::AuditStore;
            storage
                .create_audit_event(event)
                .await
                .expect("the parent's record");
        }
        storage
            .update_workflow_run_state(child.id, "interrupted", None, None, None)
            .await
            .unwrap();

        assert_eq!(
            resume_owed_workflow_runs(&state).await,
            0,
            "{parent_record}"
        );

        let ended = storage.get_workflow_run(child.id).await.unwrap().unwrap();
        assert_ended_for_its_parent(
            &ended,
            &storage.list_workflow_journal(child.id).await.unwrap(),
        );
        assert!(
            workflow_audit_kinds(&storage, child.id)
                .await
                .contains(&"cancellation_requested".to_string())
        );
        assert_eq!(
            storage
                .get_workflow_run(parent.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            "running",
            "the parent's own ending is its own"
        );
    }
}

/// A child parked on a wait that is not due — an event wait, a long timer —
/// is ended by the wake pass once its parent has ended, rather than waiting
/// to wake into a run that no longer wants it.
#[tokio::test(flavor = "multi_thread")]
async fn a_parked_child_not_due_is_ended_once_its_parent_has_ended() {
    let (state, storage) = workflow_test_state();
    let (_parent, child) = recorded_parent_and_child(&storage, "cancelled").await;
    storage
        .set_workflow_run_parked(child.id, chrono::Utc::now() + chrono::Duration::days(30))
        .await
        .expect("park the child on a distant wake");

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);

    let ended = storage.get_workflow_run(child.id).await.unwrap().unwrap();
    assert_ended_for_its_parent(
        &ended,
        &storage.list_workflow_journal(child.id).await.unwrap(),
    );
}

/// A running child whose Stop cannot be recorded is still halted by its
/// stopped parent, and its ending carries the parent's Stop: the child's
/// account names the parent and its record of who stopped it is written
/// with that ending.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_child_whose_stop_cannot_be_recorded_ends_in_its_parent_s_name() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: "log('child started'); for (;;) await wait({ timerMs: 25 });".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "return await workflow(\"child\", {});".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    let child = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let journal = storage.list_workflow_journal(started.id).await.unwrap();
            if let Some(call) = journal.iter().find(|entry| entry.kind == "workflow_call")
                && let Some(child) = storage
                    .find_child_workflow_run(started.id, call.seq)
                    .await
                    .unwrap()
                && storage
                    .list_workflow_journal(child.id)
                    .await
                    .unwrap()
                    .iter()
                    .any(|entry| entry.kind == "log")
            {
                return child;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the child runs");
    let child_id = child.id.to_string();
    storage
        .with_conn(move |connection| {
            connection.execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_child_stop_record
                 BEFORE INSERT ON audit_events
                 WHEN NEW.event_kind = 'cancellation_requested'
                     AND NEW.entity_id = '{child_id}'
                 BEGIN SELECT RAISE(FAIL, 'injected Stop record failure'); END;"
            ))
        })
        .await
        .expect("make the child's Stop record fail");

    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("stop the parent");
    // Long enough for the child to halt and its ending to fail to write.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let settling = storage.get_workflow_run(child.id).await.unwrap().unwrap();
    assert_eq!(
        settling.state, "running",
        "the child's ending is not written without its record"
    );
    assert!(settling.terminal_account.is_none());

    storage
        .with_conn(|connection| connection.execute_batch("DROP TRIGGER reject_child_stop_record"))
        .await
        .expect("restore durable writes");
    wait_for_terminal(&state, started.id).await;
    wait_for_terminal(&state, child.id).await;

    let ended = storage.get_workflow_run(child.id).await.unwrap().unwrap();
    assert_eq!(ended.state, "cancelled", "{:?}", ended.error_message);
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(ended.terminal_account.expect("child account")).unwrap();
    assert_eq!(
        account.cancellation.map(|cancellation| cancellation.source),
        Some(crate::workflow::child_run::PARENT_CANCELLATION_SOURCE.into())
    );
    assert!(
        workflow_audit_kinds(&storage, child.id)
            .await
            .contains(&"cancellation_requested".to_string())
    );
}

/// A child launched as its parent's Stop is accepted never runs its script:
/// it ends in its parent's name.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_launched_after_its_parent_was_stopped_never_runs() {
    let (state, storage) = workflow_test_state();
    let (_parent, child) = recorded_parent_and_child(&storage, "cancelled").await;
    let source = child.source.clone().expect("source");
    crate::workflow::engine_supervision::launch_existing_run(
        state.clone(),
        child.clone(),
        source,
        None,
    )
    .await
    .expect("launch");
    wait_for_terminal(&state, child.id).await;

    let ended = storage.get_workflow_run(child.id).await.unwrap().unwrap();
    assert_ended_for_its_parent(
        &ended,
        &storage.list_workflow_journal(child.id).await.unwrap(),
    );
}

/// Stopping an interrupted parent stops the child the gateway took up again
/// before it.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_an_interrupted_parent_stops_its_child_already_running_again() {
    let (state, storage) = workflow_test_state();
    let (parent, child) = recorded_parent_and_child(&storage, "interrupted").await;
    let request = serde_json::json!({"name": "child", "args": {}});
    storage
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: parent.id,
            seq: 0,
            kind: "workflow_call".into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("the parent's call");
    crate::workflow::engine_supervision::launch_existing_run(
        state.clone(),
        child.clone(),
        "for (;;) await wait({ timerMs: 25 });".into(),
        None,
    )
    .await
    .expect("the child goes on first");

    crate::workflow::cancellation::cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(parent.id),
    )
    .await
    .expect("stop the parent");
    let ended = crate::workflow::test_support::wait_for_run_state_in(
        &storage,
        child.id,
        &["cancelled", "completed", "failed"],
    )
    .await;
    assert_eq!(ended.state, "cancelled", "{:?}", ended.error_message);
}

/// What a script heard of its child's failure is in its journal, so a script
/// that caught it and went on hears the same when it is taken up again.
#[tokio::test(flavor = "multi_thread")]
async fn a_caught_child_failure_is_journalled() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let script = async |name: &str, source: &str| {
        storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: name.into(),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("script")
            .0
    };
    script("child", "throw new Error('no luck');").await;
    let parent = script(
        "parent",
        "try { return await workflow('child', {}); } catch (error) { return error.message; }",
    )
    .await;
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let heard = storage
        .get_workflow_run(started.id)
        .await
        .unwrap()
        .unwrap()
        .final_output
        .expect("the parent caught the failure");
    let journal = storage.list_workflow_journal(started.id).await.unwrap();
    let call = journal
        .iter()
        .find(|entry| entry.kind == "workflow_call")
        .expect("workflow_call entry");
    assert!(
        call.termination.is_none(),
        "the call ended before the run did"
    );
    assert!(
        call.error_message
            .as_deref()
            .is_some_and(|error| error.ends_with(heard.as_str().expect("message"))),
        "{:?}",
        call.error_message
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_pass_finds_a_working_child_its_parent_never_rejoined() {
    let (state, storage) = workflow_test_state();
    let (parent, child) = recorded_parent_and_child(&storage, "interrupted").await;
    crate::workflow::engine_supervision::launch_existing_run(
        state.clone(),
        child.clone(),
        "for (;;) await wait({timerMs: 25});".into(),
        None,
    )
    .await
    .unwrap();
    // The parent ended while its child could not be found. Nothing
    // running the parent's script remains to report its Stop.
    storage
        .update_workflow_run_state(parent.id, "cancelled", None, None, None)
        .await
        .unwrap();
    resume_owed_workflow_runs(&state).await;
    let ended =
        crate::workflow::test_support::wait_for_run_state(&storage, child.id, "cancelled").await;
    assert_ended_for_its_parent(
        &ended,
        &storage.list_workflow_journal(child.id).await.unwrap(),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parent_stops_waiting_when_a_parked_child_cannot_resume() {
    let (state, storage) = workflow_test_state();
    let (parent, child) = recorded_parent_and_child(&storage, "running").await;
    storage
        .set_workflow_run_parked(child.id, chrono::Utc::now() + chrono::Duration::days(1))
        .await
        .unwrap();
    storage
        .set_workflow_run_terminal_account(
            child.id,
            serde_json::json!({
                "ending": {"ending":"interrupted_without_resume", "reason":"source is missing"}
            }),
        )
        .await
        .unwrap();
    let call = storage
        .create_workflow_journal_intent(swage_storage::NewWorkflowJournalIntent {
            run_id: parent.id,
            seq: 0,
            kind: "workflow_call".into(),
            args_hash: "child".into(),
            request: serde_json::json!({}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    tokio::time::timeout(
        crate::test_support::HANG_BOUND,
        Box::pin(super::complete_workflow_call_entry(
            &state,
            parent.id,
            parent.topic_id,
            call.id,
            0,
            swage_workflow::WorkflowCallRequest {
                name: "child".into(),
                args: serde_json::json!({}),
                specialist_request: None,
            },
            tokio_util::sync::CancellationToken::new(),
            None,
        )),
    )
    .await
    .expect("the call ends without waiting for the wake")
    .expect_err("the child cannot return a result");
    assert_eq!(
        storage.list_workflow_journal(parent.id).await.unwrap()[0].status,
        "failed"
    );
}
