//! What a failed run leaves for whoever picks it up: the agent call that
//! ended it, the events around that call, and what could not be attributed.

use std::sync::Arc;

use serde_json::Value;
use swage_protocol::client::workflow::{
    WorkflowHandoverEvent, WorkflowHandoverEventDelivery, WorkflowHandoverFailedCall,
    WorkflowHandoverFailedCallRef, WorkflowRunHandover,
};
use swage_storage::Storage;
use uuid::Uuid;

use super::ending::author_error_sentence;
use super::journal::{has_workflow_worker, is_positional_journal_entry};

#[derive(Clone, Copy)]
pub(super) struct FailedAgentCallRef {
    pub(super) journal_entry_id: Uuid,
    pub(super) seq: u64,
}

impl FailedAgentCallRef {
    pub(super) fn host_reference(self) -> String {
        self.journal_entry_id.to_string()
    }
}

async fn failed_agent_call_handover(
    storage: &Arc<dyn Storage>,
    run_id: Uuid,
    failed_call_ref: FailedAgentCallRef,
) -> Option<WorkflowRunHandover> {
    let journal = storage.list_workflow_journal(run_id).await.ok()?;
    let failed_call = journal.iter().find(|entry| {
        entry.id == failed_call_ref.journal_entry_id
            && entry.seq == failed_call_ref.seq
            && entry.kind == "agent_call"
            && entry.status == "failed"
    })?;
    let call_error = failed_call.error_message.as_deref()?;
    let previous_agent_call_seq = journal
        .iter()
        .filter(|entry| entry.seq < failed_call.seq && has_workflow_worker(entry))
        .map(|entry| entry.seq)
        .max();
    let events = storage
        .list_workflow_run_events(run_id)
        .await
        .ok()?
        .into_iter()
        .filter_map(|event| {
            // This sequence window is deterministic for sequential agent calls.
            // Concurrent calls need structural event-to-call linkage before this
            // delivery can be attributed to one call without ambiguity.
            let delivery = match event.delivered_wake_seq {
                Some(delivery_seq)
                    if delivery_seq < failed_call.seq
                        && previous_agent_call_seq
                            .is_none_or(|previous| delivery_seq > previous) =>
                {
                    WorkflowHandoverEventDelivery::DeliveredToFailedCall
                }
                // Withdrawn before any wait took it, so nothing is owed.
                None if event.delivered_at.is_some() => return None,
                None => WorkflowHandoverEventDelivery::Pending,
                Some(_) => return None,
            };
            Some(WorkflowHandoverEvent {
                id: event.id,
                seq: event.seq,
                kind: event.kind,
                journal_entry_id: event.journal_entry_id,
                delivery,
            })
        })
        .collect::<Vec<_>>();
    let last_journal_seq = journal
        .iter()
        .filter(|entry| is_positional_journal_entry(entry))
        .map(|entry| entry.seq)
        .max()?;
    let events_delivered_to_failed_call = events
        .iter()
        .filter(|event| event.delivery == WorkflowHandoverEventDelivery::DeliveredToFailedCall)
        .count() as u64;
    let events_pending = (events.len() as u64).saturating_sub(events_delivered_to_failed_call);
    Some(WorkflowRunHandover::Interrupted {
        failure: format!("Agent call {} failed: {call_error}", failed_call.id),
        failed_call: WorkflowHandoverFailedCall {
            journal_entry_id: failed_call.id,
            seq: failed_call.seq,
            // The find above filters on kind == "agent_call".
            kind: swage_protocol::client::workflow::WorkflowJournalEntryKind::AgentCall,
            label: failed_call
                .request
                .get("label")
                .and_then(Value::as_str)
                .map(str::to_string),
            error: call_error.to_string(),
        },
        last_journal_seq,
        events_delivered_to_failed_call,
        events_pending,
        events,
    })
}

pub(super) fn degraded_failed_run_handover(terminal_error: Option<&str>) -> WorkflowRunHandover {
    if let Some(failure) = author_error_sentence(terminal_error) {
        return WorkflowRunHandover::AuthorError { failure };
    }
    WorkflowRunHandover::InterruptedUnattributed {
        failure: "The workflow failed without an attributable agent-call identity.".to_string(),
        terminal_error: terminal_error.map(str::to_string),
    }
}

fn reconstruction_failed_handover(
    failed_call: FailedAgentCallRef,
    terminal_error: Option<&str>,
) -> WorkflowRunHandover {
    WorkflowRunHandover::ReconstructionFailed {
        failure: "The journal read-back failed for a known agent call.".to_string(),
        failed_call: WorkflowHandoverFailedCallRef {
            journal_entry_id: failed_call.journal_entry_id,
            seq: failed_call.seq,
        },
        terminal_error: terminal_error.map(str::to_string),
    }
}

pub(super) async fn durable_failed_agent_call_handover(
    storage: &Arc<dyn Storage>,
    run_id: Uuid,
    failed_call: FailedAgentCallRef,
    terminal_error: Option<&str>,
) -> WorkflowRunHandover {
    failed_agent_call_handover(storage, run_id, failed_call)
        .await
        .unwrap_or_else(|| reconstruction_failed_handover(failed_call, terminal_error))
}

#[cfg(test)]
mod tests;
