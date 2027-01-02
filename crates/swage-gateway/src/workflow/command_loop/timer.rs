//! Arm, confirm and abandon timers. Only confirmation journals a win.

use std::sync::Arc;

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::journal_args_hash;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Outcome, Run};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;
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
    let existing = journal_entry_at(&run.replay, current_seq);
    if run.withdraws(existing) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let (entry_id, effective_ms) = match existing {
        Some(entry) if entry.args_hash != hash => {
            return Outcome::Direct(Err("NondeterministicReplayError".into()));
        }
        Some(entry) if entry.status == "completed" => {
            run.timer_entries.insert(timer_id, (current_seq, None));
            return Outcome::Pending(current_seq, 0);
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
    run.timer_entries
        .insert(timer_id, (current_seq, Some(entry_id)));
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
        fired = async {
            if effective_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(effective_ms)).await;
            }
            order.fire(current_seq, &abandon).await
        } => {
            if !fired {
                return;
            }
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
    order: &ReplayOrder,
    seq: u64,
    entry: Option<Uuid>,
) -> Result<(), String> {
    let Some(entry_id) = entry else {
        // A replayed win already has its place.
        return Ok(());
    };
    // The win and its place go in together. A run that stopped between the
    // two would hear the answers this timer beat before it.
    let (unheard, from) = order.still_unheard(seq);
    run.state
        .complete_heard_workflow_entry(entry_id, serde_json::json!({"fired": true}), unheard, from)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}
