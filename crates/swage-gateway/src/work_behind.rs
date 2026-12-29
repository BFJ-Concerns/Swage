//! The work behind something an agent set going, kept from when it was.
//!
//! A schedule fires, a queued message runs and a workflow run waits long
//! after what led to it, and by then any of the conversations, schedules
//! and turns on the way there may have been deleted. So whose work it was
//! is never worked out afterwards. It is read as the thing starts, while
//! what started it is still there, and kept whole with it ([`Behind`]): each
//! thing takes the record of whatever started it and adds itself, so no
//! record needs another to be read.
//!
//! - A conversation an agent opens, and a session its work opens beneath it,
//!   keep it in their metadata ([`METADATA_KEY`]), written with the session.
//! - Everything else keeps it as an event of its own in the audit trail
//!   ([`EVENT_KIND`]), against the schedule, firing, turn, reply control,
//!   session or run.
//!   One that must outlive every session is filed under none, since
//!   deleting a session deletes the events filed under it.
//!
//! Two rules read it: that an agent never acts for the person in its own
//! work ([`crate::stand_in`]), and that nothing an agent sets going runs
//! more freely than the agent may ([`crate::permission_preset::limit_in`]).
//! For the first, work whose beginnings could not be read when it was
//! recorded is marked so ([`Behind::whole`]), and counts as anyone's own:
//! nothing shows it is a stranger's.
//!
//! What a model call is charged to is narrower: the work whose request led
//! to it, and not what else was behind or running in the sessions on the way
//! ([`Behind::requested`]).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use swage_core::GatewayError;
use swage_protocol::client::{
    permission::{PermissionChoice, PermissionPreset},
    schedule::ScheduleCreator,
};
use swage_storage::{
    AuditEvent, AuditEventFilter, NewAuditEvent, QueuedTurnOptions, Schedule, Session,
    SessionOrigin, WorkflowRunRecord,
};
use uuid::Uuid;

use crate::{config_change::RouteCaller, session_lineage, state::AppState};

/// The session metadata key of the work a session was opened in.
/// Absent from one a person opened.
pub(crate) const METADATA_KEY: &str = "opened_in_work";

/// The audit event that keeps the work behind the thing it names.
pub(crate) const EVENT_KIND: &str = "work_behind";

/// What an agent set going in a conversation, as its record names it: a
/// turn, by the turn's id, and a reply control, by its invocation's. Each is
/// behind what the conversation does while it runs.
pub(crate) const TURN: &str = "turn";
pub(crate) const REPLY_CONTROL: &str = "reply_control";

/// How many sessions work is followed back through where no record cuts the
/// walk short.
const MAX_SESSIONS: usize = 64;

/// A session that what its work sets going runs no more freely than.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldBy {
    pub session: Uuid,
    /// The preset it had as the work was recorded. `None` where
    /// 0.2.0 or an earlier release recorded the work.
    preset: Option<PermissionPreset>,
    /// Whether it asked before changes then.
    #[serde(default)]
    ask_before_changes: bool,
}

impl HeldBy {
    pub(crate) fn now(session: Uuid, choice: PermissionChoice) -> Self {
        Self {
            session,
            preset: Some(choice.preset),
            ask_before_changes: choice.ask_before_changes,
        }
    }

    /// How freely the session ran as the work was recorded, which counts
    /// once the session is deleted.
    pub(crate) fn recorded(&self) -> Option<PermissionChoice> {
        self.preset.map(|preset| PermissionChoice {
            preset,
            ask_before_changes: self.ask_before_changes,
        })
    }
}

/// The work behind something.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Behind {
    /// The sessions that led to it, nearest first.
    pub sessions: Vec<Uuid>,
    /// The workflow runs any of those sessions was a worker of, each the
    /// first of its chain.
    pub runs: Vec<Uuid>,
    /// Whether everything that led to it could be read.
    pub whole: bool,
    /// The sessions that hold it: the one that set it going, and those that
    /// held that one's own turn. `None` where nothing says which they are.
    /// Read through [`Self::held_by`].
    #[serde(default)]
    held_by: Option<Vec<HeldBy>>,
    /// The sessions whose requests led to it, where those are not all of
    /// `sessions`. Read through [`Self::requested`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_by: Option<Vec<Uuid>>,
    /// The schedule that asked for this work, only on a specific request.
    /// Other work running in the same session contributes no answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) schedule_id: Option<Uuid>,
}

/// What in a session asked for something: one of its turns, or a reply
/// control run there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asker {
    Turn(Uuid),
    ReplyControl(Uuid),
}

impl Asker {
    /// What the call of an agent's tool was made in.
    pub(crate) fn of_tool(context: &dyn swage_tool::context::ToolContext) -> Option<Self> {
        if let Some(crate::tool_executor::ToolInvocation::ReplyAction(action)) = context
            .as_any()
            .downcast_ref::<crate::tool_executor::GatewayToolContext>()
            .and_then(crate::tool_executor::GatewayToolContext::invocation)
        {
            return Some(Self::ReplyControl(action.reference.invocation_id));
        }
        context.turn_id().map(Self::Turn)
    }
}

impl Behind {
    /// Nothing but the person.
    pub(crate) const NOTHING: Self = Self {
        sessions: Vec::new(),
        runs: Vec::new(),
        whole: true,
        held_by: None,
        requested_by: None,
        schedule_id: None,
    };

    /// The work of `session_id` alone, held by that session.
    pub(crate) fn of_one(session_id: Uuid) -> Self {
        Self {
            sessions: vec![session_id],
            ..Self::NOTHING
        }
    }

    /// The sessions that hold this work. 0.2.0 and the releases before it
    /// recorded none, and what they recorded is held by the session nearest to it.
    pub(crate) fn held_by(&self) -> Vec<HeldBy> {
        match &self.held_by {
            Some(holders) => holders.clone(),
            None => self
                .sessions
                .first()
                .map(|session| HeldBy {
                    session: *session,
                    preset: None,
                    ask_before_changes: false,
                })
                .into_iter()
                .collect(),
        }
    }

    /// This work with no session holding it, for what a person made their
    /// own. Who led to it stays.
    fn held_by_nobody(self) -> Self {
        Self {
            held_by: Some(Vec::new()),
            ..self
        }
    }

    /// The sessions a model call made for this is charged to, nearest first:
    /// those whose requests led to it. Work recorded before requests were
    /// told apart is charged to all of its sessions.
    pub(crate) fn requested(&self) -> &[Uuid] {
        self.requested_by.as_ref().unwrap_or(&self.sessions)
    }

    /// This work held by `holders` too, whose own work it is not.
    fn also_held_by(mut self, holders: Vec<HeldBy>) -> Self {
        if !holders.is_empty() {
            self.held_by = Some(joined(self.held_by(), holders));
        }
        self
    }

    /// Take in what else was behind the same thing.
    pub(crate) fn add(&mut self, other: Self) {
        if self.schedule_id != other.schedule_id {
            self.schedule_id = None;
        }
        let mut requested = self.requested().to_vec();
        for session in other.requested() {
            if !requested.contains(session) {
                requested.push(*session);
            }
        }
        // Read before the sessions are joined, while each side's nearest
        // session is its own.
        if self.held_by.is_some() || !self.sessions.is_empty() || other != Self::NOTHING {
            self.held_by = Some(joined(self.held_by(), other.held_by()));
        }
        for session in other.sessions {
            if !self.sessions.contains(&session) {
                self.sessions.push(session);
            }
        }
        for run in other.runs {
            if !self.runs.contains(&run) {
                self.runs.push(run);
            }
        }
        self.whole &= other.whole;
        self.requested_by = (requested != self.sessions).then_some(requested);
    }

    /// Whether two things are parts of one piece of work. Work that could
    /// not be read whole is taken to be.
    pub(crate) fn meets(&self, other: &Self) -> bool {
        !self.whole
            || !other.whole
            || self.sessions.iter().any(|id| other.sessions.contains(id))
            || self.runs.iter().any(|id| other.runs.contains(id))
    }
}

fn joined(mut holders: Vec<HeldBy>, more: Vec<HeldBy>) -> Vec<HeldBy> {
    for holder in more {
        if !holders.contains(&holder) {
            holders.push(holder);
        }
    }
    holders
}

/// The sessions that hold a script an agent saved, once the agent at work in
/// `author` has written it: those that hold that agent's own work, and
/// `before`, those that held the script already.
pub(crate) async fn holding_script(
    state: &AppState,
    author: Uuid,
    before: Option<&serde_json::Value>,
) -> Result<serde_json::Value, GatewayError> {
    let holders = joined(holders(state, author).await?, script_held_by(before)?);
    serde_json::to_value(holders).map_err(|error| GatewayError::RuntimeError(error.to_string()))
}

/// The sessions stored as holding a script. One whose holders cannot be read
/// is not run without them.
pub(crate) fn script_held_by(
    stored: Option<&serde_json::Value>,
) -> Result<Vec<HeldBy>, GatewayError> {
    stored.map_or_else(
        || Ok(Vec::new()),
        |stored| {
            Vec::<HeldBy>::deserialize(stored).map_err(|error| {
                GatewayError::ConfigError(format!(
                    "the conversations that hold this workflow cannot be read: {error}"
                ))
            })
        },
    )
}

/// The work a session was opened in, where other work opened it. A
/// record that cannot be read is work that cannot.
pub(crate) fn opened_in(session: &Session) -> Option<Behind> {
    let kept = session.metadata.as_ref()?.get(METADATA_KEY)?;
    Some(serde_json::from_value(kept.clone()).unwrap_or(Behind {
        whole: false,
        ..Behind::NOTHING
    }))
}

/// The work `caller` acts in: an agent's, or nothing for the person.
pub(crate) async fn of_caller(
    state: &AppState,
    caller: &RouteCaller,
) -> Result<Behind, GatewayError> {
    match caller.agent() {
        Some(agent) => of_request(state, agent.session_id, agent.asker()).await,
        None => Ok(Behind::NOTHING),
    }
}

/// The sessions whose work asks for what a configuration change by `caller`
/// has the gateway do later; none for a change of the person's.
pub(crate) async fn requesting_change(
    state: &AppState,
    caller: &crate::config_change::ConfigChangeCaller<'_>,
) -> Vec<Uuid> {
    let Some(AskedIn { session_id, asker }) = caller.asked_in() else {
        return Vec::new();
    };
    match of_request(state, session_id, asker).await {
        Ok(behind) => behind.requested().to_vec(),
        Err(error) => {
            tracing::warn!(%session_id, %error, "could not read what led to a settings change");
            vec![session_id]
        }
    }
}

/// The work `session_id` is doing now ([`of_session`]), asked for by `asker`.
/// Where what asked is not known, everything behind the session stands for it.
pub(crate) async fn of_request(
    state: &AppState,
    session_id: Uuid,
    asker: Option<Asker>,
) -> Result<Behind, GatewayError> {
    let mut behind = of_session(state, session_id).await?;
    let Some(asker) = asker else {
        return Ok(behind);
    };
    let mut requested = vec![session_id];
    let mut led_here = Vec::new();
    let kept = match asker {
        Asker::Turn(turn) => kept(state, TURN, turn).await?,
        Asker::ReplyControl(invocation) => kept(state, REPLY_CONTROL, invocation).await?,
    };
    let inherited = kept.as_ref().and_then(|work| work.schedule_id);
    behind.schedule_id = match asker {
        Asker::Turn(turn) => schedule_of_turn(state, turn, inherited).await?,
        Asker::ReplyControl(_) => inherited,
    };
    if let Some(kept) = kept {
        led_here.extend(kept.requested().to_vec());
    }
    // A worker's requests also include those kept on its workflow run.
    if matches!(asker, Asker::Turn(_))
        && let Some(session) = state.storage.get_session(session_id).await?
        && let SessionOrigin::WorkflowWorker { run_id } = session.origin
    {
        led_here.extend(of_workers_run(state, run_id).await?.requested().to_vec());
    }
    for session in led_here {
        if !requested.contains(&session) {
            requested.push(session);
        }
    }
    behind.requested_by = (requested != behind.sessions).then_some(requested);
    Ok(behind)
}

/// The work `session_id` is doing now: the session, what started it, and
/// what started the turn and the reply controls it is running.
pub(crate) async fn of_session(state: &AppState, session_id: Uuid) -> Result<Behind, GatewayError> {
    Box::pin(async {
        let mut behind = follow(state, session_id).await?;
        behind.held_by = Some(holders(state, session_id).await?);
        Ok(behind)
    })
    .await
}

/// The sessions that hold what `session_id` sets going now: itself,
/// and those that hold the work it is doing.
async fn holders(state: &AppState, session_id: Uuid) -> Result<Vec<HeldBy>, GatewayError> {
    let Some(session) = state.storage.get_session(session_id).await? else {
        return Ok(Vec::new());
    };
    let mut holders = vec![HeldBy::now(
        session_id,
        crate::permission_preset::session_choice(state, &session).await?,
    )];
    let held_turn = state.turn_ownership.session(session_id).holder().await;
    let mut running = of_running(state, session_id, &[Utc::now()], held_turn).await?;
    // A worker's calls keep no work of their own: the run's is theirs. A
    // turn another agent's message started there is held by both.
    if let SessionOrigin::WorkflowWorker { run_id } = session.origin {
        running.add(of_workers_run(state, run_id).await?);
    }
    let held = crate::permission_preset::holding(state, &session, &running).await?;
    holders.extend(held.by);
    Ok(holders)
}

/// The sessions whose work `session` was started in, at every depth.
pub(crate) async fn started_from(
    state: &AppState,
    session: &Session,
) -> Result<Vec<Uuid>, GatewayError> {
    let mut sessions = opened_in(session).map_or_else(Vec::new, |work| work.sessions);
    match session.origin {
        SessionOrigin::Delegation { parent_session_id } => sessions.push(parent_session_id),
        SessionOrigin::WorkflowWorker { run_id } => {
            sessions.extend(of_workers_run(state, run_id).await?.sessions);
        }
        SessionOrigin::ScheduleRun { .. } => {
            if let Some(work) = of_scheduled_session(state, session.id).await? {
                sessions.extend(work.sessions);
            }
        }
        SessionOrigin::Direct | SessionOrigin::MemoryCuration { .. } => {}
    }
    Ok(sessions)
}

/// The work behind a workflow worker's calls: that of the session that
/// dispatched the run its chain began with, held also by the conversations
/// whose agents saved the scripts along the chain.
pub(crate) async fn of_workers_run(state: &AppState, run_id: Uuid) -> Result<Behind, GatewayError> {
    let Some(run) = state.storage.get_workflow_run(run_id).await? else {
        return Ok(Behind::NOTHING);
    };
    let mut scripts_held_by = Vec::new();
    let mut in_chain = Some(run.clone());
    while let Some(run) = in_chain.take() {
        for event in kept_events(state, "workflow_run", run.id).await? {
            let of_script = script_held_by(event.metadata.get(SCRIPT_HELD_BY))?;
            scripts_held_by = joined(scripts_held_by, of_script);
        }
        if let Some(parent) = run.parent_run_id {
            in_chain = state.storage.get_workflow_run(parent).await?;
        }
    }
    let Some(run) = crate::workflow::originating_run(state, &run).await? else {
        return Ok(Behind::NOTHING.also_held_by(scripts_held_by));
    };
    let mut behind = of_run(state, &run).await?;
    // A run whose record could not be kept still names who dispatched it.
    if behind.sessions.is_empty()
        && let Some(dispatching) = run.dispatching_session_id
    {
        behind.add(Behind::of_one(dispatching));
    }
    Ok(behind.also_held_by(scripts_held_by))
}

async fn follow(state: &AppState, session_id: Uuid) -> Result<Behind, GatewayError> {
    let mut behind = Behind::NOTHING;
    // Each session with the moments its work led here: when it made what
    // is below it, and when that did what is asked about.
    let mut next = Some((session_id, vec![Utc::now()]));
    // A turn's last steps run once its reply is complete and before it hands
    // the session on, and are its work still.
    let mut held_by = state.turn_ownership.session(session_id).holder().await;
    // Whether a session below keeps the work it was opened in, which names
    // everything above it whether or not that is still stored.
    let mut kept_below = false;
    while let Some((session_id, mut moments)) = next.take() {
        if behind.sessions.len() == MAX_SESSIONS {
            behind.whole = false;
            break;
        }
        behind.add(Behind {
            sessions: vec![session_id],
            ..Behind::NOTHING
        });
        let Some(session) = state.storage.get_session(session_id).await? else {
            behind.whole &= kept_below;
            break;
        };
        behind.add(of_running(state, session_id, &moments, held_by.take()).await?);
        if let Some(opened) = opened_in(&session) {
            behind.add(opened);
            kept_below = true;
        }
        moments.push(session.created_at);
        next = match session.origin {
            SessionOrigin::Direct => None,
            SessionOrigin::Delegation { parent_session_id } => Some((parent_session_id, moments)),
            SessionOrigin::MemoryCuration {
                attended_session_id,
            } => attended_session_id.map(|attended| (attended, moments)),
            SessionOrigin::ScheduleRun { .. } => {
                match of_scheduled_session(state, session_id).await? {
                    Some(kept) => {
                        behind.add(kept);
                        None
                    }
                    None => session_lineage::parent_session(state, &session.origin)
                        .await?
                        .map(|creator| (creator, moments)),
                }
            }
            SessionOrigin::WorkflowWorker { run_id } => {
                let run = match state.storage.get_workflow_run(run_id).await? {
                    Some(run) => crate::workflow::originating_run(state, &run).await?,
                    None => None,
                };
                match run {
                    Some(run) => {
                        behind.add(Behind {
                            runs: vec![run.id],
                            ..Behind::NOTHING
                        });
                        behind.add(of_run(state, &run).await?);
                    }
                    None => behind.whole = false,
                }
                None
            }
        };
    }
    Ok(behind)
}

/// The work behind what was running in `session_id` at one of `moments`, or
/// is the turn `held_by` that holds it: a session runs one turn at a time,
/// so what it did at a moment is that turn's, or a reply control's.
///
/// A control runs beside whatever turn there is, and what the conversation
/// did meanwhile does not say which of the two did it. It is taken as the
/// work of both.
async fn of_running(
    state: &AppState,
    session_id: Uuid,
    moments: &[DateTime<Utc>],
    held_by: Option<Uuid>,
) -> Result<Behind, GatewayError> {
    let mut behind = Behind::NOTHING;
    let events = |event_kind: &str| AuditEventFilter {
        session_id: Some(session_id),
        event_kind: Some(event_kind.into()),
        limit: usize::MAX,
        ..Default::default()
    };
    let kept = state
        .storage
        .list_audit_events_filtered(events(EVENT_KIND))
        .await?;
    let controls_ended = if kept.iter().any(|event| event.entity_kind == REPLY_CONTROL) {
        state
            .storage
            .list_audit_events_filtered(events(crate::plugin::reply_control::INVOKED_EVENT_KIND))
            .await?
    } else {
        Vec::new()
    };
    for event in kept {
        let ran = match event.entity_kind.as_str() {
            TURN => {
                let Ok(turn_id) = event.entity_id.parse() else {
                    continue;
                };
                if held_by == Some(turn_id) {
                    behind.add(read(event.metadata));
                    continue;
                }
                state
                    .storage
                    .get_turn(turn_id)
                    .await?
                    .map(|turn| (turn.created_at, turn.completed_at))
            }
            REPLY_CONTROL => Some((
                event.created_at,
                controls_ended
                    .iter()
                    .find(|ended| ended.id == event.entity_id)
                    .map(|ended| ended.created_at),
            )),
            _ => None,
        };
        if ran.is_some_and(|(began, ended)| {
            moments
                .iter()
                .any(|moment| began <= *moment && ended.is_none_or(|ended| *moment <= ended))
        }) {
            behind.add(read(event.metadata));
        }
    }
    Ok(behind)
}

/// The work behind a chain's first run: nothing for one the person started,
/// and what was kept with one a session dispatched. One with nothing kept
/// cannot be read.
pub(crate) async fn of_run(
    state: &AppState,
    run: &WorkflowRunRecord,
) -> Result<Behind, GatewayError> {
    if run.dispatching_session_id.is_none() {
        return Ok(Behind::NOTHING);
    }
    Ok(kept(state, "workflow_run", run.id)
        .await?
        .unwrap_or(Behind {
            whole: false,
            ..Behind::NOTHING
        }))
}

/// The work behind the turn that a queued input goes on with: one waiting on
/// a delegated agent when the gateway stopped is continued as a new turn of
/// its thread, queued as it is ended (`crate::shutdown`). It is the newest
/// turn the thread had then.
pub(crate) async fn of_continued_turn(
    state: &AppState,
    thread_id: Uuid,
    queued_at: DateTime<Utc>,
) -> Result<Behind, GatewayError> {
    let continued = state
        .storage
        .list_turns_by_thread(thread_id)
        .await?
        .into_iter()
        .filter(|turn| turn.created_at <= queued_at)
        .max_by_key(|turn| turn.created_at);
    Ok(match continued {
        Some(turn) => of_turn(state, turn.id).await?,
        None => Behind::NOTHING,
    })
}

/// Whether any of `turns`, or of the turns those went on from, took up a
/// message that no schedule sent. What goes on from such a turn goes on with
/// both, so it is no more the schedule's own work than the turn was.
async fn had_a_message_of_its_own(state: &AppState, turns: &[Uuid]) -> Result<bool, GatewayError> {
    let mut left = turns.to_vec();
    let mut seen = Vec::new();
    while let Some(turn) = left.pop() {
        if seen.contains(&turn) {
            continue;
        }
        seen.push(turn);
        let sources = state.storage.admitted_queued_sources(turn).await?;
        for source in sources.into_iter().flatten() {
            if source.schedule_run_id.is_some() {
                continue;
            }
            match source.queue.and_then(|queue| queue.turn_options) {
                Some(options) if !options.resume_schedules.is_empty() => {
                    left.extend(options.resume_turns);
                }
                // An agent's reserved submission keeps its turn id in the
                // queue, and the schedule it was sent for with its work.
                _ if source.queued_id == turn
                    && kept(state, TURN, turn)
                        .await?
                        .is_some_and(|work| work.schedule_id.is_some()) => {}
                _ => return Ok(true),
            }
        }
    }
    Ok(false)
}

/// Only the inputs admitted to this turn decide whose answers it has. A
/// batch that also contains independent work has no schedule of its own.
/// A direct hand-off carries the schedule that made the request, even if
/// its run has ended since.
pub(crate) async fn schedule_of_turn(
    state: &AppState,
    turn: Uuid,
    inherited: Option<Uuid>,
) -> Result<Option<Uuid>, GatewayError> {
    let sources = state.storage.admitted_queued_sources(turn).await?;
    schedule_of_inputs(state, turn, sources, inherited).await
}

/// As [`schedule_of_turn`], for a turn whose inputs have yet to be admitted:
/// whose answers it has if all of them are.
pub(crate) async fn schedule_before_admission(
    state: &AppState,
    turn: Uuid,
    inherited: Option<Uuid>,
) -> Result<Option<Uuid>, GatewayError> {
    let sources = state.storage.unrefused_queued_sources(turn).await?;
    schedule_of_inputs(state, turn, sources, inherited).await
}

async fn schedule_of_inputs(
    state: &AppState,
    turn: Uuid,
    sources: Option<Vec<swage_storage::turn_input_account::QueuedInputSource>>,
    inherited: Option<Uuid>,
) -> Result<Option<Uuid>, GatewayError> {
    let runs = state.storage.schedule_runs_of_turn(turn).await?;
    let Some(sources) = sources else {
        return Ok(match runs.first() {
            Some(first) if runs.iter().all(|run| run.schedule_id == first.schedule_id) => {
                Some(first.schedule_id)
            }
            Some(_) => None,
            None => inherited,
        });
    };
    let mut schedule = None;
    for source in sources {
        let id = if let Some(run_id) = source.schedule_run_id {
            runs.iter()
                .find(|run| run.id == run_id)
                .map(|run| run.schedule_id)
        } else if source.queued_id == turn && inherited.is_some() {
            // An agent's reserved submission keeps its turn id in the queue.
            inherited
        } else {
            let options = source.queue.and_then(|queue| queue.turn_options);
            match &options {
                Some(QueuedTurnOptions {
                    resume_schedules,
                    resume_turns,
                    ..
                }) if resume_schedules.len() == 1
                    && !had_a_message_of_its_own(state, resume_turns).await? =>
                {
                    resume_schedules.first().copied()
                }
                _ => None,
            }
        };
        if id.is_none() || (schedule.is_some() && id != schedule) {
            return Ok(None);
        }
        schedule = id;
    }
    Ok(schedule)
}

/// The work behind a turn: nothing for one the person started.
pub(crate) async fn of_turn(state: &AppState, turn_id: Uuid) -> Result<Behind, GatewayError> {
    Ok(kept(state, TURN, turn_id).await?.unwrap_or(Behind::NOTHING))
}

/// The work behind a session a schedule opened, where any was kept.
pub(crate) async fn of_scheduled_session(
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<Behind>, GatewayError> {
    kept(state, "session", session_id).await
}

/// The work behind a schedule: that of each agent that made it, changed it
/// or set it going again.
///
/// A person who changes what it does makes it their own: whoever led to it
/// before still did, and holds its runs to nothing.
pub(crate) async fn of_schedule(
    state: &AppState,
    schedule: &Schedule,
) -> Result<Behind, GatewayError> {
    let changes = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("schedule".into()),
            entity_id: Some(schedule.id.to_string()),
            event_kind: Some("configuration_change".into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?;
    let action = |change: &AuditEvent| change.metadata["action"].as_str().map(str::to_owned);
    let made_theirs = changes
        .iter()
        .filter(|change| {
            change.session_id.is_none() && action(change).as_deref() == Some("update_schedule")
        })
        .map(|change| change.created_at)
        .max();
    let as_held = |behind: Behind, since: DateTime<Utc>| match made_theirs {
        Some(changed) if since <= changed => behind.held_by_nobody(),
        _ => behind,
    };

    let mut behind = Behind::NOTHING;
    for event in kept_events(state, "schedule", schedule.id).await? {
        behind.add(as_held(read(event.metadata), event.created_at));
    }
    // A schedule from 0.0.8 has only the record of its changes, each filed
    // under the session that made it.
    for change in changes {
        let sets_going = matches!(
            action(&change).as_deref(),
            Some("create_schedule" | "update_schedule" | "resume_schedule")
        );
        if let Some(author) = change.session_id
            && sets_going
            && !behind.sessions.contains(&author)
        {
            let made_in = Behind {
                requested_by: Some(vec![author]),
                ..of_session(state, author).await?
            };
            behind.add(as_held(made_in, change.created_at));
        }
    }
    if behind.sessions.is_empty() && matches!(schedule.creator, ScheduleCreator::Agent { .. }) {
        behind.whole = false;
    }
    Ok(behind)
}

/// The work behind `schedule`, for a recovery bundle to carry: every record
/// it was worked out from stays behind with the gateway that exports it.
pub(crate) async fn exported(
    state: &AppState,
    schedule: &Schedule,
) -> Result<Option<serde_json::Value>, GatewayError> {
    let behind = of_schedule(state, schedule).await?;
    Ok((behind != Behind::NOTHING).then(|| serde_json::json!(behind)))
}

/// Keep with an imported schedule the work behind it as `exported`, naming
/// each session by the one the import made of it. One the bundle lacks keeps
/// its old id, and counts as a deleted one does.
pub(crate) async fn keep_imported(
    state: &AppState,
    schedule_id: Uuid,
    exported: serde_json::Value,
    sessions: &std::collections::HashMap<Uuid, Uuid>,
) -> Result<(), GatewayError> {
    let mut behind = read(exported);
    let named = |id: &mut Uuid| *id = sessions.get(id).copied().unwrap_or(*id);
    behind.sessions.iter_mut().for_each(named);
    behind.requested_by.iter_mut().flatten().for_each(named);
    for holder in behind.held_by.iter_mut().flatten() {
        named(&mut holder.session);
    }
    keep(state, None, "schedule", schedule_id, &behind).await
}

/// Keep `behind` with the thing `entity_kind` and `entity_id` name, filed
/// under `session_id` where the record is of no use once that session is
/// gone. The person's own work is not recorded.
pub(crate) async fn keep(
    state: &AppState,
    session_id: Option<Uuid>,
    entity_kind: &str,
    entity_id: Uuid,
    behind: &Behind,
) -> Result<(), GatewayError> {
    if *behind == Behind::NOTHING {
        return Ok(());
    }
    let metadata = serde_json::to_value(behind)
        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    let event = record(session_id, entity_kind, entity_id, behind, metadata);
    state.storage.create_audit_event(event).await?;
    Ok(())
}

fn record(
    session_id: Option<Uuid>,
    entity_kind: &str,
    entity_id: Uuid,
    behind: &Behind,
    metadata: serde_json::Value,
) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id,
        entity_kind: entity_kind.to_owned(),
        entity_id: entity_id.to_string(),
        event_kind: EVENT_KIND.to_owned(),
        summary: format!(
            "Started by the work of {} session{}",
            behind.sessions.len(),
            if behind.sessions.len() == 1 { "" } else { "s" }
        ),
        metadata,
    }
}

/// The key, in the record a run keeps, of the sessions that hold the script
/// it runs. They hold the run's workers and led to nothing, so they are kept
/// apart from the work behind the run.
const SCRIPT_HELD_BY: &str = "script_held_by";

/// What a run keeps of how it was started: the work behind it, and the
/// lineage its workers' sessions have above them where a session dispatched
/// it, and what holds the script it runs.
pub(crate) struct Dispatch {
    behind: Behind,
    started_in: Option<session_lineage::StartedIn>,
    script_held_by: Vec<HeldBy>,
}

impl Dispatch {
    /// Read while the turn or reply control that dispatches is running.
    pub(crate) async fn from_session(
        state: &AppState,
        session_id: Uuid,
        asker: Option<Asker>,
    ) -> Result<Self, GatewayError> {
        Ok(Self {
            behind: of_request(state, session_id, asker).await?,
            started_in: Some(session_lineage::StartedIn::beneath(state, session_id).await?),
            script_held_by: Vec::new(),
        })
    }

    /// Of a run no session dispatches itself: the person's own, or one a
    /// script composes.
    pub(crate) const FROM_NO_SESSION: Self = Self {
        behind: Behind::NOTHING,
        started_in: None,
        script_held_by: Vec::new(),
    };

    /// Of a run whose script is held by `holders`.
    pub(crate) fn of_script(self, holders: Vec<HeldBy>) -> Self {
        Self {
            script_held_by: holders,
            ..self
        }
    }

    /// The event that keeps it with the run, which the run is recorded with.
    /// It is filed under no session, since the run outlasts the one that
    /// dispatched it. `None` where there is nothing to keep.
    pub(crate) fn record(&self) -> Option<NewAuditEvent> {
        if self.started_in.is_none() && self.script_held_by.is_empty() {
            return None;
        }
        let mut metadata = serde_json::json!(self.behind);
        if let Some(started_in) = &self.started_in {
            metadata[session_lineage::STARTED_IN] = serde_json::json!(started_in);
        }
        if !self.script_held_by.is_empty() {
            metadata[SCRIPT_HELD_BY] = serde_json::json!(self.script_held_by);
        }
        // The store gives the event the id of the run it records.
        Some(record(
            None,
            "workflow_run",
            Uuid::nil(),
            &self.behind,
            metadata,
        ))
    }
}

/// The lineage above the workers of a chain's first run, as the run keeps
/// it. `None` for one nothing was kept with.
pub(crate) async fn run_started_in(
    state: &AppState,
    run_id: Uuid,
) -> Result<Option<session_lineage::StartedIn>, GatewayError> {
    Ok(kept_events(state, "workflow_run", run_id)
        .await?
        .iter()
        .find_map(|event| session_lineage::StartedIn::read(&event.metadata)))
}

/// Everything kept with the thing `entity_kind` and `entity_id` name.
pub(crate) async fn kept(
    state: &AppState,
    entity_kind: &str,
    entity_id: Uuid,
) -> Result<Option<Behind>, GatewayError> {
    Ok(kept_events(state, entity_kind, entity_id)
        .await?
        .into_iter()
        .map(|event| read(event.metadata))
        .reduce(|mut all, one| {
            all.add(one);
            all
        }))
}

async fn kept_events(
    state: &AppState,
    entity_kind: &str,
    entity_id: Uuid,
) -> Result<Vec<AuditEvent>, GatewayError> {
    Ok(state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some(entity_kind.into()),
            entity_id: Some(entity_id.to_string()),
            event_kind: Some(EVENT_KIND.into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?)
}

fn read(metadata: serde_json::Value) -> Behind {
    serde_json::from_value(metadata).unwrap_or(Behind {
        whole: false,
        ..Behind::NOTHING
    })
}

/// The session an agent called from, and what in it made the call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AskedIn {
    pub session_id: Uuid,
    pub asker: Option<Asker>,
}

#[cfg(test)]
impl AskedIn {
    /// Called from `session_id`, by nothing in particular.
    pub(crate) fn session(session_id: Uuid) -> Self {
        Self {
            session_id,
            asker: None,
        }
    }
}

/// The record that keeps, for an agent calling from `asked_in`, its work with
/// a schedule it is making, changing or setting going again. A change to a
/// schedule is written with it, in one transaction: no firing of the schedule
/// finds it missing, and a change that is refused, or whose caller goes away
/// first, leaves none. What can be read of who set the schedule going earlier
/// is kept with it.
pub(crate) async fn for_schedule(
    state: &AppState,
    schedule_id: Uuid,
    asked_in: Option<AskedIn>,
) -> Result<Option<NewAuditEvent>, GatewayError> {
    let Some(AskedIn { session_id, asker }) = asked_in else {
        return Ok(None);
    };
    let mut behind = of_request(state, session_id, asker).await?;
    if let Some(schedule) = state.storage.get_schedule(schedule_id).await? {
        behind.add(of_schedule(state, &schedule).await?);
    }
    let metadata = serde_json::to_value(&behind)
        .map_err(|error| GatewayError::RuntimeError(error.to_string()))?;
    Ok(Some(record(
        None,
        "schedule",
        schedule_id,
        &behind,
        metadata,
    )))
}

/// Keep with a run a test wrote straight to the store what starting it from
/// its session would.
#[cfg(test)]
pub(crate) async fn keep_as_dispatched(state: &AppState, run: &WorkflowRunRecord) {
    if let Some(session_id) = run.dispatching_session_id {
        let event = Dispatch::from_session(state, session_id, None)
            .await
            .expect("its work")
            .record()
            .expect("there is work to keep");
        state
            .storage
            .create_audit_event(NewAuditEvent {
                entity_id: run.id.to_string(),
                ..event
            })
            .await
            .expect("the record is kept");
    }
}

#[cfg(test)]
mod tests;
