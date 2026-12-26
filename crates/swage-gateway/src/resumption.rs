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
    MessageOrigin, SessionOrigin, Thread, ThreadState, ThreadStore, Turn, TurnState,
};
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
    let Some(turn) = asking_place(state, conversation, asked_in).await?.turn else {
        return Ok(Vec::new());
    };
    let mut schedules = state
        .storage
        .schedule_runs_of_turn(turn.id)
        .await?
        .into_iter()
        .map(|run| run.schedule_id)
        .collect::<Vec<_>>();
    schedules.sort_unstable();
    schedules.dedup();
    Ok(schedules)
}

/// Start `conversation` again with `word`, from where `asked_in`, a turn of
/// it or of work it handed on for `schedules`, left off. A turn under way
/// takes the word next. Nothing starts where the person stopped that work.
pub(crate) async fn take_up(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
    schedules: &[Uuid],
    word: &str,
) -> Result<(), GatewayError> {
    let AskingPlace {
        thread,
        turn,
        stopped,
    } = asking_place(state, conversation, asked_in).await?;
    if stopped {
        return Ok(());
    }
    let delivery_targets = reply_targets(state, conversation, turn.as_ref(), schedules).await?;
    // Somebody is there to answer what the work asks next only where somebody
    // was there for the turn that began it.
    let attended = match &turn {
        Some(turn) => turn.attribution.attended,
        None => {
            schedules.is_empty()
                && state
                    .storage
                    .get_session(conversation)
                    .await?
                    .is_some_and(|session| crate::turn::is_person_conversation(&session.origin))
        }
    };
    let attendance = if attended {
        QueueAttendance::Attended
    } else {
        QueueAttendance::UnattendedUnlessBatched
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

/// Where in a conversation something was asked for.
struct AskingPlace {
    /// The thread to go on in.
    thread: Thread,
    /// The turn of the conversation that asked, or handed on the work that
    /// did.
    turn: Option<Turn>,
    /// Whether that turn, or any of the work between, was stopped.
    stopped: bool,
}

/// Where in `conversation` the turn `asked_in` asked. A branch abandoned since
/// takes no more turns, so its work goes on in the main thread.
async fn asking_place(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<AskingPlace, GatewayError> {
    let storage = state.storage.as_ref();
    let threads = storage.list_by_session(conversation).await?;
    let mut next = match asked_in {
        Some(turn_id) => storage.get_turn(turn_id).await?,
        None => None,
    };
    let mut found = None;
    let mut stopped = false;
    for _ in 0..MOST_HANDINGS_ON {
        let Some(turn) = next else { break };
        stopped |= turn.state == TurnState::Cancelled;
        if let Some(thread) = threads.iter().find(|thread| thread.id == turn.thread_id) {
            if thread.state != ThreadState::Abandoned {
                return Ok(AskingPlace {
                    thread: thread.clone(),
                    turn: Some(turn),
                    stopped,
                });
            }
            found = Some(turn);
            break;
        }
        next = handed_on_in(state, &turn).await?;
    }
    Ok(AskingPlace {
        thread: crate::thread_selection::resolve_thread_for_session(storage, conversation, None)
            .await?,
        turn: found,
        stopped,
    })
}

/// The turn that gave `turn` its work. A workflow's worker records none, so
/// it is the turn the conversation that started the workflow was on when it
/// did.
async fn handed_on_in(state: &AppState, turn: &Turn) -> Result<Option<Turn>, GatewayError> {
    let storage = state.storage.as_ref();
    if let Some(parent) = turn.parent_turn_id {
        return Ok(storage.get_turn(parent).await?);
    }
    let Some(thread) = ThreadStore::get(storage, turn.thread_id).await? else {
        return Ok(None);
    };
    let Some(SessionOrigin::WorkflowWorker { run_id }) = storage
        .get_session(thread.session_id)
        .await?
        .map(|session| session.origin)
    else {
        return Ok(None);
    };
    let Some(run) = storage.get_workflow_run(run_id).await? else {
        return Ok(None);
    };
    let Some(run) = crate::workflow::originating_run(state, &run).await? else {
        return Ok(None);
    };
    let Some(session_id) = run.dispatching_session_id else {
        return Ok(None);
    };
    let mut latest: Option<Turn> = None;
    for thread in storage.list_by_session(session_id).await? {
        for turn in storage.list_turns_by_thread(thread.id).await? {
            if turn.created_at <= run.created_at
                && latest
                    .as_ref()
                    .is_none_or(|latest| latest.created_at < turn.created_at)
            {
                latest = Some(turn);
            }
        }
    }
    Ok(latest)
}

/// Where the reply of `turn` went or will go, beside `conversation` itself. A
/// chat it answered that has since been unlinked, or linked to another
/// conversation, is left out. `schedules` are those known to have run it, and
/// any whose history still says so are added.
async fn reply_targets(
    state: &AppState,
    conversation: Uuid,
    turn: Option<&Turn>,
    schedules: &[Uuid],
) -> Result<Vec<DeliveryTarget>, GatewayError> {
    let mut targets = match turn {
        Some(turn) => targets_of_turn(state, conversation, turn).await?,
        None => Vec::new(),
    };
    for schedule_id in schedules {
        targets.extend(crate::schedule::output_targets(state, *schedule_id).await?);
    }
    let mut unique = Vec::new();
    for target in targets {
        crate::channel_gateway::push_unique_target(&mut unique, target);
    }
    Ok(unique)
}

async fn targets_of_turn(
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
    Ok(targets)
}

#[cfg(test)]
mod tests;
