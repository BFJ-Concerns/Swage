//! One engine generation of a run, from launch to its settled record.
//!
//! A launch replays the journal, starts the command loop and the engine on
//! a thread of its own, and when the engine ends settles the run: its state,
//! terminal budget, terminal account and handover. A parked run gives its
//! generation up and a resumed one starts another, so a generation removes
//! only its own entry from the active runs.

use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowRun;
use swage_storage::{NewAuditEvent, Storage, WorkflowRunRecord};
use swage_workflow::{EngineLimits, ScriptCapabilities, WorkflowEngine, WorkflowHost};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::budget::{record_terminal_budget, terminal_budget_accounting_from_journal};
use super::captured_sources::captured_sources_grant_for_run;
use super::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands_with_budget};
use super::ending::{account_for_run_end, ending_of_terminal_state, record_terminal_account};
use super::handover::{degraded_failed_run_handover, durable_failed_agent_call_handover};
use super::held_worker::close_open_held_workers;
use super::host::{ChannelWorkflowHost, HostCommandAdmission};
use super::internal;
use super::journal::{is_agent_call_admission_refusal, is_positional_journal_entry};
use super::run_projection::{budget_wire, run_wire};
use super::worker_placement::runtime_worker_placement;

use crate::error::ApiError;
use crate::state::AppState;
use crate::websocket::ServerEvent;

#[cfg(test)]
use super::staged_pauses::workflow_cleanup_test_hook;

/// A limit crossed inside the isolate is the engine's doing, not the
/// script's: the record names the reason beside the failed run.
async fn record_engine_termination(
    storage: &dyn Storage,
    run_id: Uuid,
    reason: swage_workflow::Termination,
) {
    let _ = storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "workflow_run".into(),
            entity_id: run_id.to_string(),
            event_kind: "engine_terminated".into(),
            summary: reason.to_string(),
            metadata: serde_json::json!({"reason": reason.reason()}),
        })
        .await;
}

pub(super) async fn launch_existing_run(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
) -> Result<WorkflowRun, ApiError> {
    launch_existing_run_for_start(state, record, source, delivery_grant, None).await
}

pub(super) async fn launch_existing_run_for_start(
    state: AppState,
    record: WorkflowRunRecord,
    source: String,
    delivery_grant: Option<Value>,
    slot_stop: Option<CancellationToken>,
) -> Result<WorkflowRun, ApiError> {
    let captured_sources_grant = captured_sources_grant_for_run(&state, &record).await?;
    let topic_id = record.topic_id;
    let started = run_wire(record.clone())?;
    let _ = state.broadcast.send(ServerEvent::WorkflowRunStarted {
        event: swage_protocol::client::workflow::WorkflowRunStartedEvent {
            run: started.clone(),
        },
    });
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "workflow_run".into(),
            entity_id: record.id.to_string(),
            event_kind: "started".into(),
            summary: "Workflow run started".into(),
            metadata: serde_json::json!({"topic_id": topic_id, "models": &started.models}),
        })
        .await
        .map_err(internal)?;
    let cancellation = CancellationToken::new();
    state
        .active_workflow_runs
        .lock()
        .await
        .insert(record.id, cancellation.clone());
    // Parking halts the engine without marking the run cancelled. The
    // engine (and the per-call tokens derived from it) watch the combined
    // halt; the park guard admits no in-flight work or armed timers, so a
    // park fires the halt with nothing else alive to cancel, while a real
    // run cancellation still reaches every in-flight call through the same
    // token. The gateway's shutdown halts it too, synchronously, being its
    // parent: see `AppState::workflow_shutdown`.
    let park = CancellationToken::new();
    let halt = state.workflow_shutdown.child_token();
    {
        let cancellation = cancellation.clone();
        let park = park.clone();
        let halt = halt.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancellation.cancelled() => {}
                () = park.cancelled() => {}
            }
            halt.cancel();
        });
    }
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let (host_tx, host_rx) = mpsc::unbounded_channel();
    let run_budget = budget_wire(&record.budget);
    let journal = state
        .storage
        .list_workflow_journal(record.id)
        .await
        .map_err(internal)?;
    // Terminal budget rows are audit records, not script commands. Keeping
    // them out of positional replay preserves the command sequence when a
    // failed or cancelled run is later resumed for recovery.
    let replay = journal
        .into_iter()
        .filter(is_positional_journal_entry)
        .collect::<Vec<_>>();
    // Admission and budget refusals use no call allowance.
    let initial_agent_calls = replay
        .iter()
        .filter(|entry| entry.kind == "agent_call" && !is_agent_call_admission_refusal(entry))
        .count() as u32;
    let replayed_through = replay
        .iter()
        .filter_map(|entry| entry.completed_order)
        .max()
        .unwrap_or(0);
    let initial_accounting = terminal_budget_accounting_from_journal(&replay, &run_budget);
    let live_budget = Arc::new(StdMutex::new(initial_accounting.live_reading(&run_budget)));
    let agent_calls = Arc::new(AtomicU32::new(initial_agent_calls));
    let token_budget = Arc::new(Mutex::new(initial_accounting));
    let failed_agent_calls = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let host_admission = Arc::new(StdMutex::new(HostCommandAdmission::default()));
    let host_task = tokio::spawn(run_host_commands_with_budget(
        state.clone(),
        record.id,
        topic_id,
        record.dispatch_bound_agent_ids.clone(),
        record.dispatch_bound_task_definition_ids.clone(),
        record
            .inherited_worker_placement
            .as_ref()
            .map(runtime_worker_placement),
        delivery_grant.clone(),
        run_budget.clone(),
        replay,
        Arc::clone(&agent_calls),
        Arc::clone(&live_budget),
        Arc::clone(&token_budget),
        Arc::clone(&failed_agent_calls),
        park.clone(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::clone(&host_admission),
        host_rx,
    ));
    let host: Arc<dyn WorkflowHost> = Arc::new(ChannelWorkflowHost {
        tx: host_tx,
        admission: host_admission,
        live_budget,
    });
    let args_json = serde_json::to_string(&record.args).map_err(internal)?;
    let models = record.models.roles.clone();
    // Composition is a top-level capability only: a child run (one carrying
    // parentage) gets no `workflow()`, which bounds nesting to one level.
    let capabilities = ScriptCapabilities {
        delivery: delivery_grant.is_some(),
        composition: record.parent_run_id.is_none(),
        captured_sources: captured_sources_grant,
    };
    #[cfg(test)]
    if slot_stop.is_some()
        && let Some(session_id) = record.dispatching_session_id
    {
        super::staged_pauses::workflow_pause_test_hook::pause(
            super::staged_pauses::PAUSE_BEFORE_SLOT_ENGINE_START,
            session_id,
        )
        .await;
    }
    if slot_stop
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        // Keep the cancellation future out of the shared launch frame. An
        // operator can already have signalled the same run while it started.
        if let Err(error) = Box::pin(super::cancellation::cancel_workflow_run(
            &state,
            record.id,
            super::start::slot_run_cancellation(record.dispatching_session_id),
        ))
        .await
            && !cancellation.is_cancelled()
        {
            return Err(error);
        }
        drop(host);
        let _ = result_tx.send(Err(swage_workflow::WorkflowEngineError::Cancelled));
    } else {
        std::thread::Builder::new()
            .name(format!("workflow-{}", record.id))
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("workflow runtime");
                let result = runtime.block_on(
                    WorkflowEngine::new(EngineLimits::default()).execute_with_models(
                        &source,
                        &args_json,
                        halt,
                        Some(host),
                        capabilities,
                        &models,
                    ),
                );
                let _ = result_tx.send(result);
            })
            .map_err(internal)?;
    }
    let storage = Arc::clone(&state.storage);
    let active = Arc::clone(&state.active_workflow_runs);
    let worktree_host = Arc::clone(&state.worktree_host);
    let terminal_budget_state = Arc::clone(&token_budget);
    let terminal_budget = run_budget;
    let terminal_budget_state_owner = state.clone();
    let run_id = record.id;
    let broadcast = state.broadcast.clone();
    let shutdown = state.workflow_shutdown.clone();
    tokio::spawn(async move {
        let engine_result = result_rx.await;
        // Read before the drain below: an engine that had already returned,
        // an error included, ended on its own even if the gateway stops
        // while its outstanding calls drain.
        let halted_by_shutdown = shutdown.is_cancelled();
        // The engine drops its host sender before producing the result. Drain the
        // command loop so fire-and-forget log/phase records are durable before the
        // run becomes terminal and visible to trace readers.
        let _ = host_task.await;
        // A parked run is not terminal: the loop already recorded state
        // `parked` and its wake time, the engine halted on the park token,
        // and the waker will relaunch by replay. Leave the record alone —
        // the ordinary state update would erase wake_at.
        if park.is_cancelled() && !cancellation.is_cancelled() {
            let _ = storage
                .create_audit_event(NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: None,
                    entity_kind: "workflow_run".into(),
                    entity_id: run_id.to_string(),
                    event_kind: "parked".into(),
                    summary: "Workflow run parked on a durable wait".into(),
                    metadata: serde_json::json!({}),
                })
                .await;
            let _ = broadcast.send(ServerEvent::WorkflowRunUpdated { run_id });
            remove_active_workflow_generation(&active, run_id, &cancellation).await;
            return;
        }
        // A run the gateway's shutdown halted has not ended: it stays
        // `running`, its in-flight entries `started`, and the next start
        // marks it interrupted and resumes it from the journal, as it would
        // after a hard stop. A person's Stop, or an engine that returned
        // before the gateway began stopping, still settles below.
        if halted_by_shutdown && !cancellation.is_cancelled() && !matches!(engine_result, Ok(Ok(_)))
        {
            tracing::info!(%run_id, "workflow run left to resume after the gateway stopped");
            remove_active_workflow_generation(&active, run_id, &cancellation).await;
            return;
        }
        if let Ok(Err(swage_workflow::WorkflowEngineError::Terminated(reason))) = &engine_result {
            record_engine_termination(storage.as_ref(), run_id, *reason).await;
        }
        let terminal_failed_call_reference = match &engine_result {
            Ok(Err(swage_workflow::WorkflowEngineError::AgentCall { host_reference, .. })) => {
                Some(host_reference.clone())
            }
            _ => None,
        };
        // Stop requests record and signal cancellation under this lock.
        // Take the terminal decision under the same lock, then close the
        // token to further requests while the terminal account is written.
        let stopped = {
            let _active = active.lock().await;
            let stopped = cancellation.is_cancelled();
            cancellation.cancel();
            stopped
        };
        let (run_state, output, error) = match engine_result {
            _ if stopped => ("cancelled", None, None),
            Ok(Ok(json)) => match serde_json::from_str(&json) {
                Ok(value) => ("completed", Some(value), None),
                Err(problem) => ("failed", None, Some(problem.to_string())),
            },
            Ok(Err(swage_workflow::WorkflowEngineError::Cancelled)) => ("cancelled", None, None),
            Ok(Err(swage_workflow::WorkflowEngineError::AgentCall { message, stack, .. })) => (
                "failed",
                None,
                Some(match stack {
                    Some(stack)
                        if stack
                            .strip_prefix(&message)
                            .is_some_and(|rest| rest.is_empty() || rest.starts_with('\n')) =>
                    {
                        stack
                    }
                    Some(stack) if !stack.is_empty() => format!("{message}\n{stack}"),
                    _ => message,
                }),
            ),
            Ok(Err(problem)) => ("failed", None, Some(problem.to_string())),
            Err(problem) => ("failed", None, Some(problem.to_string())),
        };
        // Every terminal path reaches here — the park case returned above —
        // so no outcome leaves a worker held.
        close_open_held_workers(storage.as_ref(), run_id).await;
        let handover = if run_state == "failed" && output.is_none() {
            match terminal_failed_call_reference {
                Some(host_reference) => {
                    let failed_call = failed_agent_calls
                        .lock()
                        .await
                        .get(&host_reference)
                        .copied();
                    match failed_call {
                        Some(failed_call) => Some(
                            durable_failed_agent_call_handover(
                                &storage,
                                run_id,
                                failed_call,
                                error.as_deref(),
                            )
                            .await,
                        ),
                        None => Some(degraded_failed_run_handover(error.as_deref())),
                    }
                }
                _ => Some(degraded_failed_run_handover(error.as_deref())),
            }
        } else {
            None
        };
        // Serialisation of the typed handover cannot fail: every field is a
        // JSON-safe scalar, string, or list of the same.
        let handover = handover.map(|handover| {
            serde_json::to_value(&handover).expect("workflow handover serialises to JSON")
        });
        // Every ending accounts for itself, and the account lands before the
        // run reaches its terminal state: a reader that sees the run has
        // ended sees the account of how, not a run that is briefly over with
        // nothing to say for itself. It is also assembled before any worktree
        // is reclaimed, since it names the directories the workers ran in.
        let ending = ending_of_terminal_state(run_state, error.as_deref());
        let account_error = match account_for_run_end(storage.as_ref(), run_id, ending).await {
            Some(account) => {
                record_terminal_account(storage.as_ref(), &worktree_host, run_id, account)
                    .await
                    .err()
                    .map(|error| error.to_string())
            }
            None => Some("could not read the journal to record the run's terminal account".into()),
        };
        if let Err(problem) = record_terminal_budget(
            &terminal_budget_state_owner,
            run_id,
            &terminal_budget,
            &terminal_budget_state,
            replayed_through,
        )
        .await
        {
            tracing::warn!(%run_id, %problem, "could not record terminal budget audit entry");
        }
        let (run_state, output, handover, error) = match account_error {
            Some(account_error) => {
                tracing::warn!(%run_id, %account_error, "leaving workflow run interrupted until its terminal account can be recorded");
                ("interrupted", None, None, Some(account_error))
            }
            None => (run_state, output, handover, error),
        };
        // The state write closes open holds in the same transaction that
        // publishes the terminal run.
        let state_update = storage
            .update_workflow_run_state(run_id, run_state, output, handover, error.as_deref())
            .await;
        #[cfg(test)]
        let returned_cleanup_pause = if state_update.is_ok() && run_state == "completed" {
            workflow_cleanup_test_hook::pause_at(
                run_id,
                workflow_cleanup_test_hook::Point::ReturnedCleanup,
            )
            .await
        } else {
            None
        };
        if state_update.is_ok() && run_state == "completed" {
            worktree_host.cleanup_owner(run_id).await;
        }
        #[cfg(test)]
        if let Some(pause) = returned_cleanup_pause {
            pause.finished.add_permits(1);
        }
        let _ = storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "workflow_run".into(),
                entity_id: run_id.to_string(),
                event_kind: run_state.into(),
                summary: format!("Workflow run {run_state}"),
                metadata: serde_json::json!({}),
            })
            .await;
        if let Ok(Some(record)) = storage.get_workflow_run(run_id).await
            && let Ok(run) = run_wire(record)
        {
            let _ = broadcast.send(ServerEvent::WorkflowRunCompleted {
                event: swage_protocol::client::workflow::WorkflowRunCompletedEvent { run },
            });
        }
        remove_active_workflow_generation(&active, run_id, &cancellation).await;
    });
    Ok(started)
}

async fn remove_active_workflow_generation(
    active: &Mutex<std::collections::HashMap<Uuid, CancellationToken>>,
    run_id: Uuid,
    generation: &CancellationToken,
) {
    #[cfg(test)]
    let cleanup_pause = workflow_cleanup_test_hook::pause_once(run_id).await;
    let mut active = active.lock().await;
    let removed = active.get(&run_id) == Some(generation);
    if removed {
        active.remove(&run_id);
    }
    #[cfg(test)]
    if let Some(pause) = cleanup_pause {
        pause.record_removal(removed);
        pause.finished.add_permits(1);
    }
}

#[cfg(test)]
mod tests;
