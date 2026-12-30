//! A question a run in another topic is waiting on, answered by an agent
//! standing in for the person.

use serde_json::{Value, json};
use swage_storage::{
    NewTopic, NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowRunHold, WorkflowRunRecord,
};
use uuid::Uuid;

use super::super::tests::{
    CALLING_TURN, context, persons_conversation, put_to_the_person, resource_tool,
    sqlite_state_with_session, started_conversation,
};
use crate::state::AppState;

/// A run in a topic of its own, dispatched by `session` where one did.
async fn run_elsewhere(state: &AppState, session: Option<Uuid>) -> WorkflowRunRecord {
    let slug = format!("topic-{}", Uuid::new_v4());
    let topic = state
        .topic_store
        .create(NewTopic {
            name: slug.clone(),
            slug: slug.parse().expect("a slug"),
        })
        .await
        .expect("a topic");
    let run = state
        .storage
        .create_workflow_run(NewWorkflowRun {
            dispatching_session_id: session,
            args: json!({"question": "Which birds sing at night?"}),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("a run");
    crate::work_behind::keep_as_dispatched(state, &run).await;
    run
}

/// A decision `run` is waiting on.
async fn open_hold(state: &AppState, run: &WorkflowRunRecord) -> Uuid {
    let request = json!({"content": "Ship it?"});
    let entry = state
        .storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "hold".into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("the hold's journal entry");
    state
        .storage
        .create_workflow_run_hold(NewWorkflowRunHold {
            run_id: run.id,
            journal_entry_id: entry.id,
            content: "Ship it?".into(),
            verdicts: vec!["ship".into(), "wait".into()],
        })
        .await
        .expect("an open hold")
        .id
}

fn answer(run: &WorkflowRunRecord, hold: Uuid, verdict: &str) -> Value {
    json!({"operation": "answer_workflow_run_hold", "path": {"id": run.id},
           "body": {"hold_id": hold, "verdict": verdict}})
}

fn event(run: &WorkflowRunRecord) -> Value {
    json!({"operation": "post_workflow_run_event", "path": {"id": run.id},
           "body": {"kind": "decision.answer", "payload": {"verdict": "accept"}}})
}

/// The acts recorded against `run` as an agent's in the person's place.
async fn stood_in(state: &AppState, run: &WorkflowRunRecord) -> Vec<swage_storage::AuditEvent> {
    state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("workflow_run".into()),
            entity_id: Some(run.id.to_string()),
            event_kind: Some(crate::stand_in::EVENT_KIND.into()),
            ..Default::default()
        })
        .await
        .expect("the run's record")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_answers_a_run_in_another_topic_and_it_is_recorded_as_the_agents() {
    let (state, session_id) = sqlite_state_with_session().await;
    let other = persons_conversation(&state).await;
    let run = run_elsewhere(&state, Some(other)).await;
    let hold = open_hold(&state, &run).await;
    let tool = resource_tool("workflow_question");
    let context = context(&state, session_id);

    tool.execute(event(&run), &context)
        .await
        .expect("the event is posted");
    let events = state
        .storage
        .list_workflow_run_events(run.id)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source_surface, "agent");
    assert_eq!(events[0].source_agent_id.as_deref(), Some("gateway"));
    assert_eq!(events[0].source_session_id, Some(session_id));
    assert_eq!(events[0].source_turn_id, Some(CALLING_TURN));

    tool.execute(answer(&run, hold, "maybe"), &context)
        .await
        .expect_err("not one of the hold's verdicts");
    let mut approved = answer(&run, hold, "ship");
    approved["body"]["note"] = json!("Approved by the owner");
    let answered = tool
        .execute(approved, &context)
        .await
        .expect("the hold is answered");
    assert_eq!(answered["hold"]["verdict"], "ship");
    assert_eq!(answered["hold"]["note"], "Approved by the owner");
    assert_eq!(answered["hold"]["answered_by"]["surface"], "agent");
    assert_eq!(
        answered["hold"]["answered_by"]["session_id"],
        json!(session_id)
    );

    // The run and its answers outlast the conversation that started it, and
    // so does the account of who answered.
    state.storage.delete_session(other).await.unwrap();
    let acts = stood_in(&state, &run).await;
    assert_eq!(acts.len(), 2, "{acts:?}");
    for action in ["post_workflow_run_event", "answer_workflow_run_hold"] {
        let act = acts
            .iter()
            .find(|act| act.metadata["action"] == action)
            .expect("each answer is recorded");
        assert_eq!(
            act.metadata["detail"]["dispatching_session_id"],
            json!(other)
        );
        assert_eq!(act.metadata["agent_id"], "gateway");
        assert_eq!(act.metadata["agent_session_id"], json!(session_id));
        assert_eq!(act.metadata["agent_turn_id"], json!(CALLING_TURN));
        assert_eq!(act.metadata["source"], "workflow_question");
        for session in [other, session_id] {
            let found = state
                .storage
                .list_audit_events_filtered(swage_storage::AuditEventFilter {
                    involving_session: Some(session),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert!(
                found.iter().any(|event| event.id == act.id),
                "{action} is found from both conversations"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_answer_a_run_its_own_work_started() {
    let (state, session_id) = sqlite_state_with_session().await;
    let run = run_elsewhere(&state, Some(session_id)).await;
    let hold = open_hold(&state, &run).await;
    let tool = resource_tool("workflow_question");
    let context = context(&state, session_id);

    for call in [event(&run), answer(&run, hold, "ship")] {
        let error = tool
            .execute(call, &context)
            .await
            .expect_err("its own run's question is the person's");
        assert!(
            error.to_string().contains("belongs to your own work"),
            "{error}"
        );
    }
    assert!(
        state
            .storage
            .list_workflow_run_events(run.id)
            .await
            .unwrap()
            .is_empty()
    );
    let held = state.storage.get_workflow_run_hold(hold).await.unwrap();
    assert_eq!(held.expect("the hold").state, "open");
    assert!(stood_in(&state, &run).await.is_empty());
}

/// Opened either way an agent can open one, and whether the conversation
/// or an agent it delegated to dispatched the run.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_cannot_answer_a_run_from_a_conversation_it_opened() {
    let (state, session_id) = sqlite_state_with_session().await;
    let in_general = started_conversation(&state, session_id).await;
    let topic = run_elsewhere(&state, None).await.topic_id;
    let context = context(&state, session_id);
    let in_topic: Uuid = resource_tool("conversation")
        .execute(
            json!({"operation": "create_topic_session", "path": {"topic_id": topic},
                   "body": {"effort": "low"}}),
            &context,
        )
        .await
        .expect("a conversation is started in the topic")["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("an id");
    let delegated = state
        .storage
        .create_session(swage_storage::NewSession {
            origin: swage_storage::SessionOrigin::Delegation {
                parent_session_id: in_topic,
            },
            ..swage_storage::fixtures::new_session(topic)
        })
        .await
        .expect("a delegated session")
        .id;

    for dispatching in [in_general, in_topic, delegated] {
        let run = run_elsewhere(&state, Some(dispatching)).await;
        let hold = open_hold(&state, &run).await;
        for call in [event(&run), answer(&run, hold, "ship")] {
            let error = resource_tool("workflow_question")
                .execute(call, &context)
                .await
                .expect_err("the run is its own work's");
            assert!(
                error.to_string().contains("belongs to your own work"),
                "{error}"
            );
        }
        assert!(stood_in(&state, &run).await.is_empty());
    }
}

/// A conversation opened by one the agent opened, once the one between is
/// deleted: its run and its questions are still the agent's work.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_conversation_between_leaves_the_work_the_agents() {
    let (state, session_id) = sqlite_state_with_session().await;
    let between = started_conversation(&state, session_id).await;
    let last = started_conversation(&state, between).await;
    let run = run_elsewhere(&state, Some(last)).await;
    let hold = open_hold(&state, &run).await;
    let stranger = persons_conversation(&state).await;
    state.storage.delete_session(between).await.unwrap();
    let after = run_elsewhere(&state, Some(last)).await;

    for call in [event(&run), answer(&run, hold, "ship"), event(&after)] {
        let error = resource_tool("workflow_question")
            .execute(call, &context(&state, session_id))
            .await
            .expect_err("the run is its own work's");
        assert!(
            error.to_string().contains("belongs to your own work"),
            "{error}"
        );
    }
    resource_tool("workflow_question")
        .execute(answer(&run, hold, "ship"), &context(&state, stranger))
        .await
        .expect("a stranger's run is answered");
}

/// The run a call names is the one weighed as the agent's own work or not,
/// so a decision is answered only through the run that raised it.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_is_not_answered_through_another_run() {
    let (state, session_id) = sqlite_state_with_session().await;
    let own = run_elsewhere(&state, Some(session_id)).await;
    let hold = open_hold(&state, &own).await;
    let other = run_elsewhere(&state, None).await;

    let error = resource_tool("workflow_question")
        .execute(answer(&other, hold, "ship"), &context(&state, session_id))
        .await
        .expect_err("the named run raised no such decision");
    assert!(error.to_string().contains("not found"), "{error}");
    let held = state.storage.get_workflow_run_hold(hold).await.unwrap();
    assert_eq!(held.expect("the hold").state, "open");
}

/// The person's yes to such a call would count for nothing, so they are
/// never asked for it.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_asked_to_allow_an_answer_to_the_agents_own_run() {
    let (state, session_id) = sqlite_state_with_session().await;
    let own = run_elsewhere(&state, Some(session_id)).await;
    let own_hold = open_hold(&state, &own).await;
    for call in [event(&own), answer(&own, own_hold, "ship")] {
        let refused = put_to_the_person(&state, session_id, "workflow_question", call)
            .await
            .expect_err("the run is its own work's");
        assert!(refused.contains("belongs to your own work"), "{refused}");
    }

    let other = persons_conversation(&state).await;
    let run = run_elsewhere(&state, Some(other)).await;
    let hold = open_hold(&state, &run).await;
    put_to_the_person(&state, session_id, "workflow_question", event(&run))
        .await
        .expect("the person is asked about another's run");
    let told = put_to_the_person(
        &state,
        session_id,
        "workflow_question",
        answer(&run, hold, "ship"),
    )
    .await
    .expect("the person is asked about another's run")
    .expect("and told what it answers");
    assert!(told.contains("Ship it?"), "{told}");
    assert!(told.contains("Which birds sing at night?"), "{told}");
}

/// A question answered by an event that repeats the nonce `triage-1`.
async fn asked_by_event(state: &AppState, run: &WorkflowRunRecord, options: &[&str]) {
    let entry = journal_entry(state, run, 2, "event", json!({})).await;
    state
        .storage
        .complete_workflow_journal_entry(entry, Value::Null)
        .await
        .expect("the question is posted");
    state
        .storage
        .create_workflow_run_event(swage_storage::NewWorkflowRunEvent {
            run_id: run.id,
            journal_entry_id: entry,
            kind: "decision.needed".into(),
            payload: json!({"nonce": "triage-1", "content": "Land it?",
                            "options": options}),
            source_surface: "script".into(),
            source_agent_id: None,
            source_session_id: None,
            source_turn_id: None,
        })
        .await
        .expect("a question asked by event");
}

async fn journal_entry(
    state: &AppState,
    run: &WorkflowRunRecord,
    seq: u64,
    kind: &str,
    request: Value,
) -> Uuid {
    state
        .storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq,
            kind: kind.into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("a journal entry")
        .id
}

fn sent(run: &WorkflowRunRecord, kind: &str, payload: Value) -> Value {
    json!({"operation": "post_workflow_run_event", "path": {"id": run.id},
           "body": {"kind": kind, "payload": payload}})
}

/// What the person asked to allow `call` is told beneath the question.
async fn told(state: &AppState, session_id: Uuid, call: Value) -> String {
    put_to_the_person(state, session_id, "workflow_question", call)
        .await
        .expect("the person is asked")
        .expect("and told what the call does")
}

/// The person allows an answer for what the run asked. An event the run's
/// script would not take as that answer is not presented as one, whatever
/// it repeats of the question.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_event_the_run_takes_as_the_answer_is_called_one() {
    let (state, session_id) = sqlite_state_with_session().await;
    let other = persons_conversation(&state).await;
    let run = run_elsewhere(&state, Some(other)).await;
    asked_by_event(&state, &run, &["land", "park"]).await;
    journal_entry(
        &state,
        &run,
        3,
        "await_event",
        json!({"kinds": ["decision.answer"]}),
    )
    .await;

    let answer = sent(
        &run,
        "decision.answer",
        json!({"nonce": "triage-1", "verdict": "land", "note": "Go on"}),
    );
    assert!(told(&state, session_id, answer).await.contains("Land it?"));

    for (kind, payload) in [
        // Another kind of event that happens to carry the nonce.
        (
            "report.ready",
            json!({"nonce": "triage-1", "verdict": "land"}),
        ),
        // An answer the question does not offer, which the script passes over.
        (
            "decision.answer",
            json!({"nonce": "triage-1", "verdict": "ship"}),
        ),
        (
            "decision.answer",
            json!({"nonce": "triage-1", "verdict": "land", "note": 7}),
        ),
        (
            "decision.answer",
            json!({"nonce": "another", "verdict": "land"}),
        ),
    ] {
        let told = told(&state, session_id, sent(&run, kind, payload.clone())).await;
        assert!(
            !told.contains("Land it?"),
            "{kind} {payload} is no answer: {told}"
        );
        assert!(told.contains(kind), "{told}");
        assert!(told.contains("Which birds sing at night?"), "{told}");
    }
}

/// An event goes to a run whether or not the run is waiting for one of its
/// kind, and the person is told which.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_is_told_whether_the_run_is_waiting_for_an_event() {
    let (state, session_id) = sqlite_state_with_session().await;
    let other = persons_conversation(&state).await;
    let run = run_elsewhere(&state, Some(other)).await;
    let report = sent(&run, "report.ready", json!({"pages": 3}));

    let unawaited = told(&state, session_id, report.clone()).await;
    journal_entry(
        &state,
        &run,
        1,
        "await_event",
        json!({"kinds": ["report.ready", "report.failed"]}),
    )
    .await;
    let awaited = told(&state, session_id, report).await;

    assert!(unawaited.contains("not waiting"), "{unawaited}");
    assert!(!awaited.contains("not waiting"), "{awaited}");
    for told in [&unawaited, &awaited] {
        assert!(told.contains("report.ready"), "{told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn joined_answers_across_topics_wait_for_a_fresh_yes_and_name_the_answerer() {
    for verdict in ["land", " land", "Approve release ", " ", ""] {
        answer_across_topics(verdict).await;
    }
}

async fn answer_across_topics(verdict: &str) {
    use crate::tool::{
        Tool, ToolDispatcher,
        workflows::{CONTROL, INSPECT},
    };
    use std::sync::Arc;
    use swage_tool::permission::PermissionConfig;

    let (state, session) = sqlite_state_with_session().await;
    let other = persons_conversation(&state).await;
    let run = run_elsewhere(&state, Some(other)).await;
    open_hold(&state, &run).await;
    asked_by_event(&state, &run, &[verdict, "park"]).await;
    let all = ToolDispatcher::allow_all([Arc::new(INSPECT) as Arc<dyn Tool>, Arc::new(CONTROL)]);
    let dispatcher = Arc::new(ToolDispatcher::new(
        all.registry().clone(),
        PermissionConfig {
            allow: vec!["*".into(), "workflow".into(), "workflow_question".into()],
            ..Default::default()
        },
        Arc::default(),
        Default::default(),
        Arc::default(),
        false,
    ));
    let ctx = context(&state, session).with_session_dispatcher(Some(dispatcher.clone()));
    // A hook may ask about the former name before dispatch adapts it.
    let legacy = event(&run);
    let subject = dispatcher.approval_subject("workflow_question", &legacy);
    assert!(dispatcher.asks_each_time(&subject, "workflow_question", &legacy));
    assert_eq!(
        subject,
        swage_protocol::client::question::QuestionSubject::ToolCall {
            tool: "workflow_question".into(),
            action: Some("post_workflow_run_event".into())
        }
    );
    assert!(
        dispatcher
            .dispatch(
                "workflow_inspect",
                json!({"run_id":run.id}),
                &ctx,
                "gateway"
            )
            .await
            .is_err()
    );
    let detail = dispatcher
        .dispatch(
            "workflow_inspect",
            json!({"run_id":run.id,"any_topic":true}),
            &ctx,
            "gateway",
        )
        .await
        .unwrap()
        .result;
    let questions = detail["runs"][0]["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 2);
    for question in questions {
        assert_eq!(question["may_answer"], "for_person");
        let mut answer = json!({"action":"answer","question_id":question["question_id"],"verdict":question["verdicts"][0]});
        assert!(
            dispatcher
                .dispatch("workflow_control", answer.clone(), &ctx, "gateway")
                .await
                .is_err()
        );
        answer["for_person"] = json!(true);
        let swage_core::ToolError::RequiresApproval { call } = dispatcher
            .dispatch("workflow_control", answer, &ctx, "gateway")
            .await
            .unwrap_err()
        else {
            panic!("a fresh yes is required")
        };
        assert!(dispatcher.asks_each_time(&call.subject, &call.name, &call.arguments));
        let note = dispatcher
            .approval_note(&call.name, &call.arguments, &ctx)
            .await
            .unwrap();
        assert!(note.contains(question["asks"].as_str().unwrap()), "{note}");
        let result = dispatcher
            .dispatch_approved(&call.name, call.arguments, &ctx, "gateway")
            .await
            .unwrap()
            .result;
        assert_eq!(result["answered"], true);
    }
    // A script can be cut off between claiming the event and recording
    // the await as complete. Replaying the approved answer must not put
    // a second one on the queue in that interval.
    let reply = state
        .storage
        .list_workflow_run_events(run.id)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "decision.answer")
        .unwrap();
    assert_eq!(reply.payload["verdict"], verdict);
    journal_entry(
        &state,
        &run,
        3,
        "await_event",
        json!({"kinds":["decision.answer"]}),
    )
    .await;
    assert!(
        state
            .storage
            .mark_workflow_run_event_delivered(run.id, reply.seq, 3)
            .await
            .unwrap()
    );
    let event_question = questions.iter().find(|q| q["asks"] == "Land it?").unwrap();
    let again = json!({"action":"answer","question_id":event_question["question_id"],
        "for_person":true,"verdict":"park"});
    assert!(
        dispatcher
            .dispatch_approved("workflow_control", again, &ctx, "gateway")
            .await
            .is_err()
    );
    let acts = stood_in(&state, &run).await;
    assert_eq!(acts.len(), 2);
    assert!(
        acts.iter()
            .all(|a| a.metadata["source"] == "workflow_question")
    );
}
