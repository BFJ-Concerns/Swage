//! The permission preset a session runs under, and the person's switch of it.
//!
//! A session takes its scope's default — the topic's setting over the
//! install's — when it is first resolved, and keeps that preset, or the one
//! the person switched it to, whatever the default later becomes. Only the
//! person switches it, through the conversation; a switch to unrestricted
//! is confirmed first through the question surface, whose don't-ask-again
//! answer is remembered like any other. Every switch is recorded once in
//! the audit trail, when it is made.

use swage_core::GatewayError;
use swage_protocol::client::permission::{
    PermissionPreset, PermissionPresetResponse, SwitchPermissionPresetRequest,
};
use swage_protocol::client::question::{QuestionSubject, RememberedAnswer};
use swage_storage::Storage;
use swage_storage::model::Session;
use uuid::Uuid;

use crate::config_change::{ConfigChange, record_config_change};
use crate::error::ApiError;
use crate::question::{SessionAnswers, question_place};
use crate::state::AppState;

/// The session's preset, keeping `default` as it where the session has none
/// yet.
pub(crate) async fn settle(
    storage: &dyn Storage,
    session: &Session,
    default: PermissionPreset,
) -> Result<PermissionPreset, GatewayError> {
    if let Some(preset) = session.permission_preset {
        return Ok(preset);
    }
    storage
        .set_session_permission_preset(session.id, default)
        .await?;
    Ok(default)
}

/// The preset `session` runs under, resolving its scope's default where it
/// has none yet.
pub(crate) async fn session_preset(
    state: &AppState,
    session: &Session,
) -> Result<PermissionPreset, GatewayError> {
    if let Some(preset) = session.permission_preset {
        return Ok(preset);
    }
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    let config = crate::turn::load_session_config(state, &topic.location(), &session.agent_id)?;
    settle(state.storage.as_ref(), session, config.permission_preset).await
}

async fn read_session(state: &AppState, session_id: Uuid) -> Result<Session, ApiError> {
    state
        .storage
        .get_session(session_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| ApiError::not_found("conversation", session_id))
}

/// Read the preset a session runs under.
pub(crate) async fn read(
    state: &AppState,
    session_id: Uuid,
) -> Result<PermissionPresetResponse, ApiError> {
    let session = read_session(state, session_id).await?;
    let preset = session_preset(state, &session).await?;
    Ok(PermissionPresetResponse::Current { preset })
}

/// Switch a session's preset at the person's request. A switch that needs
/// confirming and has none is answered with the question instead; a
/// confirmation remembered for every session is kept so that the switch is
/// not asked about again.
pub(crate) async fn switch(
    state: &AppState,
    session_id: Uuid,
    request: SwitchPermissionPresetRequest,
) -> Result<PermissionPresetResponse, ApiError> {
    let session = read_session(state, session_id).await?;
    let prior = session_preset(state, &session).await?;
    let next = request.preset;
    if prior == next {
        return Ok(PermissionPresetResponse::Current { preset: prior });
    }

    let subject = QuestionSubject::Unrestricted;
    let mut confirmation = None;
    if prior.needs_switch_confirmation(next)
        && !SessionAnswers::load(state, Some(session_id), None)
            .await
            .cover(&subject)
    {
        let place = question_place(state, session_id).await?;
        let offered = subject.offered_scopes(&place);
        let Some(scope) = request.answer else {
            return Ok(PermissionPresetResponse::ConfirmationRequired {
                preset: next,
                subject,
                offered,
            });
        };
        if !offered.contains(&scope) {
            return Err(ApiError::validation(format!(
                "a switch to the unrestricted preset is not confirmed with scope '{scope:?}'"
            )));
        }
        if let Some(answer) = RememberedAnswer::given(subject.clone(), scope, &place) {
            state
                .storage
                .remember_answer(answer, None)
                .await
                .map_err(|error| ApiError::internal(error.to_string()))?;
        }
        confirmation = Some(scope);
    }

    state
        .storage
        .set_session_permission_preset(session_id, next)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    record_config_change(
        state,
        ConfigChange {
            entity_kind: "session_permission_preset",
            entity_id: &session_id.to_string(),
            action: "switch_permission_preset",
            source: "operator_http",
            session_id: Some(session_id),
            summary: &format!(
                "session switched from the {} preset to the {} preset",
                prior.describe(),
                next.describe()
            ),
            prior_state: Some(serde_json::json!({ "preset": prior })),
            new_state: Some(serde_json::json!({
                "preset": next,
                "confirmation": confirmation,
            })),
        },
    )
    .await?;
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(PermissionPresetResponse::Current { preset: next })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_protocol::client::question::AnswerScope;
    use swage_storage::{AuditStore, SessionStore, SqliteStorage, TopicStore};

    use super::*;

    async fn fixture(
        default: PermissionPreset,
    ) -> (AppState, Arc<SqliteStorage>, Uuid, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let config = swage_config::ResolvedConfig {
            permission_preset: default,
            ..Default::default()
        };
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::turn::tests::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        (state, storage, session.id, root)
    }

    fn current(preset: PermissionPreset) -> PermissionPresetResponse {
        PermissionPresetResponse::Current { preset }
    }

    async fn ask(
        state: &AppState,
        session_id: Uuid,
        preset: PermissionPreset,
        answer: Option<AnswerScope>,
    ) -> Result<PermissionPresetResponse, ApiError> {
        switch(
            state,
            session_id,
            SwitchPermissionPresetRequest { preset, answer },
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_keeps_the_default_it_started_with() {
        let (state, _storage, session_id, _root) = fixture(PermissionPreset::ReadOnly).await;
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::ReadOnly)
        );
        state.runtime_config.write().unwrap().permission_preset = PermissionPreset::Unrestricted;
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::ReadOnly),
            "a changed default does not reach a session that already has a preset"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn switching_to_unrestricted_is_confirmed_once_and_recorded() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;

        let asked = ask(&state, session_id, PermissionPreset::Unrestricted, None)
            .await
            .unwrap();
        assert_eq!(
            asked,
            PermissionPresetResponse::ConfirmationRequired {
                preset: PermissionPreset::Unrestricted,
                subject: QuestionSubject::Unrestricted,
                offered: vec![AnswerScope::Once, AnswerScope::Everywhere],
            }
        );
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::Workspace),
            "an unconfirmed switch changes nothing"
        );
        assert!(
            ask(
                &state,
                session_id,
                PermissionPreset::Unrestricted,
                Some(AnswerScope::Session)
            )
            .await
            .is_err(),
            "a scope the question does not offer is refused"
        );

        assert_eq!(
            ask(
                &state,
                session_id,
                PermissionPreset::Unrestricted,
                Some(AnswerScope::Everywhere)
            )
            .await
            .unwrap(),
            current(PermissionPreset::Unrestricted)
        );
        assert_eq!(
            ask(&state, session_id, PermissionPreset::ReadOnly, None)
                .await
                .unwrap(),
            current(PermissionPreset::ReadOnly),
            "a switch away from unrestricted asks nothing"
        );
        assert_eq!(
            ask(&state, session_id, PermissionPreset::Unrestricted, None)
                .await
                .unwrap(),
            current(PermissionPreset::Unrestricted),
            "the don't-ask-again answer is remembered"
        );

        let switches: Vec<_> = storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.metadata["action"] == "switch_permission_preset")
            .collect();
        assert_eq!(switches.len(), 3, "each switch is recorded once");
        assert!(
            switches
                .iter()
                .any(|event| event.metadata["new_state"]["confirmation"] == "everywhere")
        );
    }
}
