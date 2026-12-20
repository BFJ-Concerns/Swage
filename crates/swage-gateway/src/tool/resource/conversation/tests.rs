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

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_attaches_reference_material_to_a_conversation() {
    let (state, session_id) = super::super::tests::sqlite_state_with_session().await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    let created = tool
        .execute(
            json!({"operation": "create_material", "body": {
                "scope_kind": "session",
                "session_id": session_id,
                "title": "Notes",
                "relative_path": "notes.md",
                "content_text": "The meeting moved to Friday.",
            }}),
            &context,
        )
        .await
        .expect("the material is attached");
    let listed = tool
        .execute(
            json!({"operation": "list_session_materials", "path": {"id": session_id}}),
            &context,
        )
        .await
        .expect("the conversation's material");
    assert!(
        listed["materials"]
            .as_array()
            .expect("a list")
            .iter()
            .any(|material| material["id"] == created["id"]),
        "{listed}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_the_conversation_is_not_offered_is_refused() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);

    let error = tool
        .execute(
            json!({
                "operation": "set_conversation_model",
                "path": {"id": session_id},
                "body": {"model": "no-such-model"},
            }),
            &context,
        )
        .await
        .expect_err("an unknown model is refused");
    assert!(error.to_string().contains("no-such-model"), "{error}");
    let session = state
        .storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.selected_model_id, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_run_a_reply_control_on_its_own_conversation() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let tool = resource_tool("conversation");
    let context = context(&state, session_id);
    let message_id = uuid::Uuid::new_v4();

    for call in [
        json!({"operation": "invoke_offered_reply_control", "path": {
            "id": session_id, "message_id": message_id, "control_id": "any",
        }, "body": {"binding": uuid::Uuid::new_v4()}}),
        json!({"operation": "invoke_reply_control", "path": {
            "id": session_id, "message_id": message_id, "plugin": "any", "control": "any",
        }, "body": {"revision": 0}}),
    ] {
        let error = tool
            .execute(call.clone(), &context)
            .await
            .expect_err("its own conversation is refused");
        assert!(
            error
                .to_string()
                .contains("start a reply in it while you run"),
            "{call}: {error}"
        );
    }
}
