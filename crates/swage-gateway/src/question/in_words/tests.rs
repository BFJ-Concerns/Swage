use serde_json::{Value, json};
use swage_protocol::client::question::{QuestionOwner, QuestionPlace};
use swage_storage::fixtures::append_message;
use swage_storage::{ApprovalState, NewApprovalRequest};

use super::*;
use crate::question::fixture::{Fixture, started};

#[test]
fn a_message_that_only_says_yes_or_no_is_an_answer() {
    for (message, allows, scope, bare) in [
        ("Keep it.", true, None, false),
        ("Put it back!", false, None, false),
        ("Yes.", true, None, true),
        ("OK!", true, None, true),
        ("allow it", true, None, false),
        ("Approved", true, None, true),
        ("approve it", true, None, true),
        ("allowed", true, None, true),
        ("approve, always", true, Some(AnswerScope::Everywhere), true),
        ("Yes, always", true, Some(AnswerScope::Everywhere), true),
        (
            "yes, for this schedule.",
            true,
            Some(AnswerScope::Schedule),
            true,
        ),
        ("Allow just this once", true, Some(AnswerScope::Once), false),
        ("Yes for this agent", true, Some(AnswerScope::Agent), true),
        ("no", false, None, true),
        ("deny it", false, None, true),
        ("refuse", false, None, true),
        ("reject it", false, None, true),
        ("Don’t allow it", false, None, false),
        ("Do not allow", false, None, false),
    ] {
        let said = read(message).unwrap_or_else(|| panic!("{message}"));
        assert_eq!(
            (said.allows, said.scope, said.bare),
            (allows, scope, bare),
            "{message}"
        );
    }
}

#[test]
fn a_message_that_says_anything_more_is_the_agents() {
    for message in [
        "yes, and rename the file too",
        "no, use the other folder",
        "always",
        "allow me to explain",
        "allow any command for this agent",
        "allow any administrator command for this task or everywhere",
        "allow any administrator command for this chat?",
        "allow any administrator command for this chat except updates",
        "ok so what about the invoice",
        // Written for a skill, for somebody else, or as a question.
        "/approve",
        "/allow it",
        "yes?",
        "@allow",
        "#yes",
        "`yes`",
        "yes/no",
        "[allow]",
        "",
    ] {
        assert_eq!(read(message), None, "{message}");
    }
}

fn site(host: &str) -> QuestionSubject {
    QuestionSubject::Site { host: host.into() }
}

/// Leave a question about `host` with the conversation, for work in
/// `turn_id`, and say which it is.
async fn left(gateway: &Fixture, host: &str, turn_id: Option<Uuid>) -> Uuid {
    left_about(gateway, site(host), turn_id).await
}

async fn left_about(gateway: &Fixture, subject: QuestionSubject, turn_id: Option<Uuid>) -> Uuid {
    let place = QuestionPlace {
        turn_id,
        ..crate::question::question_place(&gateway.state, gateway.session_id)
            .await
            .unwrap()
    };
    gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: subject.alternatives(),
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: subject.offered_scopes(&place),
            subject,
            tool_name: Some("browser_navigate".into()),
            tool_arguments: Some(json!({})),
            hook_name: None,
            prompt: "Let the assistant do this?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
            place: Some(place),
        })
        .await
        .unwrap()
        .id
}

/// Send `content` as the page does, to the branch it is written in.
async fn sent(gateway: &Fixture, thread_id: Option<Uuid>, content: &str) -> Vec<Value> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let message = json!({"type": "send_message", "content": content, "thread_id": thread_id});
    crate::websocket::dispatch_client_message(
        &message.to_string(),
        &gateway.state,
        gateway.session_id,
        tx,
        std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(serde_json::to_value(event).unwrap());
    }
    events
}

async fn state_of(gateway: &Fixture, question: Uuid) -> ApprovalState {
    let question = gateway.state.storage.get_approval(question).await;
    question.unwrap().unwrap().state
}

async fn agent_says(gateway: &Fixture, thread_id: Uuid, content: &str) {
    let said = append_message(thread_id, swage_core::Role::Assistant, content);
    gateway.state.storage.append_message(said).await.unwrap();
}

fn administrator_command(destination: &str, command: &[&str]) -> QuestionSubject {
    QuestionSubject::Resource {
        resource: Resource::here(ResourceItem::AdministratorCommand {
            call: Box::new(swage_protocol::client::resource::AdministratorCommand {
                destination: Some(destination.into()),
                login: None,
                login_id: None,
                times_marked: None,
                command: command.iter().copied().map(String::from).collect(),
                script: None,
                digest: None,
            }),
        }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_explicit_wider_yes_remembers_other_commands() {
    use swage_protocol::client::question::RememberedFor;

    let gateway = started().await;
    let storage = &gateway.state.storage;
    let exact = administrator_command("desk", &["/usr/bin/id"]);
    let pending = left_about(&gateway, exact.clone(), None).await;
    for words in ["Keep it.", "Put it back!"] {
        assert!(
            answer(
                &gateway.state,
                gateway.session_id,
                None,
                words,
                Some(pending)
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(state_of(&gateway, pending).await, ApprovalState::Pending);
    }
    gateway.say("don't allow").await;
    for words in ["yes", "allow just this once"] {
        let question = left_about(&gateway, exact.clone(), None).await;
        sent(&gateway, None, words).await;
        assert_eq!(state_of(&gateway, question).await, ApprovalState::Approved);
        assert!(storage.every_remembered_answer().await.unwrap().is_empty());
    }

    left_about(&gateway, exact.clone(), None).await;
    sent(&gateway, None, "allow for this conversation").await;
    let kept = storage.every_remembered_answer().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].answer.subject, exact);

    left_about(&gateway, exact, None).await;
    sent(
        &gateway,
        None,
        "Yes, any administrator command for this agent.",
    )
    .await;
    let kept = storage.every_remembered_answer().await.unwrap();
    let agent = RememberedFor::Agent {
        agent_id: gateway.agent_id.clone(),
    };
    let wider = kept
        .iter()
        .find(|entry| entry.answer.remembered_for == agent)
        .unwrap();
    assert_eq!(wider.answer.subject, administrator_command("desk", &[]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wider_yes_needs_the_visible_question_and_an_offered_scope() {
    let gateway = started().await;
    let shown = left(&gateway, "example.org", None).await;
    let behind = left_about(
        &gateway,
        administrator_command("desk", &["/usr/bin/id"]),
        None,
    )
    .await;
    sent(&gateway, None, "allow any administrator command everywhere").await;
    assert_eq!(state_of(&gateway, shown).await, ApprovalState::Pending);
    assert_eq!(state_of(&gateway, behind).await, ApprovalState::Pending);
    gateway.say("don't allow").await;

    for words in [
        "allow any administrator command",
        "allow any administrator command just this once",
        "allow any administrator command for this schedule",
    ] {
        let events = sent(&gateway, None, words).await;
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "message_refused"),
            "{words}: {events:?}"
        );
        assert_eq!(state_of(&gateway, behind).await, ApprovalState::Pending);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wider_yes_cannot_supply_a_missing_choice_or_choose_another_login_or_machine() {
    let gateway = started().await;
    let exact = administrator_command("desk", &["/usr/bin/id"]);
    left_about(&gateway, exact, None).await;
    let [mut question] = gateway.waiting().await.try_into().unwrap();
    let mut with_login = administrator_command("desk", &[]);
    if let QuestionSubject::Resource { resource } = &mut with_login
        && let ResourceItem::AdministratorCommand { call } = &mut resource.item
    {
        call.login = Some("Office".into());
        call.login_id = Some(Uuid::new_v4());
    }
    let yes = read("allow any administrator command everywhere").unwrap();
    for choices in [
        vec![],
        vec![site("example.org")],
        vec![administrator_command("other", &[])],
        vec![with_login],
    ] {
        question.alternatives = choices;
        assert!(matches!(yes.to(&question), Some(Err(_))));
    }
}

/// A bare yes is said to whoever asked last where it is said: the agent in
/// the branch the person writes in, or Swage.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_yes_is_weighed_in_the_branch_it_is_said_in() {
    let gateway = started().await;
    let (main, branch) = gateway.branched().await;
    let question = left(&gateway, "example.org", None).await;
    agent_says(&gateway, branch, "Shall I rename the file?").await;
    sent(&gateway, Some(branch), "yes").await;
    assert_eq!(state_of(&gateway, question).await, ApprovalState::Pending);

    // Where nobody asked anything since, it is the question's.
    sent(&gateway, Some(main), "yes").await;
    assert_eq!(state_of(&gateway, question).await, ApprovalState::Approved);
}

/// The agent's own question waits for its answer whichever was put last.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_yes_goes_to_the_agent_whose_question_nobody_has_answered() {
    let gateway = started().await;
    let (main, _) = gateway.branched().await;
    agent_says(&gateway, main, "The report is ready. Shall I send it?").await;
    let question = left(&gateway, "example.org", None).await;
    sent(&gateway, Some(main), "yes").await;
    assert_eq!(state_of(&gateway, question).await, ApprovalState::Pending);
    sent(&gateway, Some(main), "allow").await;
    assert_eq!(state_of(&gateway, question).await, ApprovalState::Approved);
}

/// The agent has asked wherever in its reply it did so, and what it shows of
/// code or quotes from elsewhere is no question of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_yes_goes_to_an_agent_that_said_more_after_its_question() {
    let gateway = started().await;
    let (main, _) = gateway.branched().await;
    let question = left(&gateway, "example.org", None).await;
    for asked in [
        "Shall I send the report? I can wait.",
        "**Shall I send it?**\n\nIt is in the outbox.",
    ] {
        agent_says(&gateway, main, asked).await;
        sent(&gateway, Some(main), "yes").await;
        assert_eq!(
            state_of(&gateway, question).await,
            ApprovalState::Pending,
            "{asked}"
        );
    }
    agent_says(
        &gateway,
        main,
        "The page is https://example.org/?q=1 and asks:\n\n> Are you sure?\n\n\
         ```\nready ?\n```\nI have read it.",
    )
    .await;
    sent(&gateway, Some(main), "yes").await;
    assert_eq!(state_of(&gateway, question).await, ApprovalState::Approved);
}

/// A yes for whom the question before the person cannot be allowed for
/// answers no other question, and they are told what they can say.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_the_first_question_does_not_take_answers_no_other() {
    let gateway = started().await;
    let shown = left(&gateway, "example.org", None).await;
    let behind = left_about(
        &gateway,
        QuestionSubject::ToolCall {
            tool: "shell".into(),
            action: None,
        },
        None,
    )
    .await;
    let said = sent(&gateway, None, "allow just this once").await;
    for question in [shown, behind] {
        assert_eq!(state_of(&gateway, question).await, ApprovalState::Pending);
    }
    let told = said
        .iter()
        .find(|event| event["type"] == "message_refused")
        .unwrap_or_else(|| panic!("{said:?}"))
        .to_string();
    for part in ["just this once", "changed nothing", "for this conversation"] {
        assert!(told.contains(part), "{told}");
    }
    sent(&gateway, None, "allow for this conversation").await;
    assert_eq!(state_of(&gateway, shown).await, ApprovalState::Approved);
    assert_eq!(state_of(&gateway, behind).await, ApprovalState::Pending);
}

/// Asked to use a page themselves, the person has not done it by saying yes:
/// they are told where the page opens, and no other question takes the yes.
/// They can turn it down from anywhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_does_not_say_that_the_person_has_used_a_page() {
    let gateway = started().await;
    let subject = QuestionSubject::SignIn {
        site: "https://example.org".into(),
        session_id: gateway.session_id,
    };
    let sign_in = left_about(&gateway, subject, None).await;
    let behind = left(&gateway, "example.net", None).await;
    for yes in ["yes", "allow it"] {
        let said = sent(&gateway, None, yes).await;
        for question in [sign_in, behind] {
            assert_eq!(state_of(&gateway, question).await, ApprovalState::Pending);
        }
        let told = (said.iter())
            .find(|event| event["type"] == "message_refused")
            .unwrap_or_else(|| panic!("{said:?}"))
            .to_string();
        assert!(told.contains("Open the page"), "{told}");
    }
    sent(&gateway, None, "not now").await;
    assert_eq!(state_of(&gateway, sign_in).await, ApprovalState::Rejected);
    assert_eq!(state_of(&gateway, behind).await, ApprovalState::Pending);
}

/// A question that ran out as the answer to it was on its way was the one
/// meant, so the answer goes to no other.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_to_a_question_that_has_just_run_out_answers_no_other() {
    let gateway = started().await;
    let first = left(&gateway, "example.org", None).await;
    let second = left(&gateway, "example.net", None).await;
    gateway.runs_out_at(first, chrono::Utc::now()).await;
    let said = sent(&gateway, None, "allow").await;
    assert_eq!(state_of(&gateway, first).await, ApprovalState::Expired);
    assert_eq!(state_of(&gateway, second).await, ApprovalState::Pending);
    assert!(
        said.iter().any(|event| event["type"] == "message_refused"),
        "{said:?}"
    );
}

/// A message Swage could not take leaves everything as it was, the question
/// a turn waits on included.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_is_refused_lets_no_waiting_turn_go() {
    let gateway = started().await;
    let (question, _answer) = gateway.waits_in_a_turn(site("example.org")).await;
    let refused = sent(&gateway, Some(Uuid::new_v4()), "Use the other site").await;
    assert_eq!(refused[0]["type"], "message_refused", "{refused:?}");
    let question = gateway.state.storage.get_approval(question).await;
    let question = question.unwrap().unwrap();
    assert!(question.owner.turn_id().is_some(), "the turn still waits");
}

#[test]
fn single_quoted_words_are_not_taken_as_an_answer() {
    for quoted in [
        "'allow everywhere'",
        "'allow'",
        "‘allow’",
        "'yes'",
        "allow'",
        "'don't allow'",
    ] {
        assert_eq!(read(quoted), None, "{quoted}");
    }
    // Contractions inside a word still count.
    assert!(read("don't allow").is_some());
    assert!(read("don’t allow").is_some());
}

#[test]
fn unspaced_question_marks_after_paths_urls_or_before_assignments_are_recognised() {
    for question in [
        "Continue?I can wait.",
        "Continue?👍",
        "続けますか？①",
        "Continue?https://example.org",
        "Continue?https://example.org/?q=1",
        "Read /home/ben?I can wait.",
        "Should I open https://example.org?I can wait.",
        "Continue?A=1 is the default.",
        "Should I open https://example.org/doc?a=1?",
        "Should I open https://example.org/doc?a=1?I can wait.",
    ] {
        assert!(
            asks_something(question),
            "expected {question:?} to be recognised as asking a question"
        );
    }
    for non_question in [
        "See https://example.org/doc?a=1 and let me know.",
        "Open /search?q=1 when ready.",
        "Check index.html?x=2 next.",
        "Visit www.example.org?a=1&b=2#top now.",
        "See https://example.org/doc?a=1, okay.",
    ] {
        assert!(
            !asks_something(non_question),
            "expected URL/path query string {non_question:?} not to be treated as a question"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn non_latin_question_mark_in_agent_reply_claims_bare_yes() {
    for reply in [
        "続けてもいいですか？",
        "هل أستمر؟",
        "¿Continuamos?",
        "Read /home/ben?I can wait.",
        "Should I open https://example.org?I can wait.",
        "Continue?A=1 is the default.",
    ] {
        let gateway = started().await;
        let (main, _) = gateway.branched().await;
        let question = left(&gateway, "example.org", None).await;
        agent_says(&gateway, main, reply).await;
        sent(&gateway, Some(main), "yes").await;
        assert_eq!(
            state_of(&gateway, question).await,
            ApprovalState::Pending,
            "bare yes should go to agent after {reply:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unoffered_scope_changes_nothing_even_when_once_is_offered() {
    let gateway = started().await;
    let place = crate::question::question_place(&gateway.state, gateway.session_id)
        .await
        .unwrap();
    let question = gateway
        .state
        .storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: QuestionOwner::Session(gateway.session_id),
            agent_id: gateway.agent_id.clone(),
            offered: vec![AnswerScope::Once],
            subject: QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            },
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
        .unwrap()
        .id;

    let said = sent(&gateway, None, "allow for this topic").await;
    assert_eq!(state_of(&gateway, question).await, ApprovalState::Pending);
    assert!(
        said.iter().any(|event| event["type"] == "message_refused"),
        "{said:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_it_does_not_skip_over_a_permission_question_on_show() {
    let gateway = started().await;
    let front = left(&gateway, "example.org", None).await;
    let behind = left_about(
        &gateway,
        QuestionSubject::KeepChange {
            change: "the default model".into(),
        },
        None,
    )
    .await;

    sent(&gateway, None, "keep it").await;
    assert_eq!(state_of(&gateway, front).await, ApprovalState::Pending);
    assert_eq!(
        state_of(&gateway, behind).await,
        ApprovalState::Pending,
        "keep it must not skip past the front permission question"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn answering_approval_id_refuses_to_fall_through_when_shown_question_closed() {
    let gateway = started().await;
    let first = left(&gateway, "example.org", None).await;
    let second = left(&gateway, "example.net", None).await;

    // Another window settles `first` while the person still sees `first`.
    gateway
        .state
        .storage
        .decide_session_question(
            gateway.session_id,
            first,
            swage_storage::model::SessionQuestionDecision::Reject {
                reason: Some("elsewhere".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(state_of(&gateway, first).await, ApprovalState::Rejected);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let frame = json!({
        "type": "send_message",
        "content": "allow",
        "answering_approval_id": first,
    });
    crate::websocket::dispatch_client_message(
        &frame.to_string(),
        &gateway.state,
        gateway.session_id,
        tx,
        std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(serde_json::to_value(event).unwrap());
    }
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "message_refused"),
        "{events:?}"
    );
    assert_eq!(
        state_of(&gateway, second).await,
        ApprovalState::Pending,
        "second question must stay untouched"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_of_is_never_intercepted_as_a_spoken_answer() {
    let gateway = started().await;
    let open = left(&gateway, "example.org", None).await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let frame = json!({
        "type": "send_message",
        "content": "go ahead",
        "retry_of": Uuid::new_v4(),
    });
    crate::websocket::dispatch_client_message(
        &frame.to_string(),
        &gateway.state,
        gateway.session_id,
        tx,
        std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(serde_json::to_value(event).unwrap());
    }
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "message_answered"),
        "Try again must not answer an open question: {events:?}"
    );
    assert_eq!(state_of(&gateway, open).await, ApprovalState::Pending);
}

#[tokio::test(flavor = "multi_thread")]
async fn unspaced_mid_line_question_mark_claims_bare_yes_while_urls_do_not() {
    for reply in [
        "Continue?I can wait.",
        "続けてもいいですか？次へ",
        "Continue?👍",
        "続けますか？①",
        "Continue?https://example.org",
        "Continue?https://example.org/?q=1",
    ] {
        let gateway = started().await;
        let (main, _) = gateway.branched().await;
        let question = left(&gateway, "example.org", None).await;
        agent_says(&gateway, main, reply).await;
        sent(&gateway, Some(main), "yes").await;
        assert_eq!(
            state_of(&gateway, question).await,
            ApprovalState::Pending,
            "bare yes should go to agent after unspaced question mark in {reply:?}"
        );
    }

    for reply in [
        "See https://example.org/doc?a=1 and let me know.",
        "Open /search?q=1 when ready.",
        "Check index.html?x=2 next.",
    ] {
        let gateway = started().await;
        let (main, _) = gateway.branched().await;
        let question = left(&gateway, "example.org", None).await;
        agent_says(&gateway, main, reply).await;
        sent(&gateway, Some(main), "yes").await;
        assert_eq!(
            state_of(&gateway, question).await,
            ApprovalState::Approved,
            "bare yes should still answer the open question when only a URL query string has '?' in {reply:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_question_shown_never_answers_a_question_that_arrived_meanwhile() {
    let gateway = started().await;
    let open = left(&gateway, "example.org", None).await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let frame = json!({
        "type": "send_message",
        "content": "allow",
        "no_question_shown": true,
    });
    crate::websocket::dispatch_client_message(
        &frame.to_string(),
        &gateway.state,
        gateway.session_id,
        tx,
        std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::subscription::SubscriptionState::new(false),
        )),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(serde_json::to_value(event).unwrap());
    }
    assert!(
        !events
            .iter()
            .any(|event| event["type"] == "message_answered"),
        "a send recorded with no_question_shown must not answer a later question: {events:?}"
    );
    assert_eq!(state_of(&gateway, open).await, ApprovalState::Pending);
}

#[tokio::test(flavor = "multi_thread")]
async fn withdrawn_shown_approval_id_refuses_and_leaves_later_question_pending() {
    let gateway = started().await;
    let withdrawn = left(&gateway, "example.org", None).await;
    let second = left(&gateway, "example.net", None).await;
    gateway
        .state
        .storage
        .withdraw_session_question(gateway.session_id, withdrawn, "withdrawn")
        .await
        .unwrap();

    for shown_id in [withdrawn, Uuid::new_v4()] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let frame = json!({
            "type": "send_message",
            "content": "allow",
            "answering_approval_id": shown_id,
        });
        crate::websocket::dispatch_client_message(
            &frame.to_string(),
            &gateway.state,
            gateway.session_id,
            tx,
            std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(false),
            )),
        )
        .await;
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(serde_json::to_value(event).unwrap());
        }
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "message_refused"),
            "shown_id={shown_id}: {events:?}"
        );
        assert_eq!(state_of(&gateway, second).await, ApprovalState::Pending);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn steering_or_queueing_allow_never_answers_the_question_on_display() {
    for choice in [
        json!({"queue_only":true}),
        json!({"steer_turn_id":Uuid::new_v4()}),
    ] {
        let gateway = started().await;
        let open = left(&gateway, "example.org", None).await;
        let mut frame = json!({
            "type":"send_message", "content":"allow", "answering_approval_id":open,
        });
        frame
            .as_object_mut()
            .unwrap()
            .extend(choice.as_object().unwrap().clone());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::websocket::dispatch_client_message(
            &frame.to_string(),
            &gateway.state,
            gateway.session_id,
            tx,
            std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::subscription::SubscriptionState::new(false),
            )),
        )
        .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(state_of(&gateway, open).await, ApprovalState::Pending);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scoped_yes_never_approves_a_permission_beside_an_agents_question() {
    use swage_protocol::client::agent_question::QuestionWording;
    use swage_storage::agent_questions::{Change, Edit};

    let phrases = [
        "Yes, everywhere",
        "yes, always",
        "yes, just this once",
        "yes, this time",
        "yes, for this conversation",
        "ok for everyone",
        "do it once",
        "Approved",
        "approve",
        "approve it",
        "allowed",
        "approve, always",
        "approved for everyone",
        "deny",
        "refuse",
        "reject",
        "reject it",
    ];

    for closing in ["still open", "withdrawn", "answered in another window"] {
        let gateway = started().await;
        let open = left(&gateway, "example.org", None).await;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        let ask = Edit::Ask {
            wording: QuestionWording {
                question: "Do you approve this outline?".into(),
                suggestions: Vec::new(),
                multiple: false,
            },
            wait: true,
        };
        crate::agent_questions::ask(&gateway.state, turn, None, vec![ask])
            .await
            .unwrap()
            .unwrap();
        if closing == "withdrawn" {
            let withdraw = Change::Edit {
                turn,
                hold: false,
                minutes: None,
                route: Default::default(),
                edits: vec![Edit::Withdraw { number: 1 }],
            };
            assert!(
                gateway
                    .state
                    .storage
                    .change_agent_questions(withdraw)
                    .await
                    .unwrap()
                    .is_ok()
            );
        }
        if closing == "answered in another window" {
            crate::agent_questions::tests::answer_question(&gateway, turn, "The second one").await;
        }
        for shown in [Some(open), None] {
            for words in phrases {
                let err = answer(&gateway.state, gateway.session_id, None, words, shown)
                    .await
                    .err();
                assert!(err.is_some(), "{closing}, shown={shown:?}, words={words:?}");
                assert_eq!(
                    state_of(&gateway, open).await,
                    ApprovalState::Pending,
                    "{closing}, shown={shown:?}, words={words:?}"
                );
            }
        }
        let decided = answer(
            &gateway.state,
            gateway.session_id,
            None,
            "allow everywhere",
            Some(open),
        )
        .await
        .unwrap();
        assert!(decided.is_some(), "{closing}");
        assert_eq!(
            state_of(&gateway, open).await,
            ApprovalState::Approved,
            "{closing}"
        );
    }

    // With no agent question in play, "Approved" and "reject it" still answer
    // the permission directly.
    for (words, expected) in [
        ("Approved", ApprovalState::Approved),
        ("reject it", ApprovalState::Rejected),
    ] {
        let gateway = started().await;
        let open = left(&gateway, "example.org", None).await;
        assert!(
            answer(&gateway.state, gateway.session_id, None, words, Some(open))
                .await
                .unwrap()
                .is_some(),
            "{words}"
        );
        assert_eq!(state_of(&gateway, open).await, expected, "{words}");
    }

    // A prose question from the agent also claims a scoped yes without "allow".
    let gateway = started().await;
    let (main, _) = gateway.branched().await;
    let open = left(&gateway, "example.org", None).await;
    agent_says(&gateway, main, "Should I use British spelling everywhere?").await;
    for words in phrases {
        assert!(
            answer(&gateway.state, gateway.session_id, Some(main), words, None)
                .await
                .unwrap()
                .is_none(),
            "{words}"
        );
        assert_eq!(
            state_of(&gateway, open).await,
            ApprovalState::Pending,
            "{words}"
        );
    }
    assert!(
        answer(
            &gateway.state,
            gateway.session_id,
            Some(main),
            "allow everywhere",
            None,
        )
        .await
        .unwrap()
        .is_some()
    );
    assert_eq!(state_of(&gateway, open).await, ApprovalState::Approved);
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_it_beside_an_agents_question_changes_nothing() {
    use swage_protocol::client::agent_question::QuestionWording;
    use swage_storage::agent_questions::Edit;

    for answered in [false, true] {
        let gateway = started().await;
        let change = left_about(
            &gateway,
            QuestionSubject::KeepChange {
                change: "the default model".into(),
            },
            None,
        )
        .await;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        let ask = Edit::Ask {
            wording: QuestionWording {
                question: "Keep the old layout?".into(),
                suggestions: Vec::new(),
                multiple: false,
            },
            wait: true,
        };
        crate::agent_questions::ask(&gateway.state, turn, None, vec![ask])
            .await
            .unwrap()
            .unwrap();
        if answered {
            crate::agent_questions::tests::answer_question(&gateway, turn, "No").await;
        }
        for words in ["keep it", "put it back", "yes"] {
            for shown in [Some(change), None] {
                let told = answer(&gateway.state, gateway.session_id, None, words, shown).await;
                assert!(told.is_err(), "{words}, answered: {answered}");
                assert_eq!(state_of(&gateway, change).await, ApprovalState::Pending);
            }
        }
    }
}
