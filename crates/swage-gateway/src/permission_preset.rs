//! The permission preset a session runs under, and whether what its agent
//! would change waits for the person's yes, which is chosen, stored and
//! switched with it.
//!
//! A session takes its scope's default when its preset is first resolved.
//! Whoever creates the session may name another for it to start under
//! ([`admit_start`], [`finish_start`]): the person any, an agent none freer
//! than its own.
//! After that the person switches it, from the composer or by telling an
//! agent to. The calling turn's policy decides whether an agent's switch
//! needs the person's yes (`Tool::changes_limits`), whichever way it moves
//! the preset. The person's own switch to unrestricted waits on
//! a session-owned question unless a remembered answer covers it. Applied
//! switches are recorded with what the session ran under before and after.
//!
//! What an agent sets going is held to what the agent runs under: a session
//! it opens starts under the narrower of its scope's default and that
//! ([`for_session_opened_by`]), and a turn it starts in a session that
//! exists runs under the narrower of the session's own and that
//! ([`limit_in`]). Whose choice that is, is kept with the work
//! ([`crate::work_behind`]), so the rule holds at every depth and is read
//! afresh each time something starts. Work that is already running keeps
//! what it started under. It is one part of the limits work is handed on
//! with, which a turn takes up all at once (`crate::turn::Limits`).

use swage_config::QuestionTimers;
use swage_core::GatewayError;
use swage_protocol::client::approval::ApprovalDecision;
use swage_protocol::client::conversation::{ConversationResponse, CreateConversationRequest};
use swage_protocol::client::permission::{
    PermissionChoice, PermissionPreset, PermissionPresetResponse, SelfConfiningProgram,
    SwitchPermissionPresetRequest,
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

/// Resolve what the session runs under. When the snapshot has no preset, initialise
/// it only if storage still has none and use the value returned by storage.
pub(crate) async fn settle(
    storage: &dyn Storage,
    session: &Session,
    default: PermissionChoice,
) -> Result<PermissionChoice, GatewayError> {
    if let Some(choice) = session.permission_choice() {
        return Ok(choice);
    }
    let stored = storage
        .initialise_session_permission_preset(session.id, default)
        .await?;
    Ok(stored.permission_choice().unwrap_or(default))
}

/// What `session` runs under, resolving its scope's default where it has
/// none yet.
pub(crate) async fn session_choice(
    state: &AppState,
    session: &Session,
) -> Result<PermissionChoice, GatewayError> {
    if let Some(choice) = session.permission_choice() {
        return Ok(choice);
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
    settle(state.storage.as_ref(), session, config.permission_choice()).await
}

/// How freely the work `behind` may run at most, as the sessions that hold
/// it are set now. `None` for the person's own work, which nothing holds.
pub(crate) async fn limit_of(
    state: &AppState,
    behind: &Behind,
) -> Result<Option<PermissionChoice>, GatewayError> {
    Held {
        by: behind.held_by(),
        freed: false,
    }
    .limit(state)
    .await
}

/// How freely `session` may do the work `behind` at most, whatever its own
/// choice.
pub(crate) async fn limit_in(
    state: &AppState,
    session: &Session,
    behind: &Behind,
) -> Result<Option<PermissionChoice>, GatewayError> {
    holding(state, session, behind).await?.limit(state).await
}

/// What holds a piece of work where one session does it.
pub(crate) struct Held {
    /// The sessions other than that one which hold it.
    pub(crate) by: Vec<HeldBy>,
    /// Whether the person's own switch of that session freed the work from
    /// any of the sessions that hold it elsewhere.
    pub(crate) freed: bool,
}

impl Held {
    /// The narrowest of the holders' choices, each as it stands now, or as
    /// it stood when the work was recorded where the session has been
    /// deleted.
    pub(crate) async fn limit(
        &self,
        state: &AppState,
    ) -> Result<Option<PermissionChoice>, GatewayError> {
        let mut limit = None;
        for holder in &self.by {
            let choice = match state.storage.get_session(holder.session).await? {
                Some(session) => Some(session_choice(state, &session).await?),
                None => holder.recorded(),
            };
            limit = narrowest(limit, choice);
        }
        Ok(limit)
    }

    /// The narrowest of the holders' choices as the work was recorded.
    pub(crate) fn limit_recorded(&self) -> Option<PermissionChoice> {
        self.by.iter().map(HeldBy::recorded).fold(None, narrowest)
    }
}

/// The narrower of two limits, where either is one.
pub(crate) fn narrowest(
    one: Option<PermissionChoice>,
    other: Option<PermissionChoice>,
) -> Option<PermissionChoice> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.narrower(other)),
        (one, other) => one.or(other),
    }
}

/// How a new session runs where the work `behind` opens it: as its scope's
/// default says, or as freely as that work may if that is less. `came_with`
/// is what the turn opening it was held to by the limits its own work came
/// with, which can be less than the sessions behind it may use by now.
pub(crate) async fn for_session_opened_by(
    state: &AppState,
    default: PermissionChoice,
    behind: &Behind,
    came_with: Option<PermissionChoice>,
) -> Result<PermissionChoice, GatewayError> {
    Ok(narrowest(limit_of(state, behind).await?, came_with)
        .map_or(default, |limit| default.narrower(limit)))
}

/// What holds the work `behind` where `session` does it.
///
/// Once the person has switched `session`, their choice stands in place of
/// the sessions it was started from. It says nothing of any other session:
/// what an agent elsewhere may do is not widened by handing the work to a
/// session the person has freed for its own.
pub(crate) async fn holding(
    state: &AppState,
    session: &Session,
    behind: &Behind,
) -> Result<Held, GatewayError> {
    let mut by = behind.held_by();
    by.retain(|holder| holder.session != session.id);
    if by.is_empty() || !switched_by_the_person(state, session.id).await? {
        return Ok(Held { by, freed: false });
    }
    let started_from = crate::work_behind::started_from(state, session).await?;
    let held_by = by.len();
    by.retain(|holder| !started_from.contains(&holder.session));
    let freed = by.len() < held_by;
    Ok(Held { by, freed })
}

/// Whether the person has settled the session's preset for themselves. A
/// switch an agent made counts too, including one the person authorised
/// by choosing No limits.
async fn switched_by_the_person(state: &AppState, session_id: Uuid) -> Result<bool, GatewayError> {
    // What a conversation was started under is recorded here too, and an
    // agent may have chosen that.
    Ok(state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(session_id),
            entity_kind: Some(ENTITY_KIND.into()),
            event_kind: Some("configuration_change".into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?
        .iter()
        .any(|event| event.metadata["action"] == SWITCHED))
}

/// Record that a turn, or a command run outside one, is held to less than
/// the session or scope it runs in, where it is.
pub(crate) async fn record_held(
    state: &AppState,
    owner: BuildAuditOwner,
    own: PermissionChoice,
    held: PermissionChoice,
) -> Result<(), GatewayError> {
    if own == held {
        return Ok(());
    }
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
                "ran with {}, as the work that started it does, and not with its own {}",
                held.describe(),
                own.describe()
            ),
            metadata: serde_json::json!({
                "session_preset": own.preset,
                "session_asks_before_changes": own.ask_before_changes,
                "preset": held.preset,
                "asks_before_changes": held.ask_before_changes,
            }),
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
    let choice = session_choice(state, &session).await?;
    if let Some(question) = pending_confirmation(state, session_id).await? {
        return Ok(confirmation_required(&question, choice));
    }
    let program = self_confining_program(state, &session).await;
    Ok(current(choice, program))
}

fn current(
    choice: PermissionChoice,
    program: Option<SelfConfiningProgram>,
) -> PermissionPresetResponse {
    PermissionPresetResponse::Current {
        preset: choice.preset,
        ask_before_changes: choice.ask_before_changes,
        program,
    }
}

/// The program `session`'s model runs in, where that one runs commands of its
/// own in a sandbox of its own. Claude Code has no tools but Swage's.
async fn self_confining_program(
    state: &AppState,
    session: &Session,
) -> Option<SelfConfiningProgram> {
    use crate::turn::ModelStanding;
    let model = crate::turn::conversation_model(state, session)
        .await
        .inspect_err(|error| tracing::warn!(%error, "cannot tell which program runs a session"))
        .ok()??;
    let ModelStanding::Offered {
        provider: Some(provider),
        ..
    } = model.standing
    else {
        return None;
    };
    match provider.protocol {
        swage_config::Protocol::Codex => Some(SelfConfiningProgram::Codex),
        swage_config::Protocol::Antigravity => Some(SelfConfiningProgram::Antigravity),
        _ => None,
    }
}

/// Switch a session's preset at the person's request. A switch to
/// unrestricted that no remembered answer covers is not made here: it waits
/// on a question the session owns, answered through the approvals surface
/// like any other (`decide`). The question outlives the request and a
/// restart, and every client reading the preset sees it.
///
/// An agent's switch has already passed the calling turn's checks. One
/// that narrows the session it calls from leaves the turn under
/// way as it is, since that turn is the one saying so, and holds from the
/// next.
pub(crate) async fn switch(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    request: SwitchPermissionPresetRequest,
) -> Result<PermissionPresetResponse, ApiError> {
    let next = PermissionChoice {
        preset: request.preset,
        ask_before_changes: request.ask_before_changes.unwrap_or(false),
    };
    let mut transition = state.session_authority.transition(session_id).await;
    let session = read_session(state, session_id).await?;
    let prior = session_choice(state, &session).await?;
    let pending = pending_confirmation(state, session_id).await?;

    if caller.agent().is_none()
        && prior.preset.needs_switch_confirmation(next.preset)
        && !SessionAnswers::load(state, session_id)
            .await
            .cover(&QuestionSubject::Unrestricted)
    {
        if let Some(question) = pending {
            if confirmed_choice(&question) == next {
                return Ok(confirmation_required(&question, prior));
            }
            withdraw(state, session_id, &question).await?;
        }
        let question = ask_confirmation(state, &session, prior, next).await?;
        crate::service::announce_session_updated(&state.broadcast, session_id);
        return Ok(confirmation_required(&question, prior));
    }

    // Any other switch settles the matter the open question asked about.
    if let Some(question) = pending {
        withdraw(state, session_id, &question).await?;
    }
    if prior != next {
        if next.narrows(prior) && !caller.is_session(session_id) {
            transition
                .stop_and_drain(
                    crate::session_authority::AuthorityChange::Permissions,
                    &state.active_helpers,
                )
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
    let program = self_confining_program(state, &session).await;
    Ok(current(next, program))
}

/// Decide whether `caller` may start a conversation under what `request`
/// names. The person may name anything. An agent may name nothing freer
/// than the conversation it calls from runs under, so that opening another
/// gets it nothing a switch would not; there is then nothing for the person
/// to confirm, and whether they did is not the agent's to say.
pub(crate) async fn admit_start(
    state: &AppState,
    caller: &RouteCaller,
    request: &mut CreateConversationRequest,
) -> Result<(), ApiError> {
    let Some(agent) = caller.agent() else {
        return Ok(());
    };
    let named = (request.permission_preset, request.ask_before_changes);
    if named == (None, None) {
        return Ok(());
    }
    // A turn of this conversation may itself be held to less than the
    // conversation is.
    let work = crate::work_behind::of_session(state, agent.session_id).await?;
    let own = match narrowest(limit_of(state, &work).await?, agent.came_with()) {
        Some(limit) => limit,
        None => session_choice(state, &read_session(state, agent.session_id).await?).await?,
    };
    if named
        .0
        .is_some_and(|preset| own.preset.is_narrower_than(preset))
        || (own.ask_before_changes && named.1 == Some(false))
    {
        return Err(ApiError::conflict(format!(
            "this turn runs with {}, and you can start one only as free as that or less. \
             Name such a way, or leave out `permission_preset` and `ask_before_changes`. If the \
             person wants a freer one, they choose it from the new conversation's Permissions menu",
            own.describe()
        )));
    }
    if own.ask_before_changes {
        request.ask_before_changes = Some(true);
    }
    request.permission_preset_confirmed = true;
    Ok(())
}

/// Finish starting a conversation whose request named `chosen`, a preset and
/// whether changes wait: record the choice it started under, or, where the
/// service left it under its scope's preset because nobody had confirmed the
/// one named, ask for the switch as any other is asked for.
pub(crate) async fn finish_start(
    state: &AppState,
    caller: &RouteCaller,
    chosen: (Option<PermissionPreset>, Option<bool>),
    started: &mut ConversationResponse,
) -> Result<(), ApiError> {
    if chosen == (None, None) {
        return Ok(());
    }
    if let Some(preset) = chosen
        .0
        .filter(|preset| *preset != started.permission_preset)
        // An agent's is under what the agent is held to, whatever it named.
        .filter(|_| caller.agent().is_none())
    {
        let request = SwitchPermissionPresetRequest {
            preset,
            ask_before_changes: chosen.1,
        };
        if let PermissionPresetResponse::Current {
            preset,
            ask_before_changes,
            ..
        } = switch(state, caller, started.id, request).await?
        {
            started.permission_preset = preset;
            started.ask_before_changes = ask_before_changes;
        }
        return Ok(());
    }
    let under = PermissionChoice {
        preset: started.permission_preset,
        ask_before_changes: started.ask_before_changes,
    };
    let (source, _) = caller.config_change().audit_fields();
    record_config_change(
        state,
        ConfigChange {
            entity_kind: ENTITY_KIND,
            entity_id: &started.id.to_string(),
            action: "start_under_permission_preset",
            source,
            session_id: Some(started.id),
            summary: &format!(
                "session started with {}, as chosen for it",
                under.describe()
            ),
            prior_state: None,
            new_state: Some(serde_json::json!({
                "preset": under.preset,
                "ask_before_changes": under.ask_before_changes,
            })),
        },
    )
    .await?;
    Ok(())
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
    let mut transition = state.session_authority.transition(session_id).await;
    if deadline::pending_questions(state, vec![question.clone()])
        .await?
        .is_empty()
    {
        return Err(closed_confirmation());
    }
    let approved = decision.is_approved();
    let selected = crate::question::offered_subject(question, &decision)?;
    let (switched, stored_decision) = if approved {
        let session = read_session(state, session_id).await?;
        let prior = session_choice(state, &session).await?;
        let next = confirmed_choice(question);
        let remember = if decision.scope.is_once() {
            None
        } else {
            let place = question_place(state, session_id).await?;
            Some(
                RememberedAnswer::given(selected.clone(), decision.scope, &place).ok_or_else(
                    || {
                        ApiError::validation(
                            "this answer cannot be remembered for that scope here".to_string(),
                        )
                    },
                )?,
            )
        };
        if next.narrows(prior) {
            transition
                .stop_and_drain(
                    crate::session_authority::AuthorityChange::Permissions,
                    &state.active_helpers,
                )
                .await;
        }
        (
            Some((prior, next)),
            SessionQuestionDecision::AllowPreset {
                choice: next,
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
    if switched.is_none() {
        // A no changes nothing, so nothing follows it.
        crate::question::waiting::follow_up(state, question.id).await;
    }
    if let Some((prior, next)) = switched.filter(|(prior, next)| prior != next) {
        publish_switch(
            state,
            &RouteCaller::PERSON,
            session_id,
            prior,
            next,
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

const CONFIRMATION_PROMPT: &str = "Switch this session to no limits? \
Nothing asks you from then on, and its commands run as you, outside the sandbox. \
It can use any tool except those you denied it.";

/// The same, where what the session would change goes on waiting for a yes.
const CONFIRMATION_PROMPT_ASKING_BEFORE_CHANGES: &str = "Switch this session to no limits, \
still asking you before it changes anything? Once you say yes to a change, it is made as you, \
outside the sandbox. It can use any tool except those you denied it.";

/// What a session is switched to when the person allows `question`, its
/// confirmation of a switch to unrestricted.
fn confirmed_choice(question: &ApprovalRequest) -> PermissionChoice {
    PermissionChoice {
        preset: PermissionPreset::Unrestricted,
        ask_before_changes: question
            .context
            .as_ref()
            .and_then(|context| context["ask_before_changes"].as_bool())
            .unwrap_or(false),
    }
}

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
    prior: PermissionChoice,
    next: PermissionChoice,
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
            alternatives: Vec::new(),
            owner: QuestionOwner::Session(session.id),
            agent_id: session.agent_id.clone(),
            subject,
            offered,
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: if next.ask_before_changes {
                CONFIRMATION_PROMPT_ASKING_BEFORE_CHANGES
            } else {
                CONFIRMATION_PROMPT
            }
            .to_string(),
            context: Some(serde_json::json!({
                "preset": next.preset,
                "ask_before_changes": next.ask_before_changes,
                "from": prior.preset,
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
    current: PermissionChoice,
) -> PermissionPresetResponse {
    let next = confirmed_choice(question);
    PermissionPresetResponse::ConfirmationRequired {
        current_preset: current.preset,
        current_ask_before_changes: current.ask_before_changes,
        preset: next.preset,
        ask_before_changes: next.ask_before_changes,
        approval_id: question.id,
        subject: question.subject.clone(),
        offered: question.offered.clone(),
        prompt: question.prompt.clone(),
    }
}

/// What the audit trail calls the setting a session keeps.
const ENTITY_KIND: &str = "session_permission_preset";

/// What the record of the person's switch calls it.
const SWITCHED: &str = "switch_permission_preset";

/// Publish the committed switch and record the answer that confirmed it.
async fn publish_switch(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    prior: PermissionChoice,
    next: PermissionChoice,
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
            entity_kind: ENTITY_KIND,
            entity_id: &session_id.to_string(),
            action: SWITCHED,
            source,
            session_id: Some(session_id),
            summary: &format!(
                "session switched from {} to {}",
                prior.describe(),
                next.describe()
            ),
            prior_state: Some(serde_json::json!({
                "preset": prior.preset,
                "ask_before_changes": prior.ask_before_changes,
            })),
            new_state: Some(serde_json::json!({
                "preset": next.preset,
                "ask_before_changes": next.ask_before_changes,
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
    use crate::test_support::ASKS_BEFORE_CHANGES;

    async fn fixture(
        default: impl Into<PermissionChoice>,
    ) -> (AppState, Arc<SqliteStorage>, Uuid, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.set_permission_choice(default.into());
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

    fn current(choice: impl Into<PermissionChoice>) -> PermissionPresetResponse {
        super::current(choice.into(), None)
    }

    async fn ask(
        state: &AppState,
        session_id: Uuid,
        choice: impl Into<PermissionChoice>,
    ) -> PermissionPresetResponse {
        let PermissionChoice {
            preset,
            ask_before_changes,
        } = choice.into();
        // Off is what a request that does not say means.
        let request = SwitchPermissionPresetRequest {
            preset,
            ask_before_changes: ask_before_changes.then_some(true),
        };
        switch(state, &RouteCaller::default(), session_id, request)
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
                alternative: None,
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

    /// A session whose model runs in a program that confines commands of its
    /// own is said to, and one whose program has only Swage's tools is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_names_the_program_that_confines_itself() {
        use swage_config::Protocol::{Antigravity, ClaudeSubscription, Codex};
        for (protocol, program) in [
            (Codex, Some(SelfConfiningProgram::Codex)),
            (Antigravity, Some(SelfConfiningProgram::Antigravity)),
            (ClaudeSubscription, None),
        ] {
            let mut config = crate::test_support::codex_turn_config();
            config.providers.entries.get_mut("codex").unwrap().protocol = protocol.clone();
            let (state, session_id) = crate::test_support::make_state_with_config_and_storage(
                Vec::new(),
                config,
                Arc::new(crate::test_support::MockStorage::new()),
            )
            .await;
            let PermissionPresetResponse::Current { program: named, .. } =
                read(&state, session_id).await.unwrap()
            else {
                panic!("no switch is waiting");
            };
            assert_eq!(named, program, "{protocol:?}");
        }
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
    async fn asking_before_changes_lets_only_observational_operations_of_mixed_tools_by() {
        use swage_core::ToolError;
        use swage_tool::context::MockToolContext;
        use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        use crate::tool::{
            Tool, ToolDispatcher, agent_definition::AgentDefinitionTool, schedule::ScheduleTool,
            surface::SurfaceLibraryTool, task_definition::TaskDefinitionTool,
        };

        let (state, storage, session_id, _root) = fixture(ASKS_BEFORE_CHANGES).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let base = MockToolContext::new("gateway", session_id.to_string());
        let policy = TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::Workspace,
                ask_before_changes: true,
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

        let existing_schedule = crate::schedule::create_schedule(
            ctx.app_state().unwrap(),
            swage_protocol::client::schedule::CreateScheduleRequest {
                message: "Check status".into(),
                spec: swage_protocol::client::schedule::ScheduleSpec::Interval {
                    every: "every 1 hours".into(),
                },
                session: swage_protocol::client::schedule::SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: "gateway".into(),
                },
                routing: None,
                gate: None,
                script: None,
            },
            swage_storage::ScheduleCreator::User,
        )
        .await
        .unwrap();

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
                serde_json::json!({"action": "pause", "schedule_id": existing_schedule.id}),
            ),
            ("surface_library", serde_json::json!({"add": Uuid::nil()})),
        ] {
            let call_ctx = ctx
                .clone()
                .with_call_admission(swage_tool::admission::Admission::default());
            let result = dispatcher
                .dispatch(tool, arguments, &call_ctx, "gateway")
                .await;
            assert!(
                matches!(result, Err(ToolError::RequiresApproval { .. })),
                "{tool}: {result:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_to_asking_drains_a_turn_waiting_to_write() {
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
                ask(&state, session_id, ASKS_BEFORE_CHANGES)
            )
            .await
            .unwrap(),
            current(ASKS_BEFORE_CHANGES)
        );
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(10), turn)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(ASKS_BEFORE_CHANGES)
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
            ask(&state, session_id, ASKS_BEFORE_CHANGES).await,
            current(ASKS_BEFORE_CHANGES)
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
            let taken = crate::question::in_words::answer(state, session_id, None, words, None)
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
                alternatives: Vec::new(),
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
        let (state, _storage, session_id, _root) = fixture(ASKS_BEFORE_CHANGES).await;
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(ASKS_BEFORE_CHANGES)
        );
        state.runtime_config.write().unwrap().permission_preset = PermissionPreset::Unrestricted;
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(ASKS_BEFORE_CHANGES),
            "a changed default does not reach a session that already has a preset"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_read_racing_a_switch_returns_the_switched_preset() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;
        let snapshot = storage.get_session(session_id).await.unwrap().unwrap();
        assert_eq!(snapshot.permission_preset, None);

        assert_eq!(
            ask(&state, session_id, ASKS_BEFORE_CHANGES).await,
            current(ASKS_BEFORE_CHANGES)
        );
        assert_eq!(
            session_choice(&state, &snapshot).await.unwrap(),
            ASKS_BEFORE_CHANGES
        );
        assert_eq!(
            read(&state, session_id).await.unwrap(),
            current(ASKS_BEFORE_CHANGES)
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
            ask(&state, session_id, ASKS_BEFORE_CHANGES).await,
            current(ASKS_BEFORE_CHANGES),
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

    /// What the session does about changes goes with every switch: it is held
    /// by the question that confirms one, a switch asking otherwise asks
    /// again, and a switch that does not mention it turns it off.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_carries_whether_the_session_asks_before_changes() {
        let (state, storage, session_id, _root) = fixture(PermissionPreset::Workspace).await;
        let asking = PermissionChoice {
            preset: PermissionPreset::Unrestricted,
            ask_before_changes: true,
        };

        let first = approval_id(&ask(&state, session_id, PermissionPreset::Unrestricted).await);
        let asked = ask(&state, session_id, asking).await;
        let second = approval_id(&asked);
        assert_ne!(first, second, "the first question was about another switch");
        assert_eq!(
            storage.get_approval(first).await.unwrap().unwrap().state,
            ApprovalState::Expired
        );
        assert!(matches!(
            asked,
            PermissionPresetResponse::ConfirmationRequired {
                current_ask_before_changes: false,
                ask_before_changes: true,
                ..
            }
        ));
        answer(
            &state,
            second,
            ApprovalDecisionValue::Approved,
            AnswerScope::Once,
        )
        .await
        .unwrap();
        assert_eq!(read(&state, session_id).await.unwrap(), current(asking));

        // The preset is confirmed already, so only what is asked changes.
        assert_eq!(
            ask(&state, session_id, PermissionPreset::Unrestricted).await,
            current(PermissionPreset::Unrestricted)
        );
        let recorded = switches(&storage, session_id).await;
        assert_eq!(recorded.len(), 2);
        assert!(recorded.iter().any(|metadata| {
            metadata["prior_state"]["ask_before_changes"] == true
                && metadata["new_state"]["ask_before_changes"] == false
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
            ask(&state, session_id, ASKS_BEFORE_CHANGES).await,
            current(ASKS_BEFORE_CHANGES)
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
            current(ASKS_BEFORE_CHANGES)
        );
    }

    /// Create a conversation as a client does, through the handler, and
    /// return what it was told.
    async fn create(
        state: &AppState,
        caller: RouteCaller,
        preset: PermissionPreset,
        confirmed: bool,
    ) -> Result<ConversationResponse, ApiError> {
        use axum::response::IntoResponse as _;
        let response = crate::handlers::conversations::create_conversation(
            axum::extract::State(state.clone()),
            caller,
            Some(crate::error::Json(CreateConversationRequest {
                permission_preset: Some(preset),
                permission_preset_confirmed: confirmed,
                ..Default::default()
            })),
        )
        .await?
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        Ok(serde_json::from_slice(&body).unwrap())
    }

    /// An agent calling from `session_id`, as its granted tool does.
    fn agent_in(session_id: Uuid) -> RouteCaller {
        crate::config_change::AgentCaller {
            tool: "conversation",
            session_id,
            agent_id: "gateway".into(),
            turn_id: None,
            access: None,
            reply_control: None,
        }
        .into()
    }

    async fn switches_of(storage: &SqliteStorage, session_id: Uuid) -> Vec<String> {
        storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                entity_kind: Some(ENTITY_KIND.into()),
                entity_id: Some(session_id.to_string()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.summary)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversation_starts_under_the_preset_chosen_for_it() {
        let (state, storage, _, _root) = fixture(PermissionPreset::Workspace).await;
        for preset in [
            PermissionPreset::TakesWhatItNeeds,
            PermissionPreset::UnrestrictedButAsks,
        ] {
            let started = create(&state, RouteCaller::PERSON, preset, false)
                .await
                .unwrap();
            assert_eq!(started.permission_preset, preset);
            assert_eq!(read(&state, started.id).await.unwrap(), current(preset));
            assert_eq!(
                switches_of(&storage, started.id).await,
                [format!(
                    "session started with {}, as chosen for it",
                    PermissionChoice::from(preset).describe()
                )]
            );
        }
    }

    /// What a switch asks the person to confirm is not had by creating the
    /// conversation with it instead.
    #[tokio::test(flavor = "multi_thread")]
    async fn starting_with_no_limits_waits_for_the_question_unless_confirmed() {
        let (state, _, _, _root) = fixture(PermissionPreset::Workspace).await;

        let unconfirmed = create(
            &state,
            RouteCaller::PERSON,
            PermissionPreset::Unrestricted,
            false,
        )
        .await
        .unwrap();
        assert_eq!(unconfirmed.permission_preset, PermissionPreset::Workspace);
        let question = approval_id(&read(&state, unconfirmed.id).await.unwrap());

        let confirmed = create(
            &state,
            RouteCaller::PERSON,
            PermissionPreset::Unrestricted,
            true,
        )
        .await
        .unwrap();
        assert_eq!(confirmed.permission_preset, PermissionPreset::Unrestricted);
        assert_eq!(
            read(&state, confirmed.id).await.unwrap(),
            current(PermissionPreset::Unrestricted)
        );

        // Told never to ask again, a switch is made at once, and so is this.
        answer(
            &state,
            question,
            ApprovalDecisionValue::Approved,
            AnswerScope::Everywhere,
        )
        .await
        .unwrap();
        let remembered = create(
            &state,
            RouteCaller::PERSON,
            PermissionPreset::Unrestricted,
            false,
        )
        .await
        .unwrap();
        assert_eq!(remembered.permission_preset, PermissionPreset::Unrestricted);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_starts_no_conversation_freer_than_its_own() {
        let (state, storage, own, _root) = fixture(PermissionPreset::TakesWhatItNeeds).await;
        let general = storage.general_scope().await.unwrap().id;
        let before = storage.list_by_topic(general).await.unwrap().len();
        for freer in [
            PermissionPreset::UnrestrictedButAsks,
            PermissionPreset::Unrestricted,
        ] {
            // Saying the person confirmed it is worth nothing from an agent.
            create(&state, agent_in(own), freer, true)
                .await
                .expect_err("an agent cannot name a freer way than its own");
        }
        assert_eq!(storage.list_by_topic(general).await.unwrap().len(), before);

        for no_freer in [
            PermissionPreset::TakesWhatItNeeds,
            PermissionPreset::Workspace,
        ] {
            let started = create(&state, agent_in(own), no_freer, false)
                .await
                .unwrap();
            assert_eq!(started.permission_preset, no_freer);
        }
    }
}
