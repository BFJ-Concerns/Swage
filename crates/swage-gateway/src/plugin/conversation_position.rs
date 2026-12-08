use swage_core::GatewayError;
use swage_protocol::plugin::ConversationPosition;
use swage_storage::{Session, SessionOrigin, model::NewAuditEvent, store::Storage};
use uuid::Uuid;

/// Take the snapshot before a turn invokes any plugin and record the value
/// served. Curation's private transcript is an implementation of the pass.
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
    storage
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
        .await?;
    Ok(Some(position))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::store::{SessionStore, ThreadStore};

    use super::*;
    use crate::test_support::{MockStorage, make_state_with_storage};

    #[tokio::test]
    async fn conversation_position_requires_its_audit_record_and_is_absent_for_curation() {
        let storage = Arc::new(MockStorage::new());
        let (_state, session_id) = make_state_with_storage(Vec::new(), storage.clone()).await;
        let mut session = storage.get_session(session_id).await.unwrap().unwrap();
        let threads = storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;
        let turn_id = Uuid::new_v4();
        storage.fail_audit_writes();
        assert!(
            for_turn(storage.as_ref(), &session, thread_id, turn_id)
                .await
                .is_err()
        );

        session.origin = SessionOrigin::MemoryCuration {
            attended_session_id: Some(session_id),
        };
        assert_eq!(
            for_turn(storage.as_ref(), &session, thread_id, turn_id)
                .await
                .unwrap(),
            None,
        );
    }
}
