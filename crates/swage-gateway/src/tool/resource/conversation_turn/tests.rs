//! A message sent to another conversation, and a reply's control run on
//! one, by an agent standing in for the person.

use serde_json::{Value, json};
use swage_core::StreamChunk;
use swage_tool::session_policy::CallEffect;

use super::super::tests::{context, resource_tool, sqlite_state_replying};
use crate::state::AppState;

fn reply(text: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: text.into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

async fn another_conversation(state: &AppState, from: uuid::Uuid) -> uuid::Uuid {
    super::super::tests::started_conversation(state, from).await
}

async fn ended(
    tool: &std::sync::Arc<dyn swage_tool::tool::Tool>,
    context: &crate::tool_executor::GatewayToolContext,
    turn_id: &Value,
) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let turn = tool
                .execute(
                    json!({"operation": "get_turn", "path": {"id": turn_id}}),
                    context,
                )
                .await
                .expect("the turn reads");
            if matches!(
                turn["state"].as_str(),
                Some("completed" | "failed" | "incomplete" | "cancelled")
            ) {
                return turn;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the turn ends")
}

#[test]
fn every_message_and_control_is_asked_about_and_reading_is_not() {
    let tool = resource_tool("conversation_turn");
    for (operation, effect) in [
        ("get_turn", CallEffect::Observe),
        ("list_reply_controls", CallEffect::Observe),
        ("submit_turn", CallEffect::Admit),
        ("invoke_offered_reply_control", CallEffect::Admit),
        ("invoke_reply_control", CallEffect::Admit),
    ] {
        assert_eq!(
            tool.effect(&json!({"operation": operation})),
            effect,
            "{operation}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_sends_a_message_to_another_conversation_recorded_as_its_own() {
    let (state, session_id) = sqlite_state_replying(reply("Noted.")).await;
    let other = another_conversation(&state, session_id).await;
    let tool = resource_tool("conversation_turn");
    let context = context(&state, session_id);

    let sent = tool
        .execute(
            json!({"operation": "submit_turn", "body": {
                "conversation_id": other,
                "message": "The meeting moved to Friday.",
            }}),
            &context,
        )
        .await
        .expect("the message is sent");
    let turn = ended(&tool, &context, &sent["turn_id"]).await;
    assert_eq!(turn["state"], "completed", "{turn}");

    let events = state
        .storage
        .list_audit_events_by_session(other)
        .await
        .unwrap();
    let stood_in = events
        .iter()
        .find(|event| event.event_kind == crate::stand_in::EVENT_KIND)
        .expect("the message is recorded as the agent's");
    assert_eq!(stood_in.entity_kind, "turn");
    assert_eq!(stood_in.entity_id, sent["turn_id"].as_str().unwrap());
    assert_eq!(stood_in.metadata["agent_session_id"], json!(session_id));
    assert_eq!(
        stood_in.metadata["detail"]["sent"]["message"],
        "The meeting moved to Friday."
    );
}

/// Ask again, as the conversation view does it: a branch taken before the
/// request, and the request sent again on the branch.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_asks_again_on_a_branch_of_another_conversation() {
    let (state, session_id) = sqlite_state_replying(reply("Friday.")).await;
    let other = another_conversation(&state, session_id).await;
    let turns = resource_tool("conversation_turn");
    let conversations = resource_tool("conversation");
    let context = context(&state, session_id);

    let first = turns
        .execute(
            json!({"operation": "submit_turn", "body": {"conversation_id": other, "message": "When is it?"}}),
            &context,
        )
        .await
        .expect("the first message is sent");
    ended(&turns, &context, &first["turn_id"]).await;
    let main = state.storage.list_by_session(other).await.unwrap()[0].id;
    let thread = conversations
        .execute(
            json!({"operation": "get_thread", "path": {"id": main}}),
            &context,
        )
        .await
        .expect("the thread reads");
    let request = thread["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "user")
        .expect("the request")
        .clone();

    let branch = conversations
        .execute(
            json!({"operation": "create_conversation_branch", "path": {"id": other}, "body": {
                "thread_id": main,
                "from_message_id": request["id"],
                "before": true,
            }}),
            &context,
        )
        .await
        .expect("a branch before the request");
    let again = turns
        .execute(
            json!({"operation": "submit_turn", "body": {
                "conversation_id": other,
                "thread_id": branch["child_thread_id"],
                "message": request["content"],
            }}),
            &context,
        )
        .await
        .expect("the request is sent again on the branch");
    let turn = ended(&turns, &context, &again["turn_id"]).await;
    assert_eq!(turn["state"], "completed", "{turn}");
    assert_ne!(branch["child_thread_id"], json!(main));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_send_or_run_a_control_in_its_own_work() {
    let (state, session_id) = sqlite_state_replying(vec![]).await;
    let child = state
        .storage
        .create_session(swage_storage::NewSession {
            origin: swage_storage::SessionOrigin::Delegation {
                parent_session_id: session_id,
            },
            ..swage_storage::fixtures::new_session(
                state.topic_store.general_scope().await.unwrap().id,
            )
        })
        .await
        .unwrap()
        .id;
    let tool = resource_tool("conversation_turn");
    let context = context(&state, session_id);
    let message_id = uuid::Uuid::new_v4();

    for conversation in [session_id, child] {
        for call in [
            json!({"operation": "submit_turn", "body": {"conversation_id": conversation, "message": "Hello"}}),
            json!({"operation": "invoke_offered_reply_control", "path": {
                "id": conversation, "message_id": message_id, "control_id": "any",
            }, "body": {"binding": uuid::Uuid::new_v4()}}),
            json!({"operation": "invoke_reply_control", "path": {
                "id": conversation, "message_id": message_id, "plugin": "any", "control": "any",
            }, "body": {"revision": 0}}),
        ] {
            let refused = super::super::tests::put_to_the_person(
                &state,
                session_id,
                "conversation_turn",
                call.clone(),
            )
            .await
            .expect_err("nobody is asked to allow it");
            assert!(refused.contains("belongs to your own work"), "{refused}");
            let error = tool
                .execute(call.clone(), &context)
                .await
                .expect_err("its own work is refused");
            assert!(
                error.to_string().contains("belongs to your own work"),
                "{call}: {error}"
            );
        }
    }
}

/// A message naming a skill, as the person's composer sends one: the turn
/// that carries it activates the skill in that conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_skill_an_agents_message_names_is_activated_in_that_conversation() {
    let (state, session_id) = sqlite_state_replying(reply("Starting.")).await;
    let other = another_conversation(&state, session_id).await;
    let tool = resource_tool("conversation_turn");
    let context = context(&state, session_id);

    let sent = tool
        .execute(
            json!({"operation": "submit_turn", "body": {
                "conversation_id": other,
                "message": "/research the meeting's venue",
            }}),
            &context,
        )
        .await
        .expect("the message is sent");
    ended(&tool, &context, &sent["turn_id"]).await;
    let active = state.storage.list_active_skills(other).await.unwrap();
    assert!(
        active.iter().any(|skill| skill.skill_name == "research"),
        "{active:?}"
    );
    assert!(
        state
            .storage
            .list_active_skills(session_id)
            .await
            .unwrap()
            .is_empty(),
        "the sending conversation activates nothing"
    );
}

/// A message sent with no `thread_id` goes on the branch the conversation
/// began on, even where a later branch exists.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_without_a_branch_goes_on_the_first() {
    let (state, session_id) = sqlite_state_replying(reply("Noted.")).await;
    let other = another_conversation(&state, session_id).await;
    let turns = resource_tool("conversation_turn");
    let conversations = resource_tool("conversation");
    let context = context(&state, session_id);

    let first = turns
        .execute(
            json!({"operation": "submit_turn", "body": {"conversation_id": other, "message": "First."}}),
            &context,
        )
        .await
        .expect("the first message is sent");
    ended(&turns, &context, &first["turn_id"]).await;
    let root = state.storage.list_by_session(other).await.unwrap()[0].id;
    let thread = conversations
        .execute(
            json!({"operation": "get_thread", "path": {"id": root}}),
            &context,
        )
        .await
        .expect("the thread reads");
    let reply_id = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .expect("the reply")["id"]
        .clone();
    let branch = conversations
        .execute(
            json!({"operation": "create_conversation_branch", "path": {"id": other},
                   "body": {"thread_id": root, "from_message_id": reply_id}}),
            &context,
        )
        .await
        .expect("a later branch");
    assert_ne!(branch["child_thread_id"], json!(root));

    let sent = turns
        .execute(
            json!({"operation": "submit_turn", "body": {"conversation_id": other, "message": "Second."}}),
            &context,
        )
        .await
        .expect("the message is sent");
    let turn_id: uuid::Uuid = sent["turn_id"].as_str().unwrap().parse().unwrap();
    ended(&turns, &context, &sent["turn_id"]).await;
    let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(turn.thread_id, root, "the first branch, not the latest");
}

/// Retry as the description tells it: the failed turn's request rebuilt
/// from the thread, its attachment and the text as it was sent included,
/// and sent with `retry_of`. Other text is a new request.
#[tokio::test(flavor = "multi_thread")]
async fn retry_built_from_the_thread_is_recorded_as_a_retry_of_the_failed_request() {
    use swage_storage::model::AppendMessage;
    use swage_storage::{InboundAudit, NewTurn, TurnState};

    let (state, session_id) = sqlite_state_replying(reply("Here it is.")).await;
    let other = another_conversation(&state, session_id).await;
    let root = state.storage.list_by_session(other).await.unwrap()[0].id;
    let failed = state
        .storage
        .create_turn(NewTurn {
            thread_id: root,
            agent_id: "gateway".into(),
            state: TurnState::Failed,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let image = swage_protocol::client::turn::MessageAttachment::ImageUrl {
        url: "data:image/png;base64,iVBORw0KGgo=".into(),
    };
    state
        .storage
        .append_message(AppendMessage {
            turn_id: Some(failed.id),
            attachments: crate::turn::attachment_records(std::slice::from_ref(&image)),
            ..swage_storage::fixtures::append_message(root, swage_core::Role::User, "rewritten")
        })
        .await
        .unwrap();
    state
        .storage
        .append_message(AppendMessage {
            turn_id: Some(failed.id),
            ..swage_storage::fixtures::append_message(root, swage_core::Role::User, "and this")
        })
        .await
        .unwrap();
    state
        .storage
        .update_inbound_audit(
            failed.id,
            &InboundAudit {
                retry_of: None,
                canonical_input: "rewritten\n\nand this".into(),
                modified_by_hooks: vec!["rewrite".into()],
                submitted_inputs: vec![Some("Describe the picture".into()), None],
            },
        )
        .await
        .unwrap();

    let turns = resource_tool("conversation_turn");
    let context = context(&state, session_id);
    let thread = resource_tool("conversation")
        .execute(
            json!({"operation": "get_thread", "path": {"id": root}, "view":{"detail":"speech"}}),
            &context,
        )
        .await
        .expect("the thread reads");
    let request: Vec<&Value> = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["origin"] == "user" && message["turn_id"] == json!(failed.id))
        .collect();
    let text = request
        .iter()
        .map(|message| {
            message["submitted_content"]
                .as_str()
                .or(message["content"].as_str())
                .unwrap()
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let attachments: Vec<Value> = request
        .iter()
        .flat_map(|message| {
            message["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(text, "Describe the picture\n\nand this", "{thread}");
    assert_eq!(attachments.len(), 1, "{thread}");

    let send = async |message: &str| {
        let sent = turns
            .execute(
                json!({"operation": "submit_turn", "body": {
                    "conversation_id": other,
                    "thread_id": root,
                    "message": message,
                    "attachments": attachments,
                    "retry_of": failed.id,
                }}),
                &context,
            )
            .await
            .expect("the request is sent again");
        ended(&turns, &context, &sent["turn_id"]).await;
        let turn_id: uuid::Uuid = sent["turn_id"].as_str().unwrap().parse().unwrap();
        state
            .storage
            .get_turn(turn_id)
            .await
            .unwrap()
            .unwrap()
            .inbound_audit
            .and_then(|audit| audit.retry_of)
    };
    assert_eq!(
        send("Describe it").await,
        None,
        "other text is a new request"
    );
    assert_eq!(send(&text).await, Some(failed.id), "recorded as a retry");
}
