//! Evaluate a wake condition beside the loop.

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{GateRequest, journal_args_hash};
use tokio_util::sync::CancellationToken;

use super::{Outcome, Run};
use crate::workflow::journal::journal_entry_at;
use crate::workflow::wake_gate::complete_gate_entry;

pub(super) fn evaluate(
    run: &Run,
    request: GateRequest,
    cancellation: CancellationToken,
) -> Outcome<
    Result<Value, String>,
    impl Future<Output = Result<Value, String>> + Send + 'static + use<>,
> {
    let run_id = run.run_id;
    let current_seq = run.take_seq();
    let request_json = serde_json::to_value(&request).expect("gate request serialises");
    let hash = journal_args_hash(&request_json);
    let existing = journal_entry_at(&run.replay, current_seq).cloned();
    let state = run.state.clone();
    Outcome::Pending(current_seq, async move {
        match existing {
            Some(entry) if entry.args_hash != hash => {
                Err("NondeterministicReplayError".into())
            }
            Some(entry) if entry.status == "completed" => {
                entry
                    .result
                    .clone()
                    .ok_or_else(|| "completed gate entry has no result".to_string())
            }
            Some(entry) if entry.status == "failed" => Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded gate failure".to_string())),
            Some(entry) => {
                complete_gate_entry(&state, run_id, entry.id, request, cancellation)
                    .await
            }
            None if request.criteria.trim().is_empty() => Err(
                "RunEventError: gate() needs `criteria`, a sentence saying what would be worth waking for"
                    .into(),
            ),
            None => {
                match state
                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                        run_id,
                        seq: current_seq,
                        kind: "gate".into(),
                        args_hash: hash,
                        request: request_json,
                        effect_kind: None,
                        idempotency_key: None,
                        target_kind: None,
                    })
                    .await
                {
                    Ok(intent) => {
                        complete_gate_entry(
                            &state,
                            run_id,
                            intent.id,
                            request,
                            cancellation,
                        )
                        .await
                    }
                    Err(error) => Err(error.to_string()),
                }
            }
        }
    })
}
