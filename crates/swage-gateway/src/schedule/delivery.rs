//! Sending what a run has to say to each of its destinations.
//!
//! One record says what each destination has received
//! ([`swage_storage::ScheduleDelivery`]). It is written before the first
//! message goes out, before each part of one, and as each is answered, so a
//! gateway stopped at any point leaves what has still to be sent and which
//! messages may have arrived. Sending again reads the same record: what is
//! known not to have arrived goes first, and a message that may have arrived
//! goes again only when it alone is left to ask for, or when its destination is
//! named.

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
        // A page that read the last receipt while we held the run saw
        // no retry choices. Tell it when those choices are available.
        super::notify_schedules_changed(self.state);
    }
}

/// What a run sends: what its work produced, or word that it went wrong.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Sends {
    Output,
    Notice,
}

/// What puts an end to sending. Whichever it is, and whenever Swage is shutting
/// down, the request already made is answered and no other is made.
#[derive(Clone, Copy)]
pub(super) enum Until<'a> {
    /// The run sends as its last work, and is over: deleting the conversation
    /// it worked in ends it.
    RunEnds,
    /// Somebody asked for an ended run to be sent again, and has stopped.
    Stopped(&'a CancellationToken),
}

impl Until<'_> {
    /// Whether to make no further request. That a run has ended is read as
    /// the request is recorded.
    fn reached(self, state: &AppState) -> bool {
        state
            .turn_shutdown_started
            .load(std::sync::atomic::Ordering::Acquire)
            || matches!(self, Self::Stopped(stop) if stop.is_cancelled())
    }
}

const WITHDRAWN_DESTINATION_REASON: &str =
    "This destination was removed from the schedule before this run finished.";

/// Send `content` to every destination authorised for `run_id` that is still
/// configured on its schedule. Destinations added after the run was
/// authorised are never sent to; destinations removed since are recorded as
/// unsent so the withdrawal is respected and still visible for a new decision.
/// `session_id` is the conversation it came from, where it came from one.
/// Nothing is sent that could not first be recorded. Answers what did not
/// arrive or may not have, and `None` where all of it did.
pub(super) async fn send_all(
    state: &AppState,
    schedule: &Schedule,
    run_id: Uuid,
    (session_id, turn_id): (Option<Uuid>, Option<Uuid>),
    content: &str,
    sends: Sends,
) -> Result<Option<String>, GatewayError> {
    let run = state.storage.get_schedule_run(run_id).await?;
    let Some(authorised_routing) = run.as_ref().and_then(|run| run.delivery_routing.as_ref())
    else {
        let reason = "This run started before Swage recorded its authorised destinations, so nothing was sent automatically.";
        if sends == Sends::Output {
            let _ = crate::channel_gateway::record_no_delivery(state, run_id, reason).await;
        }
        return Ok(Some(reason.into()));
    };
    let authorised = super::routing_targets(authorised_routing)?;
    let current = match state.storage.get_schedule(schedule.id).await? {
        Some(live) => super::schedule_targets(&live)?,
        None => Vec::new(),
    };
    let mut targets = Vec::with_capacity(authorised.len());
    let mut withdrawn = Vec::new();
    for (position, target) in authorised.iter().enumerate() {
        targets.push(
            serde_json::to_value(target)
                .map_err(|error| GatewayError::ValidationError(error.to_string()))?,
        );
        if !current.contains(target) {
            withdrawn.push((position as u32, WITHDRAWN_DESTINATION_REASON.to_owned()));
        }
    }
    let _sending = SendingRun::begin(state, run_id)?;
    let deliveries = state
        .storage
        .begin_schedule_deliveries(NewScheduleDeliveries {
            run_id,
            session_id,
            turn_id,
            targets,
            withdrawn,
            content: content.to_owned(),
            is_output: sends == Sends::Output,
        })
        .await?
        .into_iter()
        .filter(|delivery| delivery.status == RunDeliveryStatus::Waiting)
        .collect();
    // Deleting the conversation ends the run under the last request, and
    // its answer then settles what the run came to.
    let settle = (sends == Sends::Output).then_some(problem as DeliveryProblem);
    send(state, schedule.id, deliveries, settle, Until::RunEnds).await;
    problem_of(state, run_id, None).await
}

/// Send each of `deliveries` the part of its content that has not arrived,
/// till `until` puts an end to it.
pub(super) async fn send(
    state: &AppState,
    schedule_id: Uuid,
    deliveries: Vec<ScheduleDelivery>,
    settle: Option<DeliveryProblem>,
    until: Until<'_>,
) {
    let _sending = state.sends.token();
    let mut remaining = deliveries.into_iter().peekable();
    while let Some(mut delivery) = remaining.next() {
        let recorded = match send_one(state, schedule_id, &mut delivery, until).await {
            Ok(true) => state
                .storage
                .settle_schedule_delivery(&delivery, settle)
                .await
                .map_err(GatewayError::from),
            Ok(false) => break,
            Err(unrecorded) => Err(unrecorded),
        };
        if let Err(error) = recorded {
            tracing::warn!(run_id = %delivery.run_id, %error, "a schedule's delivery was not recorded");
        }
        if remaining.peek().is_some() {
            super::notify_schedules_changed(state);
        }
    }
}

/// Send one destination what it lacks, and leave in `delivery` how that
/// ended. False where `until` came first: what had arrived is then on record,
/// and the rest waits. An error is a send that could not be recorded and was
/// not made.
async fn send_one(
    state: &AppState,
    schedule_id: Uuid,
    delivery: &mut ScheduleDelivery,
    until: Until<'_>,
) -> Result<bool, GatewayError> {
    let target: DeliveryTarget = serde_json::from_value(delivery.target.clone())
        .map_err(|error| GatewayError::ValidationError(error.to_string()))?;
    let attribution = DeliveryAttribution {
        schedule_run: Some(ScheduleRunAttribution {
            run_id: delivery.run_id,
            schedule_id,
        }),
        turn_id: delivery.turn_id,
    };
    let mut advanced = false;
    let mut checked = None;
    loop {
        if matches!(until, Until::RunEnds) {
            let still_configured = match state.storage.get_schedule(schedule_id).await? {
                Some(live) => super::schedule_targets(&live)?.contains(&target),
                None => false,
            };
            if !still_configured {
                delivery.status = RunDeliveryStatus::Failed;
                delivery.error = Some(WITHDRAWN_DESTINATION_REASON.into());
                return Ok(true);
            }
        }
        if matches!(
            target,
            DeliveryTarget::Channel {
                integration: crate::channel_gateway::ExternalChannelIntegration::Telegram,
                ..
            }
        ) {
            let secrets = state.storage.registered_secret_values().current();
            if checked
                .as_ref()
                .is_none_or(|previous| !std::sync::Arc::ptr_eq(previous, &secrets))
            {
                // Mask before splitting. A newly registered value may span
                // two parts, neither of which contains it on its own.
                if !mask_before_split(delivery, &secrets) {
                    if advanced || delivery.status != RunDeliveryStatus::Uncertain {
                        delivery.status = RunDeliveryStatus::Failed;
                    }
                    delivery.error = Some("A newly saved secret overlaps the part already sent. Swage could not safely send the rest.".into());
                    return Ok(true);
                }
                checked = Some(secrets);
            }
        }
        if !may_send(state, delivery, &target, until).await? {
            if advanced {
                delivery.status = RunDeliveryStatus::Waiting;
                state
                    .storage
                    .record_schedule_progress(delivery, false)
                    .await?;
            }
            return Ok(false);
        }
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
        let sent = deliver_to_target(
            state,
            delivery.session_id,
            &attribution,
            &target,
            &part,
            matches!(until, Until::RunEnds).then_some(schedule_id),
            || !until.reached(state),
        )
        .await;
        (delivery.status, delivery.error) = match sent {
            Ok(DeliveryOutcome::Stopped) => {
                // Stop arrived during storage or token lookup. Undo the
                // provisional sending mark, keeping earlier receipts.
                if advanced {
                    delivery.status = RunDeliveryStatus::Waiting;
                }
                state
                    .storage
                    .record_schedule_progress(delivery, false)
                    .await?;
                return Ok(false);
            }
            Ok(DeliveryOutcome::Withdrawn) => (
                RunDeliveryStatus::Failed,
                Some(WITHDRAWN_DESTINATION_REASON.into()),
            ),
            Ok(DeliveryOutcome::Sent { .. }) => {
                delivery.received_bytes += part.len();
                if delivery.received_bytes < delivery.content.len() {
                    advanced = true;
                    delivery.error = None;
                    continue;
                }
                (RunDeliveryStatus::Sent, None)
            }
            Ok(DeliveryOutcome::NotSent(why)) => (RunDeliveryStatus::NotSent, Some(why.into())),
            Err(failure) => (
                if failure.unanswered
                    || (delivery.status == RunDeliveryStatus::Uncertain && !advanced)
                {
                    RunDeliveryStatus::Uncertain
                } else {
                    RunDeliveryStatus::Failed
                },
                Some(reason_words(&failure.error)),
            ),
        };
        return Ok(true);
    }
}

/// Keep the receipt at the end of the same text, even when a replacement
/// changes the number of bytes before it. If masking across that boundary
/// loses it, sending from the start risks another copy of an accepted part.
fn mask_before_split(delivery: &mut ScheduleDelivery, secrets: &[String]) -> bool {
    if secrets.is_empty() {
        return true;
    }
    let mut masked = delivery.content.clone();
    if !swage_core::secret_masking::mask_record_text(&mut masked, secrets) {
        return true;
    }
    let Some(prefix) = delivery.content.get(..delivery.received_bytes) else {
        return false;
    };
    let mut received = prefix.to_owned();
    swage_core::secret_masking::mask_record_text(&mut received, secrets);
    if !masked.starts_with(&received) || received.len() == masked.len() {
        return false;
    }
    delivery.received_bytes = received.len();
    delivery.content = masked;
    true
}

/// Whether the next request may be made, with its record written if so.
async fn may_send(
    state: &AppState,
    delivery: &mut ScheduleDelivery,
    target: &DeliveryTarget,
    until: Until<'_>,
) -> Result<bool, GatewayError> {
    if until.reached(state) {
        return Ok(false);
    }
    let while_running = matches!(until, Until::RunEnds);
    // The gateway's own log takes the message as the attempt is settled.
    if *target == DeliveryTarget::LocalStorage {
        let run = state.storage.get_schedule_run(delivery.run_id).await?;
        return Ok(run.is_some_and(|run| !while_running || !run.state.is_terminal()));
    }
    let sending = ScheduleDelivery {
        status: RunDeliveryStatus::Sending,
        ..delivery.clone()
    };
    Ok(state
        .storage
        .record_schedule_progress(&sending, while_running)
        .await?)
}

/// Which of a run's destinations are sent to when it is sent again with none
/// named: each that is known to lack something or, where none is, each that
/// may lack it, so that asking for the rest repeats no message.
pub(super) fn goes_next(
    deliveries: &[ScheduleDelivery],
) -> impl Fn(&ScheduleDelivery) -> bool + use<> {
    let any_unsent = deliveries.iter().any(ScheduleDelivery::is_unsent);
    move |delivery| {
        if any_unsent {
            delivery.is_unsent()
        } else {
            delivery.status == RunDeliveryStatus::Uncertain
        }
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

/// What is left of a run's sending, once its task has finished with it: at
/// every destination, or at the one `destination` names.
pub(super) async fn problem_of(
    state: &AppState,
    run_id: Uuid,
    destination: Option<u32>,
) -> Result<Option<String>, GatewayError> {
    let deliveries = state.storage.list_run_deliveries(run_id).await?;
    Ok(problem_at(&as_they_stand(deliveries, false), destination))
}

/// What a run's deliveries came to, for whoever reads of the run. One that is
/// `sending` has nothing to be asked for again.
pub(super) fn wire(deliveries: Vec<ScheduleDelivery>, sending: bool) -> Vec<RunDelivery> {
    let next = goes_next(&deliveries);
    deliveries
        .into_iter()
        .filter_map(|delivery| {
            let partly_received = is_partial(&delivery);
            let next_to_send = !sending && next(&delivery);
            Some(RunDelivery {
                position: delivery.position,
                target: serde_json::from_value(delivery.target).ok()?,
                status: delivery.status,
                problem: delivery.error,
                partly_received,
                next_to_send,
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
    problem_at(deliveries, None)
}

fn problem_at(deliveries: &[ScheduleDelivery], destination: Option<u32>) -> Option<String> {
    let mut problems = Vec::new();
    let mut webhook = 0;
    for delivery in deliveries {
        let Ok(target) = serde_json::from_value(delivery.target.clone()) else {
            continue;
        };
        let is_webhook = matches!(target, DeliveryTarget::Webhook { .. });
        webhook += usize::from(is_webhook);
        if destination.is_some_and(|position| position != delivery.position) {
            continue;
        }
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
            RunDeliveryStatus::Waiting if is_partial(delivery) => format!("{destination}:"),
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
                " The first part of the message arrived. A retry skips the parts already confirmed.",
            );
        }
        problems.push(words);
    }
    (!problems.is_empty()).then(|| problems.join(" "))
}

#[cfg(test)]
mod tests;
