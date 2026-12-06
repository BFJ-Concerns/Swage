//! Delivering a journalled effect once across a crash.
//!
//! An effect left started is recovered by its kind: sent again under its
//! idempotency key, or probed for before it is sent again. Its entry
//! settles with the receipt or the failure.

use std::sync::Arc;

use serde_json::Value;
use swage_workflow::{EffectPayload, EffectReceipt, EffectRecoveryHost, recover_started_effect};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::AppState;
use crate::workflow_delivery::DeliveryCapability;

pub(super) async fn complete_effect_entry(
    state: &AppState,
    capability: Arc<dyn DeliveryCapability>,
    entry_id: Uuid,
    payload: EffectPayload,
    cancellation: CancellationToken,
    effect_seq: u64,
    key: Uuid,
) -> Result<EffectReceipt, String> {
    let request = serde_json::to_value(&payload).expect("effect payload serialises");
    let recovery_host = GatewayEffectRecoveryHost {
        capability: Arc::clone(&capability),
        payload,
        effect_seq,
        cancellation,
    };
    let result = recover_started_effect(capability.effect_kind(), key, &request, &recovery_host)
        .await
        .and_then(|value| serde_json::from_value(value).map_err(|error| error.to_string()));
    match result {
        Ok(receipt) => {
            let serialised = serde_json::to_value(&receipt).expect("receipt serialises");
            match state
                .complete_workflow_journal_entry(entry_id, serialised)
                .await
            {
                Ok(_) => Ok(receipt),
                Err(error) => {
                    let error = error.to_string();
                    let _ = state.fail_workflow_journal_entry(entry_id, &error).await;
                    Err(error)
                }
            }
        }
        Err(error) if error.starts_with("WorkflowCancelledError") => Err(error),
        Err(error) => {
            let _ = state.fail_workflow_journal_entry(entry_id, &error).await;
            Err(error)
        }
    }
}

struct GatewayEffectRecoveryHost {
    capability: Arc<dyn DeliveryCapability>,
    payload: EffectPayload,
    effect_seq: u64,
    cancellation: CancellationToken,
}

#[async_trait::async_trait]
impl EffectRecoveryHost for GatewayEffectRecoveryHost {
    async fn resend(&self, key: Uuid, _request: &Value) -> Result<Value, String> {
        self.capability
            .deliver(
                key,
                self.payload.clone(),
                self.effect_seq,
                self.cancellation.clone(),
            )
            .await
            .and_then(|receipt| serde_json::to_value(receipt).map_err(|error| error.to_string()))
    }

    async fn probe(&self, key: Uuid, _request: &Value) -> Result<Option<Value>, String> {
        self.capability
            .probe(key, &self.payload, self.effect_seq)
            .await
            .and_then(|receipt| {
                receipt
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|error| error.to_string())
            })
    }
}

#[cfg(test)]
mod tests;
