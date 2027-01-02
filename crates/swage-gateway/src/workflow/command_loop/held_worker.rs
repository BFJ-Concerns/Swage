//! Open, close and read the staleness of workers held by this generation.

use std::sync::Arc;

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{HeldWorkerOpen, journal_args_hash};
use uuid::Uuid;

use super::{Outcome, Run};
use crate::workflow::agent_call::{BARE_WORKFLOW_AGENT_ID, WorkerModel, choose_worker_model};
use crate::workflow::held_worker::{
    HeldWorker, complete_worker_close, complete_worker_open, held_worker_catalogues,
    held_worker_replay_matches, held_worker_staleness_reading, resolve_held_worker_open,
};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn open(run: &mut Run, open: HeldWorkerOpen) -> Outcome<Result<Value, String>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let requested_agent = open.agent.clone();
    let current_seq = run.next_seq();
    let run_models = match run.state.storage.get_workflow_run(run_id).await {
        Ok(run) => run.map(|run| run.models).unwrap_or_default(),
        Err(error) => {
            return Outcome::Direct(Err(format!("HeldWorkerError: {error}")));
        }
    };
    // The worker's model is chosen from what the script asked
    // for; a replayed opening keeps the choice it recorded, so
    // its names are read in the catalogues they were read in
    // even where its agent's settings have changed since.
    let mut chosen = choose_worker_model(
        &run.state,
        topic_id,
        &run_models,
        open.agent.as_deref(),
        open.task.as_deref(),
        open.model.as_deref(),
    )
    .await;
    // A refused open leaves no row. The next recorded open may
    // belong to a later request naming a different agent.
    let open = match journal_entry_at(&run.replay, current_seq) {
        Some(entry)
            if entry.kind == "worker"
                && entry.request.get("action").and_then(Value::as_str) == Some("open")
                && entry.request["open"]["agent"].as_str() == open.agent.as_deref() =>
        {
            let recorded = entry
                .request
                .get("open")
                .cloned()
                .ok_or_else(|| "recorded worker open has no creation envelope".to_string())
                .and_then(|value| {
                    serde_json::from_value::<HeldWorkerOpen>(value)
                        .map_err(|error| error.to_string())
                });
            let recorded = match recorded {
                Ok(recorded) => recorded,
                Err(error) => {
                    return Outcome::Direct(Err(error));
                }
            };
            if let Some(choice) = entry
                .request
                .get("model_choice")
                .cloned()
                .and_then(|choice| serde_json::from_value(choice).ok())
            {
                chosen.choice = choice;
            }
            // The opening settled the worker's model, so what
            // its task names now is left unread.
            chosen.key.clone_from(&recorded.model);
            chosen.opened_on = entry
                .request
                .get("opened_on")
                .cloned()
                .and_then(|identity| serde_json::from_value(identity).ok());
            // The script's names are read again in the
            // catalogues the opening read them in.
            let resolved_agent = entry.request["resolved_agent"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| recorded.agent.clone())
                .unwrap_or_else(|| BARE_WORKFLOW_AGENT_ID.to_owned());
            let catalogues = match held_worker_catalogues(
                &run.state,
                topic_id,
                &run_models,
                &chosen,
                &resolved_agent,
                recorded.task.as_deref(),
                recorded.fallback_model.is_some(),
            )
            .await
            {
                Ok(catalogues) => catalogues,
                Err(error) => {
                    return Outcome::Direct(Err(format!("HeldWorkerError: {error}")));
                }
            };
            if !held_worker_replay_matches(&catalogues, &open, &recorded) {
                return Outcome::Direct(Err("NondeterministicReplayError".into()));
            }
            let mut creation = recorded;
            if let Some(id) = entry.request["resolved_agent"].as_str() {
                creation.agent = Some(id.to_owned());
            }
            creation
        }
        _ => {
            match resolve_held_worker_open(&run.state, topic_id, &run_models, &chosen, open).await {
                Ok((open, opened_on)) => {
                    chosen.opened_on = opened_on;
                    open
                }
                Err(error) => {
                    return Outcome::Direct(Err(format!("HeldWorkerError: {error}")));
                }
            }
        }
    };
    let mut request = serde_json::json!({
        "action": "open",
        "open": serde_json::to_value(&open).expect("held worker open serialises"),
    });
    if open.agent != requested_agent {
        // Match the script's selector on replay and keep the identity chosen at open.
        request["open"]["agent"] = serde_json::json!(requested_agent);
        request["resolved_agent"] = serde_json::json!(open.agent);
    }
    let hash = journal_args_hash(&request);
    // Who chose the model, and which model its key named, are a
    // record of the opening, not part of what the script asked
    // for.
    request["model_choice"] = serde_json::json!(chosen.choice);
    request["opened_on"] = serde_json::json!(chosen.opened_on);
    run.take_seq();
    let existing = journal_entry_at(&run.replay, current_seq);
    if run.withdraws(existing) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = match existing {
        Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
            Err("NondeterministicReplayError".into())
        }
        Some(entry) if entry.status == "completed" => entry
            .result
            .clone()
            .ok_or_else(|| "completed worker entry has no result".to_string()),
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded worker failure".to_string())),
        // Started: the original run crashed between intent and
        // completion. The worker id is the entry id, so
        // re-completing lands the same identity it would have.
        Some(entry) => complete_worker_open(&run.state, entry.id, &open).await,
        None => {
            match run
                .state
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id,
                    seq: current_seq,
                    kind: "worker".into(),
                    args_hash: hash,
                    request,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
            {
                Ok(intent) => complete_worker_open(&run.state, intent.id, &open).await,
                Err(error) => Err(error.to_string()),
            }
        }
    };
    if let Ok(value) = result.as_ref()
        && let Some(worker_id) = value
            .get("worker_id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
    {
        run.held_workers.insert(
            worker_id,
            HeldWorker {
                model: WorkerModel {
                    choice: chosen.choice,
                    key: open.model.clone(),
                    opened_on: chosen.opened_on,
                },
                selected_model: Arc::new(std::sync::Mutex::new(open.model.clone())),
                open,
                session: Arc::new(std::sync::Mutex::new(None)),
                last_completed_at: Arc::new(std::sync::Mutex::new(chrono::Utc::now())),
            },
        );
    }
    Outcome::Ordered(current_seq, result)
}

pub(super) async fn close(run: &mut Run, worker_id: Uuid) -> Outcome<Result<Value, String>> {
    let run_id = run.run_id;
    // Closing a worker that was never open, or is already closed,
    // is a script error and consumes no journal seq — the same
    // treatment event-kind validation gets, so the verdict is
    // identical live and on replay.
    if !run.held_workers.contains_key(&worker_id) {
        return Outcome::Direct(Err(format!(
            "HeldWorkerError: worker {worker_id} is not an open worker of this run"
        )));
    }
    let current_seq = run.take_seq();
    let request = serde_json::json!({
        "action": "close", "worker_id": worker_id, "closed_by": "script",
    });
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(&run.replay, current_seq);
    if run.withdraws(existing) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = match existing {
        Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
            Err("NondeterministicReplayError".into())
        }
        Some(entry) if entry.status == "completed" => entry
            .result
            .clone()
            .ok_or_else(|| "completed worker entry has no result".to_string()),
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded worker failure".to_string())),
        Some(entry) => complete_worker_close(&run.state, entry.id, worker_id, "script").await,
        None => {
            match run
                .state
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id,
                    seq: current_seq,
                    kind: "worker".into(),
                    args_hash: hash,
                    request,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
            {
                Ok(intent) => {
                    complete_worker_close(&run.state, intent.id, worker_id, "script").await
                }
                Err(error) => Err(error.to_string()),
            }
        }
    };
    if result.is_ok() {
        run.held_workers.remove(&worker_id);
        // A wake still owed to this worker would have the script send to it.
        if let Err(error) = run
            .state
            .storage
            .reconsider_board_wakes(Some(run_id), Some(worker_id))
            .await
        {
            tracing::warn!(%run_id, %worker_id, %error, "failed to withdraw a closed worker's board wake");
        }
    }
    Outcome::Ordered(current_seq, result)
}

pub(super) async fn staleness(run: &Run, worker_id: Uuid) -> Outcome<Result<Value, String>> {
    let run_id = run.run_id;
    let Some(worker) = run.held_workers.get(&worker_id) else {
        return Outcome::Direct(Err(format!(
            "HeldWorkerError: worker {worker_id} is not an open worker of this run"
        )));
    };
    let current_seq = run.take_seq();
    if run.withdraws(journal_entry_at(&run.replay, current_seq)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let request = serde_json::json!({
        "action": "staleness", "worker_id": worker_id,
    });
    let hash = journal_args_hash(&request);
    let result = match journal_entry_at(&run.replay, current_seq) {
        Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
            Err("NondeterministicReplayError".into())
        }
        // Replay returns the RECORDED reading. Idle time is
        // wall-clock, so a fresh measurement here would differ
        // from the one the script branched on live.
        Some(entry) if entry.status == "completed" => entry
            .result
            .clone()
            .ok_or_else(|| "completed worker entry has no result".to_string()),
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded worker failure".to_string())),
        existing => {
            let reading = held_worker_staleness_reading(&run.state.active_config(), worker);
            match existing {
                Some(entry) => run
                    .state
                    .complete_workflow_journal_entry(entry.id, reading.clone())
                    .await
                    .map(|_| reading)
                    .map_err(|error| error.to_string()),
                None => {
                    match run
                        .state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "worker".into(),
                            args_hash: hash,
                            request,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(intent) => run
                            .state
                            .complete_workflow_journal_entry(intent.id, reading.clone())
                            .await
                            .map(|_| reading)
                            .map_err(|error| error.to_string()),
                        Err(error) => Err(error.to_string()),
                    }
                }
            }
        }
    };
    Outcome::Ordered(current_seq, result)
}
