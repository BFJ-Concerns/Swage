//! How a run ended, and the terminal account of its workers.
//!
//! The ending is read from the run's settled state and its journal. The
//! account names every worker with what became of it, a worker the run's
//! own end cut short as distinct from one that failed, with the results a
//! failed run still holds and the placements it keeps.

use std::collections::HashMap;

use serde_json::Value;
use swage_protocol::client::workflow::{
    WorkflowAttemptCause, WorkflowCutShortCause, WorkflowJournalEntryKind, WorkflowJournalResult,
    WorkflowPartialResult, WorkflowPartialResults, WorkflowRunEnding, WorkflowRunTerminalAccount,
    WorkflowWorkerAccount, WorkflowWorkerPartition, WorkflowWorkerTermination,
    WorkflowWorktreeCompletion,
};
use swage_storage::{Storage, WorkflowJournalRecord};
use uuid::Uuid;

use super::cancellation::recorded_cancellation;
use super::journal::{
    agent_call_attempt_turns, has_workflow_worker, interrupt_outstanding_rounds,
    is_agent_call_admission_refusal, journal_result_from_storage, recorded_dispatch_attempts,
};

/// The error recorded for an entry still in flight when its run is cancelled.
pub(super) const CANCELLED_JOURNAL_SETTLEMENT: &str = "WorkflowCancelledError: run cancelled";

/// What cut a worker short, recorded in the terminal account and on its
/// journal entry when the run ends with the worker still in flight.
fn run_end_settlement_detail(ending: &WorkflowRunEnding) -> &'static str {
    match ending {
        WorkflowRunEnding::Cancelled => CANCELLED_JOURNAL_SETTLEMENT,
        WorkflowRunEnding::Threw { .. } | WorkflowRunEnding::AuthorError { .. } => {
            "WorkflowRunEndedError: the run failed"
        }
        WorkflowRunEnding::WoundDown { .. } => "WorkflowRunEndedError: the run wound down",
        WorkflowRunEnding::Returned => "WorkflowRunEndedError: the run returned",
        WorkflowRunEnding::InterruptedWithoutResume { .. } => {
            "WorkflowRunEndedError: the run was interrupted"
        }
    }
}

pub(super) fn cut_short_termination(
    ending: &WorkflowRunEnding,
) -> Option<WorkflowWorkerTermination> {
    let cause = match ending {
        WorkflowRunEnding::Returned => WorkflowCutShortCause::RunReturned,
        WorkflowRunEnding::Threw { .. } | WorkflowRunEnding::AuthorError { .. } => {
            WorkflowCutShortCause::RunFailed
        }
        WorkflowRunEnding::Cancelled => WorkflowCutShortCause::RunCancelled,
        WorkflowRunEnding::WoundDown { .. } => WorkflowCutShortCause::RunWoundDown,
        WorkflowRunEnding::InterruptedWithoutResume { .. } => return None,
    };
    Some(WorkflowWorkerTermination::CutShort {
        cause,
        detail: Some(run_end_settlement_detail(ending).to_string()),
    })
}

/// How the run ended, from the state it settled into.
///
/// A failed run may have ended under its closing boundary rather than on its
/// own terms; `refine_ending` separates the two from the journal, so the
/// coarse reading here never has to guess.
pub(super) fn author_error_sentence(error: Option<&str>) -> Option<String> {
    let sentence = error?
        .strip_prefix("workflow script failed: ")
        .unwrap_or(error?)
        .lines()
        .next()?;
    let name = sentence.split_once(':')?.0;
    matches!(
        name,
        "UnknownAgentOptionError"
            | "AgentRequiredError"
            | "InvalidAgentOptionError"
            | "InvalidAgentPromptError"
            | "InvalidAgentSchemaError"
            | "WorkflowReferenceError"
            | "WorkflowArgumentsError"
    )
    .then(|| sentence.to_owned())
}

pub(super) fn ending_of_terminal_state(run_state: &str, error: Option<&str>) -> WorkflowRunEnding {
    match run_state {
        "completed" => WorkflowRunEnding::Returned,
        "cancelled" => WorkflowRunEnding::Cancelled,
        _ if author_error_sentence(error).is_some() => WorkflowRunEnding::AuthorError {
            error: author_error_sentence(error).expect("author error sentence"),
        },
        _ => WorkflowRunEnding::Threw {
            error: error
                .unwrap_or("the run failed without a recorded error")
                .to_string(),
        },
    }
}

/// A failed run that latched wind-down ended under its closing boundary. The
/// latch is a completed `wind_down` journal entry — an intent alone may have
/// failed before the closing boundary took effect. This is never inferred from
/// the script's error text.
pub(super) fn refine_ending(
    ending: WorkflowRunEnding,
    journal: &[WorkflowJournalRecord],
) -> WorkflowRunEnding {
    match ending {
        WorkflowRunEnding::Threw { error }
            if journal
                .iter()
                .any(|entry| entry.kind == "wind_down" && entry.status == "completed") =>
        {
            WorkflowRunEnding::WoundDown { error }
        }
        ending => ending,
    }
}

/// The directories the host provisioned for this run's workers, keyed by the
/// sequence of the call each one placed.
///
/// A worker that never returned a result carries no directory in its own
/// record, and its work is exactly the work most worth finding again. The
/// placement is journalled immediately before the call it places, so the
/// provisioning entry at `seq` belongs to the call at `seq + 1`.
fn provisioned_placements(journal: &[WorkflowJournalRecord]) -> HashMap<u64, String> {
    journal
        .iter()
        .filter(|entry| entry.kind == "worker_placement" && entry.status == "completed")
        .filter_map(|entry| {
            let result = journal_result_from_storage(
                WorkflowJournalEntryKind::WorkerPlacement,
                entry.result.as_ref()?,
            )
            .ok()?;
            match result {
                WorkflowJournalResult::WorkerPlacement { path, .. } => Some((entry.seq + 1, path)),
                _ => None,
            }
        })
        .collect()
}

fn worker_placement_of(
    entry: &WorkflowJournalRecord,
    placements: &HashMap<u64, String>,
) -> Option<String> {
    if worker_worktree_completion(entry).is_some_and(|completion| completion.removed) {
        return None;
    }
    entry
        .result
        .as_ref()
        .and_then(|result| {
            journal_result_from_storage(WorkflowJournalEntryKind::AgentCall, result).ok()
        })
        .and_then(|result| match result {
            WorkflowJournalResult::AgentCall {
                working_directory, ..
            } => working_directory,
            _ => None,
        })
        .or_else(|| placements.get(&entry.seq).cloned())
}

fn worker_worktree_completion(entry: &WorkflowJournalRecord) -> Option<WorkflowWorktreeCompletion> {
    entry
        .result
        .as_ref()
        .and_then(|result| {
            journal_result_from_storage(WorkflowJournalEntryKind::AgentCall, result).ok()
        })
        .and_then(|result| match result {
            WorkflowJournalResult::AgentCall { worktree, .. } => worktree,
            _ => None,
        })
}

/// One worker's standing for the terminal account. An unreadable attempt
/// record fails the account because it cannot tell us whether replay redispatched the worker.
pub(super) fn worker_account(
    entry: &WorkflowJournalRecord,
    placements: &HashMap<u64, String>,
    termination: Option<WorkflowWorkerTermination>,
) -> Result<WorkflowWorkerAccount, String> {
    let attempts = recorded_dispatch_attempts(entry)?.unwrap_or_default();
    Ok(WorkflowWorkerAccount {
        journal_entry_id: entry.id,
        seq: entry.seq,
        label: entry
            .request
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_string),
        agent_definition_id: entry
            .request
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string),
        placement: worker_placement_of(entry, placements),
        worktree: worker_worktree_completion(entry),
        termination,
        redispatch_causes: attempts
            .into_iter()
            .map(|attempt| attempt.cause)
            .filter(|cause| {
                matches!(
                    cause,
                    WorkflowAttemptCause::AfterInterruption
                        | WorkflowAttemptCause::AfterProviderFailure { .. }
                )
            })
            .collect(),
    })
}

/// Account for every worker the run dispatched, at the instant it ends.
///
/// The journal is read once, and read here rather than later, because an
/// entry still `started` when the run ends is exactly the worker the ending
/// cut short — a fact that stops being legible as soon as anything else
/// touches the entry. An ending nobody was alive to observe — a gateway death
/// — leaves its workers `unsettled` rather than dressed as cut short by a
/// process that arrived long afterwards. An observed ending settles the
/// entries and provider rounds it caught in flight.
pub(super) async fn account_for_run_end(
    storage: &dyn Storage,
    run_id: Uuid,
    ending: WorkflowRunEnding,
) -> Option<WorkflowRunTerminalAccount> {
    let journal = match storage.list_workflow_journal(run_id).await {
        Ok(journal) => journal,
        Err(error) => {
            tracing::warn!(
                %run_id,
                %error,
                "could not read the journal to account for the run's end"
            );
            return None;
        }
    };
    let ending = refine_ending(ending, &journal);
    let cut_short = cut_short_termination(&ending);
    let account = match terminal_account_from_journal(&journal, ending.clone(), cut_short.clone()) {
        Ok(account) => account,
        Err(problem) => {
            tracing::warn!(%run_id, %problem, "could not account for the run's end");
            return None;
        }
    };
    if let Some(cut_short) = cut_short {
        interrupt_cut_short_worker_rounds(storage, run_id, &journal).await;
        let termination =
            serde_json::to_value(cut_short).expect("worker termination serialises to JSON");
        for entry in journal.iter().filter(|entry| entry.status == "started") {
            if let Err(error) = storage
                .cut_short_workflow_journal_entry(
                    entry.id,
                    termination.clone(),
                    run_end_settlement_detail(&ending),
                    cut_short_worker_metadata(storage, entry).await,
                )
                .await
            {
                tracing::warn!(
                    %run_id,
                    journal_entry_id = %entry.id,
                    %error,
                    "could not settle cut-short workflow journal entry"
                );
                return None;
            }
        }
    }
    Some(account)
}

/// Capture the spend from every started worker's recorded attempts before
/// committing its cut-short termination. Other journal intents have no spend.
pub(super) async fn cut_short_worker_metadata(
    storage: &dyn Storage,
    entry: &WorkflowJournalRecord,
) -> Option<serde_json::Value> {
    if entry.kind != "agent_call" {
        return None;
    }
    let spend = super::journal::failed_worker_spend(storage, entry).await;
    let mut metadata = entry
        .terminal_metadata
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    metadata["failed_call_spend"] = serde_json::json!(spend);
    Some(metadata)
}

/// End the provider requests belonging to workers the run cut short. The
/// journal settlement itself is performed while the terminal account is
/// recorded, so both projections use the same derived termination.
pub(super) async fn interrupt_cut_short_worker_rounds(
    storage: &dyn Storage,
    run_id: Uuid,
    journal: &[WorkflowJournalRecord],
) {
    for entry in journal.iter().filter(|entry| entry.status == "started") {
        match agent_call_attempt_turns(entry) {
            Ok(turns) => {
                if let Err(error) =
                    interrupt_outstanding_rounds(storage, turns.into_iter().flatten()).await
                {
                    tracing::warn!(
                        %run_id,
                        journal_entry_id = %entry.id,
                        %error,
                        "could not end the cut-short worker's outstanding provider rounds"
                    );
                }
            }
            Err(problem) => tracing::warn!(
                %run_id,
                journal_entry_id = %entry.id,
                %problem,
                "could not read the cut-short worker's attempts"
            ),
        }
    }
}

pub(super) fn terminal_account_from_journal(
    journal: &[WorkflowJournalRecord],
    ending: WorkflowRunEnding,
    cut_short_termination: Option<WorkflowWorkerTermination>,
) -> Result<WorkflowRunTerminalAccount, String> {
    let placements = provisioned_placements(journal);
    let mut workers = WorkflowWorkerPartition::default();
    let mut recovered = Vec::new();
    for entry in journal.iter().filter(|entry| has_workflow_worker(entry)) {
        if is_agent_call_admission_refusal(entry) {
            workers.unsettled.push(worker_account(
                entry,
                &placements,
                Some(WorkflowWorkerTermination::Unsettled),
            )?);
            continue;
        }
        if let Some(termination) = &entry.termination {
            let termination = serde_json::from_value::<WorkflowWorkerTermination>(
                termination.clone(),
            )
            .map_err(|error| {
                format!(
                    "invalid termination for journal entry {}: {error}",
                    entry.id
                )
            })?;
            if matches!(termination, WorkflowWorkerTermination::CutShort { .. }) {
                workers
                    .cut_short
                    .push(worker_account(entry, &placements, Some(termination))?);
                continue;
            }
        }
        if entry.status == "started"
            && !matches!(ending, WorkflowRunEnding::InterruptedWithoutResume { .. })
        {
            workers.cut_short.push(worker_account(
                entry,
                &placements,
                cut_short_termination.clone(),
            )?);
            continue;
        }
        match entry.status.as_str() {
            "completed" => {
                workers.done.push(worker_account(entry, &placements, None)?);
                if let Some(WorkflowJournalResult::AgentCall { output, .. }) =
                    entry.result.as_ref().and_then(|result| {
                        journal_result_from_storage(WorkflowJournalEntryKind::AgentCall, result)
                            .ok()
                    })
                {
                    recovered.push(WorkflowPartialResult {
                        journal_entry_id: entry.id,
                        seq: entry.seq,
                        label: entry
                            .request
                            .get("label")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        output,
                        placement: worker_placement_of(entry, &placements),
                    });
                }
            }
            "failed" => workers.failed.push(worker_account(
                entry,
                &placements,
                Some(WorkflowWorkerTermination::Failed {
                    message: entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "the worker failed without a recorded error".into()),
                }),
            )?),
            _ => workers.unsettled.push(worker_account(
                entry,
                &placements,
                Some(WorkflowWorkerTermination::Unsettled),
            )?),
        }
    }
    // A run that returned has a result of its own; its completed workers are
    // accounted for, not offered as a stand-in for one.
    let partial_results = (!matches!(ending, WorkflowRunEnding::Returned) && !recovered.is_empty())
        .then(|| WorkflowPartialResults {
            reason: partial_reason(&ending),
            results: recovered,
        });
    Ok(WorkflowRunTerminalAccount {
        ending,
        workers,
        partial_results,
        settled_at: chrono::Utc::now(),
        cancellation: None,
    })
}

/// Why the run's completed work is partial rather than a result.
fn partial_reason(ending: &WorkflowRunEnding) -> String {
    match ending {
        WorkflowRunEnding::Returned => "the run returned".into(),
        WorkflowRunEnding::Threw { error } | WorkflowRunEnding::AuthorError { error } => {
            format!("the run failed before returning: {error}")
        }
        WorkflowRunEnding::Cancelled => "the run was cancelled before returning".into(),
        WorkflowRunEnding::WoundDown { error } => {
            format!("the run wound down before returning: {error}")
        }
        WorkflowRunEnding::InterruptedWithoutResume { reason } => {
            format!(
                "the gateway ended with the run in flight and it could not be resumed: {reason}"
            )
        }
    }
}

/// The worker directories a run's ending kept, as its own account names them.
///
/// A run that returned has a result of its own, and its workers' directories
/// are reclaimed with the rest of the run's scaffolding as they always were.
/// Every other ending leaves the account pointing a reader at them, so those
/// are the directories the host must stop reclaiming.
pub(super) fn retained_placements(account: &WorkflowRunTerminalAccount) -> Vec<String> {
    if matches!(account.ending, WorkflowRunEnding::Returned) {
        return Vec::new();
    }
    let workers = &account.workers;
    [
        &workers.done,
        &workers.failed,
        &workers.cut_short,
        &workers.unsettled,
    ]
    .into_iter()
    .flatten()
    .filter_map(|worker| worker.placement.clone())
    .collect()
}

/// Write the run's terminal account, having assembled it. Serialisation
/// cannot fail: every field is a JSON-safe scalar, string, or list of the
/// same, and the workers' outputs came out of the journal as JSON. The write
/// itself is first-write-wins once the row is terminal. A residue on a running
/// row can only be from a crash between the account and state writes, so a
/// resumed run replaces it with its actual ending.
///
/// The directories the account names are claimed from the worktree host
/// first, so that from the moment a reader can find them nothing — not this
/// gateway's shutdown, not the next one's reclaim sweep — takes them away.
pub(super) async fn record_terminal_account(
    storage: &dyn Storage,
    worktree_host: &crate::worktree::WorktreeHost,
    run_id: Uuid,
    mut account: WorkflowRunTerminalAccount,
) -> Result<(), swage_core::StorageError> {
    if matches!(account.ending, WorkflowRunEnding::Cancelled) {
        account.cancellation = recorded_cancellation(storage, run_id).await?;
    }
    let placements = retained_placements(&account);
    let claim = worktree_host.retain(run_id, &placements).await;
    let account = serde_json::to_value(&account).expect("terminal account serialises to JSON");
    if let Err(error) = storage
        .set_workflow_run_terminal_account(run_id, account)
        .await
    {
        if let Some(claim) = claim {
            worktree_host.withdraw(run_id, claim).await;
        }
        return Err(error);
    }
    if placements.is_empty() {
        worktree_host.release(run_id).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
