//! Taking work up again once something it left with the person is settled, or
//! a helper it sent off has ended.
//!
//! A turn that asks the person for a login, or for a yes that nothing waits
//! for, ends without it. The word of their answer is then queued as a message
//! from Swage, and the agent goes on from that. Its reply belongs where the
//! reply of the turn that asked went: to the chat a message came from, or to
//! where a schedule sends its output, beside the conversation itself.
//!
//! Work a conversation handed on, to a helper or to a workflow's worker, ends
//! with the task it was given. What such work asked for is taken up by the
//! conversation that handed it on, in the turn's own branch.
//!
//! A helper's result starts its conversation again in the same way, as the
//! turn that sent the helper would have gone on.
//!
//! A turn the person stopped stays stopped. What it asked for is settled
//! without starting it again, and what already goes on from it stops with it.

use swage_core::{GatewayError, StorageError};
use swage_storage::turn_input_account::QueuedInputSource;
use swage_storage::{
    AuditEventFilter, MessageOrigin, NewAuditEvent, NewQueuedTurnInput, PendingChannelOrigin,
    QueuedTurnOptions, ResumedScheduleRouting, SessionOrigin, Storage, TURN_STOP_REQUESTED, Thread,
    ThreadState, ThreadStore, Turn,
};
use uuid::Uuid;

use crate::channel_gateway::ReplyDestination;
use crate::state::AppState;
use crate::turn::Limits;

/// The event kind that records that a turn goes on although work it had taken up
/// was stopped: an agent working for the turn stopped it.
const WENT_ON_WITHOUT: &str = "went_on_without_stopped_work";

/// As deep as a worker's helper of a worker goes. A longer chain is a fault in
/// the stored origins.
const MOST_HANDINGS_ON: usize = 16;

/// What goes on with the turn `turn_id`, which admitted `sources`: the Stops
/// that end it, and the schedules it answers. Work it was let go on without
/// ([`stop_what_follows`]) no longer ends it.
pub(crate) async fn carried_by(
    storage: &dyn Storage,
    turn_id: Uuid,
    sources: &[QueuedInputSource],
) -> Result<QueuedTurnOptions, StorageError> {
    if !QueuedTurnOptions::carried_on(sources).continues_work() {
        return Ok(QueuedTurnOptions::default());
    }
    let without: Vec<Uuid> = storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("turn".into()),
            entity_id: Some(turn_id.to_string()),
            event_kind: Some(WENT_ON_WITHOUT.into()),
            limit: usize::MAX,
            ..Default::default()
        })
        .await?
        .iter()
        .filter_map(|event| event.metadata["work"].as_str()?.parse().ok())
        .collect();
    let mut carried = QueuedTurnOptions::default();
    for options in sources
        .iter()
        .filter_map(|source| source.queue.as_ref()?.turn_options.as_ref())
    {
        if without.iter().any(|work| options.goes_on_from(*work)) {
            carried.add_work(&QueuedTurnOptions {
                resume_schedules: options.resume_schedules.clone(),
                resume_schedule_routing: options.resume_schedule_routing.clone(),
                ..Default::default()
            });
        } else {
            carried.add_work(options);
        }
    }
    Ok(carried)
}

/// The conversation that takes up again what work in `session_id` asked for:
/// the nearest one that goes on after its turn has ended.
pub(crate) async fn conversation_of(
    state: &AppState,
    session_id: Uuid,
) -> Result<Uuid, GatewayError> {
    let mut current = session_id;
    for _ in 0..MOST_HANDINGS_ON {
        let Some(session) = state.storage.get_session(current).await? else {
            break;
        };
        if !matches!(
            session.origin,
            SessionOrigin::Delegation { .. } | SessionOrigin::WorkflowWorker { .. }
        ) {
            break;
        }
        match crate::session_lineage::parent_session(state, &session.origin).await? {
            Some(above) if state.storage.get_session(above).await?.is_some() => current = above,
            _ => break,
        }
    }
    Ok(current)
}

/// The schedules whose runs `asked_in`, a turn of `conversation` or of work it
/// handed on, belongs to. Clearing a schedule's history forgets which runs
/// were whose, so whatever is to be taken up later notes them as it asks.
pub(crate) async fn schedules_of(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<Vec<Uuid>, GatewayError> {
    if asked_in.is_none() {
        return Ok(Vec::new());
    }
    let Some(place) = asking_place(state, conversation, asked_in).await? else {
        return Ok(Vec::new());
    };
    match place.turn {
        Some(turn) => schedules_of_turn(state, turn.id).await,
        None => Ok(Vec::new()),
    }
}

/// The authorised schedule delivery routing for `asked_in`, captured from its
/// runs and any resumed schedule work carried on that turn.
pub(crate) async fn schedule_routing_of(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<Vec<ResumedScheduleRouting>, GatewayError> {
    if asked_in.is_none() {
        return Ok(Vec::new());
    }
    let Some(place) = asking_place(state, conversation, asked_in).await? else {
        return Ok(Vec::new());
    };
    let mut routing = place.options.resume_schedule_routing;
    if let Some(turn) = place.turn {
        for entry in schedule_routing_of_turn(state, turn.id).await? {
            if !routing.contains(&entry) {
                routing.push(entry);
            }
        }
    }
    Ok(routing)
}

// A drained batch names every run on the batch turn until settlement moves
// refused runs away. Only the admitted inputs can have asked for a login.
async fn schedules_of_turn(state: &AppState, turn_id: Uuid) -> Result<Vec<Uuid>, GatewayError> {
    let sources = state.storage.admitted_queued_sources(turn_id).await?;
    let mut schedules = Vec::new();
    for run in state.storage.schedule_runs_of_turn(turn_id).await? {
        if sources.as_ref().is_none_or(|sources| {
            sources
                .iter()
                .any(|input| input.schedule_run_id == Some(run.id))
        }) {
            schedules.push(run.schedule_id);
        }
    }
    for source in sources.into_iter().flatten() {
        if let Some(options) = source.queue.and_then(|queue| queue.turn_options) {
            schedules.extend(options.resume_schedules);
        }
    }
    schedules.sort_unstable();
    schedules.dedup();
    Ok(schedules)
}

/// Whether `turn_id` goes on with a schedule's work, as after a question it
/// left was answered. Its reply is then the schedule's one answer.
pub(crate) async fn goes_on_for_a_schedule(
    state: &AppState,
    turn_id: Uuid,
) -> Result<bool, GatewayError> {
    let sources = state.storage.admitted_queued_sources(turn_id).await?;
    let carried = QueuedTurnOptions::carried_on(&sources.unwrap_or_default());
    Ok(!carried.resume_schedules.is_empty())
}

async fn schedule_routing_of_turn(
    state: &AppState,
    turn_id: Uuid,
) -> Result<Vec<ResumedScheduleRouting>, GatewayError> {
    let sources = state.storage.admitted_queued_sources(turn_id).await?;
    let mut routing = Vec::new();
    for run in state.storage.schedule_runs_of_turn(turn_id).await? {
        if sources.as_ref().is_none_or(|sources| {
            sources
                .iter()
                .any(|input| input.schedule_run_id == Some(run.id))
        }) {
            let entry = ResumedScheduleRouting {
                schedule_id: run.schedule_id,
                delivery_routing: run.delivery_routing,
            };
            if !routing.contains(&entry) {
                routing.push(entry);
            }
        }
    }
    for source in sources.into_iter().flatten() {
        if let Some(options) = source.queue.and_then(|queue| queue.turn_options) {
            for entry in options.resume_schedule_routing {
                if !routing.contains(&entry) {
                    routing.push(entry);
                }
            }
        }
    }
    Ok(routing)
}

pub(crate) async fn stopped(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<bool, GatewayError> {
    Ok(asking_place(state, conversation, asked_in).await?.is_none())
}

/// The answer to something work left with the person, for that work to go on
/// from.
pub(crate) struct Answered<'a> {
    /// What was answered, by its kind and its id in the record. They identify
    /// this answer through retries, including a retry after its turn.
    pub(crate) kind: &'static str,
    pub(crate) id: Uuid,
    /// The turn that asked.
    pub(crate) asked_in: Option<Uuid>,
    /// The schedules the work was done for.
    pub(crate) schedules: &'a [Uuid],
    /// Authorised delivery routing captured when the scheduled work began.
    /// `None` only when carried from a release that did not snapshot routing.
    pub(crate) schedule_routing: Option<&'a [ResumedScheduleRouting]>,
    /// The chats the question was put in. They hear the reply too, unless the
    /// work was a schedule's, whose own destinations have it.
    pub(crate) asked_at: Vec<PendingChannelOrigin>,
    /// What the agent is told.
    pub(crate) word: &'a str,
}

/// Start the conversation again in the branch that asked.
pub(crate) async fn take_up(
    state: &AppState,
    conversation: Uuid,
    answered: Answered<'_>,
) -> Result<(), GatewayError> {
    let Answered {
        kind,
        id,
        asked_in,
        schedules,
        schedule_routing,
        asked_at,
        word,
    } = answered;
    let Some(mut going_on) =
        going_on(state, conversation, asked_in, schedules, schedule_routing).await?
    else {
        return Ok(());
    };
    if going_on.options.resume_schedules.is_empty() {
        let chats: Vec<_> = asked_at.into_iter().map(ReplyDestination::linked).collect();
        for target in crate::channel_gateway::stored_destinations(&chats)? {
            if !going_on.delivery_targets.contains(&target) {
                going_on.delivery_targets.push(target);
            }
        }
    }
    let receipt = NewAuditEvent {
        id: format!("answer-queued-{id}"),
        session_id: Some(conversation),
        entity_kind: kind.into(),
        entity_id: id.to_string(),
        event_kind: "answer_queued".into(),
        summary: "Queued the word of the person's answer".into(),
        metadata: serde_json::json!({ "turn_id": asked_in, "queued_id": id }),
    };
    let input = going_on.input(conversation, MessageOrigin::Platform, word.to_owned());
    let found_holding = state.turn_ownership.session(conversation).holder().await;
    let state = state.clone();
    tokio::spawn(async move {
        crate::turn_queue::queue_arrival(
            &state,
            conversation,
            found_holding,
            state.storage.enqueue_turn_input_once(id, input, receipt),
        )
        .await
    })
    .await
    .map_err(|error| {
        GatewayError::RuntimeError(format!("queueing the answer failed: {error}"))
    })??;
    Ok(())
}

/// How work goes on from an earlier turn: in which branch, under which Stops
/// and limits, whether a person attends it and who hears the reply.
struct GoingOn {
    thread: Thread,
    options: QueuedTurnOptions,
    attended: bool,
    delivery_targets: Vec<serde_json::Value>,
    limits: Limits,
}

impl GoingOn {
    fn input(
        self,
        conversation: Uuid,
        origin: MessageOrigin,
        content: String,
    ) -> NewQueuedTurnInput {
        NewQueuedTurnInput {
            session_id: conversation,
            thread_id: self.thread.id,
            origin,
            content,
            attended: self.attended,
            turn_options: Some(self.options),
            delivery_targets: self.delivery_targets,
            own_turn: false,
            client_id: None,
            requested_model: None,
            skill_names: Vec::new(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: Vec::new(),
            limits_handed_on: self.limits.stored(),
        }
    }
}

/// `None` where the work was stopped or its record is gone.
async fn going_on(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
    schedules: &[Uuid],
    schedule_routing: Option<&[ResumedScheduleRouting]>,
) -> Result<Option<GoingOn>, GatewayError> {
    let Some(AskingPlace {
        thread,
        turn,
        mut options,
    }) = asking_place(state, conversation, asked_in).await?
    else {
        return Ok(None);
    };
    options.resume_schedules.extend_from_slice(schedules);
    if let Some(entries) = schedule_routing {
        for entry in entries {
            if !options.resume_schedule_routing.contains(entry) {
                options.resume_schedule_routing.push(entry.clone());
            }
        }
    }
    let limits = limits_of(state, turn.as_ref(), schedules).await?;
    let (attended, delivery_targets) = match turn {
        Some(turn) => {
            options
                .resume_schedules
                .extend(schedules_of_turn(state, turn.id).await?);
            for entry in schedule_routing_of_turn(state, turn.id).await? {
                if !options.resume_schedule_routing.contains(&entry) {
                    options.resume_schedule_routing.push(entry);
                }
            }
            asked_from(state, &turn).await?
        }
        None => (
            schedules.is_empty()
                && state
                    .storage
                    .get_session(conversation)
                    .await?
                    .is_some_and(|session| crate::turn::is_person_conversation(&session.origin)),
            Vec::new(),
        ),
    };
    options.resume_schedules.sort_unstable();
    options.resume_schedules.dedup();
    Ok(Some(GoingOn {
        thread,
        options,
        attended,
        delivery_targets,
        limits,
    }))
}

/// The input with which `conversation` takes up `result`, that of a helper
/// `sent_by` sent off: `None` where that turn's work was stopped.
pub(crate) async fn with_helper_result(
    state: &AppState,
    conversation: Uuid,
    sent_by: Uuid,
    result: String,
) -> Result<Option<NewQueuedTurnInput>, GatewayError> {
    // The main thread did not send for it, so an abandoned branch keeps its
    // own helpers' results.
    let storage = state.storage.as_ref();
    let Some(sender) = storage.get_turn(sent_by).await? else {
        return Ok(None);
    };
    let sent_from = ThreadStore::get(storage, sender.thread_id).await?;
    if sent_from.is_none_or(|thread| thread.state == ThreadState::Abandoned) {
        return Ok(None);
    }
    let Some(mut going_on) = going_on(state, conversation, Some(sent_by), &[], None).await? else {
        return Ok(None);
    };
    // One helper can lead to the next for as long as the work takes. A turn
    // that has ended can no longer be stopped, so only the last is kept.
    let mut behind = Vec::new();
    for id in std::mem::take(&mut going_on.options.resume_turns) {
        if id == sent_by
            || state
                .storage
                .get_turn(id)
                .await?
                .is_some_and(|turn| !turn.state.is_terminal())
        {
            behind.push(id);
        }
    }
    going_on.options.resume_turns = behind;
    going_on.options.delivered = true;
    Ok(Some(going_on.input(
        conversation,
        MessageOrigin::Delegation,
        result,
    )))
}

/// The thread of `conversation` that the work which asked in `asked_in` is in:
/// the main one where that cannot be told, or where the work was stopped.
pub(crate) async fn thread_of(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<Thread, GatewayError> {
    if let Some(place) = asking_place(state, conversation, asked_in).await? {
        return Ok(place.thread);
    }
    let storage = state.storage.as_ref();
    crate::thread_selection::resolve_thread_for_session(storage, conversation, None).await
}

struct AskingPlace {
    thread: Thread,
    turn: Option<Turn>,
    options: QueuedTurnOptions,
}

/// A missing link in a known chain cannot be treated as an answer to a
/// conversation that never had an asking turn.
async fn asking_place(
    state: &AppState,
    conversation: Uuid,
    asked_in: Option<Uuid>,
) -> Result<Option<AskingPlace>, GatewayError> {
    let storage = state.storage.as_ref();
    let mut options = QueuedTurnOptions::default();
    let Some(mut id) = asked_in else {
        if storage.get_session(conversation).await?.is_none() {
            return Ok(None);
        }
        return Ok(Some(AskingPlace {
            thread: crate::thread_selection::resolve_thread_for_session(
                storage,
                conversation,
                None,
            )
            .await?,
            turn: None,
            options,
        }));
    };
    // A workflow goes on when the reply that started it is stopped, and what it
    // asks for with it, so only the turns below one can end this.
    let mut left_running = false;
    for _ in 0..MOST_HANDINGS_ON {
        let Some(turn) = storage.get_turn(id).await? else {
            return Ok(None);
        };
        let Some(thread) = ThreadStore::get(storage, turn.thread_id).await? else {
            return Ok(None);
        };
        let mut carried = match storage.admitted_queued_sources(id).await? {
            Some(sources) => carried_by(storage, id, &sources).await?,
            None => QueuedTurnOptions::default(),
        };
        if left_running {
            carried.resume_turns.clear();
            carried.resume_runs.clear();
        } else {
            if state
                .turn_ownership
                .session(thread.session_id)
                .is_stopping(id)
                .await
            {
                return Ok(None);
            }
            options.resume_turns.push(id);
        }
        // A turn that itself took work up again stops with that work too.
        options.add_work(&carried);
        let Some(session) = storage.get_session(thread.session_id).await? else {
            return Ok(None);
        };
        let mut dispatch = None;
        if let SessionOrigin::WorkflowWorker { run_id } = session.origin {
            let mut next = Some(run_id);
            while let Some(run_id) = next {
                let Some(run) = storage.get_workflow_run(run_id).await? else {
                    return Ok(None);
                };
                options.resume_runs.push(run_id);
                if let Some(session_id) = run.dispatching_session_id {
                    dispatch = Some((session_id, run.created_at));
                    break;
                }
                next = run.parent_run_id;
            }
        }
        if thread.session_id == conversation {
            if storage.work_stopped(&options).await? {
                return Ok(None);
            }
            let thread = if thread.state == ThreadState::Abandoned {
                crate::thread_selection::resolve_thread_for_session(storage, conversation, None)
                    .await?
            } else {
                thread
            };
            return Ok(Some(AskingPlace {
                thread,
                turn: Some(turn),
                options,
            }));
        }
        if let Some(parent) = turn.parent_turn_id {
            id = parent;
            continue;
        }
        // A workflow records its dispatching conversation and start time.
        let Some((session_id, started)) = dispatch else {
            return Ok(None);
        };
        let mut latest: Option<Turn> = None;
        for thread in storage.list_by_session(session_id).await? {
            for candidate in storage.list_turns_by_thread(thread.id).await? {
                if candidate.created_at <= started
                    && latest
                        .as_ref()
                        .is_none_or(|last| last.created_at < candidate.created_at)
                {
                    latest = Some(candidate);
                }
            }
        }
        let Some(parent) = latest else {
            return Ok(None);
        };
        id = parent.id;
        left_running = true;
    }
    Ok(None)
}

/// Why the questions of a turn were left unanswered when the work it went on
/// from was stopped.
const WORK_STOPPED: &str = "the work this went on from was stopped";

/// Whether `turn_id` was last stopped for the work it went on from, and not by
/// a Stop of its own conversation.
pub(crate) async fn stopped_with_its_work(
    state: &AppState,
    turn_id: Uuid,
) -> Result<bool, StorageError> {
    let stops = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("turn".into()),
            entity_id: Some(turn_id.to_string()),
            event_kind: Some(TURN_STOP_REQUESTED.into()),
            limit: 1,
            ..Default::default()
        })
        .await?;
    Ok(stops
        .first()
        .is_some_and(|stop| stop.summary == WORK_STOPPED))
}

/// End `turn_id`, which is yet to admit the answer it runs on, as stopped if
/// the work that answer goes on from has been. Says whether it did.
pub(crate) async fn end_if_stopped(
    state: &AppState,
    conversation: Uuid,
    turn_id: Uuid,
) -> Result<bool, GatewayError> {
    let mut options = QueuedTurnOptions::default();
    for account in state.storage.turn_input_accounts(turn_id).await? {
        if let Some(carried) = account.source.queue.and_then(|queue| queue.turn_options) {
            options.add_work(&carried);
        }
    }
    let asked_in = options.resume_turns.first().copied();
    if !state.storage.work_stopped(&options).await?
        && !stopped(state, conversation, asked_in).await?
    {
        return Ok(false);
    }
    // Refused before the Stop, which would otherwise put it back in the queue.
    state
        .storage
        .settle_queued_input(turn_id, swage_storage::QueuedInputAdmission::Refused)
        .await?;
    crate::turn::stop_turn(state, conversation, Some(turn_id), WORK_STOPPED.into()).await;
    Ok(true)
}

/// Stop what goes on from `work`, a turn or a workflow run that has just been
/// stopped: an answer still waiting leaves its queue, and a turn already
/// running on one is stopped. The turn of `asked_by`, the conversation of an
/// agent that stopped the work itself, goes on, and so do those that handed
/// that agent its work.
pub(crate) async fn stop_what_follows(state: &AppState, work: Uuid, asked_by: Option<Uuid>) {
    if let Err(error) = crate::turn_queue::drop_stopped_continuations(state).await {
        // The queue leaves it out when it is next taken from.
        tracing::warn!(%work, %error, "an answer to stopped work could not be taken from its queue");
    }
    let stopping_it = match asked_by {
        Some(session_id) => handed_on_from(state, session_id).await,
        None => Vec::new(),
    };
    for held in state.turn_ownership.held().await {
        let sources = match state.storage.turn_input_accounts(held.turn_id).await {
            Ok(accounts) => accounts.into_iter().map(|account| account.source),
            Err(error) => {
                tracing::warn!(%work, turn_id = %held.turn_id, %error, "could not tell what a running turn goes on from");
                continue;
            }
        };
        let goes_on = sources
            .filter_map(|source| source.queue?.turn_options)
            .any(|options| options.goes_on_from(work));
        if goes_on && stopping_it.contains(&held.session_id) {
            let went_on = NewAuditEvent {
                id: format!("turn-went-on-{}", Uuid::new_v4()),
                session_id: Some(held.session_id),
                entity_kind: "turn".into(),
                entity_id: held.turn_id.to_string(),
                event_kind: WENT_ON_WITHOUT.into(),
                summary: "Went on without work that an agent of its own stopped".into(),
                metadata: serde_json::json!({ "work": work, "stopped_by_session": asked_by }),
            };
            if let Err(error) = state.storage.create_audit_event(went_on).await {
                tracing::warn!(%work, turn_id = %held.turn_id, %error, "could not record that a turn goes on without the work it stopped");
            }
        } else if goes_on {
            crate::turn::stop_turn(
                state,
                held.session_id,
                Some(held.turn_id),
                WORK_STOPPED.into(),
            )
            .await;
        }
    }
}

/// `session_id` and the conversations whose work it was handed.
async fn handed_on_from(state: &AppState, session_id: Uuid) -> Vec<Uuid> {
    let mut sessions = vec![session_id];
    let mut current = session_id;
    while sessions.len() <= MOST_HANDINGS_ON {
        let above = async {
            match state.storage.get_session(current).await? {
                Some(session)
                    if matches!(
                        session.origin,
                        SessionOrigin::Delegation { .. } | SessionOrigin::WorkflowWorker { .. }
                    ) =>
                {
                    crate::session_lineage::parent_session(state, &session.origin).await
                }
                _ => Ok(None),
            }
        };
        match above.await {
            Ok(Some(above)) => {
                sessions.push(above);
                current = above;
            }
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(%session_id, %error, "could not tell which conversations handed on this work");
                break;
            }
        }
    }
    sessions
}

/// Carry the original work to the new turn before its permissions are resolved.
pub(crate) async fn keep_limits(
    state: &AppState,
    conversation: Uuid,
    turn: Uuid,
    options: &QueuedTurnOptions,
) -> Result<(), GatewayError> {
    use crate::work_behind::{Behind, TURN, keep, kept};
    let mut behind = Behind::NOTHING;
    for id in &options.resume_turns {
        if let Some(work) = kept(state, TURN, *id).await? {
            behind.add(work);
        }
    }
    for id in &options.resume_runs {
        if let Some(work) = kept(state, "workflow_run", *id).await? {
            behind.add(work);
        }
    }
    keep(state, Some(conversation), TURN, turn, &behind).await
}

/// The limits that the work an answer goes on with came with: those of `turn`,
/// or of the schedules whose script asked outside any turn.
async fn limits_of(
    state: &AppState,
    turn: Option<&Turn>,
    schedules: &[Uuid],
) -> Result<Limits, GatewayError> {
    if let Some(turn) = turn {
        return Limits::from_stored(turn.attribution.limits_handed_on.as_ref());
    }
    let mut limits = Limits::NONE;
    for id in schedules {
        if let Some(schedule) = state.storage.get_schedule(*id).await? {
            let of_this_one = crate::question::for_schedule::limits_now(state, &schedule).await?;
            limits = limits.within(of_this_one.for_schedule(schedule.id));
        }
    }
    Ok(limits)
}

/// Whether a person attended the turn, and where its reply went: as the
/// inputs it admitted had it, since a message refused at admission had no
/// part in the turn. Where a schedule sends its output is left to the
/// schedule, which says so when the reply is sent.
async fn asked_from(
    state: &AppState,
    turn: &Turn,
) -> Result<(bool, Vec<serde_json::Value>), GatewayError> {
    let Some(sources) = state.storage.admitted_queued_sources(turn.id).await? else {
        return Ok((
            turn.attribution.attended,
            turn.attribution.delivery_targets.clone(),
        ));
    };
    let attended = sources.iter().any(|source| source.attended);
    let mut targets = Vec::new();
    let mut messages = Vec::new();
    for source in sources {
        if source.schedule_run_id.is_none() {
            targets.extend(source.delivery_targets);
        }
        messages.extend(source.channel_message_ids);
    }
    let chats: Vec<_> = crate::channel_gateway::chats_answered(state, &messages)
        .await?
        .into_iter()
        .map(ReplyDestination::linked)
        .collect();
    targets.extend(crate::channel_gateway::stored_destinations(&chats)?);
    let mut unique = Vec::new();
    for target in targets {
        if !unique.contains(&target) {
            unique.push(target);
        }
    }
    Ok((attended, unique))
}

#[cfg(test)]
mod tests;
