//! Open a decision once. An unanswered decision belongs to the loop
//! until it is answered or the run parks.

use serde_json::Value;
use swage_storage::{NewWorkflowJournalIntent, NewWorkflowRunHold};
use swage_workflow::{HoldRequest, journal_args_hash};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Outcome, Run};
use crate::websocket::ServerEvent;
use crate::workflow::hold::settle_answered_hold;
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;
use crate::workflow::parking::Question;

pub(super) async fn raise(
    run: &Run,
    request: HoldRequest,
    cancellation: CancellationToken,
) -> Outcome<Result<Value, String>, (Uuid, Question)> {
    let run_id = run.run_id;
    // The raise-time rule is checked before a seq is consumed,
    // so a refused hold is deterministic across live runs and
    // replays alike and leaves the journal's sequence alone.
    let verdicts = match request.validated_verdicts() {
        Ok(verdicts) => verdicts,
        Err(error) => {
            return Outcome::Direct(Err(error));
        }
    };
    let content = request.content.trim().to_owned();
    let current_seq = run.take_seq();
    let request_json = serde_json::json!({
        "action": "raise", "content": content, "verdicts": verdicts,
    });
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
            .ok_or_else(|| "completed hold entry has no result".to_string());
        return Outcome::Ordered(current_seq, result);
    }
    if let Some(entry) = existing.as_ref().filter(|entry| entry.status == "failed") {
        let error = entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded hold failure".into());
        return Outcome::Ordered(current_seq, Err(error));
    }
    let entry_id = match existing {
        Some(entry) => entry.id,
        None => match run
            .state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "hold".into(),
                args_hash: hash,
                request: request_json,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
        {
            Ok(entry) => entry.id,
            Err(error) => {
                return Outcome::Direct(Err(error.to_string()));
            }
        },
    };
    // Opening the hold is idempotent on the raising entry, so a
    // started entry redone after a crash reads its own decision
    // back instead of opening a second one.
    #[cfg(test)]
    crate::workflow::staged_pauses::workflow_pause_test_hook::pause(
        crate::workflow::staged_pauses::PAUSE_BEFORE_OPEN_HOLD,
        entry_id,
    )
    .await;
    let hold = match run
        .state
        .storage
        .create_workflow_run_hold(NewWorkflowRunHold {
            run_id,
            journal_entry_id: entry_id,
            content,
            verdicts,
        })
        .await
    {
        Ok(hold) => hold,
        Err(error) => {
            return Outcome::Direct(Err(error.to_string()));
        }
    };
    // The journal intent can reach readers before the hold exists.
    // Announce the open decision even when the run cannot park.
    let _ = run
        .state
        .broadcast
        .send(ServerEvent::WorkflowRunUpdated { run_id });
    match settle_answered_hold(&run.state, entry_id, hold.id).await {
        Ok(Some(result)) => Outcome::Ordered(current_seq, Ok(result)),
        Err(error) => Outcome::Direct(Err(error)),
        Ok(None) => Outcome::Pending(
            current_seq,
            (
                entry_id,
                Question::Hold {
                    id: hold.id,
                    cancellation,
                },
            ),
        ),
    }
}
