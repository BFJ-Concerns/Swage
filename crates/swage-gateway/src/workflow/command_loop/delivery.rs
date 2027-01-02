//! Deliver effects in script order. Only a successful delivery, live
//! or replayed, takes a place among this run's delivered effects.

use std::sync::Arc;

use swage_storage::NewWorkflowJournalIntent;
use swage_workflow::{EffectPayload, EffectReceipt, journal_args_hash};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Outcome, Run};
use crate::workflow::effect::complete_effect_entry;
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::journal_entry_at;
use crate::workflow_delivery::capability_from_grant;

pub(super) async fn deliver(
    run: &mut Run,
    payload: EffectPayload,
    cancellation: CancellationToken,
) -> Outcome<Result<EffectReceipt, String>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let request_json = serde_json::to_value(&payload).expect("effect payload serialises");
    let hash = journal_args_hash(&request_json);
    let current_seq = run.take_seq();
    let current_effect = run.effect_seq;
    let existing = journal_entry_at(&run.replay, current_seq);
    if run.withdraws(existing) {
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
    }
    let result = if let Some(entry) = existing {
        if entry.args_hash != hash {
            Err("NondeterministicReplayError".into())
        } else if entry.status == "failed" {
            // A terminal effect failure is part of the observed
            // run. Only a started effect enters recovery.
            Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded effect failure".to_string()))
        } else if entry.status == "completed" {
            entry
                .result
                .clone()
                .ok_or_else(|| "completed effect entry has no result".to_string())
                .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()))
        } else if let Some(key) = entry.idempotency_key {
            let capability = match capability_from_grant(
                Some(run.state.clone()),
                run_id,
                topic_id,
                Arc::clone(&run.state.storage),
                run.delivery_grant.as_ref(),
                payload.target.as_deref(),
            )
            .await
            {
                Ok(capability) => capability,
                Err(error) => {
                    return Outcome::Direct(Err(error));
                }
            };
            complete_effect_entry(
                &run.state,
                capability,
                entry.id,
                payload,
                cancellation,
                current_effect,
                key,
            )
            .await
        } else {
            Err("effect intent has no idempotency key".into())
        }
    } else {
        let key = Uuid::new_v4();
        let capability = match capability_from_grant(
            Some(run.state.clone()),
            run_id,
            topic_id,
            Arc::clone(&run.state.storage),
            run.delivery_grant.as_ref(),
            payload.target.as_deref(),
        )
        .await
        {
            Ok(capability) => capability,
            Err(error) => {
                return Outcome::Direct(Err(error));
            }
        };
        let effect_kind = match capability.effect_kind() {
            swage_workflow::EffectKind::IdempotencyKey => "idempotency_key",
            swage_workflow::EffectKind::CheckBeforeRedo => "check_before_redo",
        };
        match run
            .state
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq: current_seq,
                kind: "effect".into(),
                args_hash: hash,
                request: request_json,
                effect_kind: Some(effect_kind.into()),
                idempotency_key: Some(key),
                target_kind: Some(capability.kind().into()),
            })
            .await
        {
            Ok(intent) => {
                complete_effect_entry(
                    &run.state,
                    capability,
                    intent.id,
                    payload,
                    cancellation,
                    current_effect,
                    key,
                )
                .await
            }
            Err(error) => Err(error.to_string()),
        }
    };
    if result.is_ok() {
        run.effect_seq += 1;
    }
    Outcome::Ordered(current_seq, result)
}
