//! Sending what a run has to say to each of its destinations.
//!
//! One record says what each destination has received
//! ([`swage_storage::ScheduleDelivery`]). It is written before the first
//! message goes out, before each part of one, and as each is answered, so a
//! gateway stopped at any point leaves what has still to be sent and which
//! messages may have arrived. Sending again reads the same record: what is
//! known not to have arrived goes first, and a message that may have arrived
//! goes again only when it alone is left to ask for.

use swage_core::GatewayError;
use swage_protocol::client::schedule::{RunDelivery, RunDeliveryStatus};
use swage_storage::store::DeliveryProblem;
use swage_storage::{NewScheduleDeliveries, Schedule, ScheduleDelivery};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::channel_gateway::{
    DeliveryAttribution, DeliveryOutcome, DeliveryTarget, ScheduleRunAttribution,
    deliver_to_target, reason_words,
};
use crate::state::AppState;

/// The one task that may send for a run. Keep only the membership across
/// awaits, so other runs can still send. The task holds the claim until it
/// has accounted for the last response.
pub(super) struct SendingRun<'a> {
    state: &'a AppState,
    id: Uuid,
}

impl<'a> SendingRun<'a> {
    pub(super) fn begin(state: &'a AppState, id: Uuid) -> Result<Self, GatewayError> {
        if !state
            .sending_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id)
        {
            return Err(GatewayError::ValidationError(
                "This run is already sending its output. Wait for it to finish.".into(),
            ));
        }
        Ok(Self { state, id })
    }
}

impl Drop for SendingRun<'_> {
    fn drop(&mut self) {
        self.state
            .sending_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// What a run sends: what its work produced, or word that it went wrong.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Sends {
    Output,
    Notice,
}

/// What came of sending.
pub(super) struct Delivered {
    /// Whether somebody outside the gateway has the message, or may have.
    pub reached: bool,
    /// What did not arrive or may not have; `None` where all of it did.
    pub problem: Option<String>,
}

/// Send `content` to every destination of `schedule`, as what `run_id` has
/// to say. `session_id` is the conversation it came from, where it came from
/// one. Nothing is sent that could not first be recorded.
pub(super) async fn send_all(
    state: &AppState,
    schedule: &Schedule,
    run_id: Uuid,
    (session_id, turn_id): (Option<Uuid>, Option<Uuid>),
    content: &str,
    sends: Sends,
) -> Result<Delivered, GatewayError> {
    let targets = super::schedule_targets(schedule)?
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(|error| GatewayError::ValidationError(error.to_string()))?;
    let _sending = SendingRun::begin(state, run_id)?;
    let deliveries = state
        .storage
        .begin_schedule_deliveries(NewScheduleDeliveries {
            run_id,
            session_id,
            turn_id,
            targets,
            content: content.to_owned(),
            is_output: sends == Sends::Output,
        })
        .await?
        .into_iter()
        .filter(ScheduleDelivery::is_unsent)
        .collect();
    let reached = send(
        state,
        schedule.id,
        deliveries,
        None,
        &CancellationToken::new(),
    )
    .await;
    Ok(Delivered {
        reached,
        problem: problem_of(state, run_id).await?,
    })
}

/// Send each of `deliveries` the part of its content that has not arrived.
/// Once `stop` is cancelled the one under way finishes and no other begins.
/// Answers whether any reached, or may have reached, somebody outside.
pub(super) async fn send(
    state: &AppState,
    schedule_id: Uuid,
    deliveries: Vec<ScheduleDelivery>,
    settle: Option<DeliveryProblem>,
    stop: &CancellationToken,
) -> bool {
    let mut reached = false;
    for mut delivery in deliveries {
        if stop.is_cancelled() {
            break;
        }
        let recorded = match send_one(state, schedule_id, &mut delivery).await {
            Ok(()) => {
                reached |= delivery.target["kind"] != "local_storage"
                    && matches!(
                        delivery.status,
                        RunDeliveryStatus::Sent | RunDeliveryStatus::Uncertain
                    );
                state
                    .storage
                    .settle_schedule_delivery(&delivery, settle)
                    .await
                    .map_err(GatewayError::from)
            }
            Err(unrecorded) => Err(unrecorded),
        };
        if let Err(error) = recorded {
            tracing::warn!(run_id = %delivery.run_id, %error, "a schedule's delivery was not recorded");
        }
        super::notify_schedules_changed(state);
    }
    reached
}

/// Send one destination what it lacks, and leave in `delivery` how that
/// ended. An error is a send that could not be recorded and was not made.
async fn send_one(
    state: &AppState,
    schedule_id: Uuid,
    delivery: &mut ScheduleDelivery,
) -> Result<(), GatewayError> {
    let target: DeliveryTarget = serde_json::from_value(delivery.target.clone())
        .map_err(|error| GatewayError::ValidationError(error.to_string()))?;
    let attribution = DeliveryAttribution {
        schedule_run: Some(ScheduleRunAttribution {
            run_id: delivery.run_id,
            schedule_id,
        }),
        turn_id: delivery.turn_id,
    };
    loop {
        // Only Telegram takes a message in parts. An offset that no longer
        // falls in the text means starting from its beginning.
        let part = match &target {
            DeliveryTarget::Channel { .. } => crate::telegram::first_part(
                delivery
                    .content
                    .get(delivery.received_bytes..)
                    .unwrap_or(&delivery.content),
            ),
            _ => &delivery.content,
        }
        .to_owned();
        delivery.status = RunDeliveryStatus::Sending;
        // The gateway's own log takes the message as the attempt is settled.
        if target != DeliveryTarget::LocalStorage {
            state.storage.record_schedule_send(delivery).await?;
        }
        let sent =
            deliver_to_target(state, delivery.session_id, &attribution, &target, &part).await;
        (delivery.status, delivery.error) = match sent {
            Ok(DeliveryOutcome::Sent) => {
                delivery.received_bytes += part.len();
                if delivery.received_bytes < delivery.content.len() {
                    delivery.error = None;
                    continue;
                }
                (RunDeliveryStatus::Sent, None)
            }
            Ok(DeliveryOutcome::NotSent(why)) => (RunDeliveryStatus::NotSent, Some(why.into())),
            Err(failure) => (
                if failure.unanswered {
                    RunDeliveryStatus::Uncertain
                } else {
                    RunDeliveryStatus::Failed
                },
                Some(reason_words(&failure.error)),
            ),
        };
        return Ok(());
    }
}

/// What a run's destinations have received, where `active` says that a task
/// is sending for it now. With none, a message still marked as being sent is
/// one whose ending could not be recorded.
pub(super) fn as_they_stand(
    mut deliveries: Vec<ScheduleDelivery>,
    active: bool,
) -> Vec<ScheduleDelivery> {
    for delivery in &mut deliveries {
        if !active && delivery.status == RunDeliveryStatus::Sending {
            delivery.status = RunDeliveryStatus::Uncertain;
            delivery.error = Some("What came of it could not be recorded.".into());
        }
    }
    deliveries
}

pub(super) fn is_sending(state: &AppState, run_id: Uuid) -> bool {
    state
        .sending_runs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&run_id)
}

/// What is left of a run's sending, once its task has finished with it.
pub(super) async fn problem_of(
    state: &AppState,
    run_id: Uuid,
) -> Result<Option<String>, GatewayError> {
    let deliveries = state.storage.list_run_deliveries(run_id).await?;
    Ok(problem(&as_they_stand(deliveries, false)))
}

/// What a run's deliveries came to, for whoever reads of the run.
pub(super) fn wire(deliveries: Vec<ScheduleDelivery>) -> Vec<RunDelivery> {
    deliveries
        .into_iter()
        .filter_map(|delivery| {
            let partly_received = is_partial(&delivery);
            Some(RunDelivery {
                target: serde_json::from_value(delivery.target).ok()?,
                status: delivery.status,
                problem: delivery.error,
                partly_received,
                at: delivery.updated_at,
            })
        })
        .collect()
}

fn is_partial(delivery: &ScheduleDelivery) -> bool {
    delivery.received_bytes > 0 && delivery.received_bytes < delivery.content.len()
}

/// Why a run's sending is not done. The run, its history and the next brief
/// all use this account. Never include the private path or query of a
/// webhook in the explanation.
pub(super) fn problem(deliveries: &[ScheduleDelivery]) -> Option<String> {
    let mut problems = Vec::new();
    let mut webhook = 0;
    for delivery in deliveries {
        let Ok(target) = serde_json::from_value(delivery.target.clone()) else {
            continue;
        };
        let is_webhook = matches!(target, DeliveryTarget::Webhook { .. });
        webhook += usize::from(is_webhook);
        let destination = match target {
            DeliveryTarget::LocalStorage => "The gateway’s own log".to_owned(),
            DeliveryTarget::Channel {
                integration,
                conversation,
                account,
            } => format!(
                "{} chat {conversation} via {account}",
                integration.as_metadata_value()
            ),
            DeliveryTarget::Surface { surface_id } => format!("Surface {surface_id}"),
            DeliveryTarget::Webhook { url } => {
                let origin = reqwest::Url::parse(&url)
                    .map(|url| url.origin().ascii_serialization())
                    .unwrap_or_default();
                format!("Web address {webhook} ({origin})")
            }
        };
        let reason = delivery
            .error
            .as_deref()
            .unwrap_or("No reason was recorded")
            .trim_end_matches('.');
        let mut words = match delivery.status {
            RunDeliveryStatus::Sent | RunDeliveryStatus::NotSent => continue,
            RunDeliveryStatus::Waiting => {
                format!("{destination}: Nothing has been sent there yet.")
            }
            RunDeliveryStatus::Sending if delivery.error.is_none() => {
                format!("{destination}: It is being sent now.")
            }
            RunDeliveryStatus::Uncertain => format!(
                "{destination}: {reason}. It may have arrived, so check there before sending it again."
            ),
            RunDeliveryStatus::Failed if is_webhook && deliveries.len() == 1 => format!(
                "This run could not send its output: {reason}. What it was to send is kept, and can be sent again."
            ),
            RunDeliveryStatus::Sending | RunDeliveryStatus::Failed => {
                format!("{destination}: {reason}.")
            }
        };
        if is_partial(delivery) {
            words.push_str(
                " The first part of the message arrived. Sending it again sends the rest.",
            );
        }
        problems.push(words);
    }
    (!problems.is_empty()).then(|| problems.join(" "))
}

#[cfg(test)]
mod tests;
