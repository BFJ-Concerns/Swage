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
    gateway
        .ask_for_administrator(
            session_id,
            "Let the assistant use administrator rights?".into(),
        )
        .await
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
                ..Default::default()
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
        Reply::Answer(answer) => answer.answer,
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
                    {"machine": "desk.invalid", "command": ["/usr/bin/id"]},
                    {"machine": "nas.invalid", "command": ["/usr/bin/id"]}
                ]
            }),
            &gateway.context(),
        )
        .await
        .unwrap();
    let [schedule] = gateway.waiting().await.try_into().unwrap();
    let text = text_of(&gateway.state, &schedule).await;
    let words = "allow any administrator command for this schedule";
    assert!(text.contains(words), "{text}");
    let named = format!("{words} {}", reference(&text));
    let elsewhere = answer(&gateway.state, &other, Uuid::new_v4(), &named, Utc::now())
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
    for detail in [
        "for this schedule",
        "any command",
        "desk.invalid",
        "nas.invalid",
    ] {
        assert!(receipt.contains(detail), "{confirmation}");
    }
    let [waiting] = gateway.waiting().await.try_into().unwrap();
    assert_eq!(waiting.id, unrelated.id);
    let id = serde_json::from_value(made["schedule"]["id"].clone()).unwrap();
    let kept = crate::question::for_schedule::allowed(&gateway.state, id)
        .await
        .unwrap();
    assert_eq!(kept.len(), 2);
    for machine in ["desk.invalid", "nas.invalid"] {
        assert!(kept.iter().any(|subject| matches!(
            subject.resource().map(|resource| resource.item),
            Some(ResourceItem::AdministratorCommand { call }) if call.destination.as_deref() == Some(machine) && call.login_id.is_none() && call.allows_any_command()
        )));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_asks_which_question_and_accepts_only_the_chosen_one() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let first_subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "example.org".into(),
    }));
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let first = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: first_subject.offered_scopes(&place),
            alternatives: Vec::new(),
            subject: first_subject,
            tool_name: Some("browser_navigate".into()),
            tool_arguments: Some(json!({"url": "https://example.org"})),
            hook_name: None,
            prompt: "Let the assistant open example.org?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    crate::question::waiting::put(&gateway.state, &first).await;
    let second = put(&gateway).await;
    for words in ["allow", "yes", "don’t allow"] {
        let choices = reply(&gateway, words).await;
        assert_eq!(gateway.waiting().await.len(), 2, "{words}: {choices}");
        assert!(choices.contains(reference(&text_of(&gateway.state, &first).await)));
        assert!(choices.contains(reference(&text_of(&gateway.state, &second).await)));
    }
    let words = format!(
        "allow for this agent {}",
        reference(&text_of(&gateway.state, &second).await)
    );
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
    let which = text_of(&gateway.state, &schedule).await;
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
    let chosen = text_of(&gateway.state, &second).await;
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
    let given = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        Utc::now(),
    )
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

    let text = text_of(&gateway.state, &question).await;
    assert!(text.contains("administrator rights"), "{text}");
    assert!(text.contains("“allow everywhere”"), "{text}");

    let elsewhere = Uuid::new_v4();
    assert!(
        answer(&gateway.state, &other, elsewhere, "allow", Utc::now())
            .await
            .unwrap()
            .is_none(),
        "a chat the question did not go to answered it"
    );
    let answered = decision(
        answer(
            &gateway.state,
            &own,
            gateway.session_id,
            "Allow everywhere",
            Utc::now(),
        )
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
        answer(&gateway.state, &own, gateway.session_id, "yes", Utc::now())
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
    let words = format!(
        "allow {}",
        reference(&text_of(&gateway.state, &schedules).await)
    );
    let named = answer(&gateway.state, &own, gateway.session_id, &words, Utc::now())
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
    let text = text_of(&gateway.state, &question).await;
    assert!(text.contains("every later"), "{text}");
}

/// A login is given to the command that asked, and a folder is open until the
/// agent has finished (or for this action for a plugin button), so a yes for
/// once says which it is.
#[test]
fn a_yes_for_once_says_how_long_it_lasts() {
    let turn = QuestionOwner::Turn(Uuid::nil());
    let action = QuestionOwner::ReplyAction(swage_protocol::client::question::ReplyActionRef {
        invocation_id: Uuid::nil(),
        message_id: Uuid::nil(),
    });
    let words = |name: &str, owner: QuestionOwner| {
        let resource = name.parse().unwrap();
        lasts(
            AnswerScope::Once,
            QuestionSubject::for_resource(&resource).once_duration(
                Some(owner),
                owner.turn_id(),
                None,
            ),
        )
    };
    let until_done = "until the agent has finished this turn";
    for (name, expected) in [
        ("login:Bank", "for this command"),
        ("folder:/srv/notes", until_done),
        ("service:/run/engine.sock", until_done),
        ("tool:mail", "for this one time"),
        ("administrator", "for this one time"),
    ] {
        assert_eq!(words(name, turn), expected, "{name}");
    }
    assert_eq!(words("folder:/srv/notes", action), "for this action");
    assert_eq!(words("service:/run/engine.sock", action), "for this action");
    assert_eq!(words("site:example.org", action), "for this action");
    assert_eq!(words("login:Bank", action), "for this command");
}

#[tokio::test(flavor = "multi_thread")]
async fn short_speakable_numbers_and_bare_numbers_answer_the_chosen_question() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;

    let first_code = gateway
        .state
        .storage
        .chat_code_of(first.id)
        .await
        .unwrap()
        .expect("short numeric chat code");
    let second_code = gateway
        .state
        .storage
        .chat_code_of(second.id)
        .await
        .unwrap()
        .expect("short numeric chat code");
    assert!(second_code > first_code);

    // Bare number (as spoken by voice) works without `#`.
    let confirmation = reply(&gateway, &format!("allow {second_code}")).await;
    assert!(confirmation.starts_with("Allowed"), "{confirmation}");
    let waiting: Vec<_> = gateway.waiting().await.iter().map(|q| q.id).collect();
    assert_eq!(waiting, [first.id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_linked_later_or_message_sent_before_question_cannot_answer_it() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let before_question = Utc::now() - chrono::Duration::seconds(5);
    let question = put(&gateway).await;
    // A chat linked after the question was put never received it.
    let linked_later = linked(&gateway, "later", Some(gateway.session_id)).await;

    assert!(
        answer(
            &gateway.state,
            &linked_later,
            gateway.session_id,
            "allow",
            Utc::now()
        )
        .await
        .unwrap()
        .is_none(),
        "a chat linked after the question must not answer it"
    );
    assert!(
        answer(
            &gateway.state,
            &own,
            gateway.session_id,
            "yes",
            before_question
        )
        .await
        .unwrap()
        .is_none(),
        "a yes sent before the question was delivered must not answer it"
    );
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(question.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_one_of_two_open_questions_does_not_let_unqualified_allow_answer_the_other() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;

    // First question is closed just before the person's unqualified "allow" arrives.
    gateway
        .state
        .storage
        .decide_session_question(
            gateway.session_id,
            first.id,
            swage_storage::model::SessionQuestionDecision::Reject {
                reason: Some("elsewhere".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(first.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Rejected
    );

    let given = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    match given {
        Reply::Notice(notice) => {
            assert!(notice.contains("Which question do you mean?"), "{notice}");
        }
        Reply::Answer(_) => {
            panic!("unqualified allow must not silently answer the second question")
        }
    }
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(second.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_words_with_an_open_code_say_which_words_it_takes() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let question = put(&gateway).await;
    let code = gateway
        .state
        .storage
        .chat_code_of(question.id)
        .await
        .unwrap()
        .unwrap();

    let response = reply(&gateway, &format!("keep it #{code}")).await;
    assert!(
        !response.contains("no longer open"),
        "open question should not claim to be closed: {response}"
    );
    assert!(
        response.contains("allow") && response.contains(&format!("#{code}")),
        "should say which words it takes: {response}"
    );
    assert_eq!(gateway.waiting().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_just_this_once_with_a_schedule_question_explains_what_it_offers() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let schedule_subject = QuestionSubject::ScheduleNeeds {
        schedule_id: Uuid::new_v4(),
        needs: vec![Resource::here(ResourceItem::Administrator)],
    };
    let schedule_place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let schedule_q = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: vec![AnswerScope::Schedule],
            subject: schedule_subject,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow schedule to use administrator rights?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(schedule_place),
        })
        .await
        .unwrap();
    crate::question::waiting::put(&gateway.state, &schedule_q).await;

    let response = reply(&gateway, "allow just this once").await;
    assert!(
        response.contains("Cannot be allowed just this once"),
        "{response}"
    );
    assert!(response.contains("for this schedule"), "{response}");
    assert_eq!(gateway.waiting().await.len(), 2);
    let _ = first;
}

#[test]
fn keep_change_refusal_says_when_later_choice_stayed() {
    let question = ApprovalRequest {
        alternatives: Vec::new(),
        alternative: None,
        id: Uuid::new_v4(),
        owner: QuestionOwner::Session(Uuid::new_v4()),
        session_id: Some(Uuid::new_v4()),
        agent_id: "assistant".into(),
        subject: QuestionSubject::KeepChange {
            change: "the default model".into(),
        },
        offered: vec![AnswerScope::Once],
        tool_name: None,
        tool_arguments: None,
        hook_name: None,
        prompt: "Keep the new model?".into(),
        context: None,
        state: ApprovalState::Rejected,
        allowed_for: None,
        decision_reason: None,
        timeout_at: None,
        timeout_policy: Default::default(),
        place: None,
        created_at: Utc::now(),
        decided_at: Some(Utc::now()),
        used_at: None,
    };
    let stayed = taken(&Answered {
        alternative: None,
        question: question.clone(),
        allowed: false,
        scope: AnswerScope::Once,
        keep_change_undone: Some(false),
    });
    assert!(stayed.contains("Nothing was changed back"), "{stayed}");

    let undone = taken(&Answered {
        alternative: None,
        question,
        allowed: false,
        scope: AnswerScope::Once,
        keep_change_undone: Some(true),
    });
    assert_eq!(undone, "It goes back to how it was.");
}

#[tokio::test(flavor = "multi_thread")]
async fn uncertain_chat_delivery_cannot_be_answered_and_blocks_unqualified_allow() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let confirmed = put(&gateway).await;

    // A second question whose chat delivery ended uncertainly.
    let subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "example.org".into(),
    }));
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let uncertain = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject.offered_scopes(&place),
            alternatives: Vec::new(),
            subject,
            tool_name: Some("browser_navigate".into()),
            tool_arguments: Some(json!({"url": "https://example.org"})),
            hook_name: None,
            prompt: "Open example.org?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    let uncertain_code = gateway
        .state
        .storage
        .chat_code_of(uncertain.id)
        .await
        .unwrap()
        .unwrap();
    gateway
        .state
        .storage
        .record_chat_delivery_outcome(
            uncertain.id,
            "dev_dm",
            "local",
            "own",
            Utc::now(),
            swage_storage::ChatDeliveryStatus::Uncertain,
            None,
        )
        .await
        .unwrap();

    // Replying by code to the uncertain question must change nothing and tell why.
    let by_code = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        &format!("allow #{uncertain_code}"),
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    match by_code {
        Reply::Notice(notice) => assert!(notice.contains("could not be confirmed"), "{notice}"),
        Reply::Answer(_) => panic!("uncertain delivery must not be answered by code"),
    }

    // Unqualified "allow" must NOT silently answer the confirmed question while
    // an uncertain question might also have reached the chat.
    let unqualified = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    match unqualified {
        Reply::Notice(notice) => {
            assert!(notice.contains("Which question do you mean?"), "{notice}")
        }
        Reply::Answer(_) => {
            panic!("unqualified allow must not skip past an uncertain delivery")
        }
    }

    for id in [confirmed.id, uncertain.id] {
        assert_eq!(
            gateway
                .state
                .storage
                .get_approval(id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ApprovalState::Pending
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn relinked_chat_cannot_answer_old_conversations_delivered_question() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let question = put(&gateway).await;
    let code = gateway
        .state
        .storage
        .chat_code_of(question.id)
        .await
        .unwrap()
        .unwrap();

    // Relink the chat to a brand-new conversation.
    let general = gateway.storage.general_scope().await.unwrap();
    let other_session = gateway
        .storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap();
    linked(&gateway, "own", Some(other_session.id)).await;

    // Neither unqualified "allow" nor the old code answers the old conversation's question.
    assert!(
        answer(&gateway.state, &own, other_session.id, "allow", Utc::now())
            .await
            .unwrap()
            .is_none()
    );
    let by_code = answer(
        &gateway.state,
        &own,
        other_session.id,
        &format!("allow #{code}"),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(
        !matches!(by_code, Some(Reply::Answer(_))),
        "relinked chat must not answer old conversation's question"
    );
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(question.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn message_predating_delivery_by_external_id_or_timestamp_cannot_answer() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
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
            alternatives: Vec::new(),
            subject,
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": "id"})),
            hook_name: None,
            prompt: "Run id?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    let delivered_at = Utc::now();
    gateway
        .state
        .storage
        .record_chat_delivery_outcome(
            question.id,
            "dev_dm",
            "local",
            "own",
            delivered_at,
            swage_storage::ChatDeliveryStatus::Delivered,
            Some(100),
        )
        .await
        .unwrap();

    // Arrived after delivery, but its platform message_id (99) predates the delivery's (100).
    let older_id = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        delivered_at + chrono::Duration::seconds(5),
        Some(delivered_at + chrono::Duration::seconds(5)),
        Some(99),
        None,
    )
    .await
    .unwrap();
    assert!(older_id.is_none(), "message_id <= delivery must not answer");

    // Platform message_id > delivery's (101) answers cleanly.
    let newer_id = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        delivered_at + chrono::Duration::seconds(5),
        Some(delivered_at + chrono::Duration::seconds(5)),
        Some(101),
        None,
    )
    .await
    .unwrap();
    assert!(
        matches!(newer_id, Some(Reply::Answer(_))),
        "message_id > delivery should answer"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn which_preserves_requested_scope_and_withdrawn_question_blocks_unqualified_allow() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;

    // Two open questions: asking "allow for this conversation" must ask which one,
    // preserving "for this conversation" in the suggested reply.
    let disambig = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow for this conversation",
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    match disambig {
        Reply::Notice(notice) => {
            assert!(notice.contains("Which question do you mean?"), "{notice}");
            assert!(
                notice.contains("for this conversation #"),
                "disambiguation must keep the requested scope: {notice}"
            );
        }
        Reply::Answer(_) => panic!("two open questions require disambiguation"),
    }

    // Withdrawing the first question just before an unqualified
    // "allow" must still refuse to silently answer the second.
    gateway
        .state
        .storage
        .withdraw_session_question(gateway.session_id, first.id, "withdrawn")
        .await
        .unwrap();
    let after_withdraw = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    match after_withdraw {
        Reply::Notice(notice) => {
            assert!(notice.contains("Which question do you mean?"), "{notice}")
        }
        Reply::Answer(_) => {
            panic!("unqualified allow must not silently answer after a sibling was withdrawn")
        }
    }
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(second.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn relinking_chat_with_schedule_question_does_not_redirect_unqualified_allow() {
    use swage_protocol::client::delivery::{
        DeliveryRoutingRequest, DeliveryTarget, ExternalChannelIntegration,
    };
    use swage_protocol::client::schedule::{CreateScheduleRequest, ScheduleSpec, SessionPolicy};

    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    // 1. Conversation question delivered to `own`.
    let conv_q = put(&gateway).await;

    // 2. Schedule delivering to `own`, with an open question delivered to `own`.
    let schedule = crate::schedule::create_schedule(
        &gateway.state,
        CreateScheduleRequest {
            message: "Hourly ping".into(),
            spec: ScheduleSpec::Interval {
                every: "every 1 hours".into(),
                times: None,
            },
            session: SessionPolicy::Fresh {
                topic_id: None,
                agent_id: gateway.agent_id.clone(),
            },
            routing: Some(DeliveryRoutingRequest {
                explicit_targets: vec![DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::DevDm,
                    account: "local".into(),
                    conversation: "own".into(),
                }],
                ..DeliveryRoutingRequest::local_only()
            }),
            gate: None,
            script: None,
        },
        swage_storage::ScheduleCreator::User,
    )
    .await
    .unwrap();
    let schedule_subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "example.net".into(),
    }));
    let schedule_place = swage_protocol::client::question::QuestionPlace {
        session_id: gateway.session_id,
        topic_id: None,
        schedule_id: Some(schedule.id),
        task_id: None,
        agent_id: Some(gateway.agent_id.clone()),
        turn_id: None,
    };
    let schedule_q = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: schedule_subject.offered_scopes(&schedule_place),
            alternatives: Vec::new(),
            subject: schedule_subject,
            tool_name: Some("browser_navigate".into()),
            tool_arguments: Some(json!({"url": "https://example.net"})),
            hook_name: None,
            prompt: "Allow schedule to open example.net?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(schedule_place),
        })
        .await
        .unwrap();
    crate::question::waiting::put(&gateway.state, &schedule_q).await;

    // 3. Relink `own` to a new conversation before processing unqualified "allow".
    let general = gateway.storage.general_scope().await.unwrap();
    let other_session = gateway
        .storage
        .create_session(swage_storage::fixtures::new_session(general.id))
        .await
        .unwrap();
    linked(&gateway, "own", Some(other_session.id)).await;

    // Unqualified "allow" must ask which question rather than silently answering
    // the schedule question alone.
    let given = answer(&gateway.state, &own, other_session.id, "allow", Utc::now())
        .await
        .unwrap()
        .expect("must return disambiguation notice");
    match given {
        Reply::Notice(notice) => {
            assert!(notice.contains("Which question do you mean?"), "{notice}")
        }
        Reply::Answer(_) => {
            panic!("relinking must not redirect unqualified allow onto the schedule question")
        }
    }
    for id in [conv_q.id, schedule_q.id] {
        assert_eq!(
            gateway
                .state
                .storage
                .get_approval(id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ApprovalState::Pending
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn same_second_platform_timestamp_without_message_id_cannot_answer() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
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
            alternatives: Vec::new(),
            subject,
            tool_name: Some("shell".into()),
            tool_arguments: Some(json!({"command": "id"})),
            hook_name: None,
            prompt: "Run id?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();
    let delivered_at = Utc::now();
    gateway
        .state
        .storage
        .record_chat_delivery_outcome(
            question.id,
            "dev_dm",
            "local",
            "own",
            delivered_at,
            swage_storage::ChatDeliveryStatus::Delivered,
            None,
        )
        .await
        .unwrap();

    // Same second as delivery with no external_message_id must not pass.
    let same_second = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        delivered_at + chrono::Duration::milliseconds(500),
        Some(delivered_at),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        same_second.is_none(),
        "same-second platform timestamp without message id must not answer"
    );

    // Strictly next second passes.
    let next_second = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        delivered_at + chrono::Duration::seconds(2),
        Some(delivered_at + chrono::Duration::seconds(1)),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(matches!(next_second, Some(Reply::Answer(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn in_flight_and_uncertain_delivery_blocks_unqualified_reply_to_earlier_question() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let subject_a = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "first.example".into(),
    }));
    let subject_b = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "second.example".into(),
    }));
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let q_a = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject_a.offered_scopes(&place),
            alternatives: Vec::new(),
            subject: subject_a,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow first.example?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place.clone()),
        })
        .await
        .unwrap();
    let q_b = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject_b.offered_scopes(&place),
            alternatives: Vec::new(),
            subject: subject_b,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow second.example?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();

    let t0 = Utc::now() - chrono::Duration::seconds(20);
    // Question A finished cleanly at t0 with external message id 100.
    gateway
        .state
        .storage
        .record_chat_delivery_outcome(
            q_a.id,
            "dev_dm",
            "local",
            "own",
            t0,
            swage_storage::ChatDeliveryStatus::Delivered,
            Some(100),
        )
        .await
        .unwrap();
    // Question B started sending at t0 + 2s (recorded Uncertain before sending,
    // remaining Uncertain at started_at while part 2 is still in flight or
    // after it times out at t0 + 10s).
    let b_started = t0 + chrono::Duration::seconds(2);
    gateway
        .state
        .storage
        .record_chat_delivery_outcome(
            q_b.id,
            "dev_dm",
            "local",
            "own",
            b_started,
            swage_storage::ChatDeliveryStatus::Uncertain,
            None,
        )
        .await
        .unwrap();

    // Reply sent at t0 + 3s (after B started and before B finishes/times out):
    // must NOT silently answer A.
    let during_b = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        t0 + chrono::Duration::seconds(4),
        Some(t0 + chrono::Duration::seconds(3)),
        Some(102),
        None,
    )
    .await
    .unwrap();
    assert!(
        matches!(during_b, Some(Reply::Notice(_))),
        "unqualified reply during or after uncertain delivery of B must not answer A"
    );
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(q_a.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );

    // A reply sent strictly before B started sending still answers A.
    let before_b = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        t0 + chrono::Duration::seconds(1),
        Some(t0 + chrono::Duration::seconds(1)),
        Some(101),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(before_b, Some(Reply::Answer(_))));

    // If B failed cleanly before anything went out, removing its provisional
    // record lets a subsequent reply answer A.
    gateway
        .state
        .storage
        .remove_chat_delivery(q_b.id, "dev_dm", "local", "own")
        .await
        .unwrap();
    let after_clean_fail = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        t0 + chrono::Duration::seconds(5),
        Some(t0 + chrono::Duration::seconds(5)),
        Some(103),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(after_clean_fail, Some(Reply::Answer(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_multipart_delivery_still_blocks_reply_sent_between_parts() {
    let gateway = started().await;
    let own = linked(&gateway, "own", Some(gateway.session_id)).await;
    let subject_a = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "alpha.example".into(),
    }));
    let subject_b = QuestionSubject::for_resource(&Resource::here(ResourceItem::Site {
        host: "beta.example".into(),
    }));
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let q_a = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject_a.offered_scopes(&place),
            alternatives: Vec::new(),
            subject: subject_a,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow alpha.example?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place.clone()),
        })
        .await
        .unwrap();
    let q_b = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject_b.offered_scopes(&place),
            alternatives: Vec::new(),
            subject: subject_b,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow beta.example?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();

    let t0 = Utc::now() - chrono::Duration::seconds(30);
    // Deliver A as message 100.
    gateway
        .state
        .storage
        .record_chat_delivery_parts(
            q_a.id,
            "dev_dm",
            "local",
            "own",
            t0,
            t0,
            swage_storage::ChatDeliveryStatus::Delivered,
            vec![100],
        )
        .await
        .unwrap();

    // Start B provisionally as Uncertain at t0 + 2s, then complete B as
    // multipart messages 101..103 at t0 + 6s BEFORE processing the inbox.
    let b_started = t0 + chrono::Duration::seconds(2);
    let b_finished = t0 + chrono::Duration::seconds(6);
    gateway
        .state
        .storage
        .record_chat_delivery_outcome(
            q_b.id,
            "dev_dm",
            "local",
            "own",
            b_started,
            swage_storage::ChatDeliveryStatus::Uncertain,
            None,
        )
        .await
        .unwrap();
    gateway
        .state
        .storage
        .record_chat_delivery_parts(
            q_b.id,
            "dev_dm",
            "local",
            "own",
            b_started,
            b_finished,
            swage_storage::ChatDeliveryStatus::Delivered,
            vec![101, 103],
        )
        .await
        .unwrap();

    // Reply "allow" sent as message 102 (between B's part 1 = 101 and part 2 = 103),
    // processed after B has already finished as message 103: must NOT land on A.
    let between_parts = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        t0 + chrono::Duration::seconds(7),
        Some(t0 + chrono::Duration::seconds(3)),
        Some(102),
        None,
    )
    .await
    .unwrap();
    assert!(
        matches!(between_parts, Some(Reply::Notice(_))),
        "a reply sent between parts of a completed multipart delivery must not redirect to A"
    );
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(q_a.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );

    // Explicitly addressing B with message 102 (before B's final chunk 103) must
    // also refuse rather than accepting an answer sent before B finished.
    let b_code = gateway
        .state
        .storage
        .chat_code_of(q_b.id)
        .await
        .unwrap()
        .unwrap();
    let addressed_b = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        &format!("allow #{b_code}"),
        t0 + chrono::Duration::seconds(7),
        Some(t0 + chrono::Duration::seconds(3)),
        Some(102),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(addressed_b, Some(Reply::Notice(_))));
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(q_b.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );

    // Same overlap protection without message IDs (timestamp-only channel):
    // reply at t0 + 3s while B spanned t0 + 2s..t0 + 6s must not land on A.
    let between_by_time = answer_with_origin_meta(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        t0 + chrono::Duration::seconds(7),
        Some(t0 + chrono::Duration::seconds(3)),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(matches!(between_by_time, Some(Reply::Notice(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_provisional_delivery_record_skips_chat_send_and_keeps_question_open() {
    use axum::{Json, Router, routing::post};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    let mut gateway = started().await;
    let sent_chat_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_for_handler = Arc::clone(&sent_chat_ids);
    let next_id = Arc::new(std::sync::atomic::AtomicI64::new(500));
    let id_for_handler = Arc::clone(&next_id);

    let app = Router::new()
        .route(
            "/bottest-token/getMe",
            post(|| async {
                Json(json!({
                    "ok": true,
                    "result": { "id": 12345, "is_bot": true, "username": "swage_test_bot" }
                }))
            }),
        )
        .route(
            "/bottest-token/sendMessage",
            post(move |Json(body): Json<serde_json::Value>| {
                let sent_for_handler = Arc::clone(&sent_for_handler);
                let id_for_handler = Arc::clone(&id_for_handler);
                async move {
                    if let Some(chat_id) = body["chat_id"].as_str() {
                        sent_for_handler.lock().unwrap().push(chat_id.to_owned());
                    }
                    let msg_id = id_for_handler.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(json!({
                        "ok": true,
                        "result": { "message_id": msg_id }
                    }))
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = Arc::new(
        crate::telegram::TelegramClient::connect(crate::telegram::TelegramClientConfig {
            base_url: format!("http://{addr}"),
            token: "test-token".into(),
            request_timeout: std::time::Duration::from_secs(5),
        })
        .await
        .unwrap(),
    );
    let bot_id = client.bot_id().expect("mock bot_id");
    gateway.state.telegram = Some(client);

    // Link two Telegram chats to this session: one whose provisional delivery
    // write will fail, and a second chat that should still receive the card.
    let general = gateway.storage.general_scope().await.unwrap();
    for chat_id in ["chat-fail", "chat-ok"] {
        gateway
            .storage
            .upsert_channel_link(NewChannelLink {
                integration: "telegram".into(),
                account: bot_id.clone(),
                conversation: chat_id.into(),
                topic_id: general.id,
                agent_id: gateway.agent_id.clone(),
                session_id: Some(gateway.session_id),
                home_target: None,
            })
            .await
            .unwrap();
    }

    // Force the provisional insert into `approval_chat_deliveries` to fail for
    // `chat-fail` BEFORE creating/delivering the question.
    gateway
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_chat_delivery_insert
                 BEFORE INSERT ON approval_chat_deliveries
                 WHEN NEW.conversation = 'chat-fail'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected provisional delivery failure');
                 END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let subject = QuestionSubject::for_resource(&Resource::here(ResourceItem::Administrator));
    let question = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject.offered_scopes(&place),
            alternatives: Vec::new(),
            subject,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow administrator rights?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap();

    tell(&gateway.state, &question).await;
    server.abort();

    let sent = sent_chat_ids.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|id| id == "chat-fail"),
        "a question whose provisional delivery record failed must not be sent to that chat: {sent:?}"
    );
    assert!(
        sent.iter().any(|id| id == "chat-ok"),
        "tell must still move on and deliver to the next chat: {sent:?}"
    );
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(question.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending,
        "the question must remain open in Swage"
    );
    let fail_records = gateway
        .state
        .storage
        .chat_delivery_records_for("telegram", &bot_id, "chat-fail")
        .await
        .unwrap();
    assert!(fail_records.is_empty());
    let ok_records = gateway
        .state
        .storage
        .chat_delivery_records_for("telegram", &bot_id, "chat-ok")
        .await
        .unwrap();
    assert_eq!(ok_records.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn bare_allow_never_passes_over_closed_later_question_past_ten_seconds_unless_answered_in_chat()
 {
    use chrono::Duration;
    use swage_storage::model::SessionQuestionDecision;

    // 1. Withdrawal, expiry, and an answer given in Swage — each well past 10s
    //    — must still block a bare "allow" from landing on an earlier open
    //    question, say that the later question is closed, and name the open
    //    question with its number.
    for closure in ["withdrawn", "expired", "answered_in_swage"] {
        let gateway = started().await;
        let own = linked(
            &gateway,
            &format!("own-{closure}"),
            Some(gateway.session_id),
        )
        .await;
        let first = put(&gateway).await;
        let second = put(&gateway).await;

        let first_code = gateway
            .state
            .storage
            .chat_code_of(first.id)
            .await
            .unwrap()
            .unwrap();
        let second_code = gateway
            .state
            .storage
            .chat_code_of(second.id)
            .await
            .unwrap()
            .unwrap();

        match closure {
            "withdrawn" => {
                gateway
                    .state
                    .storage
                    .withdraw_session_question(gateway.session_id, second.id, "schedule edited")
                    .await
                    .unwrap();
            }
            "expired" => {
                let past = Utc::now() - Duration::seconds(60);
                gateway
                    .state
                    .storage
                    .set_approval_deadline(second.id, Some(past))
                    .await
                    .unwrap();
            }
            "answered_in_swage" => {
                gateway
                    .state
                    .storage
                    .decide_session_question(
                        gateway.session_id,
                        second.id,
                        SessionQuestionDecision::Allow {
                            scope: AnswerScope::Once,
                            alternative: None,
                            remember: Vec::new(),
                            reason: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }

        // Reply well past the 10-second JUST_NOW window.
        let reply_time = Utc::now() + Duration::seconds(60);
        let given = answer(
            &gateway.state,
            &own,
            gateway.session_id,
            "allow",
            reply_time,
        )
        .await
        .unwrap()
        .unwrap();
        match given {
            Reply::Notice(notice) => {
                assert!(
                    notice.contains(&format!("#{second_code}"))
                        && notice.contains("already closed"),
                    "{closure}: notice must state #{second_code} is closed: {notice}"
                );
                assert!(
                    notice.contains(&format!("#{first_code}")),
                    "{closure}: notice must name still-open #{first_code}: {notice}"
                );
            }
            Reply::Answer(_) => {
                panic!(
                    "{closure}: bare allow past 10s must not answer earlier question #{first_code}"
                );
            }
        }
        assert_eq!(
            gateway
                .state
                .storage
                .get_approval(first.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ApprovalState::Pending,
            "{closure}: earlier question must remain pending"
        );
    }

    // 2. Answering the later question FROM THIS CHAT still blocks within 10s,
    //    but once past 10s it no longer stands in the way of the earlier open
    //    question.
    let gateway = started().await;
    let own = linked(&gateway, "own-chat", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;
    let second_code = gateway
        .state
        .storage
        .chat_code_of(second.id)
        .await
        .unwrap()
        .unwrap();

    let answer_time = Utc::now() + Duration::seconds(1);
    let reply_second = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        &format!("allow #{second_code}"),
        answer_time,
    )
    .await
    .unwrap()
    .unwrap();
    let _ = reply_second
        .give_discarding(&gateway.state, None)
        .await
        .unwrap();

    // Inside 10 seconds: still blocked by JUST_NOW.
    let too_soon = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        answer_time + Duration::seconds(2),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(too_soon, Reply::Notice(_)),
        "within 10s of chat answer, bare allow must still ask which question"
    );
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(first.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );

    // Well past 10 seconds: now bare "allow" answers the earlier open question.
    let later = answer(
        &gateway.state,
        &own,
        gateway.session_id,
        "allow",
        answer_time + Duration::seconds(60),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(later, Reply::Answer(_)),
        "past 10s of an answer given in this chat, bare allow must answer the earlier open question"
    );
    let _ = later.give_discarding(&gateway.state, None).await.unwrap();
    assert_eq!(
        gateway
            .state
            .storage
            .get_approval(first.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Approved
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn bare_allow_reaches_only_an_open_question_with_no_later_closure_elsewhere() {
    let gateway = started().await;
    let chat = linked(&gateway, "own", Some(gateway.session_id)).await;
    let first = put(&gateway).await;
    let second = put(&gateway).await;
    let third = put(&gateway).await;
    gateway
        .state
        .storage
        .withdraw_session_question(gateway.session_id, second.id, "changed")
        .await
        .unwrap();
    let code = gateway
        .state
        .storage
        .chat_code_of(third.id)
        .await
        .unwrap()
        .unwrap();
    reply(&gateway, &format!("allow #{code}")).await;
    let [open] = gateway.waiting().await.try_into().unwrap();
    assert_eq!(open.id, first.id);

    let later = Utc::now() + chrono::Duration::minutes(1);
    let response = answer(&gateway.state, &chat, gateway.session_id, "allow", later)
        .await
        .unwrap()
        .unwrap()
        .give_discarding(&gateway.state, None)
        .await
        .unwrap();
    assert_eq!(gateway.waiting().await.len(), 1, "{response}");
    assert!(response.contains("Which question"), "{response}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_telegram_replies_are_for_the_agent_even_beside_a_question() {
    let gateway = started().await;
    let chat = linked(&gateway, "own", Some(gateway.session_id)).await;
    let question = put(&gateway).await;
    for words in [
        "undo that",
        "keep it",
        "approved",
        "allow it",
        "reject it",
        "yes",
        "no",
    ] {
        let reply = answer_with_origin_meta(
            &gateway.state,
            &chat,
            gateway.session_id,
            words,
            Utc::now(),
            None,
            Some(12),
            Some(11),
        )
        .await
        .unwrap();
        assert!(reply.is_none(), "{words} should reach the agent");
    }
    assert_eq!(gateway.waiting().await[0].id, question.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_answering_chat_cannot_leave_a_decision_from_elsewhere() {
    use crate::channel_gateway::drain_channel_queue_checked;
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    linked(&gateway, "other", Some(gateway.session_id)).await;
    let question = put(&gateway).await;
    sent(&gateway, "allow").await;
    gateway
        .storage
        .with_conn(|conn| {
            conn.execute_batch(
        "CREATE TRIGGER interrupt_answer BEFORE UPDATE OF answered_here ON approval_chat_deliveries
         BEGIN SELECT RAISE(ABORT, 'interrupted'); END;"
    )
        })
        .await
        .unwrap();
    let _ = drain_channel_queue_checked(&gateway.state).await;
    assert_eq!(gateway.waiting().await.len(), 1);
    assert_eq!(
        gateway
            .state
            .storage
            .list_pending_channel_messages()
            .await
            .unwrap()
            .len(),
        1
    );
    gateway
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER interrupt_answer"))
        .await
        .unwrap();
    drain_channel_queue_checked(&gateway.state).await.unwrap();
    assert!(gateway.waiting().await.is_empty());
    for chat in ["own", "other"] {
        let records = gateway
            .state
            .storage
            .chat_delivery_records_for("dev_dm", "local", chat)
            .await
            .unwrap();
        assert_eq!(records[0].question.id, question.id);
        assert_eq!(records[0].answered_here, chat == "own");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_folder_answer_in_chat_names_the_turn_it_starts() {
    let gateway = started().await;
    linked(&gateway, "own", Some(gateway.session_id)).await;
    let (id, _) = gateway
        .waits_in_a_turn(QuestionSubject::for_resource(
            &"folder:/srv/notes".parse().unwrap(),
        ))
        .await;
    let state = &gateway.state;
    let turn = state
        .storage
        .get_approval(id)
        .await
        .unwrap()
        .unwrap()
        .owner
        .turn_id()
        .unwrap();
    crate::question::waiting::let_go(state, gateway.session_id, turn)
        .await
        .unwrap();
    let [left] = gateway.waiting().await.try_into().unwrap();
    crate::question::waiting::put(state, &left).await;
    let asked = text_of(state, &left).await;
    let confirmed = reply(&gateway, "allow just this once").await;
    assert!(confirmed.starts_with("Allowed"), "{confirmed}");
    for words in [asked, confirmed] {
        assert!(words.contains("turn your answer starts"), "{words}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_place_without_a_resumable_turn_never_promises_one_in_chat() {
    let gateway = started().await;
    let mut question = put(&gateway).await;
    question.subject = QuestionSubject::for_resource(&"folder:/srv/notes".parse().unwrap());
    question.prompt = "Allow access to the notes?".into();
    question.offered = vec![AnswerScope::Once, AnswerScope::Agent];
    for (asked, hook) in [(None, None), (Some(Uuid::new_v4()), Some("check"))] {
        question.place.as_mut().unwrap().turn_id = asked;
        question.hook_name = hook.map(str::to_owned);
        let shown = text_of(&gateway.state, &question).await;
        let summary = crate::handlers::approvals::summary(question.clone());
        assert!(summary.once_duration.is_none());
        let confirmed = taken(&Answered {
            question: question.clone(),
            scope: AnswerScope::Once,
            allowed: true,
            alternative: None,
            keep_change_undone: None,
        });
        for words in [shown, confirmed] {
            assert!(words.contains("for this one time"), "{words}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_and_both_web_views_describe_the_same_one_time_permission() {
    let gateway = started().await;
    let mut question = put(&gateway).await;
    question.place.as_mut().unwrap().turn_id = Some(Uuid::new_v4());
    question.prompt = "Allow access?".into();
    for name in ["folder:/notes", "site:example.org", "service:/run/x.sock"] {
        let mut resource: Resource = name.parse().unwrap();
        for machine in [None, Some("desk".to_owned())] {
            resource.machine = machine;
            question.subject = QuestionSubject::for_resource(&resource);
            for hook in [None, Some("check".to_owned())] {
                question.hook_name = hook;
                let opens = resource.machine.is_none() && question.hook_name.is_none();
                let expected = if opens {
                    json!("resumed_turn")
                } else {
                    json!(null)
                };
                for offered in [
                    vec![AnswerScope::Once],
                    vec![AnswerScope::Schedule, AnswerScope::Once],
                ] {
                    question.offered = offered;
                    let event = crate::question::waiting::as_event(&question);
                    let summary = crate::handlers::approvals::summary(question.clone());
                    for shown in [json!(event), json!(summary)] {
                        assert_eq!(shown["once_duration"], expected, "{shown}");
                    }
                    let words = text_of(&gateway.state, &question).await;
                    assert_eq!(
                        words.contains("turn your answer starts"),
                        opens,
                        "{name}: {words}"
                    );
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_reopened_on_the_original_call_describes_the_new_turn() {
    let gateway = started().await;
    let mut question = put(&gateway).await;
    let turn = Uuid::new_v4();
    question.owner = QuestionOwner::Turn(turn);
    question.place.as_mut().unwrap().turn_id = Some(turn);
    question.subject = QuestionSubject::for_resource(&"folder:/notes".parse().unwrap());
    for (state, duration) in [
        (ApprovalState::Pending, OnceDuration::Turn),
        (ApprovalState::Rejected, OnceDuration::ResumedTurn),
        (ApprovalState::Expired, OnceDuration::ResumedTurn),
    ] {
        question.state = state;
        let summary = crate::handlers::approvals::summary(question.clone());
        assert_eq!(summary.once_duration, Some(duration));
    }
}
