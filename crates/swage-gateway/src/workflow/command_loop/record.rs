//! Keep script log and phase records in journal order without a reply.

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::journal_args_hash;

use super::Run;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn write(run: &Run, kind: String, message: String) {
    let run_id = run.run_id;
    let request = serde_json::json!({ "message": message });
    let current_seq = run.take_seq();
    // Replay check like every other journalled command: a resumed
    // script re-emits its logs, and the recorded row already
    // holds them — re-inserting would collide on (run_id, seq).
    if journal_entry_at(&run.replay, current_seq).is_some() {
        return;
    }
    if let Ok(intent) = run
        .state
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: current_seq,
            kind,
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
    {
        let _ = run
            .state
            .complete_workflow_journal_entry(intent.id, Value::Null)
            .await;
    }
}
