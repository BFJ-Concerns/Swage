//! A conversation started, stopped and deleted by an agent, as the sidebar
//! and the conversation view do it.

use serde_json::json;
use swage_core::ToolError;

use super::super::tests::{context, resource_tool};
use crate::test_support::make_state_with_session;

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_starts_and_deletes_another_conversation() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    let created = tool
        .execute(json!({"operation": "create_conversation"}), &context)
        .await
        .expect("a conversation is started");
    let other = created["id"].as_str().expect("an id").to_owned();
    assert_ne!(other, session_id.to_string());

    let read = tool
        .execute(
            json!({"operation": "get_conversation", "path": {"id": other}}),
            &context,
        )
        .await
        .expect("the new conversation reads");
    assert_eq!(read["id"], other.as_str());

    tool.execute(
        json!({"operation": "delete_conversation", "path": {"id": other}}),
        &context,
    )
    .await
    .expect("the other conversation is deleted");
    assert!(
        state
            .storage
            .get_session(other.parse().unwrap())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_stop_or_delete_its_own_conversation() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    for (operation, words) in [
        ("cancel_conversation_turn", "end your reply"),
        ("delete_conversation", "cannot be deleted while it runs"),
    ] {
        let error = tool
            .execute(
                json!({"operation": operation, "path": {"id": session_id}}),
                &context,
            )
            .await
            .expect_err(operation);
        assert!(
            matches!(&error, ToolError::BeforeExecution { .. }),
            "{operation}: {error:?}"
        );
        assert!(error.to_string().contains(words), "{operation}: {error}");
    }
    assert!(
        state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .is_some()
    );
}
