//! Post, await and acknowledge run events. An unanswered wait can park.

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{AwaitEventRequest, EventDelivery, RunEventPost, journal_args_hash};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Outcome, Run};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;
use crate::workflow::parking::Question;
use crate::workflow::run_event::{
    answer_await_event, complete_event_post, complete_events_delivery, normalise_run_event_kind,
    serves_specialists,
};
use crate::workflow::store_retry::StepRetry;

pub(super) async fn post(run: &Run, mut event: RunEventPost) -> Outcome<Result<Value, String>> {
    let run_id = run.run_id;
    // Kind validation consumes no journal seq, so it is
    // deterministic across live runs and replays alike.
    event.kind = match normalise_run_event_kind(&event.kind) {
        Ok(kind) => kind,
        Err(error) => {
            return Outcome::Direct(Err(error));
        }
    };
    let current_seq = run.take_seq();
    let request_json = serde_json::json!({
        "action": "post", "kind": event.kind, "payload": event.payload,
    });
    let hash = journal_args_hash(&request_json);
    let existing = journal_entry_at(&run.replay, current_seq);
    if run.withdraws(existing) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = match existing {
        Some(entry) if entry.args_hash != hash => Err("NondeterministicReplayError".into()),
        Some(entry) if entry.status == "completed" => entry
            .result
            .clone()
            .ok_or_else(|| "completed event entry has no result".to_string()),
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded event failure".to_string())),
        // Started: the original run crashed between intent and
        // completion. The row insert is idempotent on the entry
        // id, so re-completing never duplicates the event.
        Some(entry) => complete_event_post(&run.state, run_id, entry.id, event).await,
        None => {
            match run
                .state
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id,
                    seq: current_seq,
                    kind: "event".into(),
                    args_hash: hash,
                    request: request_json,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
            {
                Ok(intent) => complete_event_post(&run.state, run_id, intent.id, event).await,
                Err(error) => Err(error.to_string()),
            }
        }
    };
    Outcome::Ordered(current_seq, result)
}

pub(super) async fn deliver(run: &Run, selection: EventDelivery) -> Outcome<Result<Value, String>> {
    let run_id = run.run_id;
    let current_seq = run.take_seq();
    let mut request_json = serde_json::to_value(&selection).expect("event selection");
    request_json["action"] = serde_json::json!("deliver");
    let hash = journal_args_hash(&request_json);
    let existing = journal_entry_at(&run.replay, current_seq);
    if run.withdraws(existing) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = match existing {
        Some(entry) if entry.args_hash != hash => Err("NondeterministicReplayError".into()),
        Some(entry) if entry.status == "completed" => entry
            .result
            .clone()
            .ok_or_else(|| "completed event entry has no result".to_string()),
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded event failure".to_string())),
        // Started: the stamp is idempotent, so redoing it is safe.
        Some(entry) => {
            complete_events_delivery(&run.state, run_id, entry.id, current_seq, &selection).await
        }
        None => {
            match run
                .state
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id,
                    seq: current_seq,
                    kind: "event".into(),
                    args_hash: hash,
                    request: request_json,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
            {
                Ok(intent) => {
                    complete_events_delivery(&run.state, run_id, intent.id, current_seq, &selection)
                        .await
                }
                Err(error) => Err(error.to_string()),
            }
        }
    };
    Outcome::Ordered(current_seq, result)
}

pub(super) async fn await_event(
    run: &Run,
    request: AwaitEventRequest,
    cancellation: CancellationToken,
) -> Outcome<Result<Value, String>, (Uuid, Question)> {
    let run_id = run.run_id;
    if request.kinds.is_empty() {
        return Outcome::Direct(Err(
            "RunEventError: kinds must contain at least one namespaced event kind".into(),
        ));
    }
    let kinds = match request
        .kinds
        .iter()
        .map(|kind| normalise_run_event_kind(kind))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(kinds) => kinds,
        Err(error) => {
            return Outcome::Direct(Err(error));
        }
    };
    let current_seq = run.take_seq();
    let request_json = serde_json::json!({"action": "await", "kinds": kinds});
    let hash = journal_args_hash(&request_json);
    let existing = journal_entry_at(&run.replay, current_seq).cloned();
    if run.withdraws(existing.as_ref()) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    if existing
        .as_ref()
        .is_some_and(|entry| entry.args_hash != hash)
    {
        return Outcome::Direct(Err("NondeterministicReplayError".into()));
    }
    if let Some(entry) = existing
        .as_ref()
        .filter(|entry| entry.status == "completed")
    {
        let result = entry
            .result
            .clone()
            .ok_or_else(|| "completed await-event entry has no result".to_string());
        return Outcome::Ordered(current_seq, result);
    }
    if let Some(entry) = existing.as_ref().filter(|entry| entry.status == "failed") {
        let error = entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded await-event failure".into());
        return Outcome::Ordered(current_seq, Err(error));
    }
    let entry_id = match existing {
        Some(entry) => entry.id,
        None => {
            let intent = NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "await_event".into(),
                args_hash: hash,
                request: request_json,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            };
            let mut retry = StepRetry::default();
            loop {
                match run
                    .state
                    .create_workflow_journal_intent(intent.clone())
                    .await
                {
                    Ok(entry) => break entry.id,
                    Err(error) => {
                        let error = error.to_string();
                        if !serves_specialists(&kinds) {
                            return Outcome::Direct(Err(error));
                        }
                        if let Err(given_up) = retry
                            .failed(
                                &run.state,
                                run_id,
                                "wait for a request",
                                error,
                                &cancellation,
                            )
                            .await
                        {
                            return Outcome::Direct(Err(given_up));
                        }
                    }
                }
            }
        }
    };
    if cancellation.is_cancelled() {
        return Outcome::Direct(Err(WORK_STOPPED.into()));
    }
    match answer_await_event(
        &run.state,
        run_id,
        entry_id,
        current_seq,
        &kinds,
        &cancellation,
    )
    .await
    {
        Ok(Some(result)) => Outcome::Ordered(current_seq, Ok(result)),
        Ok(None) => Outcome::Pending(
            current_seq,
            (
                entry_id,
                Question::Event {
                    kinds,
                    cancellation,
                },
            ),
        ),
        Err(error) => Outcome::Direct(Err(error)),
    }
}
