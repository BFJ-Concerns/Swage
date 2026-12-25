use serde_json::json;
use swage_protocol::client::question::QuestionSubject;
use swage_protocol::client::resource::{Resource, ResourceItem};
use swage_storage::store::{ChannelLinkStore, TopicStore};
use swage_storage::{NewApprovalRequest, NewChannelLink};

use super::*;
use crate::question::fixture::{Fixture, started};

async fn linked(gateway: &Fixture, chat: &str, session_id: Option<Uuid>) -> ChannelOrigin {
    let general = gateway.storage.general_scope().await.unwrap();
    let link = gateway
        .storage
        .upsert_channel_link(NewChannelLink {
            integration: "dev_dm".into(),
            account: "local".into(),
            conversation: chat.into(),
            topic_id: general.id,
            agent_id: gateway.agent_id.clone(),
            session_id,
            home_target: None,
        })
        .await
        .unwrap();
    origin_of_link(&link).unwrap()
}

async fn put(gateway: &Fixture) -> ApprovalRequest {
    let subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Administrator));
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let question = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject.offered_scopes(&place),
            subject,
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": "id"})),
            hook_name: None,
            prompt: "Let the assistant use administrator rights?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    crate::question::waiting::put(&gateway.state, &question).await;
    question
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_goes_to_the_conversations_own_chat_and_is_answered_there() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let other = linked(&gateway, "other", None).await;
    let question = put(&gateway).await;
    assert_eq!(
        chats_for(&gateway.state, &question).await.unwrap(),
        std::slice::from_ref(&own)
    );
    let sent = gateway.state.storage.list_delivery_records().await.unwrap();
    assert_eq!(sent.len(), 1);

    let text = as_text(&question);
    assert!(text.contains("administrator rights"), "{text}");
    assert!(text.contains("“allow everywhere”"), "{text}");

    let elsewhere = Uuid::new_v4();
    assert!(
        answer(&gateway.state, &other, elsewhere, "allow")
            .await
            .unwrap()
            .is_none(),
        "a chat the question did not go to answered it"
    );
    let answered = answer(&gateway.state, &own, gateway.session_id, "Allow everywhere")
        .await
        .unwrap()
        .unwrap();
    assert!(answered.allowed);
    assert_eq!(answered.scope, AnswerScope::Everywhere);
    assert!(taken(&answered).starts_with("Allowed, everywhere"));
}
