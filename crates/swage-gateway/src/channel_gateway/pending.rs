//! A chat's message is owed an answer from the moment its turn takes it.
//! Once admission has decided which turn answered each input, replace that
//! obligation with the individual messages in one write. A crash leaves
//! either the original turn to read or just the destinations still owing.

use swage_core::GatewayError;
use swage_storage::Turn;
use swage_storage::store::{ChatDelivery, PendingChatTurn, ReplySource};
use uuid::Uuid;

use super::{Attempt, Deliveries, DeliveryAttribution, DeliveryTarget, ReplyTargets, reply::Reply};
use crate::state::AppState;

pub(super) fn for_targets(
    from: Option<(Uuid, Uuid)>,
    targets: &[DeliveryTarget],
    text: &str,
) -> Vec<ChatDelivery> {
    targets
        .iter()
        .map(|target| ChatDelivery {
            id: Uuid::new_v4(),
            session_id: from.map(|(session, _)| session),
            turn_id: from.map(|(_, turn)| turn),
            schedule_id: None,
            required_links: Vec::new(),
            target: Some(target.clone()),
            content: text.to_owned(),
            sending: false,
        })
        .collect()
}

async fn send(state: &AppState, deliveries: &[(ChatDelivery, bool)]) -> Deliveries {
    let _sending = state.sends.token();
    let mut attempts = Vec::new();
    let mut warning_error = None;
    for (item, allow_during_shutdown) in deliveries {
        let Some(target) = &item.target else {
            if let Err(error) = unreadable_address(state, item).await {
                warning_error.get_or_insert(error);
            }
            continue;
        };
        attempts.push(Attempt {
            session_id: item.session_id,
            attribution: DeliveryAttribution {
                schedule_run: None,
                turn_id: item.turn_id,
            },
            target,
            content: &item.content,
            question: None,
            pending: Some(item),
            allow_during_shutdown: *allow_during_shutdown,
        });
    }
    let mut sent = super::send_attempts(state, attempts).await;
    sent.error = sent.error.or(warning_error);
    sent
}

async fn unreadable_address(state: &AppState, item: &ChatDelivery) -> Result<(), GatewayError> {
    let (status, reason) = if item.sending {
        (
            "uncertain",
            "Swage stopped while sending a reply and can no longer read its destination. Check whether it arrived before sending it again.",
        )
    } else {
        ("failed", UNREADABLE)
    };
    if let (Some(session), Some(id)) = (item.session_id, item.turn_id)
        && let Some(turn) = state.storage.get_turn(id).await?
    {
        warn_conversation(state, session, &turn, reason).await?;
    } else {
        tracing::warn!(id = %item.id, "{reason}");
    }
    if item.sending || state.storage.begin_chat_delivery(item.id).await? {
        state
            .storage
            .settle_chat_delivery(item.id, status, Some(reason.into()))
            .await?;
    }
    Ok(())
}

const UNREADABLE: &str = "Swage could not read a destination for this reply. Check the chat link and send the answer there if needed.";

async fn warn_conversation(
    state: &AppState,
    session_id: Uuid,
    turn: &Turn,
    reason: &str,
) -> Result<(), GatewayError> {
    crate::service::append_platform_message(
        state,
        crate::service::PlatformMessage {
            session_id,
            thread_id: turn.thread_id,
            turn_id: Some(turn.id),
            agent_id: turn.agent_id.clone(),
            origin: swage_storage::MessageOrigin::Platform,
            content: reason.into(),
        },
    )
    .await?;
    Ok(())
}

pub(super) async fn prepare_and_send(
    state: &AppState,
    source: ReplySource,
    deliveries: Vec<(ChatDelivery, bool)>,
) -> Result<Deliveries, GatewayError> {
    let rows: Vec<ChatDelivery> = deliveries.iter().map(|(row, _)| row.clone()).collect();
    if !state.storage.prepare_chat_deliveries(source, &rows).await? {
        return Ok(Deliveries::default());
    }
    Ok(send(state, &deliveries).await)
}

/// Every admitted and refused input in this batch is accounted for together.
pub(crate) async fn answer_batch(
    state: &AppState,
    session_id: Uuid,
    batch: Uuid,
    answers: Vec<(Turn, ReplyTargets)>,
) -> Result<(), GatewayError> {
    let mut warning_error = None;
    let mut planned = Vec::new();
    for (turn, targets) in answers {
        if targets.unresolved
            && let Err(error) = warn_conversation(state, session_id, &turn, UNREADABLE).await
        {
            warning_error.get_or_insert(error);
        }
        for reason in &targets.withheld_output {
            if let Err(error) = warn_conversation(state, session_id, &turn, reason).await {
                warning_error.get_or_insert(error);
            }
        }
        if targets.replied.is_empty() && targets.output.is_empty() {
            continue;
        }
        let Some(reply) = Reply::of(state, &turn).await else {
            continue;
        };
        let mut sent_to: Vec<(Option<Uuid>, DeliveryTarget)> = targets
            .replied
            .into_iter()
            .map(|target| (None, target))
            .collect();
        if reply.answered {
            for (schedule_id, target) in targets.output {
                if !sent_to.iter().any(|(_, existing)| existing == &target) {
                    sent_to.push((Some(schedule_id), target));
                }
            }
        }
        planned.extend(sent_to.into_iter().map(|(schedule_id, target)| {
            (
                ChatDelivery {
                    id: Uuid::new_v4(),
                    session_id: Some(session_id),
                    turn_id: Some(turn.id),
                    schedule_id,
                    required_links: super::links_to(&targets.required_links, &target),
                    target: Some(target),
                    content: reply.text.clone(),
                    sending: false,
                },
                reply.shutdown_notice && schedule_id.is_none(),
            )
        }));
    }
    prepare_and_send(state, ReplySource::Turn(batch), planned)
        .await?
        .error
        .or(warning_error)
        .map_or(Ok(()), Err)
}

/// The queue deletion and the decision not to present those messages again
/// were one write. Only the addresses remain, for this notice.
pub(super) async fn tell_discarded(state: &AppState) -> Result<(), GatewayError> {
    for input in state.storage.discarded_chat_inputs().await? {
        // The conversation is gone and its chats may have opened another.
        // Theirs is still the link the question went through.
        let links = input.question_links.map(|mut links| {
            for link in &mut links {
                link.asking_session = None;
            }
            links
        });
        let targets = super::resolve_chats(
            state,
            input.session_id,
            input.targets,
            &input.message_ids,
            false,
            links.as_deref(),
        )
        .await?;
        if targets.unresolved {
            tracing::warn!(queued_id = %input.id, "could not read a deleted message's reply destination");
        }
        let planned = for_targets(None, &targets.replied, &Reply::conversation_deleted().text)
            .into_iter()
            .zip(&targets.replied)
            .map(|(row, target)| {
                let required_links = super::links_to(&targets.required_links, target);
                (
                    ChatDelivery {
                        required_links,
                        ..row
                    },
                    false,
                )
            })
            .collect();
        if let Some(error) = prepare_and_send(state, ReplySource::Discarded(input.id), planned)
            .await?
            .error
        {
            tracing::warn!(%error, "could not notify a chat about a deleted message");
        }
    }
    Ok(())
}

/// Snapshot before new work starts. Only a request left by the previous
/// process may be declared uncertain without waiting for its response.
pub(crate) struct OutstandingReplies {
    turns: Vec<PendingChatTurn>,
    deliveries: Vec<ChatDelivery>,
}

impl OutstandingReplies {
    pub(crate) async fn read(state: &AppState) -> Result<Self, GatewayError> {
        Ok(Self {
            turns: state.storage.pending_chat_turns().await?,
            deliveries: state.storage.pending_chat_deliveries().await?,
        })
    }

    pub(crate) async fn deliver(self, state: &AppState) {
        let rows: Vec<_> = self
            .deliveries
            .into_iter()
            .map(|row| (row, false))
            .collect();
        if let Some(error) = send(state, &rows).await.error {
            tracing::warn!(%error, "a reply left at shutdown could not be sent");
        }
        for pending in self.turns {
            if state
                .turn_shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
            {
                break;
            }
            let id = pending.turn_id;
            if let Err(error) = resume(state, pending).await {
                tracing::warn!(%id, %error, "could not deliver a settled turn's reply at startup");
            }
        }
    }
}

async fn resume(state: &AppState, pending: PendingChatTurn) -> Result<(), GatewayError> {
    let PendingChatTurn {
        session_id: session,
        turn_id: id,
        refused_only,
    } = pending;
    let Some(turn) = state.storage.get_turn(id).await? else {
        return Ok(());
    };
    let mut accounts = state.storage.turn_input_accounts(id).await?;
    if refused_only {
        accounts.retain(|account| {
            account.outcome == swage_storage::turn_input_account::InputOutcome::Refused
        });
    }
    if !refused_only && accounts.is_empty() {
        let targets = super::resolve_chats(
            state,
            session,
            turn.attribution.delivery_targets.clone(),
            &[],
            false,
            None,
        )
        .await?;
        answer_batch(state, session, id, vec![(turn, targets)]).await
    } else {
        crate::turn_queue::settle_inputs(state, session, &turn, accounts, None).await
    }
}
