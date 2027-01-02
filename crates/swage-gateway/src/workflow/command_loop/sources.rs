//! Read the sources captured for this run.

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::journal_args_hash;

use super::{Outcome, Run};
use crate::workflow::captured_sources::complete_captured_sources;
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn captured(run: &Run) -> Outcome<Result<Value, String>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let current_seq = run.take_seq();
    if run.withdraws(journal_entry_at(&run.replay, current_seq)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let request = serde_json::json!({"action": "captured_sources"});
    let hash = journal_args_hash(&request);
    let result = match journal_entry_at(&run.replay, current_seq) {
        Some(entry) if entry.kind != "captured_sources" || entry.args_hash != hash => {
            Err("NondeterministicReplayError".into())
        }
        Some(entry) if entry.status == "completed" => entry
            .result
            .clone()
            .ok_or_else(|| "completed captured-sources entry has no result".into()),
        Some(entry) if entry.status == "failed" => Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded captured-sources failure".into())),
        Some(entry) => complete_captured_sources(&run.state, run_id, topic_id, entry.id).await,
        None => match run
            .state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "captured_sources".into(),
                args_hash: hash,
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
        {
            Ok(intent) => complete_captured_sources(&run.state, run_id, topic_id, intent.id).await,
            Err(error) => Err(error.to_string()),
        },
    };
    Outcome::Ordered(current_seq, result)
}
