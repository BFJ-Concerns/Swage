//! Trying a write again until the store takes it.
//!
//! Somebody waits for a specialist's reply, and its steps have fixed
//! positions in the journal, so a step the store could not take is tried
//! again where it stands rather than handed to the script as its answer.

use std::time::Duration;

use swage_storage::NewAuditEvent;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::host::WORK_STOPPED;
use crate::state::AppState;

/// The pauses between attempts, each twice as long as the one before.
pub(super) struct Pauses(Duration);

impl Default for Pauses {
    fn default() -> Self {
        Self(Duration::from_millis(100))
    }
}

impl Pauses {
    const LONGEST: Duration = Duration::from_secs(5);

    pub(super) fn next(&mut self) -> Duration {
        let pause = self.0;
        self.0 = (pause * 2).min(Self::LONGEST);
        pause
    }
}

/// How often a store that is otherwise taking writes may refuse one step
/// before the step is given up. It covers about three seconds.
const REFUSALS: u32 = 6;

/// The attempts at one step of a specialist's work on the board. A store
/// that takes nothing is waited for until the work is stopped. One that takes
/// the record of the failure, and still not the step, will not take it later
/// either, so the error is given back for the script to hear.
#[derive(Default)]
pub(super) struct StepRetry {
    pauses: Pauses,
    refusals: u32,
}

impl StepRetry {
    /// The store did not take `step`, in words. Returns once it is time to
    /// try again, and otherwise with what the script is told.
    pub(super) async fn failed(
        &mut self,
        state: &AppState,
        run_id: Uuid,
        step: &str,
        error: String,
        stop: &CancellationToken,
    ) -> Result<(), String> {
        tracing::warn!(%run_id, step, %error, "the store did not take a step of a specialist's work; trying again");
        let taken = state
            .storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: None,
                entity_kind: "workflow_run".into(),
                entity_id: run_id.to_string(),
                event_kind: "specialist_step_refused".into(),
                summary: format!("The store did not take a specialist's step: {step}"),
                metadata: serde_json::json!({ "step": step, "error": error }),
            })
            .await;
        self.refusals += u32::from(taken.is_ok());
        if self.refusals == REFUSALS {
            return Err(error);
        }
        tokio::select! {
            () = stop.cancelled() => Err(WORK_STOPPED.into()),
            () = tokio::time::sleep(self.pauses.next()) => Ok(()),
        }
    }
}
