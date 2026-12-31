//! Material the platform delivers into a conversation — a delegated agent's
//! result, a notice about how a turn ended, a notice about the operator's
//! memory — recorded as delivered, with the origin that composed it, and
//! announced to every client holding the conversation open.
//!
//! Placed here because it is the one route for a row a person did not type:
//! persistence and announcement travel together, so a platform message never
//! reaches a view only on reload, and the author label a person reads is
//! keyed on a recorded fact rather than guessed from the provider-facing
//! role. The person's own messages take the turn path and reach their view
//! as they type; the model's replies stream. Neither comes through here.

use swage_core::{GatewayError, Role};
use swage_protocol::client::conversation::{MessageView, TurnState as WireTurnState};
use swage_protocol::client::websocket::ServerEvent;
use swage_storage::{MessageOrigin, model::AppendMessage};
use uuid::Uuid;

use crate::state::AppState;

use super::conversation::{message_view, recorded_message_view};

/// What the platform is putting into the conversation.
#[derive(Debug, Clone)]
pub(crate) struct PlatformMessage {
    pub session_id: Uuid,
    pub thread_id: Uuid,
    /// The turn the message belongs to — a brief that opens a turn, a
    /// notice delivered as a turn begins — or none for a notice attached to
    /// an idle conversation.
    pub turn_id: Option<Uuid>,
    /// The agent the conversation runs under; the row records it like any
    /// other message the agent receives.
    pub agent_id: String,
    /// Who composed it. Never `User`, `Assistant` or `Tool`: those rows have
    /// their own routes, and routing one through here would announce a
    /// message its author's client already holds.
    pub origin: MessageOrigin,
    pub content: String,
}

/// Record a platform message on its thread and announce it to the
/// conversation's open views. The row rides the user role, the only role
/// every provider accepts for it, and is recorded as delivered: the history
/// rebuild frames it as material nobody in the conversation wrote, while the
/// recorded origin keeps the author label truthful.
pub(crate) async fn append_platform_message(
    state: &AppState,
    message: PlatformMessage,
) -> Result<MessageView, GatewayError> {
    record_platform_message(state, message, None).await
}

/// Take a helper's result out of the mailbox as `message`, in one write.
/// `None` where something else took it first. `refused` is why a hook kept it
/// from the agent, which `message` then says.
pub(crate) async fn append_helper_result(
    state: &AppState,
    result_id: Uuid,
    refused: Option<String>,
    message: PlatformMessage,
) -> Result<Option<MessageView>, GatewayError> {
    let session_id = message.session_id;
    match state
        .storage
        .append_helper_result(result_id, refused, platform_row(message)?)
        .await?
    {
        Some(recorded) => announce_recorded(state, session_id, recorded)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// Link a workflow notice in the same write as its message. The link is
/// also the receipt checked when delivery resumes after a restart.
pub(crate) async fn record_platform_message(
    state: &AppState,
    message: PlatformMessage,
    workflow_run_id: Option<Uuid>,
) -> Result<MessageView, GatewayError> {
    let session_id = message.session_id;
    let row = platform_row(message)?;
    let recorded = match workflow_run_id {
        Some(id) => state.storage.append_workflow_notice(id, row).await?,
        None => state.storage.append_message(row).await?,
    };
    announce_recorded(state, session_id, recorded).await
}

fn platform_row(message: PlatformMessage) -> Result<AppendMessage, GatewayError> {
    if matches!(
        message.origin,
        MessageOrigin::User | MessageOrigin::Assistant | MessageOrigin::Tool
    ) {
        return Err(GatewayError::ValidationError(format!(
            "a message of origin '{}' is not a platform message",
            message.origin
        )));
    }

    Ok(AppendMessage {
        client_id: None,
        thread_id: message.thread_id,
        turn_id: message.turn_id,
        role: Role::User,
        origin: message.origin,
        delivered: true,
        content: message.content,
        attachments: Vec::new(),
        agent_id: message.agent_id,
    })
}

async fn announce_recorded(
    state: &AppState,
    session_id: Uuid,
    recorded: swage_storage::model::Message,
) -> Result<MessageView, GatewayError> {
    // The message is recorded and is never recorded twice, so it is announced
    // now or not at all. Where its turn cannot be read it goes out without the
    // turn's state, which the open views then read for themselves.
    let view = match Box::pin(recorded_message_view(
        state.storage.as_ref(),
        recorded.clone(),
    ))
    .await
    {
        Ok(view) => view,
        Err(error) => {
            tracing::warn!(message_id = %recorded.id, %error, "could not read the turn of a recorded platform message");
            message_view(recorded, None, Vec::new())?
        }
    };
    announce_appended_message(state, session_id, view.clone());
    Ok(view)
}

/// Tell the open views of a helper's result that its conversation kept
/// without going on from it.
pub(crate) async fn announce_kept_result(
    state: &AppState,
    session_id: Uuid,
    recorded: swage_storage::model::Message,
) {
    if let Err(error) = announce_recorded(state, session_id, recorded).await {
        tracing::warn!(%session_id, %error, "could not show a helper's result; the conversation has it when it is next opened");
    }
}

/// Tell every client with the conversation open that a recorded message
/// joined it. Delivery is best effort over the server-wide broadcast: a
/// client with no connection open reads the row when it next loads the
/// conversation, which is why the record is written first.
pub(crate) fn announce_appended_message(state: &AppState, session_id: Uuid, message: MessageView) {
    let _ = state.broadcast.send(ServerEvent::MessageAppended {
        session_id,
        message,
    });
    announce_session_updated(&state.broadcast, session_id);
}

/// Tell mounted session lists to re-read their snapshot after a change.
pub(crate) fn announce_session_updated(
    broadcast: &tokio::sync::broadcast::Sender<ServerEvent>,
    session_id: Uuid,
) {
    let _ = broadcast.send(ServerEvent::SessionUpdated { session_id });
}

/// The wire state an inbound row's turn holds the moment it is recorded.
pub(crate) fn pending_turn_state() -> Option<WireTurnState> {
    Some(WireTurnState::Pending)
}

#[cfg(test)]
mod tests {
    use swage_core::Role;
    use swage_protocol::client::websocket::ServerEvent;
    use swage_storage::MessageOrigin;

    use super::*;
    use crate::test_support::make_state_with_session;
    use crate::thread_selection::resolve_thread_for_session;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_platform_message_is_recorded_by_its_origin_and_announced_to_its_conversation() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .expect("thread");
        let mut announcements = state.broadcast.subscribe();

        let view = append_platform_message(
            &state,
            PlatformMessage {
                session_id,
                thread_id: thread.id,
                turn_id: None,
                agent_id: "gateway".into(),
                origin: MessageOrigin::Delegation,
                content: "Delegated agent worker completed:\ndone".into(),
            },
        )
        .await
        .expect("platform message");

        // Recorded first: the row is there whether or not anyone is listening.
        let recorded = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .expect("messages");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].role, Role::User);
        assert_eq!(recorded[0].origin, MessageOrigin::Delegation);
        assert!(recorded[0].delivered, "recorded as delivered material");
        assert_eq!(recorded[0].id, view.id);
        assert_eq!(view.origin, MessageOrigin::Delegation);
        assert_eq!(
            view.turn_state, None,
            "a notice with no turn reports no turn state"
        );

        // Then announced, as the same view the conversation would load.
        match announcements.try_recv().expect("announced") {
            ServerEvent::MessageAppended {
                session_id: announced,
                message,
            } => {
                assert_eq!(announced, session_id);
                assert_eq!(message.id, view.id);
                assert_eq!(message.origin, MessageOrigin::Delegation);
            }
            other => panic!("expected the announcement, got {other:?}"),
        }
    }

    /// A notice is recorded once, so one that cannot be read back after it
    /// is recorded still reaches the open conversation then.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recorded_message_is_announced_though_its_turn_cannot_be_read() {
        use swage_storage::{MessageStore, NewTurn, TurnState, TurnStore};
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) =
            crate::test_support::make_state_with_storage(Vec::new(), storage.clone()).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .expect("thread");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Cancelled,
                user_input: Some("Research".into()),
                parent_turn_id: None,
            })
            .await
            .expect("turn");
        let mut announcements = state.broadcast.subscribe();
        storage.fail_next_turn_read();
        let content = "The reply was stopped. The workflow run “Sweep” was still in progress.";
        append_platform_message(
            &state,
            PlatformMessage {
                session_id,
                thread_id: thread.id,
                turn_id: Some(turn.id),
                agent_id: "gateway".into(),
                origin: MessageOrigin::Workflow,
                content: content.into(),
            },
        )
        .await
        .expect("the message was recorded");

        let recorded = storage.list_messages_by_thread(thread.id).await.unwrap();
        assert_eq!(recorded.len(), 1);
        match announcements.try_recv().expect("announced") {
            ServerEvent::MessageAppended { message, .. } => {
                assert_eq!(message.id, recorded[0].id);
                assert_eq!(message.content, content);
            }
            other => panic!("expected the announcement, got {other:?}"),
        }
        // The view reads the conversation again for what this one lacks.
        assert!(matches!(
            announcements.try_recv(),
            Ok(ServerEvent::SessionUpdated { session_id: updated }) if updated == session_id
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_message_supplies_its_submission_identity() {
        use swage_storage::{NewTurn, TurnState, model::TurnAttribution};

        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .expect("thread");
        let client_id = Uuid::new_v4();
        let attributed_client_id = Uuid::new_v4();
        let turn = state
            .storage
            .create_attributed_turn(
                NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".into(),
                    state: TurnState::Failed,
                    user_input: Some("Explain the result".into()),
                    parent_turn_id: None,
                },
                TurnAttribution {
                    client_id: Some(attributed_client_id),
                    ..Default::default()
                },
            )
            .await
            .expect("turn");
        let request = state
            .storage
            .append_message(AppendMessage {
                client_id: Some(client_id),
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::append_message(
                    thread.id,
                    Role::User,
                    "Explain the result",
                )
            })
            .await
            .expect("request");
        assert_eq!(turn.attribution.client_id, Some(attributed_client_id));
        let notice = append_platform_message(
            &state,
            PlatformMessage {
                session_id,
                thread_id: thread.id,
                turn_id: Some(turn.id),
                agent_id: "gateway".into(),
                origin: MessageOrigin::Platform,
                content: "The provider could not complete this response.".into(),
            },
        )
        .await
        .expect("notice");

        assert_eq!(
            notice.client_id, None,
            "live notices have their own identity"
        );
        let rows = crate::service::ConversationService::new(
            state.storage.clone(),
            state.topic_store.clone(),
        )
        .get_thread_detail(thread.id)
        .await
        .expect("recorded transcript")
        .messages;
        assert_eq!(
            rows.iter()
                .map(|row| (row.id, row.client_id))
                .collect::<Vec<_>>(),
            [(request.id, Some(client_id)), (notice.id, None)],
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_typed_or_model_message_is_refused_as_a_platform_message() {
        // Those rows have their own routes and their authors' clients already
        // hold them; routing one here would record nothing and announce a
        // duplicate.
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .expect("thread");
        for origin in [
            MessageOrigin::User,
            MessageOrigin::Assistant,
            MessageOrigin::Tool,
        ] {
            let error = append_platform_message(
                &state,
                PlatformMessage {
                    session_id,
                    thread_id: thread.id,
                    turn_id: None,
                    agent_id: "gateway".into(),
                    origin,
                    content: "not a platform message".into(),
                },
            )
            .await
            .expect_err("refused");
            assert!(
                matches!(error, GatewayError::ValidationError(ref message) if message.contains(origin.as_str())),
                "{origin}: {error}"
            );
        }
        let recorded = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .expect("messages");
        assert!(recorded.is_empty(), "a refused message leaves no row");
    }
}
