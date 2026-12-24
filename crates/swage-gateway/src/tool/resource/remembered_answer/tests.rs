//! A remembered answer forgotten by an agent, as Settings → Security
//! forgets one.

use serde_json::json;
use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};

use super::super::tests::{changes_by, context, resource_tool, sqlite_state_with_session};

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_forgets_a_remembered_answer_and_the_change_is_recorded() {
    let (state, session_id) = sqlite_state_with_session().await;
    let remembered = state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::ToolCall {
                    tool: "shell".into(),
                    action: None,
                },
                remembered_for: RememberedFor::Everywhere,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let tool = resource_tool("remembered_answer");
    let context = context(&state, session_id);

    let listed = tool
        .execute(json!({"operation": "list_remembered_answers"}), &context)
        .await
        .expect("a reading");
    assert_eq!(listed["answers"][0]["id"], json!(remembered.id));

    tool.execute(
        json!({"operation": "forget_remembered_answer", "path": {"id": remembered.id}}),
        &context,
    )
    .await
    .expect("the answer is forgotten");

    let listed = tool
        .execute(json!({"operation": "list_remembered_answers"}), &context)
        .await
        .expect("a reading");
    assert_eq!(listed["answers"], json!([]));
    let recorded = changes_by(&state, "remembered_answer").await;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].event_kind, "answer_forgotten");
    assert_eq!(recorded[0].entity_id, remembered.id.to_string());
    assert_eq!(recorded[0].metadata["agent_session_id"], json!(session_id));
}
