use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, WorkflowBudget, WorkflowCallUsage, WorkflowCutShortCause,
    WorkflowRunEnding, WorkflowRunState, WorkflowRunTerminalAccount,
    WorkflowUsageUnavailableReason, WorkflowWorkerTermination,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, SqliteStorage, Storage, TopicStore,
    WorkflowJournalRecord, WorkflowStore,
};
use swage_workflow::journal_args_hash;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{CANCELLED_JOURNAL_SETTLEMENT, refine_ending};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::cancellation::cancel_run;
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::resumption::resume_owed_workflow_runs;
use crate::workflow::run_projection::get_run;
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    GatedRoundProvider, ScriptedRecordingProvider, only_agent_call, scripted_state,
    scripted_text_output, terminal_account_of, wait_for_open_worker_round,
    wait_for_provider_requests, wait_for_terminal, wait_for_worker_turn_cancelled,
    worker_call_record_fixture, worker_call_request,
};

#[test]
fn only_a_completed_wind_down_names_the_closing_boundary_as_the_ending() {
    fn wind_down(status: &str) -> WorkflowJournalRecord {
        WorkflowJournalRecord {
            id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            seq: 1,
            completed_order: None,
            kind: "wind_down".into(),
            status: status.into(),
            args_hash: String::new(),
            request: Value::Null,
            result: None,
            terminal_metadata: None,
            error_message: None,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
            started_at: chrono::Utc::now(),
            completed_at: None,
            dispatch: None,
            dispatch_attempts: None,
            termination: None,
        }
    }
    let threw = || WorkflowRunEnding::Threw {
        error: "boom".into(),
    };

    assert!(
        matches!(
            refine_ending(threw(), &[wind_down("completed")]),
            WorkflowRunEnding::WoundDown { .. }
        ),
        "a completed wind-down entry is the host's record of the crossing"
    );
    assert!(
        matches!(
            refine_ending(threw(), &[wind_down("failed")]),
            WorkflowRunEnding::Threw { .. }
        ),
        "a wind-down intent that never completed did not close the run"
    );
    assert!(
        matches!(
            refine_ending(threw(), &[wind_down("started")]),
            WorkflowRunEnding::Threw { .. }
        ),
        "a wind-down intent still in flight did not close the run"
    );
    let snapshot = |winding_down: bool| WorkflowJournalRecord {
        kind: "budget".into(),
        result: Some(serde_json::json!({ "winding_down": winding_down })),
        ..wind_down("completed")
    };
    assert!(
        matches!(
            refine_ending(threw(), &[snapshot(true)]),
            WorkflowRunEnding::WoundDown { .. }
        ),
        "a snapshot that began wind-down closed the run as a wind-down entry does"
    );
    assert!(
        matches!(
            refine_ending(threw(), &[snapshot(false)]),
            WorkflowRunEnding::Threw { .. }
        ),
        "a snapshot taken before wind-down did not close the run"
    );
}

async fn recorded_terminal_account(storage: &SqliteStorage, run_id: Uuid) -> Value {
    storage
        .get_workflow_run(run_id)
        .await
        .expect("run")
        .expect("present")
        .terminal_account
        .expect("recorded terminal account")
}

#[tokio::test(flavor = "multi_thread")]
async fn returned_run_accounts_its_workers_and_offers_no_partial_results() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _provider) = scripted_state(&storage, vec![scripted_text_output("survey reply")]);
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const survey = await agent("survey the ground", {agent: "gateway", label: "survey"});
                return { survey };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");
    wait_for_terminal(&state, started.id).await;

    let account = terminal_account_of(&storage, started.id).await;
    assert_eq!(account.ending, WorkflowRunEnding::Returned);
    assert_eq!(account.workers.done.len(), 1);
    assert_eq!(account.workers.done[0].label.as_deref(), Some("survey"));
    assert_eq!(
        account.workers.done[0].agent_definition_id.as_deref(),
        Some("gateway")
    );
    assert!(account.workers.done[0].termination.is_none());
    assert!(account.workers.failed.is_empty());
    assert!(account.workers.cut_short.is_empty());
    assert!(account.workers.unsettled.is_empty());
    assert!(
        account.partial_results.is_none(),
        "a run with a result of its own offers no partial results"
    );

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(
        detail.run.terminal_account.expect("account on run detail"),
        account
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_is_not_shown_ended_until_its_terminal_account_is_written() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TRIGGER reject_terminal_account
                 BEFORE UPDATE OF terminal_account_json ON workflow_runs
                 WHEN NEW.terminal_account_json IS NOT NULL
                 BEGIN SELECT RAISE(FAIL, 'injected terminal account failure'); END;",
            )
        })
        .await
        .expect("install terminal account failure trigger");
    let (state, _provider) = scripted_state(&storage, vec![]);
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return { settled: true };".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");
    // Long enough for several of the ending's writes to fail.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let record = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(record.state, "running", "the run is still ending");
    assert!(record.terminal_account.is_none());
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.run.state, WorkflowRunState::Running);
    assert!(detail.run.terminal_account.is_none());

    storage
        .with_conn(|connection| connection.execute_batch("DROP TRIGGER reject_terminal_account"))
        .await
        .expect("restore durable writes");
    wait_for_terminal(&state, started.id).await;
    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.run.state, WorkflowRunState::Completed);
    assert!(detail.run.terminal_account.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_run_surfaces_its_completed_worker_as_a_partial_result() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _provider) =
        scripted_state(&storage, vec![scripted_text_output("survey findings")]);
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                await agent("survey the ground", {agent: "gateway", label: "survey"});
                throw new Error("the run failed after the survey");
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");
    wait_for_terminal(&state, started.id).await;

    let account = terminal_account_of(&storage, started.id).await;
    let WorkflowRunEnding::Threw { error } = &account.ending else {
        panic!("unexpected ending: {:?}", account.ending);
    };
    assert!(error.contains("the run failed after the survey"), "{error}");
    assert_eq!(account.workers.done.len(), 1);
    assert_eq!(account.workers.done[0].label.as_deref(), Some("survey"));
    assert!(account.workers.failed.is_empty());
    let partial = account
        .partial_results
        .expect("a run that never returned offers its completed work");
    assert!(
        partial.reason.contains("failed before returning"),
        "{}",
        partial.reason
    );
    assert_eq!(partial.results.len(), 1);
    assert_eq!(partial.results[0].label.as_deref(), Some("survey"));
    assert_eq!(
        partial.results[0].output,
        Value::String("survey findings".into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_run_accounts_for_the_worker_that_actually_failed() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let failure = "the survey provider rejected the request";
    let (state, _provider) = scripted_state(
        &storage,
        vec![vec![swage_core::StreamChunk::Error {
            message: failure.into(),
        }]],
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                await agent("survey the ground", {
                    agent: "gateway",
                    label: "failed survey",
                    maxAttempts: 1,
                });
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");
    wait_for_terminal(&state, started.id).await;

    let account = terminal_account_of(&storage, started.id).await;
    assert!(matches!(account.ending, WorkflowRunEnding::Threw { .. }));
    assert!(account.workers.done.is_empty());
    assert_eq!(account.workers.failed.len(), 1);
    let failed = &account.workers.failed[0];
    assert_eq!(failed.label.as_deref(), Some("failed survey"));
    assert!(
        matches!(
            &failed.termination,
            Some(WorkflowWorkerTermination::Failed { message }) if message.contains(failure)
        ),
        "{:?}",
        failed.termination
    );
    assert!(account.workers.cut_short.is_empty());
    assert!(account.workers.unsettled.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_threw_under_wind_down_names_the_closing_boundary_as_its_ending() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _provider) = scripted_state(
        &storage,
        vec![
            scripted_text_output("first segment"),
            scripted_text_output("second segment"),
            scripted_text_output("third segment"),
        ],
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const burst = [0, 1, 2, 3].map((i) =>
                    agentStart(`work ${i}`, {agent: "gateway", label: `worker ${i}`})
                );
                await Promise.all(
                    burst.map((handle) => handle.result.catch((error) => error.name))
                );
                throw new Error("stopped inside the closing partition");
            "#
            .into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: None,
                per_route: Default::default(),
                max_total_tokens: Some(14),
                reserved_closing_tokens: Some(8),
                max_concurrent_agent_calls: Some(3),
            }),
        }),
    )
    .await
    .expect("start inline run");
    wait_for_terminal(&state, started.id).await;

    let account = terminal_account_of(&storage, started.id).await;
    let WorkflowRunEnding::WoundDown { error } = &account.ending else {
        panic!("unexpected ending: {:?}", account.ending);
    };
    assert!(
        error.contains("stopped inside the closing partition"),
        "{error}"
    );
    assert_eq!(account.workers.done.len(), 3);
    let partial = account
        .partial_results
        .expect("wind-down leaves recoverable work");
    assert!(partial.reason.contains("wound down"));
    assert_eq!(partial.results.len(), 3);
    let mut outputs = partial
        .results
        .into_iter()
        .map(|result| result.output.as_str().expect("text result").to_string())
        .collect::<Vec<_>>();
    outputs.sort();
    assert_eq!(
        outputs,
        ["first segment", "second segment", "third segment"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_run_reads_its_in_flight_worker_as_cut_short_not_failed() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, provider) = scripted_state(&storage, vec![scripted_text_output("finishing reply")]);
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const first = agentStart("finish this", {agent: "gateway", label: "finishing", maxAttempts: 1});
                await first.result;
                const second = agentStart("never answered", {agent: "gateway", label: "hanging", maxAttempts: 1});
                return await second.result;
            "#
            .into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(4),
                per_route: Default::default(),
                max_total_tokens: None,
                reserved_closing_tokens: None,
                max_concurrent_agent_calls: Some(2),
            }),
        }),
    )
    .await
    .expect("start inline run");
    wait_for_provider_requests(&provider, 2).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let journal = storage
                .list_workflow_journal(started.id)
                .await
                .expect("journal");
            if journal
                .iter()
                .any(|entry| entry.kind == "agent_call" && entry.status == "completed")
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the answered worker completes");
    cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(started.id),
    )
    .await
    .expect("cancel the run");
    wait_for_terminal(&state, started.id).await;

    let account = terminal_account_of(&storage, started.id).await;
    assert_eq!(account.ending, WorkflowRunEnding::Cancelled);
    assert_eq!(
        account
            .workers
            .done
            .iter()
            .map(|worker| worker.label.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("finishing")]
    );
    assert_eq!(
        account
            .workers
            .cut_short
            .iter()
            .map(|worker| worker.label.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("hanging")],
        "the worker the cancellation caught in flight is cut short, not failed"
    );
    assert!(
        matches!(
            account.workers.cut_short[0].termination,
            Some(WorkflowWorkerTermination::CutShort { .. })
        ),
        "{:?}",
        account.workers.cut_short[0].termination
    );
    assert!(account.workers.failed.is_empty());
    let partial = account
        .partial_results
        .expect("cancelled run's recovered work");
    assert_eq!(partial.results.len(), 1);
    assert_eq!(
        partial.results[0].output,
        Value::String("finishing reply".into())
    );

    // The recorded blob is the wire shape, tag and all: a later reader
    // parses it back through the protocol contract, never by guesswork.
    let recorded = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present")
        .terminal_account
        .expect("recorded account");
    assert_eq!(recorded["ending"]["ending"], "cancelled");
    assert_eq!(
        recorded["workers"]["cut_short"][0]["termination"]["termination"],
        "cut_short"
    );
    assert_eq!(
        recorded["workers"]["cut_short"][0]["termination"]["cause"],
        "run_cancelled"
    );
}

/// A run nothing can relaunch keeps the state it was found in, so the
/// conversation that started it is told by its account that it is over. A
/// store that could not be read says nothing about the run.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_the_gateway_could_not_resume_tells_its_conversation_once() {
    use swage_storage::MessageStore;
    use swage_storage::{NewThread, NewTurn, SessionStore, ThreadStore, TurnState, TurnStore};
    for reply in [TurnState::Completed, TurnState::Cancelled] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .expect("session");
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .expect("thread");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("Research".into()),
                parent_turn_id: None,
            })
            .await
            .expect("turn");
        let (_, version) = storage
            .create_workflow_script(swage_storage::NewWorkflowScript {
                topic_id: topic.id,
                name: "research".into(),
                description: String::new(),
                source: "export default () => 1".into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("script");
        let run = storage
            .create_workflow_run_for_turn(
                NewWorkflowRun {
                    source: None,
                    script_version_id: Some(version.id),
                    dispatching_session_id: Some(session.id),
                    ..swage_storage::fixtures::new_workflow_run(topic.id)
                },
                Some(turn.id),
            )
            .await
            .expect("run");
        storage
            .update_turn_state(turn.id, reply.clone())
            .await
            .expect("end the reply");
        storage
            .update_workflow_run_state(run.id, "interrupted", None, None, None)
            .await
            .expect("interrupt the run");
        let (state, _provider) = scripted_state(&storage, vec![]);
        let endings = async || {
            storage
                .list_messages_by_thread(thread.id)
                .await
                .expect("messages")
                .into_iter()
                .filter(|message| {
                    message.workflow_run_id == Some(run.id) && message.turn_id.is_none()
                })
                .map(|message| message.content)
                .collect::<Vec<_>>()
        };

        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "ALTER TABLE workflow_script_versions RENAME COLUMN source TO out_of_reach",
                )
            })
            .await
            .expect("put the scripts out of reach");
        assert_eq!(resume_owed_workflow_runs(&state).await, 0);
        assert!(endings().await.is_empty(), "a read that failed ends no run");
        assert!(
            storage
                .get_workflow_run(run.id)
                .await
                .expect("run")
                .expect("present")
                .terminal_account
                .is_none()
        );
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "ALTER TABLE workflow_script_versions RENAME COLUMN out_of_reach TO source;
                     PRAGMA foreign_keys = OFF;
                     DELETE FROM workflow_script_versions;
                     PRAGMA foreign_keys = ON;",
                )
            })
            .await
            .expect("lose the script");

        for _ in 0..2 {
            assert_eq!(resume_owed_workflow_runs(&state).await, 0);
        }
        crate::turn::deliver_workflow_arrivals(&state, None).await;
        let endings = endings().await;
        assert_eq!(endings.len(), 1, "{reply:?}: {endings:?}");
        assert!(
            endings[0].contains("could not be resumed"),
            "{}",
            endings[0]
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_the_gateway_could_not_resume_accounts_for_itself_without_settling_anything() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    // A run with neither source nor script version cannot be relaunched:
    // it stands in for the run whose gateway died under it.
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: None,
            source_hash: source_hash(""),
            budget: Value::Null,
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request =
        serde_json::json!({"prompt": "in flight", "label": "in flight", "agent": "default"});
    storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("in-flight worker");
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt the run");
    let (state, _provider) = scripted_state(&storage, vec![]);

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);

    let account = terminal_account_of(&storage, run.id).await;
    let WorkflowRunEnding::InterruptedWithoutResume { reason } = &account.ending else {
        panic!("unexpected ending: {:?}", account.ending);
    };
    assert!(!reason.is_empty());
    assert_eq!(account.workers.unsettled.len(), 1);
    assert_eq!(
        account.workers.unsettled[0].label.as_deref(),
        Some("in flight")
    );
    assert_eq!(
        account.workers.unsettled[0].termination,
        Some(WorkflowWorkerTermination::Unsettled)
    );
    assert!(account.workers.cut_short.is_empty());
    // Nothing was alive to settle this worker, and the account does not
    // pretend otherwise: its journal entry is left exactly as found.
    let entry = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .into_iter()
        .next()
        .expect("journal entry");
    assert_eq!(entry.status, "started");
    assert_eq!(entry.error_message, None);
    // Resume policy is untouched: the run's own state did not move.
    assert_eq!(
        storage
            .get_workflow_run(run.id)
            .await
            .expect("run")
            .expect("present")
            .state,
        "interrupted"
    );
    // The run stays owed on every later wake pass, and each pass fails to
    // relaunch it again — but a run ends once, so the account it ended
    // with is the account it keeps rather than one re-settled at each
    // tick's instant.
    let first = recorded_terminal_account(&storage, run.id).await;
    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    assert_eq!(
        recorded_terminal_account(&storage, run.id).await,
        first,
        "a later recovery pass re-settled the account it had already written"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_the_run_cut_short_reads_cut_short_not_failed() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (storage, state, run) = worker_call_record_fixture(provider).await;
    // The entry stands for a worker still in flight when the run ended.
    let request = serde_json::to_value(worker_call_request("still working")).expect("request");
    let intent = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: source_hash("still working"),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal intent");
    // Cancel through the operator's own route rather than reaching for
    // the settling helper: a parked run is the shape where a worker is
    // genuinely still outstanding when the run is ended from outside.
    storage
        .update_workflow_run_state(run.id, "parked", None, None, None)
        .await
        .expect("park the run");
    let cancelled = cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await
    .expect("cancel the run")
    .0;
    assert_eq!(cancelled.state, WorkflowRunState::Cancelled);

    let settled = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.id == intent.id)
        .expect("settled entry");
    assert_eq!(
        settled.status, "failed",
        "the stored status stays terminal so replay is unchanged"
    );

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    let entry = detail
        .journal
        .iter()
        .find(|entry| entry.id == intent.id)
        .expect("wire entry");
    assert_eq!(
        entry.status,
        swage_protocol::client::workflow::WorkflowJournalEntryStatus::CutShort,
        "the run's own end is not the worker's failure"
    );
    assert_eq!(
        only_agent_call(&detail).termination,
        WorkflowWorkerTermination::CutShort {
            cause: WorkflowCutShortCause::RunCancelled,
            detail: Some(CANCELLED_JOURNAL_SETTLEMENT.into()),
        }
    );
    assert_eq!(
        only_agent_call(&detail).usage,
        WorkflowCallUsage::RecordedSpend {
            tokens: 0,
            incomplete: false,
        },
        "no provider round was opened before the run ended"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_run_closes_started_entries_and_provider_rounds() {
    use crate::workflow::test_support::dispatch_attempt;
    use swage_protocol::client::workflow::{WorkflowAttemptCause, WorkflowProviderRoundOutcome};
    use swage_storage::{
        NewThread, NewTurn, ProviderRoundStore, SessionStore, ThreadStore, TurnState, TurnStore,
    };

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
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
            state: TurnState::Pending,
            user_input: Some("work in flight".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let intent = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: "fixture".into(),
            request: serde_json::json!({"prompt": "work in flight", "provider_route": "routed"}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    dispatch_attempt(
        storage.as_ref(),
        intent.id,
        WorkflowAttemptCause::First,
        turn.id,
    )
    .await;
    storage
        .open_provider_round(
            turn.id,
            1,
            chrono::Utc::now(),
            serde_json::to_value(WorkflowProviderRoundOutcome::Outstanding).unwrap(),
        )
        .await
        .unwrap();
    storage.update_tokens(turn.id, 5, 2).await.unwrap();
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        Default::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let budget = WorkflowBudget {
        max_total_tokens: Some(50),
        per_route: [(
            "routed".into(),
            swage_protocol::client::workflow::WorkflowRouteBudget {
                max_total_tokens: Some(20),
                reserved_closing_tokens: Some(4),
            },
        )]
        .into(),
        ..Default::default()
    };
    let outcome = || super::WorkflowRunOutcome {
        expected_state: "running",
        state: "failed",
        output: None,
        handover: None,
        error: Some("script failed".into()),
        cancellation: None,
        events: Vec::new(),
    };
    // The run is not recorded as ended while its worker's round still reads
    // as open.
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_round BEFORE UPDATE ON provider_rounds
                 BEGIN SELECT RAISE(FAIL, 'injected round failure'); END;",
            )
        })
        .await
        .unwrap();
    super::finalise_workflow_run(&state, run.id, &budget, outcome())
        .await
        .expect_err("the round could not be ended");
    let unended = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(unended.state, "running");
    storage
        .with_conn(|connection| connection.execute_batch("DROP TRIGGER reject_round"))
        .await
        .unwrap();
    assert!(
        super::finalise_workflow_run(&state, run.id, &budget, outcome())
            .await
            .unwrap()
    );
    let record = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    let account: WorkflowRunTerminalAccount =
        serde_json::from_value(record.terminal_account.unwrap()).unwrap();
    assert!(account.workers.failed.is_empty());
    assert_eq!(account.workers.cut_short.len(), 1);
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .unwrap()
        .result
        .as_ref()
        .unwrap();
    assert_eq!(terminal["remaining"], 50);
    assert_eq!(
        terminal["per_route"]["routed"],
        serde_json::json!({
            "spent": 7, "remaining": 13, "closing_remaining": 4, "usage_unavailable_calls": 0
        })
    );
    let settled = journal
        .iter()
        .find(|entry| entry.id == intent.id)
        .unwrap()
        .clone();
    assert!(settled.completed_at.is_some());
    let projected = super::super::journal::journal_wire(settled, None).unwrap();
    assert_eq!(
        projected.agent_call.unwrap().usage,
        WorkflowCallUsage::RecordedSpend {
            tokens: 7,
            incomplete: false,
        }
    );
    let round = storage
        .list_provider_rounds_by_turn(turn.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(round.completed_at.is_some());
    assert_eq!(
        serde_json::from_value::<WorkflowProviderRoundOutcome>(round.outcome).unwrap(),
        WorkflowProviderRoundOutcome::Interrupted,
    );
    assert!(
        !super::finalise_workflow_run(&state, run.id, &budget, outcome())
            .await
            .unwrap()
    );
    assert_eq!(
        storage.list_workflow_journal(run.id).await.unwrap().len(),
        journal.len()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_cancelled_mid_round_reads_cut_short_not_failed() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"return await agent("work the run interrupts", {maxAttempts: 1});"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget {
                max_agent_calls: Some(1),
                per_route: Default::default(),
                max_total_tokens: Some(10),
                reserved_closing_tokens: Some(4),
                max_concurrent_agent_calls: Some(1),
            })
            .expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let round_opened = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(GatedRoundProvider {
            round_opened: Arc::clone(&round_opened),
            release: Arc::clone(&release),
        }) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch the run");
    // Cancel a worker that is genuinely running: the gate holds its
    // round open, so this is the live path rather than a run parked with
    // an outstanding entry nobody is working on.
    round_opened.notified().await;
    wait_for_open_worker_round(&storage).await;
    let cancellation_not_before = chrono::Utc::now();
    cancel_run(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
    )
    .await
    .expect("cancel the running run");
    wait_for_terminal(&state, run.id).await;
    wait_for_worker_turn_cancelled(&storage).await;

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    let entry = detail
        .journal
        .iter()
        .find(|entry| entry.agent_call.is_some())
        .expect("the cut-short worker's entry");
    assert_eq!(
        entry.status,
        swage_protocol::client::workflow::WorkflowJournalEntryStatus::CutShort,
        "the run's own end is not the worker's failure"
    );
    let call = only_agent_call(&detail);
    assert_eq!(
        call.termination,
        WorkflowWorkerTermination::CutShort {
            cause: WorkflowCutShortCause::RunCancelled,
            detail: Some(CANCELLED_JOURNAL_SETTLEMENT.into()),
        }
    );
    assert_eq!(
        call.usage,
        WorkflowCallUsage::Unavailable {
            reason: WorkflowUsageUnavailableReason::CallDidNotSettle,
        },
        "a round that never came back reports no spend it cannot know"
    );
    let terminal = storage
        .list_workflow_journal(run.id)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.kind == "terminal_budget")
        .unwrap()
        .result
        .unwrap();
    assert_eq!(terminal["usage_unavailable_calls"], 1);
    assert_eq!(terminal["remaining"], Value::Null);
    assert_eq!(
        call.dispatch
            .as_ref()
            .expect("the cut-short worker still left its dispatch record")
            .prompt,
        "work the run interrupts",
        "a worker cut short still accounts for what it was asked to do"
    );
    let rounds = call.provider_rounds.as_ref().expect("provider rounds");
    let caught = rounds
        .last()
        .expect("the round the cancel caught mid-flight");
    assert_eq!(
        caught.outcome,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Interrupted,
        "the run's end reaches the request it had out: nothing can answer it any more"
    );
    let caught_end = caught
        .completed_at
        .expect("the round the run's end caught still ends, at the moment it was cut short");
    assert!(
        caught_end >= cancellation_not_before,
        "the cut-short round's end is when the run ended, not the earlier request start"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_accounts_author_errors_keep_the_defect_and_no_empty_results() {
    for (source, sentence) in [
        (r#"await agent("bad", {bogusOption: true});"#, "bogusOption"),
        (r#"await agent("bad", {schema: {type: 7}});"#, "schema"),
        (
            r#"await workflow("missingChildWorkflow", {});"#,
            "missingChildWorkflow",
        ),
        (r#"await workflow("child", {value: BigInt(1)});"#, "JSON"),
    ] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let _skills = crate::skill::TestSkillRootGuard::empty(topic.id);
        let (state, provider) = scripted_state(&storage, vec![]);
        let Json(started) = start_inline_run(
            State(state.clone()),
            Path(topic.id),
            Json(StartInlineWorkflowRunRequest {
                source: source.into(),
                args: Value::Null,
                budget: None,
            }),
        )
        .await
        .expect("launch");
        wait_for_terminal(&state, started.id).await;
        let record = storage
            .get_workflow_run(started.id)
            .await
            .expect("read")
            .expect("run");
        assert_eq!(
            record.handover.as_ref().expect("handover")["classification"],
            "author_error"
        );
        let account = record.terminal_account.expect("account");
        assert_eq!(account["ending"]["ending"], "author_error");
        assert!(
            account["ending"]["error"]
                .as_str()
                .expect("defect")
                .contains(sentence),
            "{account}"
        );
        assert!(
            account.get("partial_results").is_none(),
            "no completed worker means no partial results"
        );
        assert!(
            provider.requests.lock().expect("requests").is_empty(),
            "invalid inputs must cost no provider call"
        );
    }
}
