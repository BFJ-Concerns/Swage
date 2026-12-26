//! Taking work up again once something it left with the person is settled.
//!
//! A turn that asks the person for something that may take them days ends
//! without it. The word of their answer is then queued as a message from
//! Swage, and the agent goes on from that. Its reply belongs where the reply
//! of the turn that asked went: to the chat a message came from, or to where
//! a schedule sends its output, beside the conversation itself.
//!
//! Work a conversation handed on, to a helper or to a workflow's worker, ends
//! with the task it was given. What such work asked for is taken up by the
//! conversation that handed it on, in the turn's own branch.
//!
//! A turn the person stopped stays stopped. What it asked for is settled
//! without starting it again.

use swage_core::GatewayError;
use swage_storage::{
    MessageOrigin, NewAuditEvent, NewQueuedTurnInput, PendingChannelOrigin, QueuedTurnOptions,
    SessionOrigin, Thread, ThreadState, ThreadStore, Turn, TurnState,
};
use uuid::Uuid;

use crate::channel_gateway::DeliveryTarget;
use crate::state::AppState;

/// As deep as a worker's helper of a worker goes. A longer chain is a fault in
/// the stored origins.
const MOST_HANDINGS_ON: usize = 16;

/// The conversation that takes up again what work in `session_id` asked for:
/// the nearest one that goes on after its turn has ended.
pub(crate) async fn conversation_of(
    state: &AppState,
    session_id: Uuid,
) -> Result<Uuid, GatewayError> {
    let mut current = session_id;
    for _ in 0..MOST_HANDINGS_ON {
        let Some(session) = state.storage.get_session(current).await? else {
            break;
        };
        if !matches!(
            session.origin,
            SessionOrigin::Delegation { .. } | SessionOrigin::WorkflowWorker { .. }
        ) {
            break;
        }
        match crate::session_lineage::parent_session(state, &session.origin).await? {
            Some(above) if state.storage.get_session(above).await?.is_some() => current = above,
            _ => break,
        }
    }
    Ok(current)
}

/// The schedules whose runs `asked_in`, a turn of `conversation` or of work it
/// handed on, belongs to. Clearing a schedule's history forgets which runs
/// were whose, so whatever is to be taken up later notes them as it asks.
pub(crate) async fn schedules_of(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<Vec<Uuid>, GatewayError> {
    if asked_in.is_none() {
        return Ok(Vec::new());
    }
    let Some(place) = asking_place(state, conversation, asked_in).await? else {
        return Ok(Vec::new());
    };
    match place.turn {
        Some(turn) => schedules_of_turn(state, turn.id).await,
        None => Ok(Vec::new()),
    }
}

// A drained batch names every run on the batch turn until settlement moves
// refused runs away. Only the admitted inputs can have asked for a login.
async fn schedules_of_turn(state: &AppState, turn_id: Uuid) -> Result<Vec<Uuid>, GatewayError> {
    let sources = state.storage.admitted_queued_sources(turn_id).await?;
    let mut schedules = Vec::new();
    for run in state.storage.schedule_runs_of_turn(turn_id).await? {
        if sources.as_ref().is_none_or(|sources| {
            sources
                .iter()
                .any(|input| input.schedule_run_id == Some(run.id))
        }) {
            schedules.push(run.schedule_id);
        }
    }
    for source in sources.into_iter().flatten() {
        if let Some(options) = source.queue.and_then(|queue| queue.turn_options) {
            schedules.extend(options.resume_schedules);
        }
    }
    schedules.sort_unstable();
    schedules.dedup();
    Ok(schedules)
}

pub(crate) async fn stopped(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<bool, GatewayError> {
    Ok(asking_place(state, conversation, asked_in).await?.is_none())
}

/// Start the conversation again in the branch that asked. The request ID
/// identifies this answer through retries, including a retry after its turn.
pub(crate) async fn take_up(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
    schedules: &[Uuid],
    word: &str,
    id: Uuid,
) -> Result<(), GatewayError> {
    let Some(AskingPlace {
        thread,
        turn,
        mut options,
    }) = asking_place(state, conversation, asked_in).await?
    else {
        return Ok(());
    };
    options.resume_schedules.extend_from_slice(schedules);
    let attended = match turn {
        Some(turn) => {
            options
                .resume_schedules
                .extend(schedules_of_turn(state, turn.id).await?);
            options.reply_chats = linked_chats(state, conversation, &turn).await?;
            turn.attribution.attended
        }
        None => {
            schedules.is_empty()
                && state
                    .storage
                    .get_session(conversation)
                    .await?
                    .is_some_and(|session| crate::turn::is_person_conversation(&session.origin))
        }
    };
    options.resume_schedules.sort_unstable();
    options.resume_schedules.dedup();
    let mut delivery_targets = Vec::new();
    for schedule in &options.resume_schedules {
        for target in crate::schedule::output_targets(state, *schedule).await? {
            crate::channel_gateway::push_unique_target(&mut delivery_targets, target);
        }
    }
    let receipt = NewAuditEvent {
        id: format!("login-answer-queued-{id}"),
        session_id: Some(conversation),
        entity_kind: "login_request".into(),
        entity_id: id.to_string(),
        event_kind: "login_answer_queued".into(),
        summary: "Queued the answer to a login request".into(),
        metadata: serde_json::json!({ "turn_id": asked_in, "queued_id": id }),
    };
    let input = NewQueuedTurnInput {
        session_id: conversation,
        thread_id: thread.id,
        origin: MessageOrigin::Platform,
        content: word.to_owned(),
        attended,
        turn_options: Some(options),
        delivery_targets: delivery_targets
            .into_iter()
            .map(|target| serde_json::json!(target))
            .collect(),
        own_turn: false,
        client_id: None,
        requested_model: None,
        skill_names: Vec::new(),
        attachments: Vec::new(),
        schedule_run_id: None,
        channel_message_ids: Vec::new(),
    };
    let found_holding = state.turn_ownership.session(conversation).holder().await;
    let state = state.clone();
    tokio::spawn(async move {
        crate::turn_queue::queue_arrival(
            &state,
            conversation,
            found_holding,
            state.storage.enqueue_turn_input_once(id, input, receipt),
        )
        .await
    })
    .await
    .map_err(|error| {
        GatewayError::RuntimeError(format!("queueing the answer failed: {error}"))
    })??;
    Ok(())
}

struct AskingPlace {
    thread: Thread,
    turn: Option<Turn>,
    options: QueuedTurnOptions,
}

/// A missing link in a known chain cannot be treated as an answer to a
/// conversation that never had an asking turn.
async fn asking_place(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<Option<AskingPlace>, GatewayError> {
    let storage = state.storage.as_ref();
    let mut options = QueuedTurnOptions::default();
    let Some(mut id) = asked_in else {
        if storage.get_session(conversation).await?.is_none() {
            return Ok(None);
        }
        return Ok(Some(AskingPlace {
            thread: crate::thread_selection::resolve_thread_for_session(
                storage,
                conversation,
                None,
            )
            .await?,
            turn: None,
            options,
        }));
    };
    for _ in 0..MOST_HANDINGS_ON {
        let Some(turn) = storage.get_turn(id).await? else {
            return Ok(None);
        };
        let Some(thread) = ThreadStore::get(storage, turn.thread_id).await? else {
            return Ok(None);
        };
        if turn.state == TurnState::Cancelled
            || state
                .turn_ownership
                .session(thread.session_id)
                .stop_reason(id)
                .await
                .is_some()
        {
            return Ok(None);
        }
        options.resume_turns.push(id);
        let Some(session) = storage.get_session(thread.session_id).await? else {
            return Ok(None);
        };
        let mut dispatch = None;
        if let SessionOrigin::WorkflowWorker { run_id } = session.origin {
            let mut next = Some(run_id);
            while let Some(run_id) = next {
                let Some(run) = storage.get_workflow_run(run_id).await? else {
                    return Ok(None);
                };
                if run.state == "cancelled"
                    || crate::workflow::recorded_cancellation(storage, run_id)
                        .await?
                        .is_some()
                    || crate::workflow::recorded_drain_stop(storage, run_id)
                        .await?
                        .is_some()
                {
                    return Ok(None);
                }
                options.resume_runs.push(run_id);
                if let Some(session_id) = run.dispatching_session_id {
                    dispatch = Some((session_id, run.created_at));
                    break;
                }
                next = run.parent_run_id;
            }
        }
        if thread.session_id == conversation {
            let thread = if thread.state == ThreadState::Abandoned {
                crate::thread_selection::resolve_thread_for_session(storage, conversation, None)
                    .await?
            } else {
                thread
            };
            return Ok(Some(AskingPlace {
                thread,
                turn: Some(turn),
                options,
            }));
        }
        if let Some(parent) = turn.parent_turn_id {
            id = parent;
            continue;
        }
        // A workflow records its dispatching conversation and start time.
        let Some((session_id, started)) = dispatch else {
            return Ok(None);
        };
        let mut latest: Option<Turn> = None;
        for thread in storage.list_by_session(session_id).await? {
            for candidate in storage.list_turns_by_thread(thread.id).await? {
                if candidate.created_at <= started
                    && latest
                        .as_ref()
                        .is_none_or(|last| last.created_at < candidate.created_at)
                {
                    latest = Some(candidate);
                }
            }
        }
        let Some(parent) = latest else {
            return Ok(None);
        };
        id = parent.id;
    }
    Ok(None)
}

/// Carry the original work to the new turn before its permissions are resolved.
pub(crate) async fn keep_limits(
    state: &AppState,
    conversation: Uuid,
    turn: Uuid,
    options: &QueuedTurnOptions,
) -> Result<(), GatewayError> {
    use crate::work_behind::{Behind, TURN, keep, kept};
    let mut behind = Behind::NOTHING;
    for id in &options.resume_turns {
        if let Some(work) = kept(state, TURN, *id).await? {
            behind.add(work);
        }
    }
    for id in &options.resume_runs {
        if let Some(work) = kept(state, "workflow_run", *id).await? {
            behind.add(work);
        }
    }
    keep(state, Some(conversation), TURN, turn, &behind).await
}

async fn linked_chats(
    state: &AppState,
    conversation: Uuid,
    turn: &Turn,
) -> Result<Vec<PendingChannelOrigin>, GatewayError> {
    let mut chats = Vec::new();
    if let Some(sources) = state.storage.admitted_queued_sources(turn.id).await? {
        let mut messages = Vec::new();
        for source in sources {
            messages.extend(source.channel_message_ids);
            if let Some(options) = source.queue.and_then(|queue| queue.turn_options) {
                chats.extend(options.reply_chats);
            }
        }
        chats.extend(crate::channel_gateway::chats_answered(state, turn.id, &messages).await?);
    } else {
        let targets =
            crate::channel_gateway::named_targets(turn.attribution.delivery_targets.clone())?;
        for target in targets {
            if let DeliveryTarget::Channel {
                integration,
                account,
                conversation,
            } = target
            {
                chats.push(PendingChannelOrigin {
                    integration: integration.as_metadata_value().into(),
                    account,
                    conversation,
                });
            }
        }
    }
    let mut linked = Vec::new();
    for chat in chats {
        if !linked.contains(&chat) && still_linked(state, conversation, &chat).await? {
            linked.push(chat);
        }
    }
    Ok(linked)
}

pub(crate) async fn still_linked(
    state: &AppState,
    conversation: Uuid,
    chat: &PendingChannelOrigin,
) -> Result<bool, GatewayError> {
    Ok(state
        .storage
        .get_channel_link(&chat.integration, &chat.account, &chat.conversation)
        .await?
        .is_some_and(|link| link.session_id == Some(conversation)))
}

#[cfg(test)]
mod tests;
