use serde_json::json;
use swage_protocol::client::question::QuestionSubject;
use swage_protocol::client::resource::{Resource, ResourceItem};
use swage_storage::store::{ChannelLinkStore, SessionStore, TopicStore};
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
    put_for(gateway, gateway.session_id).await
}

async fn put_for(gateway: &Fixture, session_id: Uuid) -> ApprovalRequest {
    let subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Administrator));
    let place = crate::question::question_place(&gateway.state, session_id)
        .await
        .unwrap();
    let question = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: QuestionOwner::Session(session_id),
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

async fn sent(gateway: &Fixture, content: &str) {
    gateway
        .state
        .storage
        .ingest_channel_inbound(
            vec![swage_storage::NewChannelInboundMessage {
                integration: "dev_dm".into(),
                account: "local".into(),
                conversation: "own".into(),
                external_id: content.into(),
                sender: "person".into(),
                content: content.into(),
            }],
            "dev_dm",
            "local",
            "1",
        )
        .await
        .unwrap();
}

async fn schedule_run(gateway: &Fixture) -> Uuid {
    let general = gateway.storage.general_scope().await.unwrap();
    let runs = gateway
        .storage
        .create_session(swage_storage::NewSession {
            origin: swage_storage::SessionOrigin::ScheduleRun {
                schedule_id: Uuid::new_v4(),
            },
            ..swage_storage::fixtures::new_session(general.id)
        })
        .await
        .unwrap();
    swage_storage::ThreadStore::create(
        gateway.storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: runs.id,
            agent_id: runs.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    runs.id
}

async fn reply(gateway: &Fixture, words: &str) -> String {
    use crate::channel_gateway::{DevDmInboundRequest, handle_dev_dm_inbound};

    handle_dev_dm_inbound(
        &gateway.state,
        DevDmInboundRequest {
            account: "local".into(),
            user_id: "own".into(),
            text: words.into(),
            routing: Default::default(),
        },
    )
    .await
    .unwrap()
    .response
}

fn decision(reply: Reply) -> Answer {
    match reply {
        Reply::Answer(answer) => *answer,
        Reply::Notice(text) => panic!("expected the chat to choose a question, got {text}"),
    }
}

fn reference(text: &str) -> &str {
    let start = text.find('#').expect("a choice to send back");
    text[start..].split_whitespace().next().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_can_choose_other_commands_for_one_schedule_by_code() {
    use crate::tool::Tool;
    use crate::tool::schedule::ScheduleTool;

    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let other = linked(&gateway, "other", None).await;
    let made = ScheduleTool
        .execute(
            json!({
                "action": "create",
                "message": "Weekly checks",
                "timing": "every",
                "every": "every 7 days",
                "session": "fresh",
                "agent_id": gateway.agent_id,
                "administrator_commands": [
                    {"machine": "desk", "command": ["/usr/bin/id"]},
                    {"machine": "nas", "command": ["/usr/bin/id"]}
                ]
            }),
            &gateway.context(),
        )
        .await
        .unwrap();
    let [schedule] = gateway.waiting().await.try_into().unwrap();
    let text = as_text(&schedule);
    let words = "allow any administrator command for this schedule";
    assert!(text.contains(words), "{text}");
    let named = format!("{words} {}", reference(&text));
    let elsewhere = answer(&gateway.state, &other, Uuid::new_v4(), &named)
        .await
        .unwrap();
    assert!(matches!(elsewhere, Some(Reply::Notice(_))));

    let unrelated = put(&gateway).await;
    let choices = reply(&gateway, words).await;
    assert!(choices.contains(&named), "{choices}");
    assert_eq!(gateway.waiting().await.len(), 2);
    let confirmation = reply(&gateway, &named).await;
    let receipt = confirmation
        .strip_suffix(&schedule.prompt)
        .unwrap_or(&confirmation);
    for detail in ["for this schedule", "any command", "desk", "nas"] {
        assert!(receipt.contains(detail), "{confirmation}");
    }
    let [waiting] = gateway.waiting().await.try_into().unwrap();
    assert_eq!(waiting.id, unrelated.id);
    let id = serde_json::from_value(made["schedule"]["id"].clone()).unwrap();
    let kept = crate::question::for_schedule::allowed(&gateway.state, id)
        .await
        .unwrap();
    assert_eq!(kept.len(), 2);
    for machine in ["desk", "nas"] {
        assert!(kept.iter().any(|subject| matches!(
            subject.resource().map(|resource| resource.item),
            Some(ResourceItem::AdministratorCommand {
                destination: Some(host),
                command,
                script: None,
                login_id: None,
                ..
            }) if host == machine && command.is_empty()
        )));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_asks_which_question_and_accepts_only_the_chosen_one() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;
    for words in ["allow", "yes", "don’t allow"] {
        let choices = reply(&gateway, words).await;
        assert_eq!(gateway.waiting().await.len(), 2, "{words}: {choices}");
        assert!(choices.contains(reference(&as_text(&first))));
        assert!(choices.contains(reference(&as_text(&second))));
    }
    let words = format!("allow for this agent {}", reference(&as_text(&second)));
    let confirmation = reply(&gateway, &words).await;
    assert!(confirmation.contains("for this agent"), "{confirmation}");
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|q| q.id).collect();
    assert_eq!(waiting, [first.id]);
    let late = reply(&gateway, &words).await;
    assert!(late.contains("no longer open"), "{late}");
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|q| q.id).collect();
    assert_eq!(waiting, [first.id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_does_not_favour_its_conversation_over_a_schedule() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let run = schedule_run(&gateway).await;
    let schedule = put_for(&gateway, run).await;
    let local = put(&gateway).await;
    let choices = reply(&gateway, "allow").await;
    assert_eq!(gateway.waiting().await.len(), 2, "{choices}");
    let which = as_text(&schedule);
    assert!(choices.contains(reference(&which)));
    reply(&gateway, &format!("don’t allow {}", reference(&which))).await;
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|q| q.id).collect();
    assert_eq!(waiting, [local.id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_confirmation_masks_a_secret_stored_since_the_question() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    put(&gateway).await;
    gateway
        .state
        .storage
        .registered_secret_values()
        .replace(vec!["administrator rights".into()]);
    let confirmation = reply(&gateway, "allow").await;
    assert!(confirmation.starts_with("Allowed"), "{confirmation}");
    assert!(
        !confirmation.contains("administrator rights"),
        "{confirmation}"
    );
}

/// The poll that brings a message in and the regular look at the inbox can
/// both find it there.
#[tokio::test(flavor = "multi_thread")]
async fn one_reply_from_a_chat_answers_one_question_however_often_the_inbox_is_read() {
    use crate::channel_gateway::drain_channel_queue_checked;

    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;
    let chosen = as_text(&second);
    sent(
        &gateway,
        &format!("Allow just this once {}", reference(&chosen)),
    )
    .await;
    let (one, other, third) = tokio::join!(
        drain_channel_queue_checked(&gateway.state),
        drain_channel_queue_checked(&gateway.state),
        drain_channel_queue_checked(&gateway.state),
    );
    for drained in [one, other, third] {
        drained.unwrap();
    }
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|one| one.id).collect();
    assert_eq!(waiting, [first.id]);
    assert!(
        gateway
            .state
            .storage
            .list_pending_channel_messages()
            .await
            .unwrap()
            .is_empty()
    );
}

/// The reply leaves the inbox before its answer is given, so one that found
/// its question closed is given to no other as the inbox is read again.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_whose_question_closed_meanwhile_answers_no_other() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    put(&gateway).await;
    let given = answer(&gateway.state, &own, gateway.session_id, "allow")
        .await
        .unwrap()
        .unwrap();
    gateway.say("don't allow").await;
    let next = put(&gateway).await;
    assert!(decision(given).give(&gateway.state).await.unwrap().is_err());
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|one| one.id).collect();
    assert_eq!(waiting, [next.id]);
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
    let answered = decision(
        answer(&gateway.state, &own, gateway.session_id, "Allow everywhere")
            .await
            .unwrap()
            .unwrap(),
    )
    .give(&gateway.state)
    .await
    .unwrap()
    .unwrap();
    assert!(answered.allowed);
    assert_eq!(answered.scope, AnswerScope::Everywhere);
    assert!(taken(&answered).starts_with("Allowed, everywhere"));
}

/// A schedule's question is put in every linked chat, so a reply that is the
/// agent's in the conversation the chat talks to is not taken for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_yes_to_the_chats_own_agent_allows_no_schedule_anything() {
    let gateway = started().await;
    let run = schedule_run(&gateway).await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let schedules = put_for(&gateway, run).await;
    let bare = async || {
        answer(&gateway.state, &own, gateway.session_id, "yes")
            .await
            .unwrap()
            .map(|given| decision(given).question.id)
    };
    assert_eq!(bare().await, Some(schedules.id), "nothing else was asked");

    let thread = crate::thread_selection::resolve_thread_for_session(
        gateway.state.storage.as_ref(),
        gateway.session_id,
        None,
    )
    .await
    .unwrap();
    gateway
        .state
        .storage
        .append_message(swage_storage::fixtures::append_message(
            thread.id,
            swage_core::Role::Assistant,
            "The report is ready. Shall I continue?",
        ))
        .await
        .unwrap();
    assert_eq!(bare().await, None, "the agent asked since");
    put(&gateway).await;
    assert_eq!(bare().await, None, "the agent still waits for its answer");
    gateway.say("don't allow").await;
    put_for(&gateway, run).await;
    assert_eq!(bare().await, None, "a schedule asked after the agent did");
    let words = format!("allow {}", reference(&as_text(&schedules)));
    let named = answer(&gateway.state, &own, gateway.session_id, &words)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        decision(named).question.id,
        schedules.id,
        "said in its own words"
    );
}

/// A yes for longer than once to a call is one to every later call of that
/// tool, and the chat says so before it is given.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_is_told_how_much_a_longer_yes_allows() {
    let gateway = started().await;
    let mut question = put(&gateway).await;
    question.subject = QuestionSubject::ToolCall {
        tool: "shell".into(),
        action: None,
    };
    question.prompt = "Let the assistant run `date`?".into();
    let text = as_text(&question);
    assert!(text.contains("every later"), "{text}");
}

/// A login is given to the command that asked, and a folder is open until the
/// agent has finished, so a yes for once says which it is.
#[test]
fn a_yes_for_once_says_how_long_it_lasts() {
    let words = |name: &str| {
        let resource = name.parse().unwrap();
        lasts(AnswerScope::Once, &QuestionSubject::for_resource(&resource))
    };
    let until_done = "until the agent has finished this turn";
    for (name, expected) in [
        ("login:Bank", "for this command"),
        ("folder:/srv/notes", until_done),
        ("service:/run/engine.sock", until_done),
        ("tool:mail", "for this one time"),
        ("administrator", "for this one time"),
    ] {
        assert_eq!(words(name), expected, "{name}");
    }
}
