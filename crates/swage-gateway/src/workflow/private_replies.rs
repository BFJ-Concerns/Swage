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

    /// `known` is false where nothing could say whether there was an exchange.
    fn keep(self, output: &mut Value, known: bool) -> WorkflowPrivateExchange {
        if matches!(self, Self::Session(_)) {
            *output = Value::Null;
        }
        match (self, known) {
            (Self::Person, true) => WorkflowPrivateExchange::ReplyMayRepeat,
            (Self::Person, false) => WorkflowPrivateExchange::ReplyUnchecked,
            (Self::Session(_), true) => WorkflowPrivateExchange::ReplyWithheld,
            (Self::Session(_), false) => WorkflowPrivateExchange::ReplyWithheldUnchecked,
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
            entry.private_exchange = Some(reader.keep(output, true));
        }
    }
    Ok(())
}

/// The same for the replies an ending recovered from a run that never
/// returned. Where the store cannot say which are private, all are treated
/// as though they were, so that an ending already reached is still told, and
/// each says that it could not be checked.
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
        .inspect_err(|error| tracing::warn!(%error, "cannot tell which recovered replies may repeat a private message"))
        .ok();
    for result in &mut partial.results {
        if replies
            .as_ref()
            .is_none_or(|replies| replies.contains(&result.journal_entry_id))
        {
            result.private_exchange = Some(reader.keep(&mut result.output, replies.is_some()));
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::Ordering};

    use serde_json::json;

    use super::*;
    use crate::test_support::{MockProvider, MockStorage};

    /// A reply whose exchanges cannot be read is kept as closely as one known
    /// to follow a private message, and neither reader is told that it does.
    #[tokio::test]
    async fn a_recovered_reply_that_cannot_be_checked_is_said_to_be_unchecked() {
        let storage = Arc::new(MockStorage::new());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(MockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let recovered: WorkflowRunTerminalAccount = serde_json::from_value(json!({
            "ending": {"ending": "cancelled"},
            "workers": {"done": [], "failed": [], "cut_short": [], "unsettled": []},
            "partial_results": {"reason": "cancelled", "results": [
                {"journal_entry_id": Uuid::new_v4(), "seq": 1, "output": "Plates ready."}
            ]},
            "settled_at": "2026-12-31T00:00:00Z"
        }))
        .unwrap();
        for (reader, shown) in [
            (RunReader::Person, json!("Plates ready.")),
            (RunReader::Session(Uuid::new_v4()), Value::Null),
        ] {
            let mut told = Vec::new();
            for unreadable in [false, true] {
                let reads = &storage.fail_private_reply_reads;
                reads.store(unreadable, Ordering::Relaxed);
                let mut account = recovered.clone();
                keep_partial_results_from(&state, Uuid::new_v4(), reader, &mut account).await;
                told.push(account.partial_results.unwrap().results.remove(0));
            }
            assert_eq!(told[0].output, json!("Plates ready."));
            assert_eq!(told[0].private_exchange, None);
            assert_eq!(told[1].output, shown);
            let expected = match reader {
                RunReader::Person => WorkflowPrivateExchange::ReplyUnchecked,
                RunReader::Session(_) => WorkflowPrivateExchange::ReplyWithheldUnchecked,
            };
            assert_eq!(told[1].private_exchange, Some(expected));
        }
    }
}
