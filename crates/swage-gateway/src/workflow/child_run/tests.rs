use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::StartWorkflowRunRequest;
use swage_storage::{NewWorkflowScript, SqliteStorage, Storage, TopicStore, WorkflowStore};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::resumption::resume_run;
use crate::workflow::start::{source_hash, start_saved_run};
use crate::workflow::test_support::{
    research_sweep_id, research_sweep_source, wait_for_terminal, workflow_test_state,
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
async fn composed_shipped_workflow_retains_embedded_source_and_skill_attribution() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: "return await workflow('teardown-audit', {});".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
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
    let child = storage
        .list_workflow_runs(topic.id)
        .await
        .expect("runs")
        .into_iter()
        .find(|run| run.parent_run_id == Some(started.id))
        .expect("shipped child run");
    let embedded = crate::shipped_skills::workflow_files("maestro")
        .find(|file| file.path.ends_with("/teardown-audit.js"))
        .expect("embedded teardown audit")
        .contents;
    assert_eq!(child.carrying_skill.as_deref(), Some("maestro"));
    assert_eq!(child.source.as_deref(), Some(embedded));
    assert_eq!(child.source_hash, source_hash(embedded));
}

#[tokio::test(flavor = "multi_thread")]
async fn composed_run_executes_the_child_and_journals_its_output() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::turn::tests::MockProvider::new(vec![])),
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
        Arc::new(crate::turn::tests::MockProvider::new(vec![])),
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
    assert!(
        storage
            .list_workflow_journal(started.id)
            .await
            .expect("journal")
            .iter()
            .all(|entry| entry.kind != "workflow_call"),
        "a refused call journals no row"
    );
}
