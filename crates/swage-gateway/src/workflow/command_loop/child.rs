//! Admit a child workflow in order and let the child run beside the caller.

use serde_json::Value;
use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{WorkflowCallRequest, journal_args_hash};
use tokio_util::sync::CancellationToken;

use super::{Outcome, Run};
use crate::workflow::child_run::{
    admit_child_workflow, complete_workflow_call_entry, find_composed_workflow,
    missing_composed_workflow,
};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::{journal_entry_at, recorded_call};

pub(super) async fn admit(
    run: &Run,
    request: WorkflowCallRequest,
    cancellation: CancellationToken,
) -> Outcome<
    Result<Value, String>,
    impl Future<Output = Result<Value, String>> + Send + 'static + use<>,
> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let request_json = serde_json::to_value(&request).expect("workflow request serialises");
    let hash = journal_args_hash(&request_json);
    let current_seq = run.next_seq();
    let (entry, resolved) = if let Some(entry) =
        recorded_call(&run.replay, current_seq, "workflow_call", &hash)
    {
        (entry.clone(), None)
    } else {
        if journal_entry_at(&run.replay, current_seq).is_some() {
            return Outcome::Direct(Err("NondeterministicReplayError".into()));
        }
        if run.withdraws(None) {
            run.take_seq();
            return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
        }
        let admission = match find_composed_workflow(&run.state, run_id, topic_id, &request).await {
            Ok(Some(script)) => {
                admit_child_workflow(&run.state, run_id, topic_id, &request, script).await
            }
            Ok(None) => Ok(Err(missing_composed_workflow(&request.name))),
            Err(error) => Err(error),
        };
        let admission = match admission {
            Ok(admission) => admission,
            Err(error) => {
                return Outcome::Direct(Err(error));
            }
        };
        let intent = NewWorkflowJournalIntent {
            run_id,
            seq: current_seq,
            kind: "workflow_call".into(),
            args_hash: hash,
            request: request_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        };
        // A caught admission refusal occupies the same position on replay.
        // Only an admitted child gets an intent the gateway can restart.
        let saved = match admission {
            Ok(script) => run
                .state
                .create_workflow_journal_intent(intent)
                .await
                .map(|entry| (entry, Some(script))),
            Err(error) => run
                .state
                .create_failed_workflow_journal_entry(intent, &error)
                .await
                .map(|entry| (entry, None)),
        };
        match saved {
            Ok(call) => call,
            Err(error) => {
                return Outcome::Direct(Err(error.to_string()));
            }
        }
    };
    run.take_seq();
    if run.withdraws(Some(&entry)) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    if entry.status == "failed" {
        let error = entry
            .error_message
            .unwrap_or_else(|| "recorded child workflow failure".into());
        return Outcome::Ordered(current_seq, Err(error));
    }

    let state = run.state.clone();
    Outcome::Pending(current_seq, async move {
        if entry.status == "completed" {
            entry
                .result
                .ok_or_else(|| "completed workflow entry has no result".to_string())
        } else {
            super::board::work_started(&state, run_id, request.specialist_request).await;
            Box::pin(complete_workflow_call_entry(
                &state,
                run_id,
                topic_id,
                entry.id,
                current_seq,
                request,
                cancellation,
                resolved,
            ))
            .await
        }
    })
}
