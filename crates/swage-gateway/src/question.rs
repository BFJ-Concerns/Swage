//! The gateway's handling of a question to the person: where one is asked,
//! which remembered answers apply there, and keeping a new one.
//!
//! What a question is about, the answers it offers and what a remembered
//! answer covers are defined once, in `swage_protocol::client::question`.
//! Nothing here restates them, and nothing here differs by kind of question:
//! the route that takes an answer keeps [`answers_to_remember`] of it, and a
//! turn reads what applies to it with [`SessionAnswers::load`].
//!
//! Only the person allows anything, so every answer kept now is theirs. A
//! release that let an agent answer for them kept such an answer with that
//! agent's own work left out of it, and [`SessionAnswers::load`] still
//! honours that: it names the work a question is asked in and applies no
//! answer that leaves that work out. So nothing reads the store's remembered
//! answers for a session but through it.

pub(crate) mod chats;
pub(crate) mod deadline;
#[cfg(test)]
pub(crate) mod fixture;
pub(crate) mod for_schedule;
pub(crate) mod in_words;
pub(crate) mod keep_change;
pub(crate) mod notice;
pub(crate) mod validity;
pub(crate) mod waiting;
pub(crate) mod wording;

use std::path::{Path, PathBuf};

use swage_core::GatewayError;
use swage_protocol::client::question::{
    AnswerScope, AskingWork, LocationAccess, QuestionOwner, QuestionPlace, QuestionSubject,
    RememberedAnswer, RememberedAnswerEntry, RememberedAnswerListResponse, RememberedFor,
};
use swage_protocol::client::resource::Standing;
use swage_storage::model::{ApprovalRequest, StoredRememberedAnswer};
use uuid::Uuid;

use crate::{error::ApiError, plugin::process::limits_changed, state::AppState};

/// Where the session alone asks. Only a specific request can also have
/// answers the person gave a schedule.
pub(crate) async fn question_place(
    state: &AppState,
    session_id: Uuid,
) -> Result<QuestionPlace, GatewayError> {
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    Ok(session_question_place(&session, &topic, None))
}

/// A question asked by a particular turn, including a helper whose
/// request was kept before it had a session.
pub(crate) async fn turn_question_place(
    state: &AppState,
    session_id: Uuid,
    turn_id: Option<Uuid>,
) -> Result<QuestionPlace, GatewayError> {
    let mut place = question_place(state, session_id).await?;
    if let Some(turn) = turn_id {
        let work = crate::work_behind::of_turn(state, turn).await?;
        place.schedule_id =
            crate::work_behind::schedule_of_turn(state, turn, work.schedule_id).await?;
        place.turn_id = Some(turn);
    }
    Ok(place)
}

pub(crate) fn session_question_place(
    session: &swage_storage::Session,
    topic: &swage_storage::Topic,
    schedule_id: Option<Uuid>,
) -> QuestionPlace {
    QuestionPlace {
        session_id: session.id,
        ..place_without_session(
            schedule_id,
            topic,
            &session.agent_id,
            session.dispatch_bounds.task_definition_id.clone(),
        )
    }
}

/// A helper takes its schedule from the request that started it, before
/// it has a session of its own.
pub(crate) fn place_without_session(
    schedule_id: Option<Uuid>,
    topic: &swage_storage::Topic,
    agent_id: &str,
    task_id: Option<String>,
) -> QuestionPlace {
    QuestionPlace {
        session_id: Uuid::nil(),
        topic_id: (!topic.is_general).then_some(topic.id),
        schedule_id,
        task_id,
        agent_id: Some(agent_id.to_owned()),
        turn_id: None,
    }
}

/// A workflow runs in a topic. Its workers can each have a different
/// conversation, agent and task, so none of those grants belongs to the
/// workflow as a whole.
pub(crate) async fn workflow_place(
    state: &AppState,
    topic_id: Uuid,
) -> Result<QuestionPlace, GatewayError> {
    let topic = state
        .topic_store
        .get(topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id: topic_id })?;
    Ok(QuestionPlace {
        topic_id: (!topic.is_general).then_some(topic_id),
        ..Default::default()
    })
}

/// Whether questions are switched off where `session_id`'s are asked, for the
/// installation or in the files of its topic or its agent, using the same
/// effective skip rule as a turn (`crate::turn::session_policy`). A
/// conversation's own `ask_before_changes` choice overrides the scope default.
pub(crate) async fn switched_off_in(
    state: &AppState,
    session_id: Uuid,
) -> Result<bool, GatewayError> {
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let topic =
        state
            .topic_store
            .get(session.topic_id)
            .await?
            .ok_or(GatewayError::TopicNotFound {
                id: session.topic_id,
            })?;
    let mut config = crate::turn::load_session_config(state, &topic.location(), &session.agent_id)?;
    let choice = session
        .permission_choice()
        .unwrap_or_else(|| config.permission_choice());
    config.set_permission_choice(choice);
    Ok(crate::turn::session_policy(&config).skip_questions)
}

/// Resolve both choices against the question as stored, before a yes can
/// settle even the call that is waiting now.
pub(crate) fn offered_subject<'a>(
    question: &'a ApprovalRequest,
    decision: &swage_agent::ApprovalDecision,
) -> Result<&'a QuestionSubject, ApiError> {
    if decision.is_approved() && !question.offered.contains(&decision.scope) {
        return Err(ApiError::validation(
            "this question does not offer an answer with that scope".to_string(),
        ));
    }
    decision
        .selected_subject(&question.subject, &question.alternatives)
        .ok_or_else(|| {
            ApiError::validation(
                "This question does not offer that choice. Choose again from the answers shown."
                    .into(),
            )
        })
}

/// Expand only the chosen subject. A schedule may name several things
/// together in one choice, each remembered for the same scope.
pub(crate) async fn answers_to_remember(
    state: &AppState,
    approval: &ApprovalRequest,
    selected: &QuestionSubject,
    scope: AnswerScope,
) -> Result<Vec<RememberedAnswer>, ApiError> {
    if scope.is_once() {
        return Ok(Vec::new());
    }
    let place = match &approval.place {
        Some(place) => place.clone(),
        None => {
            let session_id = approval
                .session_id
                .ok_or_else(|| ApiError::not_found("question owner", approval.id))?;
            question_place(state, session_id).await?
        }
    };
    selected
        .allows()
        .into_iter()
        .map(|subject| {
            RememberedAnswer::given(subject, scope, &place).ok_or_else(|| {
                ApiError::validation(
                    "this answer cannot be remembered for that scope here".to_string(),
                )
            })
        })
        .collect()
}

/// The login `subject` is about, by its id.
fn login_of(subject: &QuestionSubject) -> Option<Uuid> {
    match subject {
        QuestionSubject::Secret { secret_id, .. } => Some(*secret_id),
        QuestionSubject::Resource { resource } => resource.item.login_id(),
        _ => None,
    }
}

/// How often the login `subject` is about has been marked to wait for a yes.
/// `None` where it is about no login, or one that is gone.
pub(crate) async fn login_marks(
    state: &AppState,
    subject: &QuestionSubject,
) -> Result<Option<u32>, GatewayError> {
    let Some(id) = login_of(subject) else {
        return Ok(None);
    };
    let login = state.storage.get_secret(id).await?;
    Ok(login.map(|login| login.times_marked))
}

/// The login `subject` is about with its marks, read as its yes is given. A
/// login that is gone takes no yes.
pub(crate) async fn login_at_answer(
    state: &AppState,
    subject: &QuestionSubject,
) -> Result<Option<(Uuid, u32)>, ApiError> {
    let Some(id) = login_of(subject) else {
        return Ok(None);
    };
    let marks = login_marks(state, subject)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| ApiError::not_found("login", id))?;
    Ok(Some((id, marks)))
}

/// The root through which a remembered answer opens `path` for `access` in
/// `session_id`'s session, read from the store at the moment of asking —
/// for a caller without the turn's own gate, such as a Python program's
/// nested call. An answer for a place outside `within_private`, the private
/// place holding the path, does not open it (`FilesystemAuthority`); the
/// call's tool still checks each attachment's write limit itself. A placed
/// worker's directory is its whole filesystem authority, so its session
/// opens nothing this way. Work handed on is opened nothing past the limits
/// it came with. A store that cannot be read opens nothing.
pub(crate) async fn remembered_location_root(
    state: &AppState,
    session_id: Uuid,
    place: Option<&QuestionPlace>,
    path: &Path,
    access: LocationAccess,
    within_private: Option<&Path>,
    handed_on: Option<&crate::turn::HandedOn>,
) -> Option<PathBuf> {
    match state.storage.get_session(session_id).await {
        Ok(Some(session))
            if !crate::turn::worker_placement_metadata_present(session.metadata.as_ref()) => {}
        Ok(_) => return None,
        Err(error) => {
            tracing::warn!(%session_id, %error, "cannot read the session to resolve a remembered location");
            return None;
        }
    }
    let remembered = SessionAnswers::load_for(state, Some(session_id), place)
        .await
        .within(handed_on)
        .locations();
    let masked_paths: Vec<PathBuf> = within_private.map(Path::to_path_buf).into_iter().collect();
    let authority = swage_tool::filesystem_authority::FilesystemAuthority {
        writable_roots: &[],
        attachments: &[],
        remembered: &remembered,
        masked_paths: &masked_paths,
    };
    match authority.resolve(path, access) {
        swage_tool::filesystem_authority::LocationDecision::Granted(root) => {
            Some(root.to_path_buf())
        }
        _ => None,
    }
}

/// Every answer the install remembers, for the person to read and forget.
pub(crate) async fn list_remembered_answers(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Result<axum::Json<RememberedAnswerListResponse>, ApiError> {
    remembered_answer_list(&state, |_| true).await
}

/// The answers remembered for the topic and for its individual sessions.
pub(crate) async fn list_topic_remembered_answers(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(topic_id): axum::extract::Path<Uuid>,
) -> Result<axum::Json<RememberedAnswerListResponse>, ApiError> {
    let sessions: std::collections::HashSet<_> = state
        .storage
        .list_by_topic(topic_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .into_iter()
        .map(|session| session.id)
        .collect();
    remembered_answer_list(&state, |remembered_for| match remembered_for {
        RememberedFor::Topic { topic_id: id } => *id == topic_id,
        RememberedFor::Session { session_id } => sessions.contains(session_id),
        RememberedFor::Schedule { .. }
        | RememberedFor::Task { .. }
        | RememberedFor::Agent { .. }
        | RememberedFor::Everywhere => false,
    })
    .await
}

async fn remembered_answer_list(
    state: &AppState,
    listed: impl Fn(&RememberedFor) -> bool,
) -> Result<axum::Json<RememberedAnswerListResponse>, ApiError> {
    let answers = state
        .storage
        .every_remembered_answer()
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .into_iter()
        .filter(|stored| listed(&stored.answer.remembered_for))
        .map(|stored| RememberedAnswerEntry {
            id: stored.id,
            subject: stored.answer.subject,
            remembered_for: stored.answer.remembered_for,
            leaves_out: stored.answer.leaves_out,
            remembered_at: stored.created_at.to_rfc3339(),
        })
        .collect();
    Ok(axum::Json(RememberedAnswerListResponse { answers }))
}

/// Forget a remembered answer, recorded as forgotten by whoever the route
/// serves, and refresh the authorities that use it.
pub(crate) async fn forget_remembered_answer(
    axum::extract::State(state): axum::extract::State<AppState>,
    caller: crate::config_change::RouteCaller,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> Result<axum::http::StatusCode, ApiError> {
    let (source, _) = caller.config_change().audit_fields();
    let answer = state
        .storage
        .forget_answer(id, source, caller.acting())
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| ApiError::not_found("remembered answer", id))?;
    close_what_it_opened(&state, answer).await;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Close what `answer`, just forgotten, had opened to work going on.
pub(crate) async fn close_what_it_opened(state: &AppState, answer: RememberedAnswer) {
    // The running turns' sandboxes are derived from what is remembered, so
    // each looks again before its next command, as it does when an answer is
    // kept.
    state.sandbox_grants.changed();
    match answer.subject {
        // A plugin's process keeps the reach it was started with.
        QuestionSubject::Location { .. }
        | QuestionSubject::Unsandboxed
        | QuestionSubject::Resource { .. } => {
            limits_changed(state, answer.remembered_for.into()).await;
        }
        // The browser keeps the sites it has decided.
        QuestionSubject::Site { host } => {
            if let Some(browser) = state.browser_runtime.host().await {
                let session = match answer.remembered_for {
                    RememberedFor::Session { session_id } => Some(session_id.to_string()),
                    _ => None,
                };
                browser.forget_site(&host, session.as_deref());
            }
        }
        QuestionSubject::ToolCall { .. }
        | QuestionSubject::ToolVersion { .. }
        | QuestionSubject::Skill { .. }
        | QuestionSubject::Secret { .. }
        | QuestionSubject::ScheduleNeeds { .. }
        | QuestionSubject::SignIn { .. }
        | QuestionSubject::Unrestricted
        | QuestionSubject::KeepChange { .. } => {}
    }
}

/// The remembered answers that apply to one session's questions, as read
/// when a turn is configured.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionAnswers {
    /// The subjects allowed for this session, each from an answer whose
    /// scope includes it and that does not leave its work out.
    allowed: Vec<QuestionSubject>,
    /// How each of those was given, in the same order.
    given: Vec<Given>,
}

/// When the person gave an answer, and the schedule they gave it to, if any.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Given {
    /// Browser handovers have no remembered answer to forget.
    id: Option<Uuid>,
    at: chrono::DateTime<chrono::Utc>,
    schedule: Option<Uuid>,
}

impl Given {
    /// Whether the answer reaches work held to `limits` whatever they say: it
    /// is newer than they are, or it was given to the schedule the work is a
    /// run of.
    pub(crate) fn reaches(self, limits: &swage_tool::run_access::RunAccess) -> bool {
        limits.handed_on_at.is_some_and(|at| self.at > at)
            || (self.schedule.is_some() && self.schedule == limits.schedule)
    }
}

impl SessionAnswers {
    /// Read what has been allowed for `session_id`. A store that cannot be
    /// read remembers nothing, so the person is asked again.
    pub(crate) async fn load(state: &AppState, session_id: Uuid) -> Self {
        match question_place(state, session_id).await {
            Ok(place) => Self::load_at(state, &place).await,
            Err(error) => {
                tracing::warn!(%session_id, %error, "cannot place the session to read its remembered answers");
                Self::default()
            }
        }
    }

    /// Read what has been allowed for work at `place` or, where the work names
    /// none, for `session_id`.
    pub(crate) async fn load_for(
        state: &AppState,
        session_id: Option<Uuid>,
        place: Option<&QuestionPlace>,
    ) -> Self {
        match (place, session_id) {
            (Some(place), _) => Self::load_at(state, place).await,
            (None, Some(session_id)) => Self::load(state, session_id).await,
            (None, None) => Self::load_at(state, &QuestionPlace::default()).await,
        }
    }

    /// Read what has been allowed for work at `place`, which has the nil
    /// session id where the work has no session of its own yet
    /// ([`place_without_session`]) and then takes nothing allowed for one
    /// particular session.
    ///
    /// A site whose page the person handed the session's agent is among what
    /// they allowed it.
    ///
    /// An answer that leaves work out is weighed against the session's
    /// lineage, read only where such an answer is among those kept for the
    /// place. Work with no session, and a session whose lineage cannot be
    /// read to its end, take no such answer.
    pub(crate) async fn load_at(state: &AppState, place: &QuestionPlace) -> Self {
        let stored = match state.storage.remembered_answers(place.clone()).await {
            Ok(stored) => stored,
            Err(error) => {
                tracing::warn!(session_id = %place.session_id, %error, "cannot read the session's remembered answers");
                return Self::default();
            }
        };
        let lineage = match lineage_for(state, place, &stored).await {
            Ok(lineage) => lineage,
            Err(error) => {
                tracing::warn!(session_id = %place.session_id, %error, "cannot read the session's lineage; answers that leave work out are not applied");
                None
            }
        };
        Self::standing_at(state, place, stored, lineage).await
    }

    /// As [`Self::load_at`], for what is kept from the answers beyond the run
    /// that reads them: a reading that fails is an error, and not a place
    /// where nothing was allowed.
    pub(crate) async fn read_at(
        state: &AppState,
        place: &QuestionPlace,
    ) -> Result<Self, GatewayError> {
        let stored = state.storage.remembered_answers(place.clone()).await?;
        let lineage = lineage_for(state, place, &stored).await?;
        Ok(Self::standing_at(state, place, stored, lineage).await)
    }

    /// Every answer there is, whatever work it is for. It says which still
    /// stand, and never what work may use.
    pub(crate) async fn read_every(state: &AppState) -> Result<Self, GatewayError> {
        Ok(Self::of(state.storage.every_remembered_answer().await?))
    }

    /// These, and those `with` names that still stand though they are kept
    /// for other work than these are for.
    pub(crate) async fn and_standing(
        mut self,
        state: &AppState,
        with: &[Uuid],
    ) -> Result<Self, GatewayError> {
        if with.is_empty() {
            return Ok(self);
        }
        let every = Self::read_every(state).await?;
        for (subject, given) in every.allowed.into_iter().zip(every.given) {
            let known = |id| self.given.iter().any(|given| given.id == Some(id));
            if given.id.is_some_and(|id| with.contains(&id) && !known(id)) {
                self.allowed.push(subject);
                self.given.push(given);
            }
        }
        Ok(self)
    }

    async fn standing_at(
        state: &AppState,
        place: &QuestionPlace,
        stored: Vec<StoredRememberedAnswer>,
        lineage: Option<Vec<Uuid>>,
    ) -> Self {
        let session_id = Some(place.session_id).filter(|id| !id.is_nil());
        let mut answers = Self::applying(
            stored,
            place,
            lineage
                .as_deref()
                .map_or(AskingWork::Unread, AskingWork::Lineage),
        );
        if let Some(session_id) = session_id
            && let Some(browser) = state.browser_runtime.host().await
        {
            // The browser does not say when, so work handed on takes none as
            // newer than its limits.
            for host in browser.given_sites(&session_id.to_string()) {
                answers.allowed.push(QuestionSubject::Site { host });
                answers.given.push(Given {
                    id: None,
                    at: chrono::DateTime::<chrono::Utc>::MIN_UTC,
                    schedule: None,
                });
            }
        }
        answers
    }

    /// The answers among `answers` that apply to a question asked at
    /// `place` in `work`.
    pub(crate) fn applying(
        answers: impl IntoIterator<Item = StoredRememberedAnswer>,
        place: &QuestionPlace,
        work: AskingWork<'_>,
    ) -> Self {
        Self::of(
            answers
                .into_iter()
                .filter(|stored| stored.answer.applies(place, work)),
        )
    }

    fn of(answers: impl IntoIterator<Item = StoredRememberedAnswer>) -> Self {
        let (allowed, given) = answers
            .into_iter()
            .map(|stored| {
                let schedule = match stored.answer.remembered_for {
                    RememberedFor::Schedule { schedule_id } => Some(schedule_id),
                    _ => None,
                };
                let given = Given {
                    id: Some(stored.id),
                    at: stored.created_at,
                    schedule,
                };
                (stored.answer.subject, given)
            })
            .unzip();
        Self { allowed, given }
    }

    /// As [`Self::applying`], for answers given now.
    #[cfg(test)]
    pub(crate) fn applying_now(
        answers: impl IntoIterator<Item = RememberedAnswer>,
        place: &QuestionPlace,
        work: AskingWork<'_>,
    ) -> Self {
        let created_at = chrono::Utc::now();
        Self::applying(
            answers.into_iter().map(|answer| StoredRememberedAnswer {
                id: Uuid::nil(),
                answer,
                approval_id: None,
                created_at,
            }),
            place,
            work,
        )
    }

    /// These answers less those that would open to a turn something the run
    /// that handed on its work did not have. One that reaches the work
    /// whatever its limits ([`Given::reaches`]) stands.
    pub(crate) fn within(self, handed_on: Option<&crate::turn::HandedOn>) -> Self {
        let Some(handed_on) = handed_on else {
            return self;
        };
        let (allowed, given) = self
            .allowed
            .into_iter()
            .zip(self.given)
            .filter(|(subject, given)| handed_on.reached_by(*given) || handed_on.leaves(subject))
            .unzip();
        Self { allowed, given }
    }

    /// Whether the person has already allowed what `asked` asks about.
    pub(crate) fn cover(&self, asked: &QuestionSubject) -> bool {
        self.allowed.iter().any(|allowed| allowed.covers(asked))
    }

    /// Whether an answer the person gave allows every call of the tool
    /// named `tool_name`, so that a review configured for that name has
    /// nothing left to ask before any call is made. Only a tool asked about
    /// as a whole can have such an answer. One asked by action or version
    /// (`swage_tool::approval_subject`) keeps its review whatever is
    /// remembered under its name: each call's own subject is weighed
    /// against the answers where the call is held.
    pub(crate) fn cover_every_call_of(
        &self,
        tool_name: &str,
        tools: &swage_tool::registry::ToolRegistry,
    ) -> bool {
        self.cover_whole_tool(tool_name) && tools.reviewed_as_a_whole(tool_name)
    }

    pub(crate) fn cover_whole_tool(&self, tool_name: &str) -> bool {
        self.cover(&QuestionSubject::ToolCall {
            tool: tool_name.to_owned(),
            action: None,
        })
    }

    /// What the person has allowed, for the turn's own gates to consult
    /// (`AgentConfig::remembered_answers`).
    pub(crate) fn subjects(&self) -> Vec<QuestionSubject> {
        self.allowed.clone()
    }

    /// The remembered answers in force, with their identities so that a
    /// later firing can tell whether each one still stands.
    pub(crate) fn remembered(&self) -> impl Iterator<Item = (Uuid, &QuestionSubject)> {
        self.given
            .iter()
            .zip(&self.allowed)
            .filter_map(|(given, subject)| Some((given.id?, subject)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.allowed.is_empty()
    }

    /// What the person allowed that reaches work held to `limits` whatever
    /// they say ([`Given::reaches`]).
    pub(crate) fn reaching(
        &self,
        limits: &swage_tool::run_access::RunAccess,
    ) -> impl Iterator<Item = &QuestionSubject> {
        self.allowed
            .iter()
            .zip(&self.given)
            .filter(move |(_, given)| given.reaches(limits))
            .map(|(subject, _)| subject)
    }

    /// Answers still in force at the destination that the sender already
    /// had, or that the person gave the work after it was handed on.
    pub(crate) fn for_handover<'a>(
        &'a self,
        limits: &'a swage_tool::run_access::RunAccess,
    ) -> impl Iterator<Item = (Uuid, &'a QuestionSubject)> {
        self.given
            .iter()
            .zip(&self.allowed)
            .filter_map(move |(given, subject)| {
                let id = given.id?;
                if !given.reaches(limits) && !limits.earlier_answers.contains(&id) {
                    return None;
                }
                if let QuestionSubject::Location { path, .. } = subject
                    && crate::tool::workspace::led_elsewhere(Path::new(path)).is_some()
                {
                    return None;
                }
                Some((id, subject))
            })
    }

    /// The locations the person has allowed, each with the access it was
    /// allowed for. One whose path has since been made to lead somewhere else
    /// is left out: the person was asked about the place it named.
    pub(crate) fn locations(&self) -> Vec<(PathBuf, LocationAccess)> {
        self.allowed
            .iter()
            .filter_map(|subject| match subject {
                QuestionSubject::Location { path, access } => Some((PathBuf::from(path), *access)),
                QuestionSubject::ToolCall { .. }
                | QuestionSubject::ToolVersion { .. }
                | QuestionSubject::Skill { .. }
                | QuestionSubject::Site { .. }
                | QuestionSubject::Secret { .. }
                | QuestionSubject::Resource { .. }
                | QuestionSubject::ScheduleNeeds { .. }
                | QuestionSubject::SignIn { .. }
                | QuestionSubject::Unsandboxed
                | QuestionSubject::Unrestricted
                | QuestionSubject::KeepChange { .. } => None,
            })
            .filter(|(path, _)| crate::tool::workspace::led_elsewhere(path).is_none())
            .collect()
    }
}

/// The lineage of the session at `place`, where an answer among `stored`
/// leaves work out and so has to be weighed against it.
async fn lineage_for(
    state: &AppState,
    place: &QuestionPlace,
    stored: &[StoredRememberedAnswer],
) -> Result<Option<Vec<Uuid>>, GatewayError> {
    if place.session_id.is_nil()
        || stored
            .iter()
            .all(|stored| stored.answer.leaves_out.is_empty())
    {
        return Ok(None);
    }
    crate::session_lineage::whole_lineage(state, place.session_id).await
}

/// Record, before it happens, that `tool` had what `subject` names only
/// because of how the session runs, with nobody asked. A record that cannot
/// be written allows nothing: `false` says the reach is refused.
pub(crate) async fn record_unanswered_reach(
    storage: &dyn swage_storage::Storage,
    session_id: Option<Uuid>,
    owner: QuestionOwner,
    (tool, call_id): (&str, Option<&str>),
    subject: &QuestionSubject,
    permission: swage_protocol::client::permission::PermissionChoice,
) -> bool {
    let recorded = storage
        .create_audit_event(
            swage_storage::ResourceDecision {
                session_id,
                owner: owner.into(),
                tool,
                call_id,
                resource: subject.resource().as_ref(),
                standing: Standing::Has,
                decision: &swage_storage::Decision::Had,
                permission,
                limits_handed_on: None,
            }
            .into(),
        )
        .await;
    if let Err(error) = &recorded {
        tracing::warn!(%error, "cannot record reach allowed without a question; refusing it");
    }
    recorded.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_of(path: &str) -> QuestionSubject {
        QuestionSubject::Location {
            path: path.to_string(),
            access: LocationAccess::Read,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_lists_what_is_remembered_and_forgets_it() {
        use std::sync::Arc;
        use swage_storage::{ApprovalStore, SessionStore, SqliteStorage, TopicStore};
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let topic_id = TopicStore::create(
            storage.as_ref(),
            swage_storage::NewTopic {
                name: "research".into(),
                slug: "research".into(),
            },
        )
        .await
        .unwrap()
        .id;
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            std::env::temp_dir(),
        );
        let shell = storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::ToolCall {
                        tool: "shell".into(),
                        action: None,
                    },
                    remembered_for: RememberedFor::Everywhere,
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: read_of("/srv/notes"),
                    remembered_for: RememberedFor::Topic { topic_id },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        let topic_session = storage
            .create_session(swage_storage::fixtures::new_session(topic_id))
            .await
            .unwrap();
        let session_answer = storage
            .remember_answer(
                RememberedAnswer {
                    subject: read_of("/srv/session-notes"),
                    remembered_for: RememberedFor::Session {
                        session_id: topic_session.id,
                    },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: read_of("/srv/general-notes"),
                    remembered_for: RememberedFor::Session {
                        session_id: session.id,
                    },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        let place = QuestionPlace {
            session_id: session.id,
            topic_id: None,
            ..Default::default()
        };
        assert!(
            SessionAnswers::load(&state, session.id)
                .await
                .cover(&QuestionSubject::ToolCall {
                    tool: "shell".into(),
                    action: None,
                })
        );

        let every = list_remembered_answers(axum::extract::State(state.clone()))
            .await
            .unwrap()
            .0;
        assert_eq!(every.answers.len(), 4);
        let topic = list_topic_remembered_answers(
            axum::extract::State(state.clone()),
            axum::extract::Path(topic_id),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(topic.answers.len(), 2);
        assert!(topic.answers.iter().any(|entry| {
            entry.subject == read_of("/srv/notes")
                && entry.remembered_for == (RememberedFor::Topic { topic_id })
        }));
        assert!(topic.answers.iter().any(|entry| {
            entry.id == session_answer.id
                && entry.remembered_for
                    == (RememberedFor::Session {
                        session_id: topic_session.id,
                    })
        }));

        forget_remembered_answer(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            axum::extract::Path(session_answer.id),
        )
        .await
        .unwrap();
        let remaining = list_topic_remembered_answers(
            axum::extract::State(state.clone()),
            axum::extract::Path(topic_id),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(remaining.answers.len(), 1);
        assert_eq!(remaining.answers[0].subject, read_of("/srv/notes"));

        forget_remembered_answer(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            axum::extract::Path(shell.id),
        )
        .await
        .unwrap();
        assert!(
            !SessionAnswers::applying(
                storage.remembered_answers(place.clone()).await.unwrap(),
                &place,
                AskingWork::Unread,
            )
            .cover(&QuestionSubject::ToolCall {
                tool: "shell".into(),
                action: None,
            }),
            "a forgotten answer is asked about again"
        );
        assert!(
            forget_remembered_answer(
                axum::extract::State(state),
                crate::config_change::RouteCaller::default(),
                axum::extract::Path(shell.id),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_that_leaves_work_out_is_read_by_other_work_alone() {
        use std::sync::Arc;
        use swage_storage::{
            ApprovalStore, NewSession, SessionOrigin, SessionStore, SqliteStorage, TopicStore,
        };
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.unwrap().id;
        let open = async |origin: SessionOrigin| {
            storage
                .create_session(NewSession {
                    origin,
                    ..swage_storage::fixtures::new_session(topic)
                })
                .await
                .unwrap()
                .id
        };
        let started_by = |parent_session_id| SessionOrigin::Delegation { parent_session_id };
        let conversation = open(SessionOrigin::Direct).await;
        let agent = open(started_by(conversation)).await;
        let stranger = open(SessionOrigin::Direct).await;
        let shell = QuestionSubject::ToolCall {
            tool: "shell".into(),
            action: None,
        };
        // The agent allows the stranger's question everywhere: the answer
        // is kept with the agent's lineage as it stands then.
        let lineage = crate::session_lineage::whole_lineage(&state, agent)
            .await
            .unwrap()
            .unwrap();
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: shell.clone(),
                    remembered_for: RememberedFor::Everywhere,
                    leaves_out: lineage,
                },
                None,
            )
            .await
            .unwrap();
        // Work the agent's side starts afterwards is left out as well.
        let started_later = open(started_by(agent)).await;
        let beside_agent = open(started_by(conversation)).await;
        let started_by_stranger = open(started_by(stranger)).await;

        let covered = async |session_id| {
            SessionAnswers::load_for(&state, session_id, None)
                .await
                .cover(&shell)
        };
        for own_work in [agent, conversation, started_later, beside_agent] {
            assert!(!covered(Some(own_work)).await, "{own_work}");
        }
        assert!(!covered(None).await, "work with no session to name");
        for other_work in [stranger, started_by_stranger] {
            assert!(covered(Some(other_work)).await, "{other_work}");
        }
    }

    /// The person was asked about the place a path named. Where a link has
    /// since been put into the path, the answer opens nothing it leads to,
    /// whether or not anything is there yet.
    #[cfg(unix)]
    #[test]
    fn a_location_that_leads_elsewhere_is_no_longer_allowed() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("private")).unwrap();
        let (allowed, unmade) = (root.join("allowed"), root.join("allowed/unmade"));
        std::fs::create_dir(&allowed).unwrap();
        let answers = SessionAnswers {
            allowed: vec![
                read_of(allowed.to_str().unwrap()),
                read_of(unmade.to_str().unwrap()),
            ],
            given: Vec::new(),
        };
        assert_eq!(answers.locations().len(), 2);

        std::fs::remove_dir(&allowed).unwrap();
        std::os::unix::fs::symlink(root.join("private"), &allowed).unwrap();
        assert_eq!(answers.locations(), []);
    }

    #[test]
    fn only_answers_remembered_for_the_place_apply() {
        let place = QuestionPlace {
            session_id: Uuid::from_u128(1),
            topic_id: Some(Uuid::from_u128(2)),
            ..Default::default()
        };
        let answers = SessionAnswers::applying_now(
            [
                RememberedAnswer {
                    subject: read_of("/srv/here"),
                    remembered_for: RememberedFor::Session {
                        session_id: place.session_id,
                    },
                    leaves_out: Vec::new(),
                },
                RememberedAnswer {
                    subject: read_of("/srv/elsewhere"),
                    remembered_for: RememberedFor::Session {
                        session_id: Uuid::from_u128(9),
                    },
                    leaves_out: Vec::new(),
                },
            ],
            &place,
            AskingWork::Unread,
        );

        assert!(answers.cover(&read_of("/srv/here/notes")));
        assert!(!answers.cover(&read_of("/srv/elsewhere")));
        assert_eq!(
            answers.locations(),
            [(PathBuf::from("/srv/here"), LocationAccess::Read)]
        );
    }
}
