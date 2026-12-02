//! The permission preset a session runs under, and the person's switch of it.
//!
//! A session takes its scope's default — the topic's setting over the
//! install's — when it is first resolved, and keeps that preset, or the one
//! the person switched it to, whatever the default later becomes. Only the
//! person switches it, through the conversation; a switch to unrestricted
//! waits on a question the session owns, answered through the approvals
//! surface like any other, whose don't-ask-again answer is remembered like
//! any other. Every switch is recorded once in the audit trail, when it is
//! made; a refusal is recorded by the question's own state change.

use swage_core::GatewayError;
use swage_protocol::client::approval::ApprovalDecision;
use swage_protocol::client::permission::{
    PermissionPreset, PermissionPresetResponse, SwitchPermissionPresetRequest,
};
use swage_protocol::client::question::{AnswerScope, QuestionOwner, QuestionSubject};
use swage_storage::model::Session;
use swage_storage::{ApprovalRequest, ApprovalState, NewApprovalRequest, Storage};
use uuid::Uuid;

use crate::config_change::{ConfigChange, record_config_change};
use crate::error::ApiError;
use crate::question::{SessionAnswers, question_place};
use crate::state::AppState;

/// Resolve the session's preset. When the snapshot has no preset, initialise
/// it only if storage still has none and use the value returned by storage.
pub(crate) async fn settle(
    storage: &dyn Storage,
    session: &Session,
    default: PermissionPreset,
) -> Result<PermissionPreset, GatewayError> {
    if let Some(preset) = session.permission_preset {
        return Ok(preset);
    }
    let stored = storage
        .initialise_session_permission_preset(session.id, default)
        .await?;
    Ok(stored.permission_preset.unwrap_or(default))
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

/// Read the preset a session runs under, or the confirmation a switch to
/// unrestricted is waiting on.
pub(crate) async fn read(
    state: &AppState,
    session_id: Uuid,
) -> Result<PermissionPresetResponse, ApiError> {
    let session = read_session(state, session_id).await?;
    if let Some(question) = pending_confirmation(state, session_id).await? {
        return Ok(confirmation_required(&question));
    }
    let preset = session_preset(state, &session).await?;
    Ok(PermissionPresetResponse::Current { preset })
}

/// Switch a session's preset at the person's request. A switch to
/// unrestricted that no remembered answer covers is not made here: it waits
/// on a question the session owns, answered through the approvals surface
/// like any other (`decide`). The question outlives the request and a
/// restart, and every client reading the preset sees it.
pub(crate) async fn switch(
    state: &AppState,
    session_id: Uuid,
    request: SwitchPermissionPresetRequest,
) -> Result<PermissionPresetResponse, ApiError> {
    let session = read_session(state, session_id).await?;
    let prior = session_preset(state, &session).await?;
    let next = request.preset;
    let pending = pending_confirmation(state, session_id).await?;

    if prior.needs_switch_confirmation(next)
        && !SessionAnswers::load(state, Some(session_id), None)
            .await
            .cover(&QuestionSubject::Unrestricted)
    {
        if let Some(question) = pending {
            return Ok(confirmation_required(&question));
        }
        let question = ask_confirmation(state, &session, prior).await?;
        crate::service::announce_session_updated(&state.broadcast, session_id);
        return Ok(confirmation_required(&question));
    }

    // Any other switch settles the matter the open question asked about.
    if let Some(question) = pending {
        withdraw(state, &question).await?;
    }
    if prior != next {
        apply(state, session_id, prior, next, None).await?;
    }
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(PermissionPresetResponse::Current { preset: next })
}

/// Settle the person's answer to a session's unrestricted confirmation. The
/// answer is stored first, so a refusal is recorded by the question's own
/// state change; an allowing answer is remembered at its scope and the
/// switch is then made and recorded with it.
pub(crate) async fn decide(
    state: &AppState,
    question: &ApprovalRequest,
    decision: ApprovalDecision,
) -> Result<(), ApiError> {
    let QuestionOwner::Session(session_id) = question.owner else {
        return Err(ApiError::internal(format!(
            "question {} is not a session's own",
            question.id
        )));
    };
    if question.subject != QuestionSubject::Unrestricted {
        return Err(ApiError::internal(format!(
            "a session answers only its unrestricted confirmation, not question {}",
            question.id
        )));
    }
    let outcome = if decision.is_approved() {
        ApprovalState::Approved
    } else {
        ApprovalState::Rejected
    };
    let settled = state
        .storage
        .update_approval_state(question.id, outcome, decision.reason.as_deref())
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    if !settled {
        return Err(ApiError::conflict(
            "approval request is already decided; retry the operation".to_string(),
        ));
    }
    if decision.is_approved() {
        crate::question::remember_answer(state, question, decision.scope).await?;
        let session = read_session(state, session_id).await?;
        let prior = session_preset(state, &session).await?;
        if prior != PermissionPreset::Unrestricted {
            apply(
                state,
                session_id,
                prior,
                PermissionPreset::Unrestricted,
                Some((question.id, decision.scope)),
            )
            .await?;
        }
    }
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(())
}

const CONFIRMATION_PROMPT: &str = "Switch this session to the unrestricted preset? \
It then asks nothing and runs its commands without the sandbox. \
Its grants still decide which tools it may call.";

/// The session's open confirmation of a switch to unrestricted, if any.
async fn pending_confirmation(
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<ApprovalRequest>, ApiError> {
    let pending = state
        .storage
        .list_all_pending()
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(pending.into_iter().find(|question| {
        question.owner == QuestionOwner::Session(session_id)
            && question.subject == QuestionSubject::Unrestricted
    }))
}

async fn ask_confirmation(
    state: &AppState,
    session: &Session,
    prior: PermissionPreset,
) -> Result<ApprovalRequest, ApiError> {
    let subject = QuestionSubject::Unrestricted;
    let place = question_place(state, session.id).await?;
    let offered = subject.offered_scopes(&place);
    state
        .storage
        .create_approval(NewApprovalRequest {
            owner: QuestionOwner::Session(session.id),
            agent_id: session.agent_id.clone(),
            subject,
            offered,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: CONFIRMATION_PROMPT.to_string(),
            context: Some(serde_json::json!({
                "preset": PermissionPreset::Unrestricted,
                "from": prior,
            })),
            // The question waits for the person; nothing else runs on it.
            timeout_at: None,
            timeout_policy: Default::default(),
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))
}

/// Close an open confirmation the person has answered by switching elsewhere.
async fn withdraw(state: &AppState, question: &ApprovalRequest) -> Result<(), ApiError> {
    state
        .storage
        .update_approval_state(
            question.id,
            ApprovalState::Expired,
            Some("the person switched the session to another preset"),
        )
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(())
}

fn confirmation_required(question: &ApprovalRequest) -> PermissionPresetResponse {
    PermissionPresetResponse::ConfirmationRequired {
        preset: PermissionPreset::Unrestricted,
        approval_id: question.id,
        subject: question.subject.clone(),
        offered: question.offered.clone(),
    }
}

/// Store a switch and record it once, with the answer that confirmed it.
async fn apply(
    state: &AppState,
    session_id: Uuid,
    prior: PermissionPreset,
    next: PermissionPreset,
    confirmation: Option<(Uuid, AnswerScope)>,
) -> Result<(), ApiError> {
    state
        .storage
        .set_session_permission_preset(session_id, next)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    // A page the session left open must not keep sites the old preset
    // decided; the next browser call decides them under the new one.
    if let Some(browser) = state.browser_host.get() {
        browser.forget_sites(&session_id.to_string());
    }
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
                "confirmation": confirmation.map(|(_, scope)| scope),
                "approval_id": confirmation.map(|(id, _)| id),
            })),
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_protocol::client::approval::ApprovalDecisionValue;
    use swage_storage::{ApprovalStore, AuditStore, SessionStore, SqliteStorage, TopicStore};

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
    ) -> PermissionPresetResponse {
        switch(state, session_id, SwitchPermissionPresetRequest { preset })
            .await
            .unwrap()
    }

    /// Answer a question the way any client does, through the approvals
    /// surface.
    async fn answer(
        state: &AppState,
        approval_id: Uuid,
        decision: ApprovalDecisionValue,
        scope: AnswerScope,
    ) -> Result<(), ApiError> {
        let question = state
            .storage
            .get_approval(approval_id)
            .await
            .unwrap()
            .unwrap();
        crate::approval_scope::decide_approval(
            state,
            &question,
            ApprovalDecision {
                decision,
                scope,
                reason: None,
            },
        )
        .await
    }

    fn approval_id(response: &PermissionPresetResponse) -> Uuid {
        match response {
            PermissionPresetResponse::ConfirmationRequired {
                approval_id,
                subject,
                offered,
                ..
            } => {
                assert_eq!(subject, &QuestionSubject::Unrestricted);
                assert_eq!(offered, &vec![AnswerScope::Once, AnswerScope::Everywhere]);
                *approval_id
            }
            other => panic!("expected the switch to wait on a question, got {other:?}"),
        }
    }

    async fn switches(storage: &SqliteStorage, session_id: Uuid) -> Vec<serde_json::Value> {
        storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.metadata["action"] == "switch_permission_preset")
            .map(|event| event.metadata)
            .collect()
    }

    /// A switch reaches a page the session left open: a site the old preset
    /// decided is decided again, even by a call still carrying that preset.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_forgets_the_sites_the_old_preset_decided() {
        use crate::browser::tests::sites::{hop, host, policy};
        use swage_tool::session_policy::TurnAttendance;

        let (state, _storage, session_id, root) = fixture(PermissionPreset::Unrestricted).await;
        let browser = host(root.path());
        assert!(state.browser_host.set(Arc::clone(&browser)).is_ok());
        let page = session_id.to_string();
        let unrestricted = policy(PermissionPreset::Unrestricted, TurnAttendance::Attended);

        assert_eq!(hop(&browser, &page, unrestricted, Ok(())).await, (true, 1));
        assert_eq!(hop(&browser, &page, unrestricted, Ok(())).await, (true, 0));
        assert_eq!(
            ask(&state, session_id, PermissionPreset::Workspace).await,
            current(PermissionPreset::Workspace)
        );
        assert_eq!(
            hop(&browser, &page, unrestricted, Err("refused".into())).await,
            (false, 1),
            "the site is decided again after the switch"
        );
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
    async fn a_first_read_racing_a_switch_returns_the_switched_preset() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;
        let snapshot = storage.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(snapshot.permission_preset, None);

        assert_eq!(
            ask(&state, session_id, PermissionPreset::ReadOnly).await,
            current(PermissionPreset::ReadOnly)
        );
        assert_eq!(
            session_preset(&state, &snapshot).await.unwrap(),
            PermissionPreset::ReadOnly
        );
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::ReadOnly)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn switching_to_unrestricted_waits_on_the_shared_question() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;

        let asked = ask(&state, session_id, PermissionPreset::Unrestricted).await;
        let question = approval_id(&asked);
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            asked,
            "every client reading the preset sees the open question"
        );
        assert_eq!(
            ask(&state, session_id, PermissionPreset::Unrestricted).await,
            asked,
            "asking again reuses the open question"
        );
        let pending = storage.list_all_pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].owner, QuestionOwner::Session(session_id));
        assert!(
            answer(
                &state,
                question,
                ApprovalDecisionValue::Approved,
                AnswerScope::Session
            )
            .await
            .is_err(),
            "a scope the question does not offer is refused"
        );

        answer(
            &state,
            question,
            ApprovalDecisionValue::Approved,
            AnswerScope::Everywhere,
        )
        .await
        .unwrap();
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::Unrestricted)
        );
        assert!(
            answer(
                &state,
                question,
                ApprovalDecisionValue::Approved,
                AnswerScope::Once
            )
            .await
            .is_err(),
            "a question is answered once"
        );
        assert_eq!(
            ask(&state, session_id, PermissionPreset::ReadOnly).await,
            current(PermissionPreset::ReadOnly),
            "a switch away from unrestricted asks nothing"
        );
        assert_eq!(
            ask(&state, session_id, PermissionPreset::Unrestricted).await,
            current(PermissionPreset::Unrestricted),
            "the don't-ask-again answer is remembered"
        );

        let switches = switches(&storage, session_id).await;
        assert_eq!(switches.len(), 3, "each switch is recorded once");
        assert!(switches.iter().any(|metadata| {
            metadata["new_state"]["confirmation"] == "everywhere"
                && metadata["new_state"]["approval_id"] == question.to_string()
        }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_switch_changes_nothing_and_is_recorded() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;

        let question = approval_id(&ask(&state, session_id, PermissionPreset::Unrestricted).await);
        answer(
            &state,
            question,
            ApprovalDecisionValue::Rejected,
            AnswerScope::Once,
        )
        .await
        .unwrap();

        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::Workspace)
        );
        assert!(switches(&storage, session_id).await.is_empty());
        let refusal = storage.get_approval(question).await.unwrap().unwrap();
        assert_eq!(refusal.state, ApprovalState::Rejected);
        assert!(
            storage
                .list_audit_events_by_session(session_id)
                .await
                .unwrap()
                .iter()
                .any(|event| event.metadata.to_string().contains("rejected")),
            "the refusal is in the session's audit trail"
        );
        approval_id(&ask(&state, session_id, PermissionPreset::Unrestricted).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_switch_withdraws_the_open_question() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;

        let question = approval_id(&ask(&state, session_id, PermissionPreset::Unrestricted).await);
        assert_eq!(
            ask(&state, session_id, PermissionPreset::ReadOnly).await,
            current(PermissionPreset::ReadOnly)
        );
        assert_eq!(
            storage.get_approval(question).await.unwrap().unwrap().state,
            ApprovalState::Expired
        );
        assert!(
            answer(
                &state,
                question,
                ApprovalDecisionValue::Approved,
                AnswerScope::Once
            )
            .await
            .is_err()
        );
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::ReadOnly)
        );
    }
}
