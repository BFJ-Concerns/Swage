//! A fresh reply a reply control's handler asked for. The request the reply
//! answered is sent again on a new branch taken just before it, as "Ask
//! again" does, and the turn hands the control's request to the plugin's own
//! hooks, slots and steps.

use std::sync::Arc;

use swage_protocol::client::conversation::CreateConversationBranchRequest;
use swage_protocol::client::plugin::StartedReply;
use swage_protocol::plugin::ReplyControlRequest;
use swage_protocol::plugin::isolate::FreshReply;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::service::ConversationService;
use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::turn::TurnInput;
use crate::websocket::ServerEvent;

/// The person's request the reply answered: the first of its messages, where
/// the branch is taken, and the input that sends it again. A request a hook
/// rewrote is sent as the person typed it.
async fn request_answered(
    state: &AppState,
    reply: &swage_storage::Message,
) -> Result<(Uuid, TurnInput), String> {
    let unanswerable = || {
        "the reply does not answer a request a person sent, so there is nothing to ask again"
            .to_owned()
    };
    let turn_id = reply.turn_id.ok_or_else(unanswerable)?;
    let turn = state
        .storage
        .get_turn(turn_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(unanswerable)?;
    crate::turn::submitted_request(state.storage.as_ref(), &turn)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(unanswerable)
}

/// Branch just before the request `reply` answered and start a turn there
/// that sends it again, made and recorded as the person's own send is.
/// Refused while the conversation is answering, as "Ask again" is, and also
/// while it holds queued messages, which "Ask again" does not check: this
/// refusal is the control's own. `work` is the work of the agent that ran
/// the control, kept with the turn before it begins, and `limits` are that
/// agent's, which the turn is held to.
pub(super) async fn start(
    state: &AppState,
    session: &swage_storage::Session,
    reply: &swage_storage::Message,
    request: ReplyControlRequest,
    asked: &FreshReply,
    work: &crate::work_behind::Behind,
    limits: crate::turn::Limits,
) -> Result<StartedReply, String> {
    let (anchor, input) = request_answered(state, reply).await?;
    let plan = crate::turn_graph::steps::StepFailurePlan::validate(
        state.turn_graph.served(Some(session.topic_id)).await,
        asked.on_step_failure.clone(),
    )?;
    let busy = || "the conversation is still answering; try again when it has finished".to_owned();
    if crate::turn_queue::has_queued_input(state, session.id)
        .await
        .map_err(|error| error.to_string())?
    {
        return Err(
            "messages are waiting to be answered in the conversation; try again when they have been"
                .to_owned(),
        );
    }
    let claim = state
        .turn_ownership
        .session(session.id)
        .claim()
        .await
        .ok_or_else(busy)?;
    let branch = ConversationService::new(state.storage.clone(), state.topic_store.clone())
        .with_broadcast(state.broadcast.clone())
        .create_branch(
            session.id,
            CreateConversationBranchRequest {
                thread_id: reply.thread_id,
                from_message_id: anchor,
                before: Some(true),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    let thread_id = branch.child_thread_id;
    let turn = crate::turn::create_person_turn(state, session.id, Some(thread_id), &input, limits)
        .await
        .map_err(|error| error.to_string())?;
    let turn_id = turn.id;
    if let Err(error) = crate::work_behind::keep(
        state,
        Some(session.id),
        crate::work_behind::TURN,
        turn_id,
        work,
    )
    .await
    {
        let reason = format!("whose work the reply is could not be recorded ({error})");
        if let Err(error) = state.storage.fail_turn(turn_id, &reason).await {
            tracing::warn!(%turn_id, %error, "cannot settle a fresh reply that was not started");
        }
        return Err(reason);
    }
    let owner = claim.start(turn_id, tokio_util::sync::CancellationToken::new());
    let events = crate::turn_queue::deliver_turn_to_session(state, session.id, turn_id).await;
    let _ = events.send(ServerEvent::TurnStarted {
        turn_id,
        thread_id,
        client_id: None,
    });
    let mut input = input.with_reply_request(request);
    input.step_failure_plan = plan;
    let state = state.clone();
    let session_id = session.id;
    tokio::spawn(async move {
        let result = crate::turn::process_turn_with_existing_turn_and_focus_and_model(
            &state,
            session_id,
            Some(thread_id),
            input,
            events,
            Arc::new(Mutex::new(SubscriptionState::for_session_relay())),
            None,
            None,
            None,
            crate::turn::TurnAuthority::Owned(owner),
            crate::turn::TurnAttendance::Attended,
            None,
            None,
        )
        .await;
        // The coordinator has settled the turn's record and handed on its
        // session.
        if let Err(error) = result {
            tracing::warn!(%turn_id, %error, "a reply control's fresh reply failed");
        }
    });
    Ok(StartedReply { branch, turn_id })
}
