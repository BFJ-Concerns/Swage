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

use swage_core::GatewayError;
use swage_storage::{MessageOrigin, SessionOrigin, Thread, ThreadState, Turn};
use uuid::Uuid;

use crate::channel_gateway::DeliveryTarget;
use crate::state::AppState;
use crate::turn_queue::QueueAttendance;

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

/// Start `conversation` again with `word`, from where `asked_in`, a turn of
/// it or of work it handed on, left off. A turn under way takes the word next.
pub(crate) async fn take_up(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
    word: &str,
) -> Result<(), GatewayError> {
    let (thread, turn) = asking_place(state, conversation, asked_in).await?;
    let delivery_targets = match &turn {
        Some(turn) => reply_targets(state, conversation, turn).await?,
        None => Vec::new(),
    };
    let attendance = match state.storage.get_session(conversation).await? {
        Some(session) if crate::turn::is_person_conversation(&session.origin) => {
            QueueAttendance::Attended
        }
        _ => QueueAttendance::UnattendedUnlessBatched,
    };
    let found_holding = state.turn_ownership.session(conversation).holder().await;
    crate::turn_queue::queue_input_with_attribution(
        state,
        conversation,
        thread.id,
        crate::turn::TurnInput::text(word).with_origin(MessageOrigin::Platform),
        None,
        None,
        None,
        Vec::new(),
        attendance,
        delivery_targets,
        found_holding,
    )
    .await?;
    Ok(())
}

/// The thread of `conversation` that `asked_in` belongs to, and the turn of it
/// that asked or handed on the work that did. A branch abandoned since takes
/// no more turns, so its work goes on in the main thread.
async fn asking_place(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<(Thread, Option<Turn>), GatewayError> {
    let storage = state.storage.as_ref();
    let threads = storage.list_by_session(conversation).await?;
    let mut next = asked_in;
    let mut found = None;
    for _ in 0..MOST_HANDINGS_ON {
        let Some(turn_id) = next else { break };
        let Some(turn) = storage.get_turn(turn_id).await? else {
            break;
        };
        if let Some(thread) = threads.iter().find(|thread| thread.id == turn.thread_id) {
            if thread.state != ThreadState::Abandoned {
                return Ok((thread.clone(), Some(turn)));
            }
            found = Some(turn);
            break;
        }
        next = turn.parent_turn_id;
    }
    let main =
        crate::thread_selection::resolve_thread_for_session(storage, conversation, None).await?;
    Ok((main, found))
}

/// Where the reply of `turn` went or will go, beside `conversation` itself. A
/// chat it answered that has since been unlinked, or linked to another
/// conversation, is left out.
async fn reply_targets(
    state: &AppState,
    conversation: Uuid,
    turn: &Turn,
) -> Result<Vec<DeliveryTarget>, GatewayError> {
    let (named, messages) = match state.storage.admitted_queued_sources(turn.id).await? {
        Some(sources) => sources.into_iter().fold(
            (Vec::new(), Vec::new()),
            |(mut named, mut messages), source| {
                named.extend(source.delivery_targets);
                messages.extend(source.channel_message_ids);
                (named, messages)
            },
        ),
        None => (turn.attribution.delivery_targets.clone(), Vec::new()),
    };
    let mut targets = crate::channel_gateway::named_targets(named)?;
    for chat in crate::channel_gateway::chats_answered(state, turn.id, &messages).await? {
        let link = state
            .storage
            .get_channel_link(&chat.integration, &chat.account, &chat.conversation)
            .await?;
        if link.is_some_and(|link| link.session_id == Some(conversation)) {
            targets.extend(crate::channel_gateway::queued_response_targets(state, chat).await?);
        }
    }
    for run in state.storage.schedule_runs_of_turn(turn.id).await? {
        targets.extend(crate::schedule::output_targets(state, run.schedule_id).await?);
    }
    let mut unique = Vec::new();
    for target in targets {
        crate::channel_gateway::push_unique_target(&mut unique, target);
    }
    Ok(unique)
}

#[cfg(test)]
mod tests;
