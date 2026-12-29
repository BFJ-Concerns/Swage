use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::StartWorkflowRunRequest;
use swage_storage::{
    AgentDefinitionStore, AuditStore, NewSession, NewWorkflowScript, SessionStore, SqliteStorage,
    TopicStore, WorkflowStore,
};
use uuid::Uuid;

use super::list_effective_workflows;

use crate::config_change::RouteCaller;
use crate::error::{Json, Path};
use crate::workflow::launcher::{GatewayWorkflowLauncher, WorkflowLauncher};
use crate::workflow::run_projection::get_run;
use crate::workflow::scripts::{get_script, list_scripts};
use crate::workflow::start::{source_hash, start_saved_run};
use crate::workflow::test_support::{wait_for_terminal, workflow_test_state};

async fn store_test_agent(storage: &SqliteStorage, topic_id: Uuid, agent_id: &str) {
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: agent_id.into(),
            topic_id: Some(topic_id),
            display_name: "Workflow test agent".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store workflow test agent definition");
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_topic_lists_every_shipped_carried_workflow_and_nothing_else() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);

    // A skill switched off carries no workflow.
    let Json(fresh) = list_scripts(State(state.clone()), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");
    assert!(
        fresh
            .scripts
            .iter()
            .any(|script| script.name == "research-sweep")
    );
    assert!(
        fresh
            .scripts
            .iter()
            .all(|script| script.carrying_skill.as_deref() != Some("assembly")),
        "a fresh install leaves assembly off, and its workflows with it"
    );

    state
        .skill_switches
        .switch_on_unrecorded(&["assembly", "maestro"]);
    let Json(list) = list_scripts(State(state), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");

    // Nothing ships as a global built-in: every listed workflow on a
    // fresh topic names the shipped skill that carries it.
    let carried = list
        .scripts
        .iter()
        .map(|script| {
            (
                script.name.as_str(),
                script.carrying_skill.as_deref().expect("a carrying skill"),
            )
        })
        .collect::<Vec<_>>();
    assert!(carried.contains(&("research-sweep", "research")));
    assert!(carried.contains(&("build-verify", "assembly")));
    assert!(carried.contains(&("teardown-audit", "maestro")));
    assert!(
        list.scripts
            .iter()
            .all(|script| script.topic_id == topic.id)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn authored_workflow_shadows_the_same_named_shipped_workflow() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let router = crate::server::build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let address = listener.local_addr().expect("test gateway address");
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("serve test gateway");
    });
    let client = reqwest::Client::new();
    let base_url = format!("http://{address}");

    let initial_list = client
        .get(format!(
            "{base_url}/api/topics/{}/workflow-scripts",
            topic.id
        ))
        .send()
        .await
        .expect("list built-ins over HTTP")
        .error_for_status()
        .expect("built-in listing response")
        .json::<Value>()
        .await
        .expect("serialise built-in listing");
    let shipped = initial_list["scripts"]
        .as_array()
        .expect("script array")
        .iter()
        .find(|script| script["name"] == "research-sweep")
        .expect("shipped research-sweep");
    let shipped_id = shipped["id"].as_str().expect("shipped id").to_string();
    assert_eq!(shipped["carrying_skill"], "research");

    let authored = client
        .post(format!(
            "{base_url}/api/topics/{}/workflow-scripts",
            topic.id
        ))
        .json(&serde_json::json!({
            "name": "research-sweep",
            "description": "Operator variant",
            "source": "return 'operator';",
            "delivery_grant": null
        }))
        .send()
        .await
        .expect("create authored shadow over HTTP")
        .error_for_status()
        .expect("authored shadow response")
        .json::<Value>()
        .await
        .expect("serialise authored shadow");
    let authored_id = authored["id"].as_str().expect("authored id");
    assert_ne!(authored_id, shipped_id);
    assert!(authored["carrying_skill"].is_null());

    let hidden_read = client
        .get(format!("{base_url}/api/workflow-scripts/{shipped_id}"))
        .send()
        .await
        .expect("read hidden shipped workflow over HTTP");
    assert_eq!(hidden_read.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        hidden_read
            .json::<Value>()
            .await
            .expect("serialise hidden read rejection")["code"],
        "not_found"
    );

    let hidden_start = client
        .post(format!("{base_url}/api/workflow-scripts/{shipped_id}/runs"))
        .json(&serde_json::json!({ "args": null, "budget": null }))
        .send()
        .await
        .expect("start hidden shipped workflow over HTTP");
    assert_eq!(hidden_start.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        hidden_start
            .json::<Value>()
            .await
            .expect("serialise hidden start rejection")["code"],
        "not_found"
    );

    let read = client
        .get(format!("{base_url}/api/workflow-scripts/{authored_id}"))
        .send()
        .await
        .expect("read authored winner over HTTP")
        .error_for_status()
        .expect("authored winner response")
        .json::<Value>()
        .await
        .expect("serialise authored winner");
    assert_eq!(read["id"], authored_id);
    assert_eq!(read["name"], "research-sweep");
    assert!(read["carrying_skill"].is_null());

    let started = client
        .post(format!(
            "{base_url}/api/workflow-scripts/{authored_id}/runs"
        ))
        .json(&serde_json::json!({ "args": null, "budget": null }))
        .send()
        .await
        .expect("start authored winner over HTTP")
        .error_for_status()
        .expect("authored winner launch response")
        .json::<Value>()
        .await
        .expect("serialise authored winner launch");
    assert_eq!(started["script_id"], authored_id);
    assert_eq!(started["script_name"], "research-sweep");
    assert_eq!(started["script_version"], 1);
    let started_id = Uuid::parse_str(started["id"].as_str().expect("started run id"))
        .expect("valid started run id");
    wait_for_terminal(&state, started_id).await;
    let run = storage
        .get_workflow_run(started_id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(
        run.script_id.map(|id| id.to_string()).as_deref(),
        Some(authored_id)
    );
    assert_eq!(run.script_name.as_deref(), Some("research-sweep"));
    assert_eq!(run.script_version, Some(1));
    assert_eq!(run.source, None);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_carried_workflow_shadows_the_same_named_shipped_workflow_when_listed_and_started()
{
    let root = tempfile::tempdir().expect("skill root");
    let skill_dir = root.path().join("skills/research-shadow");
    std::fs::create_dir_all(skill_dir.join("workflows")).expect("workflow directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: Carried built-in shadow proof.\n---\n\nInstructions.\n",
    )
    .expect("skill definition");
    let carried_source = "return { source: 'carried-shadow' };\n";
    std::fs::write(
        skill_dir.join("workflows/research-sweep.js"),
        carried_source,
    )
    .expect("carried workflow");

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::at(topic.id, root.path());

    let Json(list) = list_scripts(State(state.clone()), RouteCaller::default(), Path(topic.id))
        .await
        .expect("workflow list");
    let listed = list
        .scripts
        .into_iter()
        .find(|script| script.name == "research-sweep")
        .expect("research sweep");
    assert_eq!(listed.carrying_skill.as_deref(), Some("research-shadow"));

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(listed.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start carried built-in shadow");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run query")
        .expect("run");
    assert_eq!(
        run.final_output,
        Some(serde_json::json!({"source": "carried-shadow"}))
    );
    assert_eq!(run.source.as_deref(), Some(carried_source));
    assert_eq!(run.carrying_skill.as_deref(), Some("research-shadow"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_carried_workflow_metadata_does_not_hide_valid_workflows() {
    let root = tempfile::tempdir().expect("skill root");
    let skill_dir = root.path().join("skills/invalid-meta");
    std::fs::create_dir_all(skill_dir.join("workflows")).expect("workflow directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: Invalid metadata proof.\n---\n\nInstructions.\n",
    )
    .expect("skill definition");
    std::fs::write(
        skill_dir.join("workflows/invalid.js"),
        r#"export const meta = { argumentSchema: { type: "object" } }; return {};"#,
    )
    .expect("carried workflow");
    std::fs::write(
        skill_dir.join("workflows/valid.js"),
        "return { valid: true };",
    )
    .expect("carried workflow");

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::at(topic.id, root.path());

    let Json(list) = list_scripts(State(state), RouteCaller::default(), Path(topic.id))
        .await
        .expect("valid carried workflows remain listable");
    assert!(
        list.scripts.iter().any(|script| script.name == "valid"),
        "the valid carried workflow must remain listed: {list:?}"
    );
    assert!(
        !list.scripts.iter().any(|script| script.name == "invalid"),
        "the malformed carried workflow must be excluded: {list:?}"
    );
    let audit = storage
        .list_audit_events()
        .await
        .expect("carried-workflow audit records");
    assert!(audit.iter().any(|event| {
        event.entity_kind == "workflow_script"
            && event.event_kind == "excluded"
            && event.metadata["skill"] == "invalid-meta"
            && event.metadata["workflow"] == "invalid"
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn operator_skill_workflow_runs_by_name_and_authored_source_shadows_it() {
    const AGENT_ID: &str = "workflow-agent";
    let root = tempfile::tempdir().expect("skill root");
    let skill_dir = root.path().join("skills/operator-proof");
    std::fs::create_dir_all(skill_dir.join("workflows")).expect("workflow directory");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: Operator carried workflow proof.\n---\n\nInstructions.\n",
    )
    .expect("skill definition");
    let carried_source = "return { source: 'carried' };\n";
    std::fs::write(skill_dir.join("workflows/proof.js"), carried_source).expect("carried workflow");

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    store_test_agent(&storage, topic.id, AGENT_ID).await;
    let session = storage
        .create_session(NewSession {
            agent_id: AGENT_ID.into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("session");
    let _skill_root = crate::skill::TestSkillRootGuard::at(session.id, root.path());

    let available = crate::skill::discover_available_for_session(&state, session.id)
        .await
        .expect("skill discovery");
    let listed = list_effective_workflows(&state, topic.id, &available)
        .await
        .expect("effective workflows");
    let carried = listed
        .iter()
        .find(|workflow| workflow.name == "proof")
        .expect("carried workflow listed");
    assert_eq!(carried.carrying_skill.as_deref(), Some("operator-proof"));
    assert!(carried.immutable);

    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "proof", Value::Null, None, false)
        .await
        .expect("start carried workflow without saving");
    let run_id: Uuid = serde_json::from_value(started["id"].clone()).expect("run id");
    wait_for_terminal(&state, run_id).await;
    let carried_run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run query")
        .expect("carried run");
    assert_eq!(
        carried_run.final_output,
        Some(serde_json::json!({"source": "carried"}))
    );
    assert_eq!(carried_run.source.as_deref(), Some(carried_source));
    assert_eq!(carried_run.source_hash, source_hash(carried_source));
    assert_eq!(
        carried_run.carrying_skill.as_deref(),
        Some("operator-proof")
    );
    let Json(detail) = get_run(State(state.clone()), Path(run_id))
        .await
        .expect("wire run detail");
    assert_eq!(detail.run.carrying_skill.as_deref(), Some("operator-proof"));

    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "proof".into(),
            description: "Authored shadow".into(),
            source: "return { source: 'authored' };".into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("authored shadow");
    let shadowed = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "proof", Value::Null, None, false)
        .await
        .expect("start authored shadow");
    let shadowed_id: Uuid =
        serde_json::from_value(shadowed["id"].clone()).expect("shadowed run id");
    wait_for_terminal(&state, shadowed_id).await;
    let shadowed_run = storage
        .get_workflow_run(shadowed_id)
        .await
        .expect("shadowed query")
        .expect("shadowed run");
    assert_eq!(
        shadowed_run.final_output,
        Some(serde_json::json!({"source": "authored"}))
    );
    assert_eq!(shadowed_run.carrying_skill, None);
    assert!(shadowed_run.source.is_none());
}

/// An agent asking for workflows is answered with the ones it would start:
/// where its own skill replaces a topic's workflow, that one is listed and
/// read. A person is answered with the topic's.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_lists_and_reads_the_script_its_own_skill_carries() {
    const AGENT_ID: &str = "workflow-agent";
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    store_test_agent(&storage, topic.id, AGENT_ID).await;
    let session = storage
        .create_session(NewSession {
            agent_id: AGENT_ID.into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("session");
    let own = "return 'the agent\\'s own';\n";
    let skill = swage_core::ScopeLocation::General
        .agent_dir(&state.config_root, AGENT_ID)
        .join("skills/own-research");
    std::fs::create_dir_all(skill.join("workflows")).expect("workflow directory");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: The agent's own research.\n---\n\nInstructions.\n",
    )
    .expect("skill definition");
    std::fs::write(skill.join("workflows/research-sweep.js"), own).expect("carried workflow");
    let agent = RouteCaller::from(crate::config_change::AgentCaller {
        tool: "workflow",
        session_id: session.id,
        agent_id: AGENT_ID.into(),
        turn_id: None,
        access: None,
        reply_control: None,
    });

    let mut read = Vec::new();
    for caller in [agent, RouteCaller::default()] {
        let Json(list) = list_scripts(State(state.clone()), caller.clone(), Path(topic.id))
            .await
            .expect("workflow list");
        let listed = list
            .scripts
            .into_iter()
            .find(|script| script.name == "research-sweep")
            .expect("research sweep");
        let Json(detail) = get_script(State(state.clone()), caller, Path(listed.id))
            .await
            .expect("the listed script reads");
        read.push((listed.carrying_skill, detail.source));
    }

    assert_eq!(read[0], (Some("own-research".into()), own.to_owned()));
    assert_eq!(read[1].0.as_deref(), Some("research"));
    let started = GatewayWorkflowLauncher::new(state.clone())
        .start_by_name(session.id, "research-sweep", Value::Null, None, true)
        .await
        .expect("the agent's start");
    assert_eq!(started["final_output"], "the agent's own");
}
