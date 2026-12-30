use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{WorkflowAttemptCause, WorkflowBudget, WorkflowCallUsage};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, SessionStore, SqliteStorage, Storage, ThreadState,
    ThreadStore, TopicStore, TurnState, TurnStore, WorkflowStore,
};
use swage_workflow::{AgentCallRequest, AgentCallResult, AgentSessionRef, journal_args_hash};
use uuid::Uuid;

use super::{resume_owed_workflow_runs, resume_run};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::start::source_hash;
use crate::workflow::test_support::{
    ScriptedRecordingProvider, dispatch_attempt, scripted_text_output, wait_for_run_state,
    wait_for_terminal, workflow_test_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_carried_run_resumes_from_its_recorded_inline_source() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let recorded_source = "return { resumed: true };";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            carrying_skill: Some("operator-proof".into()),
            source: Some(recorded_source.into()),
            source_hash: source_hash(recorded_source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt run");

    let Json(resumed) = resume_run(State(state.clone()), Path(run.id))
        .await
        .expect("resume carried run");
    wait_for_terminal(&state, resumed.id).await;
    let resumed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("resumed run");
    assert_eq!(
        resumed.final_output,
        Some(serde_json::json!({"resumed": true}))
    );
    assert_eq!(resumed.source.as_deref(), Some(recorded_source));
    assert_eq!(resumed.source_hash, source_hash(recorded_source));
    assert_eq!(resumed.carrying_skill.as_deref(), Some("operator-proof"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wake_pass_resumes_interrupted_and_due_parked_runs() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let make_run = |source: &str| NewWorkflowRun {
        source: Some(source.into()),
        source_hash: source_hash(source),
        ..swage_storage::fixtures::new_workflow_run(topic.id)
    };
    let interrupted = storage
        .create_workflow_run(make_run(r#"return "a-done""#))
        .await
        .expect("run a");
    storage
        .update_workflow_run_state(interrupted.id, "interrupted", None, None, None)
        .await
        .expect("interrupt");
    let due = storage
        .create_workflow_run(make_run(r#"return "b-woke""#))
        .await
        .expect("run b");
    storage
        .set_workflow_run_parked(due.id, chrono::Utc::now() - chrono::Duration::seconds(1))
        .await
        .expect("park due");
    let sleeping = storage
        .create_workflow_run(make_run(r#"return "c-later""#))
        .await
        .expect("run c");
    storage
        .set_workflow_run_parked(sleeping.id, chrono::Utc::now() + chrono::Duration::hours(1))
        .await
        .expect("park future");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let resumed = resume_owed_workflow_runs(&state).await;
    assert_eq!(resumed, 2, "the interrupted run and the due parked run");
    wait_for_terminal(&state, interrupted.id).await;
    wait_for_terminal(&state, due.id).await;
    let finished = storage
        .get_workflow_run(interrupted.id)
        .await
        .expect("get a")
        .expect("run a");
    assert_eq!(finished.state, "completed");
    assert_eq!(finished.final_output, Some(Value::String("a-done".into())));
    let woken = storage
        .get_workflow_run(due.id)
        .await
        .expect("get b")
        .expect("run b");
    assert_eq!(woken.state, "completed");
    assert_eq!(woken.final_output, Some(Value::String("b-woke".into())));
    assert!(
        woken.wake_at.is_none(),
        "leaving parked clears the due time"
    );
    let still_parked = storage
        .get_workflow_run(sleeping.id)
        .await
        .expect("get c")
        .expect("run c");
    assert_eq!(still_parked.state, "parked", "not due, not touched");
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_recovery_redrives_a_continuation_after_its_worker_turn_was_orphaned() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    crate::test_support::register_test_agent(storage.as_ref(), "worker").await;
    let source = r#"
        const worker = agentStart("restate", { agent: "worker" });
        await worker.result;
        return await agent("continue", { agent: "worker", session: worker.session });
    "#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let session = storage
        .create_session(swage_storage::NewSession {
            agent_id: "worker".into(),
            metadata: Some(serde_json::json!({})),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("worker session");
    let thread = swage_storage::store::ThreadStore::create(
        storage.as_ref(),
        swage_storage::NewThread {
            session_id: session.id,
            agent_id: "worker".into(),
        },
    )
    .await
    .expect("worker thread");
    storage
        .update_state(thread.id, ThreadState::Processing)
        .await
        .expect("persist processing worker thread");
    let orphan = storage
        .create_turn(swage_storage::NewTurn {
            thread_id: thread.id,
            agent_id: "worker".into(),
            state: TurnState::Processing,
            user_input: Some("continue".into()),
            parent_turn_id: None,
        })
        .await
        .expect("orphaned worker turn");
    let first_request = AgentCallRequest {
        agent: Some("worker".into()),
        max_attempts: 3,
        ..swage_workflow::fixtures::agent_call_request("restate".into())
    };
    let first_json = serde_json::to_value(&first_request).expect("first request");
    let first = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&first_json),
            request: first_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("first journal intent");
    storage
        .complete_workflow_journal_entry(
            first.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("restated".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                working_directory: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                session_id: Some(session.id),
                thread_id: Some(thread.id),
                turn_id: Some(Uuid::new_v4()),
                worktree: None,
            })
            .expect("first result"),
        )
        .await
        .expect("complete first call");
    let continuation = AgentCallRequest {
        agent: Some("worker".into()),
        session: Some(AgentSessionRef {
            session_id: session.id,
            thread_id: thread.id,
        }),
        max_attempts: 3,
        ..swage_workflow::fixtures::agent_call_request("continue".into())
    };
    let continuation_json = serde_json::to_value(&continuation).expect("continuation request");
    let started = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&continuation_json),
            request: continuation_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("started continuation");
    // The orphaned turn was this entry's first attempt, opened by the run
    // and resolved by the turn before the gateway died.
    dispatch_attempt(
        storage.as_ref(),
        started.id,
        swage_protocol::client::workflow::WorkflowAttemptCause::First,
        orphan.id,
    )
    .await;

    assert_eq!(
        crate::shutdown::recover_orphaned_turns(
            storage.as_ref(),
            storage.as_ref(),
            &swage_agent::MessageRouter::new(storage.clone(), None)
        )
        .await
        .expect("recover turns"),
        1
    );
    assert_eq!(
        storage.get_turn(orphan.id).await.unwrap().unwrap().state,
        TurnState::Interrupted
    );
    assert_eq!(
        ThreadStore::get(storage.as_ref(), thread.id)
            .await
            .expect("read worker thread")
            .expect("worker thread")
            .state,
        ThreadState::Idle
    );
    assert_eq!(
        storage
            .record_gateway_interruption(chrono::Utc::now())
            .await
            .unwrap()
            .running_interrupted,
        1
    );

    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "continued after recovery",
        )])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider.clone(),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    assert_eq!(resume_owed_workflow_runs(&state).await, 1);
    wait_for_run_state(&storage, run.id, "completed").await;
    let recovered = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(
        recovered.final_output,
        Some(Value::String("continued after recovery".into()))
    );
    assert!(
        !provider.requests.lock().expect("requests").is_empty(),
        "replayed worker call should reach the provider"
    );
    // The record shows the interruption: on the run, as the boot that found
    // it running; on the re-dispatched call, as the cause of its second
    // attempt beside the first one the orphaned turn ran; and on the
    // terminal account's worker, as a redispatch after an interruption.
    assert_eq!(recovered.interruptions.len(), 1);
    assert_eq!(recovered.interruptions[0]["run_state"], "running");
    let attempts: Vec<swage_protocol::client::workflow::WorkflowAgentCallResolution> =
        serde_json::from_value(
            storage
                .list_workflow_journal(run.id)
                .await
                .expect("journal")
                .into_iter()
                .find(|entry| entry.id == started.id)
                .expect("continuation entry")
                .dispatch_attempts
                .expect("attempts"),
        )
        .expect("attempt records");
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        attempts[0].cause,
        swage_protocol::client::workflow::WorkflowAttemptCause::First
    );
    assert_eq!(attempts[0].turn_id, Some(orphan.id));
    assert_eq!(
        attempts[1].cause,
        swage_protocol::client::workflow::WorkflowAttemptCause::AfterInterruption
    );
    assert!(
        attempts[1].turn_id.is_some_and(|turn| turn != orphan.id),
        "the re-dispatch ran its own turn"
    );
    let account: swage_protocol::client::workflow::WorkflowRunTerminalAccount =
        serde_json::from_value(recovered.terminal_account.expect("terminal account"))
            .expect("account");
    let redispatched = account
        .workers
        .done
        .iter()
        .find(|worker| worker.journal_entry_id == started.id)
        .expect("the continuation is done");
    assert_eq!(
        redispatched.redispatch_causes,
        vec![WorkflowAttemptCause::AfterInterruption]
    );
    assert!(
        account.workers.done[0].redispatch_causes.is_empty()
            || account.workers.done[0].journal_entry_id == started.id,
        "the worker that settled before the death is not marked"
    );
}

/// Make a read of `run`'s record or of its journal fail for as long as the
/// run is recorded as running, once.
async fn unreadable_once_taken_up(storage: &SqliteStorage, run: Uuid, journal: bool) {
    let (spoil, mend) = if journal {
        let request = serde_json::json!({});
        storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run,
                seq: 0,
                kind: "log".into(),
                args_hash: journal_args_hash(&request),
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("journal entry");
        (
            "UPDATE workflow_journal SET request_json='{' WHERE run_id=NEW.id",
            "DELETE FROM workflow_journal WHERE run_id=NEW.id",
        )
    } else {
        (
            "UPDATE workflow_runs SET args_json='{' WHERE id=NEW.id",
            "UPDATE workflow_runs SET args_json='null' WHERE id=NEW.id",
        )
    };
    let sql = format!(
        "CREATE TABLE unreadable (id TEXT);
         INSERT INTO unreadable VALUES ('{run}');
         CREATE TRIGGER spoil AFTER UPDATE OF state ON workflow_runs
         WHEN NEW.state='running' AND NEW.id IN (SELECT id FROM unreadable)
         BEGIN {spoil}; END;
         CREATE TRIGGER mend AFTER UPDATE OF state ON workflow_runs
         WHEN NEW.state='interrupted' AND NEW.id IN (SELECT id FROM unreadable)
         BEGIN {mend}; DELETE FROM unreadable; END;"
    );
    storage
        .with_conn(move |conn| conn.execute_batch(&sql))
        .await
        .expect("make the run unreadable");
}

async fn interrupted_run(storage: &SqliteStorage, run: NewWorkflowRun) -> Uuid {
    let run = storage.create_workflow_run(run).await.expect("run");
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt");
    run.id
}

/// A run taken up again whose record or journal cannot be read at that
/// moment is not left recorded as running with nothing running it: it can
/// still be stopped, and the next pass runs it, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_cannot_be_read_as_it_is_taken_up_is_taken_up_again() {
    for journal in [false, true] {
        for by_hand in [false, true] {
            for stopped in [false, true] {
                let case = format!("journal: {journal}, by hand: {by_hand}, stopped: {stopped}");
                let (state, storage) = workflow_test_state();
                let topic = storage.general_scope().await.expect("topic");
                let run = interrupted_run(
                    &storage,
                    NewWorkflowRun {
                        source: Some("return 'finished';".into()),
                        ..swage_storage::fixtures::new_workflow_run(topic.id)
                    },
                )
                .await;
                unreadable_once_taken_up(&storage, run, journal).await;

                if by_hand {
                    resume_run(State(state.clone()), Path(run))
                        .await
                        .expect_err("the run could not be read");
                } else {
                    assert_eq!(resume_owed_workflow_runs(&state).await, 0, "{case}");
                }
                let left = storage.get_workflow_run(run).await.expect(&case).unwrap();
                assert_eq!(left.state, "interrupted", "{case}");

                if stopped {
                    crate::workflow::cancellation::cancel_run(
                        State(state.clone()),
                        crate::config_change::RouteCaller::default(),
                        Path(run),
                    )
                    .await
                    .expect("the run can be stopped");
                }
                let resumed = resume_owed_workflow_runs(&state).await;
                assert_eq!(resumed, usize::from(!stopped), "{case}");
                let expected = if stopped { "cancelled" } else { "completed" };
                wait_for_run_state(&storage, run, expected).await;
                assert_eq!(resume_owed_workflow_runs(&state).await, 0, "{case}");
            }
        }
    }
}

/// A child of a run that can never resume does not go on without it, by the
/// wake pass or by hand, whichever of the two the pass comes to first.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_does_not_go_on_after_a_parent_that_cannot_resume() {
    for (child_state, by_hand) in [
        ("interrupted", false),
        ("interrupted", true),
        ("parked", false),
    ] {
        let (state, storage) = workflow_test_state();
        let topic = storage.general_scope().await.expect("topic");
        let parent = interrupted_run(
            &storage,
            NewWorkflowRun {
                source: None,
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            },
        )
        .await;
        let child = interrupted_run(
            &storage,
            NewWorkflowRun {
                parent_run_id: Some(parent),
                parent_seq: Some(0),
                source: Some("log('went on'); return null;".into()),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            },
        )
        .await;
        if child_state == "parked" {
            storage
                .set_workflow_run_parked(child, chrono::Utc::now() + chrono::Duration::hours(1))
                .await
                .expect("park");
        }
        if by_hand {
            let _ = resume_run(State(state.clone()), Path(child)).await;
        } else {
            resume_owed_workflow_runs(&state).await;
        }
        wait_for_run_state(&storage, child, "cancelled").await;
        let journal = storage.list_workflow_journal(child).await.expect("journal");
        assert!(
            journal.iter().all(|entry| entry.kind != "log"),
            "{child_state}, by hand: {by_hand}"
        );
    }
}

/// A run stopped while its work drained, whose own ending was never put on
/// record, is ended by that Stop rather than run again.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_stopped_while_its_work_drained_is_not_run_again() {
    use swage_storage::AuditStore;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let run = interrupted_run(
        &storage,
        NewWorkflowRun {
            source: Some("log('went on'); return null;".into()),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        },
    )
    .await;
    let stop = swage_protocol::client::workflow::WorkflowRunCancellation {
        source: "API request".into(),
        session_id: None,
        actor: None,
        requested_at: chrono::Utc::now(),
    };
    storage
        .create_audit_event(swage_storage::NewAuditEvent {
            event_kind: "drain_stop_requested".into(),
            ..crate::workflow::cancellation::cancellation_request_event(run, None, &stop)
        })
        .await
        .expect("the Stop's record");

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    wait_for_run_state(&storage, run, "cancelled").await;
    let journal = storage.list_workflow_journal(run).await.expect("journal");
    assert!(journal.iter().all(|entry| entry.kind != "log"));
}

/// A run set going again after an account said it could not resume leaves
/// that account behind, so a second interruption finds it owed a resume.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_could_be_resumed_after_all_no_longer_reads_as_ended() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let run = interrupted_run(
        &storage,
        NewWorkflowRun {
            source: None,
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        },
    )
    .await;
    resume_owed_workflow_runs(&state).await;
    let read = async || storage.get_workflow_run(run).await.unwrap().unwrap();
    assert!(read().await.terminal_account.is_some());

    assert!(
        storage
            .try_transition_workflow_run_state(run, "interrupted", "running")
            .await
            .unwrap()
    );
    storage
        .update_workflow_run_state(run, "interrupted", None, None, None)
        .await
        .unwrap();
    assert!(read().await.terminal_account.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_run_without_source_stops_taking_answers_before_its_wake() {
    Box::pin(missing_source_refuses_answers("parked")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_run_without_source_refuses_even_a_known_hold_id() {
    Box::pin(missing_source_refuses_answers("interrupted")).await;
}

async fn missing_source_refuses_answers(status: &str) {
    use swage_storage::{
        MessageStore, NewThread, NewTurn, NewWorkflowRunEvent, NewWorkflowRunHold,
        WorkflowRunHoldAnswer,
    };

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id,
            state: TurnState::Processing,
            user_input: Some("Run the report".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let run = storage
        .create_workflow_run_for_turn(
            NewWorkflowRun {
                source: None,
                dispatching_session_id: Some(session.id),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            },
            Some(turn.id),
        )
        .await
        .unwrap();
    storage
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "hold".into(),
            args_hash: "hash".into(),
            request: serde_json::json!({"action":"raise"}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    let hold = storage
        .create_workflow_run_hold(NewWorkflowRunHold {
            run_id: run.id,
            journal_entry_id: entry.id,
            content: "Go ahead?".into(),
            verdicts: vec!["yes".into(), "no".into()],
        })
        .await
        .unwrap();
    if status == "parked" {
        storage
            .set_workflow_run_parked(run.id, chrono::Utc::now() + chrono::Duration::days(1))
            .await
            .unwrap();
    } else {
        storage
            .update_workflow_run_state(run.id, status, None, None, None)
            .await
            .unwrap();
    }
    assert_eq!(
        storage.open_workflow_questions(run.id).await.unwrap().len(),
        1
    );
    let standing = async || {
        crate::workflow::get_run_standing(State(state.clone()), Path(run.id))
            .await
            .unwrap()
            .0
    };
    assert!(!standing().await.cannot_resume);
    crate::turn::deliver_workflow_arrivals(&state, None).await;
    assert!(
        storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .is_empty()
    );

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    let card = standing().await;
    assert!(card.cannot_resume);
    assert_eq!(card.open_decisions, 0);
    let notices = storage.list_messages_by_thread(thread.id).await.unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].workflow_run_id, Some(run.id));
    assert!(notices[0].turn_id.is_none());
    assert!(notices[0].content.contains("could not be resumed"));
    crate::turn::deliver_workflow_arrivals(&state, None).await;
    assert_eq!(
        storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let ended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(ended.state, status);
    assert!(crate::tool::workflow_run_status::never_goes_on(&ended));
    assert!(
        crate::operator::operator_overview(&state)
            .await
            .unwrap()
            .workflow_runs
            .iter()
            .all(|r| r.id != run.id)
    );
    let refused = Box::pin(crate::workflow::answer_run_hold(
        &state,
        swage_protocol::client::workflow::AnswerWorkflowRunHoldRequest {
            hold_id: hold.id,
            verdict: "yes".into(),
            note: None,
        },
        Some(topic.id),
        crate::workflow::RunEventSource::of(&Default::default()),
    ))
    .await
    .unwrap_err();
    assert_eq!(
        refused.code(),
        swage_protocol::client::error::ErrorCode::Conflict
    );
    assert!(
        storage
            .open_workflow_questions(run.id)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !storage
            .answer_workflow_run_hold(
                hold.id,
                WorkflowRunHoldAnswer {
                    verdict: "yes".into(),
                    note: None,
                    surface: "operator".into(),
                    agent_id: None,
                    session_id: None,
                    turn_id: None,
                }
            )
            .await
            .unwrap()
            .settled
    );
    assert!(
        storage
            .post_external_workflow_run_event(
                NewWorkflowRunEvent {
                    run_id: run.id,
                    journal_entry_id: Uuid::new_v4(),
                    kind: "operator.decision".into(),
                    source_surface: "operator".into(),
                    payload: Value::Null,
                    source_agent_id: None,
                    source_session_id: None,
                    source_turn_id: None,
                },
                None
            )
            .await
            .unwrap()
            .is_none()
    );
}
