//! A settled command replays without touching membership or followers.
//! If the write survived but its reply did not, retry with the same intent id.

use serde_json::{Value, json};
use swage_protocol::client::workflow::board::{BoardDestination, BoardPostRequest, BoardSetup};
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{DiscussionOpen, journal_args_hash};
use uuid::Uuid;

use super::{Outcome, Run};
use crate::error::ApiError;
use crate::workflow::board::{BoardAccess, BoardCaller, opening_directory};
use crate::workflow::host::BoardAction;
use crate::workflow::journal::journal_entry_at;

pub(super) async fn execute(run: &Run, action: BoardAction) -> Outcome<Result<Value, String>> {
    let seq = run.next_seq();
    let request = json!(action);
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
                    .unwrap_or_else(|| "board command failed".into())),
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
                // Compare every argument on replay, but the directory and
                // discussion belong on the board. A run's journal also
                // goes to observers and live subscribers.
                request: crate::workflow::journal::board_request(&request),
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

    let opened = match action {
        BoardAction::Open { setup } => open_board(run, entry_id, setup).await,
        BoardAction::OpenDiscussion(discussion) => open_discussion(run, entry_id, discussion)
            .await
            .map_err(|error| error.to_string()),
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

async fn open_board(run: &Run, entry_id: Uuid, setup: BoardSetup) -> Result<Value, String> {
    let board = opening_directory(run.run_id, setup, |id| run.held_workers.contains_key(&id))?;
    let opened = run
        .state
        .storage
        .open_workflow_board(entry_id, board)
        .await
        .map_err(|error| error.to_string())?;
    if !opened {
        return Err("The run has ended or already has a board.".into());
    }
    Ok(json!({"run_id": run.run_id}))
}

async fn open_discussion(
    run: &Run,
    entry_id: Uuid,
    discussion: DiscussionOpen,
) -> Result<Value, ApiError> {
    let run_id = run.run_id;
    let caller = BoardCaller::Script { run_id, entry_id };
    let access = BoardAccess::resolve(run.state.storage.as_ref(), run_id, caller).await?;
    let request = BoardPostRequest {
        request_id: entry_id,
        destination: BoardDestination::Open {
            title: discussion.title,
        },
        body: discussion.body,
        addressed: Vec::new(),
        reply_to: None,
        answers: None,
    };
    let receipt = access
        .send(&run.state, request, discussion.followers)
        .await?;
    Ok(json!({
        "run_id": run_id,
        "discussion_id": receipt.post.id,
        "post_id": receipt.post.id,
    }))
}
