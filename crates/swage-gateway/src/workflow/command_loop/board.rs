//! Board commands use the same journal positions and replay order as
//! other script calls. Keep a read's snapshot in its completed result.
//! Use the intent id as the retry key for any work outside the journal.

use serde_json::{Value, json};
use swage_protocol::client::workflow::board::BoardSetup;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::journal_args_hash;

use super::{Outcome, Run};
use crate::workflow::board::opening_directory;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn open(run: &Run, setup: BoardSetup) -> Outcome<Result<Value, String>> {
    let seq = run.next_seq();
    let request = json!({"action": "open", "setup": setup});
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(&run.replay, seq);
    if existing.is_some_and(|entry| entry.kind != "board" || entry.args_hash != hash) {
        return Outcome::Direct(Err("NondeterministicReplayError".into()));
    }
    run.take_seq();
    let entry_id = match existing {
        Some(entry) if entry.status == "completed" => {
            return Outcome::Ordered(
                seq,
                entry
                    .result
                    .clone()
                    .ok_or_else(|| "missing board result".into()),
            );
        }
        Some(entry) if entry.status == "failed" => {
            return Outcome::Ordered(
                seq,
                Err(entry
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "board opening failed".into())),
            );
        }
        Some(entry) => entry.id,
        None => match run
            .state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.run_id,
                seq,
                kind: "board".into(),
                args_hash: hash,
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
        {
            Ok(intent) => intent.id,
            Err(error) => return Outcome::Direct(Err(error.to_string())),
        },
    };

    let opened = match opening_directory(run.run_id, setup, |id| run.held_workers.contains_key(&id))
    {
        Ok(board) => match run.state.storage.open_workflow_board(entry_id, board).await {
            Ok(true) => Ok(json!({"run_id": run.run_id})),
            Ok(false) => Err("The run has ended or already has a board.".to_owned()),
            Err(error) => Err(error.to_string()),
        },
        Err(error) => Err(error),
    };
    let result = match opened {
        Ok(value) => run
            .state
            .complete_workflow_journal_entry(entry_id, value.clone())
            .await
            .map(|_| value)
            .map_err(|error| error.to_string()),
        Err(message) => run
            .state
            .fail_workflow_journal_entry(entry_id, &message)
            .await
            .map_err(|error| error.to_string())
            .and(Err(message)),
    };
    Outcome::Ordered(seq, result)
}
