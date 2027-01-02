//! What a reader of a run is given of replies that may repeat a private
//! exchange.
//!
//! The script is always handed what its worker replied, and the run's record
//! keeps it. A worker that wrote or was sent private messages on the board can
//! repeat them there, whatever it was asked. Nothing can tell a reply that does
//! from one that doesn't, so each is treated as though it did, for any reader
//! who had no part in the exchange: an agent is told that the reply is
//! withheld, and the person, whose record it is, opens it knowingly.
//!
//! What the script goes on to do with a reply is the script's own act. Its
//! result, and whatever it gives another worker, are read as they stand.

use std::collections::HashSet;

use serde_json::Value;
use swage_core::StorageError;
use swage_protocol::client::workflow::{
    WorkflowJournalEntry, WorkflowJournalResult, WorkflowPrivateExchange, WorkflowRun,
    WorkflowRunTerminalAccount,
};
use uuid::Uuid;

use crate::{config_change::RouteCaller, state::AppState};

/// Whom a run is read for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RunReader {
    Person,
    /// The agent at work in this session, which may be a member of the board.
    Session(Uuid),
}

impl RunReader {
    pub(super) fn of(caller: &RouteCaller) -> Self {
        caller.session_id().map_or(Self::Person, Self::Session)
    }

    async fn private_replies(
        self,
        state: &AppState,
        runs: &[Uuid],
    ) -> Result<HashSet<Uuid>, StorageError> {
        let session = match self {
            Self::Person => None,
            Self::Session(id) => Some(id),
        };
        state.storage.workflow_private_replies(runs, session).await
    }

    fn keep(self, output: &mut Value) -> WorkflowPrivateExchange {
        match self {
            Self::Person => WorkflowPrivateExchange::ReplyMayRepeat,
            Self::Session(_) => {
                *output = Value::Null;
                WorkflowPrivateExchange::ReplyWithheld
            }
        }
    }
}

pub(super) async fn keep_from(
    state: &AppState,
    run_id: Uuid,
    reader: RunReader,
    journal: &mut [WorkflowJournalEntry],
) -> Result<(), StorageError> {
    let replies = reader.private_replies(state, &[run_id]).await?;
    for entry in journal {
        if let Some(WorkflowJournalResult::AgentCall { output, .. }) = &mut entry.result
            && replies.contains(&entry.id)
        {
            entry.private_exchange = Some(reader.keep(output));
        }
    }
    Ok(())
}

/// The same for the replies an ending recovered from a run that never
/// returned. Where the store cannot say which are private, all are taken to
/// be, so that an ending already reached is still told.
pub(crate) async fn keep_partial_results_from(
    state: &AppState,
    run_id: Uuid,
    reader: RunReader,
    account: &mut WorkflowRunTerminalAccount,
) {
    let Some(partial) = &mut account.partial_results else {
        return;
    };
    let replies = reader
        .private_replies(state, &[run_id])
        .await
        .inspect_err(|error| tracing::warn!(%error, "taking every recovered reply as private"))
        .ok();
    for result in &mut partial.results {
        if replies
            .as_ref()
            .is_none_or(|replies| replies.contains(&result.journal_entry_id))
        {
            result.private_exchange = Some(reader.keep(&mut result.output));
        }
    }
}

pub(super) async fn keep_from_runs(state: &AppState, reader: RunReader, runs: &mut [WorkflowRun]) {
    for run in runs {
        if let Some(account) = &mut run.terminal_account {
            keep_partial_results_from(state, run.id, reader, account).await;
        }
    }
}
