//! Arm, confirm and abandon timers. Only confirmation journals a win.

use std::sync::Arc;

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::journal_args_hash;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{Outcome, Run};
use crate::workflow::journal::journal_entry_at;
use crate::workflow::parking::RunParking;
use crate::workflow::replay_order::ReplayOrder;

pub(super) async fn arm(
    run: &mut Run,
    ms: u64,
    timer_id: u64,
) -> Outcome<Result<Value, String>, u64> {
    let run_id = run.run_id;
    let current_seq = run.take_seq();
    let request_json = serde_json::json!({ "ms": ms });
    let hash = journal_args_hash(&request_json);
    // A completed timer entry replays instantly, so a wait the
    // timer won wakes the same way on resume. A started entry is
    // re-armed with its REMAINING time from the recorded start —
    // durable waits are wall-clock, so a four-hour sleep
    // interrupted at hour three owes one hour, not four (a
    // parked run's wake replays through exactly this arm). The
    // intent is written here, in the loop, so timer_entries is
    // populated before any ConfirmTimer can arrive.
    let (entry_id, effective_ms) = match journal_entry_at(&run.replay, current_seq) {
        Some(entry) if entry.args_hash != hash => {
            return Outcome::Direct(Err("NondeterministicReplayError".into()));
        }
        Some(entry) if entry.status == "completed" => {
            run.timer_entries.insert(timer_id, None);
            let result = entry
                .result
                .clone()
                .ok_or_else(|| "completed timer entry has no result".to_string());
            return Outcome::Ordered(current_seq, result);
        }
        Some(entry) => {
            let elapsed = (chrono::Utc::now() - entry.started_at)
                .num_milliseconds()
                .max(0) as u64;
            (entry.id, ms.saturating_sub(elapsed))
        }
        None => {
            match run
                .state
                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                    run_id,
                    seq: current_seq,
                    kind: "timer".into(),
                    args_hash: hash,
                    request: request_json,
                    effect_kind: None,
                    idempotency_key: None,
                    target_kind: None,
                })
                .await
            {
                Ok(intent) => (intent.id, ms),
                Err(error) => {
                    return Outcome::Direct(Err(error.to_string()));
                }
            }
        }
    };
    run.timer_entries.insert(timer_id, Some(entry_id));
    Outcome::Pending(current_seq, effective_ms)
}

pub(super) async fn fire(
    effective_ms: u64,
    current_seq: u64,
    order: Arc<ReplayOrder>,
    abandon: CancellationToken,
    cancellation: CancellationToken,
    reply: oneshot::Sender<Result<Value, String>>,
) {
    tokio::select! {
        // One that ran out while the run was down, or as it
        // was taken up, comes after all the script had heard.
        () = async {
            tokio::time::sleep(std::time::Duration::from_millis(effective_ms)).await;
            order.turn_of(current_seq).await;
        } => {
            // Reporting only — the entry is completed by
            // ConfirmTimer once the race declares this
            // firing the winner. A firing the race ignores
            // (its wait() already took a completion) leaves
            // the entry `started`.
            let _ = reply.send(Ok(serde_json::json!({ "fired": true })));
        }
        () = abandon.cancelled() => {}
        () = cancellation.cancelled() => {
            let _ = reply.send(Err("WorkflowCancelledError: timer cancelled".into()));
        }
    }
}

pub(super) async fn confirm(
    run: &Run,
    parking: &mut RunParking,
    order: &ReplayOrder,
    timer_id: u64,
) -> Outcome<Result<(), String>> {
    parking.disarm_timer(timer_id);
    let result = match run.timer_entries.get(&timer_id) {
        // Replayed-completed: nothing to write.
        Some(None) => Ok(()),
        Some(Some(entry_id)) => match run
            .state
            .complete_workflow_journal_entry(*entry_id, serde_json::json!({"fired": true}))
            .await
        {
            Ok(entry) => {
                // The script has heard it go off already.
                order
                    .put_before_the_unheard(run.state.storage.as_ref(), run.run_id, entry.seq)
                    .await;
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        },
        None => Err("WaitTimerError: unknown timer id".into()),
    };
    Outcome::Direct(result)
}

pub(super) fn abandon(parking: &mut RunParking, timer_id: u64) {
    if let Some(token) = parking.disarm_timer(timer_id) {
        token.cancel();
    }
}
