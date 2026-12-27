//! The permission preset a session runs under.
//!
//! A session takes its scope's default when its preset is first resolved.
//! After that the person switches it, from the composer or by telling an
//! agent to. An agent's call to switch one waits for the person's yes before
//! it runs, whichever way it moves the preset and whoever's session it is
//! (`Tool::changes_limits`). The person's own switch to unrestricted waits on
//! a session-owned question unless a remembered answer covers it. Applied
//! switches are recorded with both preset values.
//!
//! What an agent sets going is held to the preset the agent runs under: a
//! session it opens starts under the narrower of its scope's default and
//! that ([`for_session_opened_by`]), and a turn it starts in a session that
//! exists runs under the narrower of the session's own and that
//! ([`held_to`]). Whose preset that is, is kept with the work
//! ([`crate::work_behind`]), so the rule holds at every depth and is read
//! afresh each time something starts. Work that is already running keeps
//! what it started under.

use swage_config::QuestionTimers;
use swage_core::GatewayError;
use swage_protocol::client::approval::ApprovalDecision;
use swage_protocol::client::permission::{
    PermissionPreset, PermissionPresetResponse, SwitchPermissionPresetRequest,
};
use swage_protocol::client::question::{
    AnswerScope, QuestionOwner, QuestionSubject, RememberedAnswer,
};
use swage_storage::model::{Session, SessionQuestionDecision, SessionQuestionResult};
use swage_storage::{ApprovalRequest, NewApprovalRequest, Storage};
use uuid::Uuid;

use crate::config_change::{ConfigChange, RouteCaller, record_config_change};
use crate::error::ApiError;
use crate::plugin::process::{LimitsChangedFor, limits_changed};
use crate::question::{SessionAnswers, deadline, question_place};
use crate::state::AppState;
use crate::turn::BuildAuditOwner;
use crate::work_behind::{Behind, HeldBy};

/// The entity a switch of a session's preset is recorded against. Only the
/// person's switches are.
const SWITCHED_KIND: &str = "session_permission_preset";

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

/// The narrowest preset of the sessions that hold `behind`. `None` for the
/// person's own work, which nothing holds.
pub(crate) async fn limit_of(
    state: &AppState,
    behind: &Behind,
) -> Result<Option<PermissionPreset>, GatewayError> {
    narrowest(state, behind.held_by()).await
}

/// The narrowest preset that holds the work `behind` where `session` does
/// it. `None` where the session's own preset is all there is.
pub(crate) async fn limit_in(
    state: &AppState,
    session: &Session,
    behind: &Behind,
) -> Result<Option<PermissionPreset>, GatewayError> {
    narrowest(state, holding(state, session, behind).await?).await
}

/// The narrowest preset among `holders`, each as it stands now, or as it
/// stood when the work was recorded where the session has been deleted.
async fn narrowest(
    state: &AppState,
    holders: Vec<HeldBy>,
) -> Result<Option<PermissionPreset>, GatewayError> {
    let mut limit = None::<PermissionPreset>;
    for holder in holders {
        let preset = match state.storage.get_session(holder.session).await? {
            Some(session) => Some(session_preset(state, &session).await?),
            None => holder.preset,
        };
        if let Some(preset) = preset {
            limit = Some(limit.map_or(preset, |limit| limit.narrower(preset)));
        }
    }
    Ok(limit)
}

/// The preset a new session takes where the work `behind` opens it: its
/// scope's default, or the preset that work runs under if that is narrower.
pub(crate) async fn for_session_opened_by(
    state: &AppState,
    default: PermissionPreset,
    behind: &Behind,
) -> Result<PermissionPreset, GatewayError> {
    Ok(limit_of(state, behind)
        .await?
        .map_or(default, |limit| default.narrower(limit)))
}

/// The preset `session` does the work `behind` under: its own, or that of
/// what holds the work there ([`holding`]) if that is narrower.
pub(crate) async fn held_to(
    state: &AppState,
    session: &Session,
    own: PermissionPreset,
    behind: &Behind,
) -> Result<PermissionPreset, GatewayError> {
    Ok(limit_in(state, session, behind)
        .await?
        .map_or(own, |limit| own.narrower(limit)))
}

/// The sessions other than `session` whose presets hold the work `behind`
/// where `session` does it.
///
/// Once the person has switched `session`, their choice stands in place of
/// the sessions it was started from. It says nothing of any other session:
/// what an agent elsewhere may do is not widened by handing the work to a
/// session the person has freed for its own.
pub(crate) async fn holding(
    state: &AppState,
    session: &Session,
    behind: &Behind,
) -> Result<Vec<HeldBy>, GatewayError> {
    let mut holders = behind.held_by();
    holders.retain(|holder| holder.session != session.id);
    if holders.is_empty() || !switched_by_the_person(state, session.id).await? {
        return Ok(holders);
    }
    let started_from = crate::work_behind::started_from(state, session).await?;
    holders.retain(|holder| !started_from.contains(&holder.session));
    Ok(holders)
}

/// Whether the person has settled the session's preset for themselves. A
/// switch an agent made counts: each one, wider or narrower, was put to them
/// and had their yes first (`Tool::changes_limits`).
async fn switched_by_the_person(state: &AppState, session_id: Uuid) -> Result<bool, GatewayError> {
    Ok(!state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(session_id),
            entity_kind: Some(SWITCHED_KIND.into()),
            event_kind: Some("configuration_change".into()),
            limit: 1,
            ..Default::default()
        })
        .await?
        .is_empty())
}

/// Record that a turn, or a command run outside one, has a narrower preset
/// than the session or scope it runs in.
pub(crate) async fn record_held(
    state: &AppState,
    owner: BuildAuditOwner,
    own: PermissionPreset,
    held: PermissionPreset,
) -> Result<(), GatewayError> {
    let (entity_kind, entity_id) = owner.entity();
    state
        .storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: owner.session_id,
            entity_kind: entity_kind.into(),
            entity_id,
            event_kind: "permission_preset_held".into(),
            summary: format!(
                "ran under the {} preset of the work that started it, not its own {}",
                held.describe(),
                own.describe()
            ),
            metadata: serde_json::json!({ "session_preset": own, "preset": held }),
        })
        .await?;
    Ok(())
}

pub(crate) async fn read_session(state: &AppState, session_id: Uuid) -> Result<Session, ApiError> {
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
    let preset = session_preset(state, &session).await?;
    if let Some(question) = pending_confirmation(state, session_id).await? {
        return Ok(confirmation_required(&question, preset));
    }
    Ok(PermissionPresetResponse::Current { preset })
}

/// Switch a session's preset at the person's request. A switch to
/// unrestricted that no remembered answer covers is not made here: it waits
/// on a question the session owns, answered through the approvals surface
/// like any other (`decide`). The question outlives the request and a
/// restart, and every client reading the preset sees it.
///
/// An agent's switch had the person's yes before it came here, so it is made
/// as asked. One that narrows the session it calls from leaves the turn under
/// way as it is, since that turn is the one saying so, and holds from the
/// next.
pub(crate) async fn switch(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    request: SwitchPermissionPresetRequest,
) -> Result<PermissionPresetResponse, ApiError> {
    let next = request.preset;
    let mut transition = state.session_authority.transition(session_id).await;
    let session = read_session(state, session_id).await?;
    let prior = session_preset(state, &session).await?;
    let pending = pending_confirmation(state, session_id).await?;

    if caller.agent().is_none()
        && prior.needs_switch_confirmation(next)
        && !SessionAnswers::load(state, session_id)
            .await
            .cover(&QuestionSubject::Unrestricted)
    {
        if let Some(question) = pending {
            return Ok(confirmation_required(&question, prior));
        }
        let question = ask_confirmation(state, &session, prior).await?;
        crate::service::announce_session_updated(&state.broadcast, session_id);
        return Ok(confirmation_required(&question, prior));
    }

    // Any other switch settles the matter the open question asked about.
    if let Some(question) = pending {
        withdraw(state, session_id, &question).await?;
    }
    if prior != next {
        if next.is_narrower_than(prior) && !caller.is_session(session_id) {
            transition
                .stop_and_drain(crate::session_authority::AuthorityChange::Permissions)
                .await;
        }
        state
            .storage
            .set_session_permission_preset(session_id, next)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
        publish_switch(state, caller, session_id, prior, next, None).await?;
    }
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(PermissionPresetResponse::Current { preset: next })
}

/// What a conversation says of a turn that a change to its permissions
/// stopped: the turn's own account of its ending, shown where the stop is.
pub(crate) const STOPPED_BY_SWITCH: &str =
    "Stopped because this conversation's permissions were changed.";
/// Settle an answer to a session's unrestricted confirmation. The answer,
/// remembered scope and preset settle in one transaction.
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
    let _transition = state.session_authority.transition(session_id).await;
    if deadline::pending_questions(state, vec![question.clone()])
        .await?
        .is_empty()
    {
        return Err(closed_confirmation());
    }
    let approved = decision.is_approved();
    if approved && !question.offered.contains(&decision.scope) {
        return Err(ApiError::validation(
            "this question does not offer an answer with that scope".to_string(),
        ));
    }
    let (prior, stored_decision) = if approved {
        let session = read_session(state, session_id).await?;
        let prior = session_preset(state, &session).await?;
        let remember = if decision.scope.is_once() {
            None
        } else {
            let place = question_place(state, session_id).await?;
            Some(
                RememberedAnswer::given(question.subject.clone(), decision.scope, &place)
                    .ok_or_else(|| {
                        ApiError::validation(
                            "this answer cannot be remembered for that scope here".to_string(),
                        )
                    })?,
            )
        };
        (
            Some(prior),
            SessionQuestionDecision::AllowPreset {
                preset: PermissionPreset::Unrestricted,
                remember,
                reason: decision.reason,
            },
        )
    } else {
        (
            None,
            SessionQuestionDecision::Reject {
                reason: decision.reason,
            },
        )
    };
    match state
        .storage
        .decide_session_question(session_id, question.id, stored_decision)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
    {
        SessionQuestionResult::ExpiredNow => {
            deadline::announce_expiry(state, session_id, question).await;
            return Err(closed_confirmation());
        }
        SessionQuestionResult::Closed => return Err(closed_confirmation()),
        SessionQuestionResult::InTime(()) => {}
    }
    if prior.is_none() {
        // A no changes nothing, so nothing follows it.
        crate::question::waiting::follow_up(state, question.id).await;
    }
    if let Some(prior) = prior.filter(|prior| *prior != PermissionPreset::Unrestricted) {
        publish_switch(
            state,
            &RouteCaller::PERSON,
            session_id,
            prior,
            PermissionPreset::Unrestricted,
            Some((question.id, decision.scope)),
        )
        .await?;
    }
    crate::service::announce_session_updated(&state.broadcast, session_id);
    Ok(())
}

fn closed_confirmation() -> ApiError {
    ApiError::conflict("approval request is already closed; retry the operation".to_string())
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
        .list_pending_by_session(session_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(deadline::pending_questions(state, pending)
        .await?
        .into_iter()
        .find(|question| {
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
    let topic = state
        .topic_store
        .get(session.topic_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| ApiError::not_found("topic", session.topic_id))?;
    let config = crate::turn::load_session_config(state, &topic.location(), &session.agent_id)?;
    let timer = config
        .runtime
        .hitl
        .timer_for(subject.kind())
        .and_then(|timer| {
            let at = chrono::Utc::now()
                .checked_add_signed(chrono::Duration::from_std(timer.after).ok()?)?;
            Some((at, timer.policy))
        });
    let (timeout_at, timeout_policy) = timer
        .map(|(at, policy)| (Some(at), policy))
        .unwrap_or_default();
    let question = state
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
            timeout_at,
            timeout_policy,
            place: None,
        })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    deadline::arm(state, &question);
    Ok(question)
}

/// Close an open confirmation the person has answered by switching elsewhere.
async fn withdraw(
    state: &AppState,
    session_id: Uuid,
    question: &ApprovalRequest,
) -> Result<(), ApiError> {
    state
        .storage
        .withdraw_session_question(
            session_id,
            question.id,
            "the person switched the session to another preset",
        )
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?;
    Ok(())
}

fn confirmation_required(
    question: &ApprovalRequest,
    current_preset: PermissionPreset,
) -> PermissionPresetResponse {
    PermissionPresetResponse::ConfirmationRequired {
        current_preset,
        preset: PermissionPreset::Unrestricted,
        approval_id: question.id,
        subject: question.subject.clone(),
        offered: question.offered.clone(),
        prompt: question.prompt.clone(),
    }
}

/// Publish the committed switch and record the answer that confirmed it.
async fn publish_switch(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    prior: PermissionPreset,
    next: PermissionPreset,
    confirmation: Option<(Uuid, AnswerScope)>,
) -> Result<(), ApiError> {
    // A page the session left open must not keep sites the old preset
    // decided; the next browser call decides them under the new one.
    if let Some(browser) = state.browser_runtime.host().await {
        browser.forget_sites(&session_id.to_string());
    }
    // Nor may a plugin's process keep what the old one let it reach.
    limits_changed(state, LimitsChangedFor::Session(session_id)).await;
    let (source, by) = caller.config_change().audit_fields();
    record_config_change(
        state,
        ConfigChange {
            entity_kind: SWITCHED_KIND,
            entity_id: &session_id.to_string(),
            action: "switch_permission_preset",
            source,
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
                "switched_from_session": by,
            })),
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod handed_on_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_protocol::client::approval::ApprovalDecisionValue;
    use swage_storage::{
        ApprovalState, ApprovalStore, AuditStore, SessionStore, SqliteStorage, TopicStore,
    };

    use super::*;

    /// Whether the call was refused since the session is read-only, before it
    /// did anything.
    fn refused_as_read_only<T>(result: &Result<T, swage_core::ToolError>) -> bool {
        use swage_core::{PermissionDeniedReason, ToolError};
        let error = match result {
            Err(ToolError::BeforeExecution { source }) => source.as_ref(),
            Err(error) => error,
            Ok(_) => return false,
        };
        matches!(
            error,
            ToolError::PermissionDenied {
                reason: PermissionDeniedReason::ReadOnlySession,
                ..
            }
        )
    }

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
            Arc::new(crate::test_support::MockProvider::new(vec![]))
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
        switch(
            state,
            &RouteCaller::default(),
            session_id,
            SwitchPermissionPresetRequest { preset },
        )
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
        use crate::browser::tests::sites::{hop, policy};
        use swage_tool::session_policy::TurnAttendance;

        let (state, _storage, session_id, _root) = fixture(PermissionPreset::Unrestricted).await;
        let browser = state.browser_runtime.host().await.unwrap();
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
    async fn read_only_dispatch_allows_only_observational_operations_on_mixed_tools() {
        use swage_tool::context::MockToolContext;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        use crate::tool::{
            Tool, ToolDispatcher, agent_definition::AgentDefinitionTool, schedule::ScheduleTool,
            surface::SurfaceLibraryTool, task_definition::TaskDefinitionTool,
        };

        let (state, storage, session_id, _root) = fixture(PermissionPreset::ReadOnly).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let base = MockToolContext::new("gateway", session_id.to_string());
        let policy = TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::ReadOnly,
                sandbox_enabled: true,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: TurnAttendance::Attended,
            sandboxed: true,
        };
        let ctx = crate::tool_executor::GatewayToolContext::new(&base, tx, storage)
            .with_app_state(Some(state))
            .with_call_policy(Some(policy));
        let tools: [Arc<dyn Tool>; 4] = [
            Arc::new(TaskDefinitionTool),
            Arc::new(SurfaceLibraryTool),
            Arc::new(AgentDefinitionTool),
            Arc::new(ScheduleTool),
        ];
        let dispatcher = ToolDispatcher::allow_all(tools).with_call_policy(policy);

        for (tool, arguments, field) in [
            (
                "task_definition",
                serde_json::json!({"action": "list"}),
                "definitions",
            ),
            (
                "agent_definition",
                serde_json::json!({"action": "list"}),
                "definitions",
            ),
            (
                "schedule",
                serde_json::json!({"action": "list"}),
                "schedules",
            ),
            ("surface_library", serde_json::json!({}), "entries"),
            (
                "surface_library",
                serde_json::json!({"tag": "planning"}),
                "entries",
            ),
        ] {
            let output = dispatcher
                .dispatch(tool, arguments, &ctx, "gateway")
                .await
                .unwrap();
            assert!(
                output.result[field].is_array(),
                "{tool}: {:?}",
                output.result
            );
        }

        for (tool, arguments) in [
            (
                "task_definition",
                serde_json::json!({"action": "upsert", "id": "review", "instructions": "Review."}),
            ),
            (
                "task_definition",
                serde_json::json!({"action": "delete", "id": "review"}),
            ),
            (
                "agent_definition",
                serde_json::json!({"action": "delete", "id": "review"}),
            ),
            (
                "schedule",
                serde_json::json!({"action": "pause", "schedule_id": Uuid::nil()}),
            ),
            ("surface_library", serde_json::json!({"add": Uuid::nil()})),
        ] {
            let result = dispatcher.dispatch(tool, arguments, &ctx, "gateway").await;
            assert!(refused_as_read_only(&result), "{tool}: {result:?}");
        }
    }

    /// The person can be asked from a read-only conversation to change what a
    /// task that exists may use, as they can for an agent. Everything else
    /// about a task stays refused there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_only_conversation_may_ask_to_change_what_a_task_may_use() {
        use swage_storage::TaskDefinitionStore;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        use crate::tool::tools_question::fixture::Person;
        use crate::tool::{Tool, ToolDispatcher, task_definition::TaskDefinitionTool};

        let (state, storage, session_id, _root) = fixture(PermissionPreset::ReadOnly).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let base = swage_tool::context::MockToolContext::new("gateway", session_id.to_string());
        let task = |allow: &str, instructions: &str| {
            serde_json::json!({
                "action": "upsert",
                "id": "review",
                "instructions": instructions,
                "tool_permissions": {
                    "allow": [allow], "deny": [], "bundles": {}, "require_approval": []
                },
            })
        };
        for (skip_questions, allows) in [(false, true), (false, false), (true, true)] {
            let person = Person::who(allows);
            let outside_a_turn =
                crate::tool_executor::GatewayToolContext::new(&base, tx.clone(), storage.clone())
                    .with_app_state(Some(state.clone()));
            TaskDefinitionTool
                .execute(
                    task("file_read", "Review."),
                    &outside_a_turn
                        .clone()
                        .with_questions(Some(Person::who(true))),
                )
                .await
                .unwrap();
            let policy = TurnCallPolicy {
                session: SessionPolicy {
                    preset: PermissionPreset::ReadOnly,
                    sandbox_enabled: true,
                    skip_questions,
                    allow_unanswered_unattended: false,
                },
                attendance: TurnAttendance::Attended,
                sandboxed: true,
            };
            let ctx = outside_a_turn
                .with_questions(Some(person.clone()))
                .with_call_policy(Some(policy));
            let dispatcher =
                ToolDispatcher::allow_all([Arc::new(TaskDefinitionTool) as Arc<dyn Tool>])
                    .with_call_policy(policy);
            let reworded = dispatcher
                .dispatch(
                    "task_definition",
                    task("file_read", "Review twice."),
                    &ctx,
                    "gateway",
                )
                .await;
            assert!(refused_as_read_only(&reworded), "{reworded:?}");
            assert!(person.asked().is_empty());

            let changed = dispatcher
                .dispatch("task_definition", task("shell", "Review."), &ctx, "gateway")
                .await;
            assert_eq!(changed.is_ok(), allows && !skip_questions, "{changed:?}");
            assert_eq!(person.asked().len(), usize::from(!skip_questions));
            let stored = storage
                .get_task_definition("review")
                .await
                .unwrap()
                .unwrap();
            let tools = stored.tool_permissions.unwrap()["allow"][0].clone();
            let now = if changed.is_ok() {
                "shell"
            } else {
                "file_read"
            };
            assert_eq!(tools, now);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_only_switch_drains_a_turn_waiting_to_write() {
        use futures::StreamExt;
        use swage_core::{
            CompletionRequest, CompletionResponse, ProviderError, StreamChunk,
            ToolCompletionRequest, ToolCompletionResponse,
        };
        use swage_provider::LlmProvider;
        use tokio::sync::{Mutex, Notify, mpsc};

        struct HeldProvider {
            requested: Arc<Notify>,
            release: Arc<Notify>,
        }
        #[async_trait::async_trait]
        impl LlmProvider for HeldProvider {
            fn model_id(&self) -> &str {
                "held-writer"
            }

            async fn complete(
                &self,
                _: CompletionRequest,
            ) -> Result<CompletionResponse, ProviderError> {
                unreachable!("the turn uses streaming")
            }

            async fn complete_with_tools(
                &self,
                _: ToolCompletionRequest,
            ) -> Result<ToolCompletionResponse, ProviderError> {
                unreachable!("the turn uses streaming")
            }

            fn stream(
                &self,
                _: CompletionRequest,
            ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
                let requested = self.requested.clone();
                let release = self.release.clone();
                Box::pin(futures::stream::once(async move {
                    requested.notify_one();
                    release.notified().await;
                    StreamChunk::ToolUse {
                        call_id: "held-write".into(),
                        name: "file_write".into(),
                        arguments: serde_json::json!({"path": "held.txt", "content": "written"}),
                    }
                }).chain(futures::stream::iter([StreamChunk::Done { finish_reason: None }])))
            }
        }

        let (state, storage, session_id, root) = fixture(PermissionPreset::Unrestricted).await;
        swage_storage::ThreadStore::create(
            storage.as_ref(),
            swage_storage::NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        state
            .runtime_config
            .write()
            .unwrap()
            .runtime
            .tools
            .permissions
            .allow = vec!["file_write".into()];
        let writer: Arc<dyn crate::tool::Tool> = Arc::new(crate::tool::file_write::FileWriteTool);
        state.replace_tool_dispatcher(crate::tool::ToolDispatcher::allow_all([writer]));
        let requested = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        state.replace_provider(Arc::new(HeldProvider {
            requested: requested.clone(),
            release: release.clone(),
        }));
        let (tx, mut events) = mpsc::unbounded_channel();
        let turn_state = state.clone();
        let turn = tokio::spawn(async move {
            crate::turn::process_turn(
                &turn_state,
                session_id,
                None,
                "Write a marker".to_owned(),
                tx,
                Arc::new(Mutex::new(crate::subscription::SubscriptionState::new(
                    true,
                ))),
                None,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), requested.notified())
            .await
            .unwrap();

        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                ask(&state, session_id, PermissionPreset::ReadOnly)
            )
            .await
            .unwrap(),
            current(PermissionPreset::ReadOnly)
        );
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::ReadOnly)
        );
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, crate::websocket::ServerEvent::Cancelled { .. }))
        );
        assert!(!events.iter().any(|event| matches!(event, crate::websocket::ServerEvent::ToolStart { tool, .. } if tool == "file_write")));
        assert!(!root.path().join("held.txt").exists());
        // The turn's own record says what stopped it, for the page to show.
        let stopped_turn = events
            .iter()
            .find_map(|event| match event {
                crate::websocket::ServerEvent::Cancelled { turn_id } => Some(*turn_id),
                _ => None,
            })
            .expect("the switch stopped the turn");
        let turn = state
            .storage
            .get_turn(stopped_turn)
            .await
            .unwrap()
            .expect("the stopped turn is recorded");
        assert_eq!(turn.failure_message.as_deref(), Some(STOPPED_BY_SWITCH));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_that_stops_nothing_gives_no_turn_an_account() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Unrestricted).await;
        let thread = swage_storage::ThreadStore::create(
            storage.as_ref(),
            swage_storage::NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        // A turn the person stopped themselves, some time before the switch.
        let turn = swage_storage::TurnStore::create_turn(
            storage.as_ref(),
            swage_storage::NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: swage_storage::TurnState::Pending,
                user_input: Some("Write a marker".into()),
                parent_turn_id: None,
            },
        )
        .await
        .unwrap();
        swage_storage::TurnStore::update_turn_state(
            storage.as_ref(),
            turn.id,
            swage_storage::TurnState::Cancelled,
        )
        .await
        .unwrap();

        assert_eq!(
            ask(&state, session_id, PermissionPreset::ReadOnly).await,
            current(PermissionPreset::ReadOnly)
        );

        let kept = state.storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(kept.failure_message, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn words_in_the_conversation_do_not_answer_the_switch_to_unrestricted() {
        let gateway = crate::question::fixture::started().await;
        let (state, session_id) = (&gateway.state, gateway.session_id);
        ask(state, session_id, PermissionPreset::Workspace).await;
        let id = approval_id(&ask(state, session_id, PermissionPreset::Unrestricted).await);
        for words in ["allow", "yes", "no"] {
            let taken = crate::question::in_words::answer(state, session_id, None, words)
                .await
                .unwrap();
            assert!(taken.is_none(), "{words}");
        }
        let [waiting] = gateway.waiting().await.try_into().unwrap();
        assert_eq!(waiting.id, id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unrestricted_confirmation_expires_and_refuses_a_late_answer() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;
        state.runtime_config.write().unwrap().runtime.hitl.timeout = Some(1);

        let id = approval_id(&ask(&state, session_id, PermissionPreset::Unrestricted).await);
        let issued = storage.get_approval(id).await.unwrap().unwrap();
        assert!(issued.timeout_at.is_some());

        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                if storage.get_approval(id).await.unwrap().unwrap().state == ApprovalState::Expired
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the timer settles expiry without a client request");
        assert!(
            answer(
                &state,
                id,
                ApprovalDecisionValue::Approved,
                AnswerScope::Everywhere
            )
            .await
            .is_err()
        );
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::Workspace)
        );
        assert!(storage.every_remembered_answer().await.unwrap().is_empty());
        assert!(switches(&storage, session_id).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_question_deadline_is_restored_after_restart() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;
        let persisted = storage
            .create_approval(NewApprovalRequest {
                owner: QuestionOwner::Session(session_id),
                agent_id: "gateway".into(),
                subject: QuestionSubject::Unrestricted,
                offered: vec![AnswerScope::Once, AnswerScope::Everywhere],
                tool_name: None,
                tool_arguments: None,
                hook_name: None,
                prompt: CONFIRMATION_PROMPT.to_owned(),
                context: None,
                // Far enough off that recovery on a loaded machine still
                // finds the question in time.
                timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
                timeout_policy: swage_core::ApprovalTimeoutPolicy::Interrupt,
                place: None,
            })
            .await
            .unwrap();

        crate::shutdown::recover_expired_approvals(storage.as_ref())
            .await
            .unwrap();
        let recovered = storage.get_approval(persisted.id).await.unwrap().unwrap();
        assert_eq!(recovered.state, ApprovalState::Pending);
        assert!(
            recovered.timeout_at.is_some(),
            "the question keeps its persisted deadline"
        );
        // The deadline falls due while the gateway is down: the restored
        // timer settles it from the persisted deadline, with no client asking.
        let due = (chrono::Utc::now() + chrono::Duration::milliseconds(200)).to_rfc3339();
        storage
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE approval_requests SET timeout_at = ?1 WHERE id = ?2",
                    rusqlite::params![due, persisted.id.to_string()],
                )
            })
            .await
            .unwrap();
        let mut events = state.broadcast.subscribe();
        deadline::restore_timers(&state).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(4), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            storage
                .get_approval(persisted.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ApprovalState::Expired
        );
        assert!(
            answer(
                &state,
                persisted.id,
                ApprovalDecisionValue::Approved,
                AnswerScope::Once
            )
            .await
            .is_err()
        );
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(PermissionPreset::Workspace)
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
