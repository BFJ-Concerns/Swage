//! A saved workflow read whole by an agent before it changes it.

use serde_json::json;
use swage_tool::session_policy::CallEffect;

use super::super::tests::{context, resource_tool, sqlite_state_with_session};

#[test]
fn reading_a_script_observes_and_stopping_a_run_acts() {
    let tool = resource_tool("workflow");
    assert_eq!(
        tool.effect(&json!({"operation": "get_workflow_script"})),
        CallEffect::Observe
    );
    assert_eq!(
        tool.effect(&json!({"operation": "cancel_workflow_run"})),
        CallEffect::Act
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_reads_a_saved_workflows_script_before_changing_it() {
    let (state, session_id) = sqlite_state_with_session().await;
    let topic = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .expect("the session")
        .topic_id;
    let _skills = crate::skill::TestSkillRootGuard::empty(topic);
    let tool = resource_tool("workflow");
    let context = context(&state, session_id);

    let listed = tool
        .execute(
            json!({"operation": "list_workflow_scripts", "path": {"id": topic}}),
            &context,
        )
        .await
        .expect("the topic's workflows");
    let sweep = listed["scripts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|script| script["name"] == "research-sweep")
        .expect("the shipped research sweep");
    assert!(sweep.get("source").is_none(), "a listing carries no script");

    let read = tool
        .execute(
            json!({"operation": "get_workflow_script", "path": {"id": sweep["id"]}}),
            &context,
        )
        .await
        .expect("the workflow with its script");
    assert_eq!(read["id"], sweep["id"]);
    assert_eq!(read["name"], "research-sweep");
    let shipped = crate::shipped_skills::workflow_files("research")
        .find(|file| file.path.ends_with("/research-sweep.js"))
        .expect("the embedded research sweep")
        .contents;
    assert_eq!(read["source"], shipped);
}
