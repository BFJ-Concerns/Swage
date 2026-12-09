use swage_core::GatewayError;
use swage_protocol::plugin::ConversationPosition;
use swage_storage::{Session, SessionOrigin, model::NewAuditEvent, store::Storage};
use uuid::Uuid;

/// The audit record's name for the served position in a degradation record.
const RECORD: &str = "conversation_position";

/// Take the snapshot before a turn invokes any plugin and record the value
/// served. Curation's private transcript is an implementation of the pass.
///
/// The `conversation_position_recorded` event is a reconstructive record
/// (class 2 in [`crate::record_durability`]): it explains what the plugins
/// saw, and the stored branch it was counted from remains. Losing it records
/// a gap and the turn goes on; only a failure to record that gap fails it.
pub(crate) async fn for_turn(
    storage: &dyn Storage,
    session: &Session,
    thread_id: Uuid,
    turn_id: Uuid,
) -> Result<Option<ConversationPosition>, GatewayError> {
    if matches!(session.origin, SessionOrigin::MemoryCuration { .. }) {
        return Ok(None);
    }
    let position = storage
        .conversation_position(thread_id, Some(turn_id), None)
        .await?;
    if let Err(error) = storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session.id),
            entity_kind: "turn".to_owned(),
            entity_id: turn_id.to_string(),
            event_kind: "conversation_position_recorded".to_owned(),
            summary: "Recorded the turn's conversation position".to_owned(),
            metadata: serde_json::json!({
                "thread_id": thread_id,
                "conversation_position": position,
            }),
        })
        .await
    {
        crate::record_durability::record_reconstruction_gap(
            storage,
            Some(session.id),
            turn_id,
            RECORD,
            &error,
        )
        .await
        .map_err(|gap_error| {
            GatewayError::RuntimeError(format!(
                "conversation position record lost ({error}) and the loss could not be recorded: {gap_error}"
            ))
        })?;
    }
    Ok(Some(position))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_core::Role;
    use swage_storage::store::{AuditStore, MessageStore, SessionStore, ThreadStore};
    use swage_storage::{MessageOrigin, NewMessage};

    use super::*;
    use crate::test_support::{MockStorage, make_state_with_storage};

    async fn session_on_thread(storage: &Arc<MockStorage>) -> (Session, Uuid) {
        let (_state, session_id) = make_state_with_storage(Vec::new(), storage.clone()).await;
        let session = storage.get_session(session_id).await.unwrap().unwrap();
        let thread_id = storage.list_by_session(session_id).await.unwrap()[0].id;
        (session, thread_id)
    }

    async fn events_of(storage: &MockStorage, kind: &str) -> Vec<swage_storage::AuditEvent> {
        storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == kind)
            .collect()
    }

    #[tokio::test]
    async fn the_served_position_is_the_one_recorded() {
        let storage = Arc::new(MockStorage::new());
        let (session, thread_id) = session_on_thread(&storage).await;
        let turn_id = Uuid::new_v4();
        let served = for_turn(storage.as_ref(), &session, thread_id, turn_id)
            .await
            .unwrap()
            .unwrap();
        let recorded = events_of(&storage, "conversation_position_recorded").await;
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].entity_id, turn_id.to_string());
        assert_eq!(
            recorded[0].metadata["thread_id"],
            serde_json::json!(thread_id)
        );
        assert_eq!(
            recorded[0].metadata["conversation_position"],
            serde_json::to_value(served).unwrap()
        );
    }

    #[tokio::test]
    async fn a_lost_position_record_is_a_gap_and_the_position_is_still_served() {
        let storage = Arc::new(MockStorage::new());
        let (session, thread_id) = session_on_thread(&storage).await;
        let turn_id = Uuid::new_v4();
        storage
            .create_message(NewMessage {
                thread_id,
                attachments: Vec::new(),
                turn_id: Some(Uuid::new_v4()),
                role: Role::Assistant,
                origin: MessageOrigin::Assistant,
                delivered: false,
                content: "An earlier reply.".to_owned(),
                position: 0,
                agent_id: session.agent_id.clone(),
            })
            .await
            .unwrap();
        storage.fail_audit_writes_of("conversation_position_recorded");
        let served = for_turn(storage.as_ref(), &session, thread_id, turn_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(served.prior_assistant_replies, 1);
        let gaps = events_of(&storage, "turn_record_degraded").await;
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].entity_id, turn_id.to_string());
        assert_eq!(gaps[0].metadata["record"], RECORD);
    }

    #[tokio::test]
    async fn an_unrecordable_gap_fails_the_turn_and_curation_has_no_position() {
        let storage = Arc::new(MockStorage::new());
        let (mut session, thread_id) = session_on_thread(&storage).await;
        let turn_id = Uuid::new_v4();
        storage.fail_audit_writes();
        let error = for_turn(storage.as_ref(), &session, thread_id, turn_id)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("conversation position record lost")
        );

        session.origin = SessionOrigin::MemoryCuration {
            attended_session_id: Some(session.id),
        };
        assert_eq!(
            for_turn(storage.as_ref(), &session, thread_id, turn_id)
                .await
                .unwrap(),
            None,
        );
    }
}
