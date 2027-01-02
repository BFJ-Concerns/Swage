//! Provision, resolve and list worker placements.

use serde_json::Value;
use swage_protocol::client::workflow::WorkerIsolation;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{ResolvedWorkerPlacement, journal_args_hash};

use super::{Outcome, Run};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;
use crate::workflow::worker_placement::{
    complete_worker_placement_listing, provision_worker_command, resolve_worker_directory_command,
};

pub(super) async fn provision(
    run: &Run,
    cwd: Option<String>,
    isolation: WorkerIsolation,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Outcome<Result<Option<ResolvedWorkerPlacement>, String>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let current_seq = run.take_seq();
    if run.withdraws(journal_entry_at(&run.replay, current_seq)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = provision_worker_command(
        &run.state,
        run_id,
        topic_id,
        &run.replay,
        current_seq,
        run.inherited_worker_placement.as_ref(),
        cwd,
        isolation,
        cancellation,
    )
    .await;
    Outcome::Ordered(current_seq, result)
}

pub(super) async fn resolve_directory(
    run: &Run,
    cwd: String,
) -> Outcome<Result<Option<ResolvedWorkerPlacement>, String>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let current_seq = run.take_seq();
    if run.withdraws(journal_entry_at(&run.replay, current_seq)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = resolve_worker_directory_command(
        &run.state,
        run_id,
        topic_id,
        &run.replay,
        current_seq,
        run.inherited_worker_placement.as_ref(),
        cwd,
    )
    .await;
    Outcome::Ordered(current_seq, result)
}

pub(super) async fn list(run: &Run) -> Outcome<Result<Value, String>> {
    let run_id = run.run_id;
    let current_seq = run.take_seq();
    if run.withdraws(journal_entry_at(&run.replay, current_seq)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let request = serde_json::json!({"action": "list"});
    let hash = journal_args_hash(&request);
    let existing = journal_entry_at(&run.replay, current_seq);
    let result = if let Some(entry) = existing {
        if entry.kind != "worker_placement" || entry.args_hash != hash {
            Err("NondeterministicReplayError".into())
        } else if entry.status == "completed" {
            entry
                .result
                .clone()
                .ok_or_else(|| "completed placement listing has no result".into())
        } else if entry.status == "failed" {
            Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded placement listing failure".into()))
        } else {
            complete_worker_placement_listing(&run.state, run_id, entry.id).await
        }
    } else {
        match run
            .state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "worker_placement".into(),
                args_hash: hash,
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
        {
            Ok(intent) => complete_worker_placement_listing(&run.state, run_id, intent.id).await,
            Err(error) => Err(error.to_string()),
        }
    };
    Outcome::Ordered(current_seq, result)
}
