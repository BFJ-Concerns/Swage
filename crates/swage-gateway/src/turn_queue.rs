//! Messages that arrive while a session's turn is running.
//!
//! A person's message is never refused for arriving mid-turn: it is
//! accepted, held durably in delivery order, shown as queued to every open
//! view, and becomes input when the running turn ends, unless a request in
//! that turn first takes it as a correction. Consecutive messages
//! for the same thread and model choice share a turn. Each is recorded as
//! its own message with the origin it arrived with. Stop alone leaves the
//! queue standing. Interrupt and send puts its own turn first and resumes
//! delivery. A gateway restart drains any queue
//! it finds once the orphaned turns are settled. One queue serves every
//! entry point; the HTTP and WebSocket person paths enqueue here, and a
//! channel's or a schedule's brief joins the same queue through the same
//! function.
//!
//! Placed here because the queue is a session-level fact between turns: the
//! coordinator owns a turn; this module owns what waits for the next one.

use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_protocol::client::conversation::QueuedMessageView;
use swage_protocol::client::websocket::ServerEvent;
use swage_storage::model::{MessageOrigin, NewQueuedTurnInput, QueuedTurnInput};
use swage_storage::{Turn, TurnState};

use crate::service::{message_view, pending_turn_state};
use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::turn::{TurnAttendance, TurnInput, attachment_records, message_attachments};

pub(crate) type TurnEventDeliveries =
    std::collections::HashMap<Uuid, Arc<Mutex<Option<SessionEventDelivery>>>>;

/// Settlement of the task carrying a turn's events into session listeners.
/// Finishing closes its receiver to further sends and delivers its buffered events.
pub(crate) struct SessionEventDelivery {
    finish: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl SessionEventDelivery {
    pub(crate) async fn finish(self) -> Result<(), GatewayError> {
        self.finish.cancel();
        self.task.await.map_err(|error| {
            GatewayError::WebSocketError(format!("session event delivery failed: {error}"))
        })
    }
}

/// The wire view of a queued message.
pub fn queued_message_view(queued: &QueuedTurnInput) -> Result<QueuedMessageView, GatewayError> {
    Ok(QueuedMessageView {
        interrupt_turn_id: queued
            .turn_options
            .as_ref()
            .and_then(|o| o.interrupt_turn_id),
        steer_turn_id: queued
            .turn_options
            .as_ref()
            .and_then(|options| options.steer_turn_id),
        id: queued.id,
        thread_id: queued.thread_id,
        client_id: queued.client_id,
        origin: queued.origin,
        content: queued.content.clone(),
        attachments: message_attachments(&queued.attachments)?,
        queued_at: queued.created_at,
    })
}

pub(crate) enum QueueAttendance {
    Attended,
    /// A background input can share a turn with an attended input.
    UnattendedUnlessBatched,
}

/// Accept a person's message that cannot start a turn of its own — a turn
/// holds the session (`found_holding`), or messages already wait — hold it
/// durably and tell every open view it is queued. A model chosen with the
/// message, which must be a catalogue key, is the model its turn runs on.
/// Returns the queued view; the caller answers its client with it.
pub async fn queue_input(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    input: TurnInput,
    found_holding: Option<Uuid>,
) -> Result<QueuedMessageView, GatewayError> {
    let requested_model = input.model_choice.clone();
    let options = input.retry_of.map(|id| swage_storage::QueuedTurnOptions {
        retry_of: Some(id),
        ..Default::default()
    });
    queue_input_with_options(
        state,
        session_id,
        thread_id,
        input,
        requested_model,
        options,
        QueueAttendance::Attended,
        found_holding,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn queue_input_with_options(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    input: TurnInput,
    requested_model: Option<String>,
    turn_options: Option<swage_storage::QueuedTurnOptions>,
    attendance: QueueAttendance,
    found_holding: Option<Uuid>,
) -> Result<QueuedMessageView, GatewayError> {
    queue_input_with_attribution(
        state,
        session_id,
        thread_id,
        input,
        requested_model,
        turn_options,
        None,
        Vec::new(),
        attendance,
        Vec::new(),
        found_holding,
        crate::turn::Limits::NONE,
    )
    .await
}

/// Join the shared queue with durable automation or inbox attribution, and
/// with the limits the turn the message becomes is held to.
/// `found_holding` is the turn the caller found holding the session when it
/// chose to queue, if any (`queue_arrival`). The row's commit and
/// its announcement run on a task of their own, so a caller whose request
/// is dropped once the row is committed still leaves it announced and its
/// drain started.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn queue_input_with_attribution(
    state: &AppState,
    session_id: Uuid,
    thread_id: Uuid,
    input: TurnInput,
    requested_model: Option<String>,
    turn_options: Option<swage_storage::QueuedTurnOptions>,
    schedule_run_id: Option<Uuid>,
    channel_message_ids: Vec<Uuid>,
    attendance: QueueAttendance,
    delivery_targets: Vec<crate::channel_gateway::ReplyDestination>,
    found_holding: Option<Uuid>,
    limits: crate::turn::Limits,
) -> Result<QueuedMessageView, GatewayError> {
    let input = NewQueuedTurnInput {
        requested_model,
        turn_options,
        delivery_targets: crate::channel_gateway::stored_destinations(&delivery_targets)?,
        attended: matches!(attendance, QueueAttendance::Attended),
        own_turn: false,
        client_id: input.client_id,
        skill_names: input.skill_names,
        session_id,
        thread_id,
        origin: input.origin,
        content: input.text,
        attachments: attachment_records(&input.attachments),
        schedule_run_id,
        channel_message_ids,
        limits_handed_on: limits.stored(),
    };
    let state = state.clone();
    tokio::spawn(async move {
        if let Some(target) = input
            .turn_options
            .as_ref()
            .and_then(|o| o.interrupt_turn_id)
        {
            return interrupt_and_send(&state, target, input).await;
        }
        queue_arrival(
            &state,
            session_id,
            found_holding,
            state.storage.enqueue_turn_inputs(vec![input]),
        )
        .await?
        .pop()
        .ok_or_else(|| GatewayError::ValidationError("enqueue returned no input".into()))
    })
    .await
    .map_err(|error| GatewayError::RuntimeError(format!("queueing the message failed: {error}")))?
}

/// The session slot covers the queue write as well as Stop. As in a drain,
/// take it before the arrivals lock. Only this turn's release can hand on
/// the reservation, after its cancellation and final events have settled.
async fn interrupt_and_send(
    state: &AppState,
    target: Uuid,
    input: NewQueuedTurnInput,
) -> Result<QueuedMessageView, GatewayError> {
    let session_id = input.session_id;
    let reserve = async {
        let _arrival = state.queue_arrivals.lock().await;
        if state
            .turn_shutdown_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(GatewayError::ValidationError(
                "Swage is shutting down. Your message was not sent.".into(),
            ));
        }
        let queued = state.storage.enqueue_turn_input(input).await?;
        let view = queued_message_view(&queued)?;
        announce_queued(state, session_id, &view).await;
        Ok(view)
    };
    let mut helpers = Vec::new();
    let mut interrupted_at = chrono::Utc::now();
    let view = state
        .turn_ownership
        .session(session_id)
        .interrupt(target, reserve, async |id| {
            let at = chrono::Utc::now();
            interrupted_at = at;
            if !crate::turn::record_turn_stop_once(
                state,
                id,
                crate::turn::STOPPED_BY_PERSON,
                at,
                false,
            )
            .await
            {
                crate::turn::keep_recording_turn_stop(
                    state,
                    id,
                    crate::turn::STOPPED_BY_PERSON.into(),
                    at,
                    false,
                );
            }
            // Before the turn ends, which would record them as cut off.
            helpers = state.active_helpers.stop_with_turn(id);
        })
        .await?;
    for helper in &helpers {
        let _ = crate::turn::stop_helper_turn(
            state,
            helper,
            crate::turn::STOPPED_BY_PERSON.into(),
            interrupted_at,
        )
        .await;
    }
    if !helpers.is_empty() {
        crate::turn::announce_active_helpers(state, session_id);
    }
    crate::resumption::stop_what_follows(state, target, None).await;
    Ok(view)
}

/// Commit and announce an arrival before the drain can take it. A
/// running turn's hand-off will claim the queue if the arrival cannot.
pub(crate) async fn queue_arrival(
    state: &AppState,
    session_id: Uuid,
    found_holding: Option<Uuid>,
    persist: impl std::future::Future<Output = Result<Vec<QueuedTurnInput>, swage_core::StorageError>>,
) -> Result<Vec<QueuedMessageView>, GatewayError> {
    let arrival = state.queue_arrivals.lock().await;
    let queued = persist.await?;
    if queued.is_empty() {
        return Ok(Vec::new());
    }
    let wakes_after_stop = queued
        .iter()
        .filter(|item| item.origin != MessageOrigin::Delegation)
        .map(|item| item.created_at)
        .max();
    let views = publish_queued_inputs(state, session_id, &queued).await?;
    drop(arrival);
    if let Some(claim) = state
        .turn_ownership
        .session(session_id)
        .claim_arrival_at(found_holding, wakes_after_stop)
        .await
    {
        spawn_drain_claimed(state.clone(), session_id, claim);
    }
    Ok(views)
}

pub(crate) async fn publish_queued_inputs(
    state: &AppState,
    session_id: Uuid,
    queued: &[QueuedTurnInput],
) -> Result<Vec<QueuedMessageView>, GatewayError> {
    let mut views = Vec::with_capacity(queued.len());
    for queued in queued {
        let view = queued_message_view(queued)?;
        announce_queued(state, session_id, &view).await;
        views.push(view);
    }
    Ok(views)
}

async fn announce_queued(state: &AppState, session_id: Uuid, view: &QueuedMessageView) {
    state
        .send_to_session(
            session_id,
            &ServerEvent::MessageQueued {
                session_id,
                queued: view.clone(),
            },
        )
        .await;
}

/// Whether messages wait in the session's queue. Queued messages reach the
/// session's next turn in delivery order, so while any stand — left by a Stop,
/// or not yet drained — the store registers no turn of a new input's own
/// (`create_attributed_turn`): that input queues behind them, and the drain
/// its queueing starts runs consecutive messages for the same thread as one
/// turn.
pub async fn has_queued_input(state: &AppState, session_id: Uuid) -> Result<bool, GatewayError> {
    Ok(!state
        .storage
        .list_queued_turn_inputs(session_id)
        .await?
        .is_empty())
}

/// Whether a turn's ending hands the session to its queue. A completed or
/// failed turn does; a cancelled one does not — stopping a turn leaves the
/// queue standing for the person to look at.
pub fn drains_queue_after(turn_state: TurnState) -> bool {
    !matches!(turn_state, TurnState::Interrupted | TurnState::Cancelled)
}

/// Something that reads a turn's events beside the views open on its
/// session. It is given each event before those views are, its opening and
/// what is said once the turn has handed on excepted.
pub(crate) struct TurnEventReader {
    events: mpsc::UnboundedSender<ServerEvent>,
    subscription: Arc<Mutex<SubscriptionState>>,
}

impl TurnEventReader {
    /// Read the events `subscription` takes, on `events`.
    pub(crate) fn new(
        events: mpsc::UnboundedSender<ServerEvent>,
        subscription: Arc<Mutex<SubscriptionState>>,
    ) -> Self {
        Self {
            events,
            subscription,
        }
    }

    async fn read(&self, event: &ServerEvent) {
        let mut event = event.clone();
        if self
            .subscription
            .lock()
            .await
            .prepare_for_delivery(&mut event)
        {
            let _ = self.events.send(event);
        }
    }
}

/// Open `turn_id` on the views of its session with `opening`, and return the
/// channel its events go into. They reach every view open on the session —
/// those open when the turn starts and those that connect, or reconnect,
/// while it runs, which are sent the turn from its opening. The coordinator
/// calls this for every turn it runs, whatever started it, so nothing that
/// starts a turn has to.
pub(crate) async fn deliver_turn_to_session(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    opening: ServerEvent,
    reader: Option<TurnEventReader>,
) -> mpsc::UnboundedSender<ServerEvent> {
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    relay_turn_to_session(state, session_id, turn_id, opening, events_rx, reader).await;
    events_tx
}

/// As [`deliver_turn_to_session`], for a turn whose events already go into a
/// channel. The turn's release waits for the events already sent to enter
/// the session's listeners, so whatever the session does next reaches them
/// after the turn's own ending.
pub(crate) async fn relay_turn_to_session(
    state: &AppState,
    session_id: Uuid,
    turn_id: Uuid,
    opening: ServerEvent,
    mut events_rx: mpsc::UnboundedReceiver<ServerEvent>,
    reader: Option<TurnEventReader>,
) {
    state.turn_followers.relay(turn_id, &opening);
    state.send_to_session(session_id, &opening).await;
    let relay_state = state.clone();
    let finish = tokio_util::sync::CancellationToken::new();
    let relay_finish = finish.clone();
    let task = tokio::spawn(async move {
        let relay = async |event: ServerEvent| {
            if let Some(reader) = &reader {
                reader.read(&event).await;
            }
            relay_state.turn_followers.relay(turn_id, &event);
            relay_state.send_to_session(session_id, &event).await;
        };
        loop {
            tokio::select! {
                _ = relay_finish.cancelled() => {
                    events_rx.close();
                    while let Some(event) = events_rx.recv().await {
                        relay(event).await;
                    }
                    break;
                }
                event = events_rx.recv() => match event {
                    Some(event) => relay(event).await,
                    None => break,
                },
            }
        }
        relay_state.finish_turn_events(session_id, turn_id).await;
    });
    state.turn_event_deliveries.lock().await.insert(
        turn_id,
        Arc::new(Mutex::new(Some(SessionEventDelivery { finish, task }))),
    );
}

/// Run the queue's drain on its own task, if no turn holds the session; a
/// running turn's hand-off drains it instead.
pub fn spawn_drain(state: AppState, session_id: Uuid) {
    tokio::spawn(async move {
        let claim = state.turn_ownership.session(session_id).claim().await;
        report_drain(session_id, drain_claimed(&state, claim).await);
    });
}

/// Run the queue's drain on its own task under `claim`, already taken.
fn spawn_drain_claimed(
    state: AppState,
    session_id: Uuid,
    claim: crate::turn::ownership::TurnClaim,
) {
    tokio::spawn(async move {
        report_drain(session_id, drain_claimed(&state, Some(claim)).await);
    });
}

/// Run the queue's drain on its own task once a turn has handed its
/// session on, so the ending turn's own path is not held open by the next
/// turn. The drain claims the session only if nothing has since.
pub(crate) fn spawn_drain_after(
    state: AppState,
    permission: crate::turn::ownership::DrainPermission,
) {
    let session_id = permission.session_id();
    tokio::spawn(async move {
        let claim = permission.claim().await;
        report_drain(session_id, drain_claimed(&state, claim).await);
    });
}

fn report_drain(session_id: Uuid, drained: Result<Option<Uuid>, GatewayError>) {
    match drained {
        Ok(Some(turn_id)) => {
            tracing::info!(%session_id, %turn_id, "queued messages ran as the next turn")
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%session_id, %error, "turn queue drain failed"),
    }
}

/// Claim the session, then take the first group of compatible inputs
/// (QueuedTurnInput::shares_turn_with). The store creates the turn, records
/// each message with its origin and removes the group in one transaction.
/// The rows stay out of the model's history until the turn admits them: the
/// same attachment checks and inbound hooks a direct message passes.
/// `None` when nothing was queued or a turn is already running (the queue
/// waits for that turn's end, whose hand-off drains it).
pub async fn drain_queue(state: &AppState, session_id: Uuid) -> Result<Option<Uuid>, GatewayError> {
    let claim = state.turn_ownership.session(session_id).claim().await;
    Box::pin(drain_claimed(state, claim)).await
}

/// Drain under `claim`, the session's reservation; `None` when another
/// turn holds the session. The claim covers the durable take, so a queued
/// row is never removed for a turn that may not run.
async fn drain_claimed(
    state: &AppState,
    claim: Option<crate::turn::ownership::TurnClaim>,
) -> Result<Option<Uuid>, GatewayError> {
    let Some(claim) = claim else {
        return Ok(None);
    };
    // Shutdown reads the turns holding sessions after raising its flag; a
    // drain that claims afterwards would start a turn it never stops.
    if state
        .turn_shutdown_started
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Ok(None);
    }
    let session_id = claim.session_id();
    let mut delay = tokio::time::Duration::from_millis(100);
    let drained = loop {
        let arrivals = state.queue_arrivals.lock().await;
        if state
            .turn_shutdown_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(None);
        }
        let drained = async {
            let Some(session) = state.storage.get_session(session_id).await? else {
                return Ok(None);
            };
            drop_stopped_continuations(state).await?;
            state
                .storage
                .drain_queued_turn_inputs_before_shutdown(
                    session_id,
                    &session.agent_id,
                    Some(state.turn_shutdown_started.as_ref()),
                )
                .await
        }
        .await;
        drop(arrivals);
        match drained {
            Ok(Some(drained)) => break drained,
            Ok(None) => return Ok(None),
            Err(error) => {
                tracing::warn!(%session_id, %error, "queue take failed, retrying");
                tokio::select! {
                    () = state.queue_takes_stopped.cancelled() => return Ok(None),
                    () = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(tokio::time::Duration::from_secs(5));
            }
        }
    };
    // Held until the chats behind the messages have been told how it went.
    let _sending = state.sends.token();
    // Read while the conversation and its chats' links are sure to be here:
    // one deleted under the turn takes both with it. Try unreadable
    // addresses once more when the turn ends.
    let destinations = reply_destinations(state, session_id, &drained.inputs).await;
    let batch = Box::new(drained);
    let turn = batch.turn.clone();
    let attended = batch.attended;
    let request_origin = batch
        .messages
        .first()
        .map(|message| message.origin)
        .unwrap_or(MessageOrigin::User);
    let thread_id = turn.thread_id;
    let turn_id = turn.id;
    let request = batch.inputs.first();
    let requested_model = request.and_then(|input| input.requested_model.clone());
    let turn_options = request.and_then(|input| input.turn_options.clone());
    let resume_from = turn_options
        .as_ref()
        .and_then(|options| options.resume_turns.first().copied());
    let (output_schema, compaction_focus, retry_of) = match turn_options {
        Some(options) => (
            options.output_schema,
            options.compaction_focus,
            options.retry_of,
        ),
        None => (None, None, None),
    };

    let mut owner = claim.start(turn_id, tokio_util::sync::CancellationToken::new());
    let settlement = owner.observe_settlement();
    // The store has taken the inputs, so nothing may fail between here and the
    // coordinator, which settles a turn that cannot start. What a queued turn
    // needs set up first is done there (`keep_origins`).
    //
    // The recorded rows hold the attachments the turn's history is
    // rebuilt from, and the turn admits each row's against its provider.
    let input = TurnInput {
        client_id: None,
        retry_of,
        instructions: None,
        text: turn.user_input.clone().unwrap_or_default(),
        resume_from,
        attachments: Vec::new(),
        origin: request_origin,
        reply_request: None,
        step_failure_plan: None,
        held_turn_end: None,
        model_choice: None,
        model_from: crate::turn::ModelFrom::Session,
        // Each admitted row's own skills are read from its account.
        skill_names: Vec::new(),
    };
    let result = Box::pin(crate::turn::process_turn_with_composition_and_focus(
        state,
        session_id,
        Some(thread_id),
        input,
        None,
        output_schema,
        None,
        None,
        crate::turn::TurnAuthority::Drained { owner, batch },
        // Person-facing inputs make the whole batch attended; a batch of
        // channel and schedule inputs keeps their unattended execution.
        if attended {
            TurnAttendance::Attended
        } else {
            TurnAttendance::Unattended
        },
        Default::default(),
        None,
        compaction_focus,
        requested_model,
        None,
        None,
        None,
        true,
    ))
    .await;
    // The coordinator can return while hand-off retries a failed ending.
    // Keep schedule accounting and channel delivery behind that hand-off.
    let settled = match settlement.await {
        Ok(settled) => settled,
        Err(_) => {
            result?;
            return Err(GatewayError::RuntimeError(format!(
                "queued turn {turn_id} lost its owner before settlement"
            )));
        }
    };
    let Some(settled) = settled else {
        if state.storage.get_session(session_id).await?.is_some() {
            // An independent request stopped during admission keeps its ID in
            // the queue. Its provisional turn has no deliveries to settle.
            return Ok(None);
        }
        let mut targets = Vec::new();
        for (_, of_input) in destinations {
            for target in of_input.replied {
                crate::channel_gateway::push_unique_target(&mut targets, target);
            }
        }
        crate::channel_gateway::deliver_to_targets(
            state,
            None,
            // The turn went with its conversation, so no record can name it.
            crate::channel_gateway::DeliveryAttribution::default(),
            &targets,
            &crate::channel_gateway::reply::Reply::conversation_deleted().text,
        )
        .await?;
        return Ok(None);
    };
    let accounts = settled_inputs(state, turn.id).await?;
    let delivered = settle_inputs(state, session_id, &settled, accounts, Some(destinations)).await;
    // A Stop of the conversation leaves its queue standing. This turn ended
    // with work stopped elsewhere, so what waits behind it goes on.
    if settled.state == TurnState::Cancelled
        && crate::resumption::stopped_with_its_work(state, settled.id).await?
    {
        spawn_drain(state.clone(), session_id);
    }
    result?;
    delivered?;
    Ok(Some(turn.id))
}

pub(crate) async fn settle_inputs(
    state: &AppState,
    session_id: Uuid,
    settled: &Turn,
    accounts: Vec<swage_storage::turn_input_account::TurnInputAccount>,
    mut destinations: Option<Vec<(Uuid, crate::channel_gateway::ReplyTargets)>>,
) -> Result<(), GatewayError> {
    let mut delivery_error = None;
    // Each input is settled against the turn admission recorded for it: one
    // refused took a failed turn of its own — or, the last of a batch none of
    // which passed, the batch's — while the rest ran as this one. Its
    // schedule run ends on that turn, its inbox rows are attributed to it,
    // and its destinations are sent what came of that turn.
    let mut to_tell: Vec<(Turn, crate::channel_gateway::ReplyTargets)> = Vec::new();
    for account in accounts {
        let mut input = account.source;
        if account.outcome == swage_storage::turn_input_account::InputOutcome::Requeued {
            continue;
        }
        // Startup has already returned a crashed turn's unprocessed inbox
        // messages to the queue. The new turn alone answers those.
        if destinations.is_none() && !input.channel_message_ids.is_empty() {
            input.channel_message_ids = state
                .storage
                .channel_messages(&input.channel_message_ids)
                .await?
                .into_iter()
                .filter(|row| {
                    row.turn_id == Some(settled.id) || row.turn_id == Some(account.turn_id)
                })
                .map(|row| row.id)
                .collect();
        }
        let earlier = destinations.as_mut().and_then(|known| {
            known
                .iter_mut()
                .find(|(queued_id, _)| *queued_id == input.queued_id)
                .map(|(_, targets)| std::mem::take(targets))
        });
        let targets = match earlier {
            Some(known) if !crate::channel_gateway::goes_on(&input) && !known.unresolved => known,
            _ => targets_for_input(state, session_id, input.clone()).await,
        };
        if account.turn_id != settled.id
            && !input.channel_message_ids.is_empty()
            && let Err(error) = state
                .storage
                .present_channel_messages_on(account.turn_id, &input.channel_message_ids)
                .await
        {
            delivery_error.get_or_insert(error.into());
        }
        let ended_on = if account.turn_id == settled.id {
            settled.clone()
        } else {
            match state.storage.get_turn(account.turn_id).await? {
                Some(turn) => turn,
                None => settled.clone(),
            }
        };
        let told = match to_tell.iter().position(|(turn, _)| turn.id == ended_on.id) {
            Some(index) => &mut to_tell[index].1,
            None => &mut to_tell.push_mut((ended_on.clone(), Default::default())).1,
        };
        told.unresolved |= targets.unresolved;
        for target in targets.replied {
            crate::channel_gateway::push_unique_target(&mut told.replied, target);
        }
        for (schedule_id, target) in targets.output {
            if !told.output.iter().any(|(_, existing)| existing == &target) {
                told.output.push((schedule_id, target));
            }
        }
        for reason in targets.withheld_output {
            if !told.withheld_output.contains(&reason) {
                told.withheld_output.push(reason);
            }
        }
        if destinations.is_none() {
            // Schedule startup recovery owns those runs.
            continue;
        }
        let Some(run_id) = input.schedule_run_id else {
            continue;
        };
        if ended_on.id != settled.id
            && let Err(error) = state
                .storage
                .update_schedule_run(
                    run_id,
                    swage_storage::ScheduleRunUpdate {
                        turn_id: Some(ended_on.id),
                        ..Default::default()
                    },
                )
                .await
        {
            delivery_error.get_or_insert(error.into());
        }
        if let Err(error) = crate::schedule::settle_queued_run(state, run_id, &ended_on).await {
            delivery_error.get_or_insert(error);
        }
    }
    crate::channel_gateway::answer_batch(state, session_id, settled.id, to_tell).await?;
    delivery_error.map_or(Ok(()), Err)
}

/// The queue has already given up its inputs and the turn has ended.
/// Retry the read alone, before any delivery, so that a transient failure
/// cannot strand its schedules or replay the work.
async fn settled_inputs(
    state: &AppState,
    turn_id: Uuid,
) -> Result<Vec<swage_storage::turn_input_account::TurnInputAccount>, GatewayError> {
    let mut delay = tokio::time::Duration::from_millis(100);
    loop {
        match state.storage.turn_input_accounts(turn_id).await {
            Ok(inputs) => return Ok(inputs),
            Err(error) => {
                tracing::warn!(%turn_id, %error, "retrying the read of a settled turn's inputs");
                tokio::select! {
                    () = state.queue_takes_stopped.cancelled() => return Err(error.into()),
                    () = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(tokio::time::Duration::from_secs(5));
            }
        }
    }
}

/// Where each queued input's reply goes, as it stands before its turn runs.
async fn reply_destinations(
    state: &AppState,
    session_id: Uuid,
    inputs: &[QueuedTurnInput],
) -> Vec<(Uuid, crate::channel_gateway::ReplyTargets)> {
    let mut destinations = Vec::new();
    for input in inputs {
        destinations.push((
            input.id,
            targets_for_input(state, session_id, input.into()).await,
        ));
    }
    destinations
}

async fn targets_for_input(
    state: &AppState,
    session_id: Uuid,
    input: swage_storage::turn_input_account::QueuedInputSource,
) -> crate::channel_gateway::ReplyTargets {
    crate::channel_gateway::reply_targets(state, session_id, input)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%session_id, %error, "could not read a reply destination");
            crate::channel_gateway::ReplyTargets {
                unresolved: true,
                ..Default::default()
            }
        })
}

/// Take out of the queues what would go on with work the person has stopped,
/// and out of the views that show it waiting. A helper's result among it is
/// shown where its conversation now keeps it.
pub(crate) async fn drop_stopped_continuations(
    state: &AppState,
) -> Result<(), swage_core::StorageError> {
    let mut dropped: std::collections::BTreeMap<Uuid, Vec<Uuid>> = Default::default();
    let mut kept = Vec::new();
    for taken in state.storage.take_stopped_continuations().await? {
        dropped
            .entry(taken.session_id)
            .or_default()
            .push(taken.queued_id);
        kept.extend(taken.kept.map(|message| (taken.session_id, message)));
    }
    for (session_id, message_ids) in dropped {
        state
            .send_to_session(
                session_id,
                &ServerEvent::MessagesRemoved {
                    session_id,
                    message_ids,
                },
            )
            .await;
    }
    for (session_id, message) in kept {
        crate::service::announce_kept_result(state, session_id, message).await;
    }
    Ok(())
}

/// Tell the session's views that each recorded row has replaced the queued
/// input it came from. Said before the turn opens on them.
pub(crate) async fn announce_taken(
    state: &AppState,
    session_id: Uuid,
    batch: &swage_storage::DrainedTurnQueue,
) -> Result<(), GatewayError> {
    for (recorded, input) in batch.messages.iter().zip(&batch.inputs) {
        let mut message = message_view(recorded.clone(), pending_turn_state(), Vec::new())?;
        if recorded.origin == MessageOrigin::Delegation && recorded.delivered {
            message.helper_result =
                Some(swage_protocol::client::conversation::HelperResultDelivery::StartedTurn);
        }
        state
            .send_to_session(
                session_id,
                &ServerEvent::QueuedMessageSent {
                    session_id,
                    queued_id: input.id,
                    message,
                },
            )
            .await;
    }
    Ok(())
}

/// Keep with the queued turn what each of its inputs came from, before the
/// turn is admitted under it: the work behind a schedule's firing, that an
/// answer goes on from, and that behind a message another agent sent.
pub(crate) async fn keep_origins(
    state: &AppState,
    session_id: Uuid,
    batch: &swage_storage::DrainedTurnQueue,
) -> Result<(), GatewayError> {
    let keep = async |behind: &crate::work_behind::Behind| {
        crate::work_behind::keep(
            state,
            Some(session_id),
            crate::work_behind::TURN,
            batch.turn.id,
            behind,
        )
        .await
    };
    for run_id in &batch.schedule_run_ids {
        if let Some(behind) = crate::work_behind::kept(state, "schedule_run", *run_id).await? {
            keep(&behind).await?;
        }
    }
    for input in &batch.inputs {
        if let Some(options) = &input.turn_options {
            crate::resumption::keep_limits(state, session_id, batch.turn.id, options).await?;
        }
        if input.origin == MessageOrigin::Delegation {
            keep(
                &crate::work_behind::of_continued_turn(
                    state,
                    batch.turn.thread_id,
                    input.created_at,
                )
                .await?,
            )
            .await?;
        }
    }
    Ok(())
}

/// After a restart: every session with a queue and no live turn runs its
/// queue, once the orphaned turns have been settled. One the person stopped
/// waits for their next message, as it did before.
pub async fn drain_queues_at_startup(state: &AppState) -> Result<usize, GatewayError> {
    let sessions = state.storage.sessions_with_queue_to_run().await?;
    let count = sessions.len();
    for session_id in sessions {
        spawn_drain(state.clone(), session_id);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use swage_core::{FinishReason, Role, StreamChunk};
    use swage_storage::MessageOrigin;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_support::make_state_with_session;
    use crate::thread_selection::resolve_thread_for_session;
    use swage_protocol::client::conversation::TurnState as TurnStateView;

    fn reply(text: &str) -> Vec<StreamChunk> {
        vec![
            StreamChunk::Delta {
                content: text.into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]
    }

    async fn queued_tool_call_prompts(schedule: bool, person: bool) {
        use crate::test_support::make_state_with_approval_gated_echo;
        use swage_storage::model::NewChannelInboundMessage;

        let (mut state, _) = make_state_with_approval_gated_echo(vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "queued-echo".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text": "granted call"}),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            reply("Executed."),
        ])
        .await;
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("queue.db");
        let storage = Arc::new(swage_storage::sqlite::SqliteStorage::open(&database).unwrap());
        let topic = swage_storage::store::TopicStore::general_scope(storage.as_ref())
            .await
            .unwrap();
        let session_id = swage_storage::store::SessionStore::create_session(
            storage.as_ref(),
            swage_storage::fixtures::new_session(topic.id),
        )
        .await
        .unwrap()
        .id;
        swage_storage::store::ThreadStore::create(
            storage.as_ref(),
            swage_storage::model::NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        state.storage = storage.clone();
        state.topic_store = storage;
        state.config_root = root.path().to_path_buf();
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let busy =
            crate::automated_turn::create_placeholder_turn(&state, session_id, "gateway", "busy")
                .await
                .unwrap();
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        if schedule {
            use swage_protocol::client::schedule::{
                CreateScheduleRequest, ScheduleCreator, ScheduleSpec, SessionPolicy,
            };
            let schedule = crate::schedule::create_schedule(
                &state,
                CreateScheduleRequest {
                    message: "schedule brief".into(),
                    spec: ScheduleSpec::Interval {
                        every: "every 5 seconds".into(),
                    },
                    session: SessionPolicy::Continuation { session_id },
                    routing: None,
                    gate: None,
                    script: None,
                },
                ScheduleCreator::User,
            )
            .await
            .unwrap();
            crate::schedule::trigger_schedule(&state, schedule.id)
                .await
                .unwrap();
        } else {
            state
                .storage
                .ingest_channel_inbound(
                    vec![NewChannelInboundMessage {
                        integration: "dev_dm".into(),
                        account: "bot".into(),
                        conversation: "chat".into(),
                        external_id: "one".into(),
                        sender: "person".into(),
                        content: "channel message".into(),
                        ..Default::default()
                    }],
                    "dev_dm",
                    "bot",
                    "cursor",
                )
                .await
                .unwrap();
            state
                .storage
                .upsert_channel_link(swage_storage::model::NewChannelLink {
                    integration: "dev_dm".into(),
                    account: "bot".into(),
                    conversation: "chat".into(),
                    topic_id: topic.id,
                    agent_id: "gateway".into(),
                    session_id: Some(session_id),
                    home_target: None,
                })
                .await
                .unwrap();
            crate::channel_gateway::drain_channel_queue_checked(&state)
                .await
                .unwrap();
        }
        if person {
            queue_input(
                &state,
                session_id,
                thread.id,
                TurnInput::text("person message"),
                None,
            )
            .await
            .unwrap();
        }
        state
            .storage
            .update_turn_state(busy, TurnState::Completed)
            .await
            .unwrap();
        state.vacate_session(session_id).await;
        // Replace both handles with a reopened store: attendance must survive
        // storage closure, rather than depending on the enqueue's task.
        let reopened = Arc::new(swage_storage::sqlite::SqliteStorage::open(&database).unwrap());
        state.storage = reopened.clone();
        state.topic_store = reopened;
        let held_attendance = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap()
            .iter()
            .map(|input| input.attended)
            .collect::<Vec<_>>();
        let drain_state = state.clone();
        let task = tokio::spawn(async move { drain_queue(&drain_state, session_id).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !task.is_finished() && state.storage.list_all_pending().await.unwrap().is_empty()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("queued tool turn must reach execution or approval");
        let approvals = state.storage.list_approvals().await.unwrap();
        // Only an attended turn waits for its answer.
        for approval in approvals.iter().filter(|_| person) {
            state
                .approval_channels
                .lock()
                .unwrap()
                .remove(&approval.id)
                .unwrap()
                .send(swage_agent::approval::ApprovalDecision {
                    alternative: None,
                    decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                    scope: swage_agent::approval::AnswerScope::Once,
                    reason: None,
                })
                .unwrap();
        }
        let turn_id = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .unwrap();
        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
        let calls = state
            .storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .unwrap();
        let outcomes: Vec<_> = calls.iter().map(|call| call.status.as_deref()).collect();
        assert_eq!(
            serde_json::json!([
                held_attendance,
                approvals.len(),
                turn.state,
                turn.assistant_response,
                outcomes
            ]),
            serde_json::json!([
                if person {
                    vec![false, true]
                } else {
                    vec![false]
                },
                1,
                "completed",
                "Executed.",
                [if person { "success" } else { "waiting" }]
            ]),
            "queued source attendance must survive reopening; any attended input makes the batch attended, otherwise the question is left and the turn goes on"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_schedule_leaves_the_question_for_a_gated_call() {
        queued_tool_call_prompts(true, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_channel_leaves_the_question_for_a_gated_call() {
        queued_tool_call_prompts(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mixed_queue_is_attended_when_any_input_is_a_persons() {
        queued_tool_call_prompts(true, true).await;
        queued_tool_call_prompts(false, true).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn messages_arriving_mid_turn_queue_in_order_and_run_as_the_next_turn() {
        let root = tempfile::tempdir().unwrap();
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            reply("Both answered."),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_path_buf()),
        )
        .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (listener, mut session_events) = mpsc::unbounded_channel::<ServerEvent>();
        state.listen_to_session(session_id, listener).await;

        // A turn is running: the session holds its guard.
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;

        let first = queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("first thought"),
            None,
        )
        .await
        .expect("queued");
        let second = queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("and another").with_origin(MessageOrigin::Schedule),
            None,
        )
        .await
        .expect("queued");
        assert_eq!(first.origin, MessageOrigin::User);
        assert_eq!(second.origin, MessageOrigin::Schedule);

        // Both are visible as queued, in arrival order, and were announced.
        let listed = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|q| q.content.as_str())
                .collect::<Vec<_>>(),
            vec!["first thought", "and another"]
        );
        let queued_events = std::iter::from_fn(|| session_events.try_recv().ok())
            .filter(|event| matches!(event, ServerEvent::MessageQueued { .. }))
            .count();
        assert_eq!(queued_events, 2);
        // Nothing ran: the guard is still held.
        assert!(
            state
                .storage
                .list_messages_by_thread(thread.id)
                .await
                .unwrap()
                .is_empty()
        );

        // The running turn ends: the queue runs as one turn.
        state.vacate_session(session_id).await;
        let turn_id = drain_queue(&state, session_id)
            .await
            .expect("drain")
            .expect("a turn ran");

        let messages = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap();
        let recorded: Vec<(&str, MessageOrigin, Role)> = messages
            .iter()
            .map(|m| (m.content.as_str(), m.origin, m.role))
            .collect();
        assert_eq!(
            recorded,
            vec![
                ("first thought", MessageOrigin::User, Role::User),
                ("and another", MessageOrigin::Schedule, Role::User),
                ("Both answered.", MessageOrigin::Assistant, Role::Assistant),
            ],
            "each queued message is its own row with its origin, then the reply"
        );
        assert!(messages[..2].iter().all(|m| m.turn_id == Some(turn_id)));
        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Completed);
        assert_eq!(
            turn.user_input.as_deref(),
            Some("first thought\n\nand another")
        );
        assert!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .is_empty(),
            "the queue is empty once its turn has started"
        );

        // Open views learned of each recorded row and of the queue emptying,
        // and the turn's own events reached the session channel.
        let later: Vec<ServerEvent> =
            std::iter::from_fn(|| session_events.try_recv().ok()).collect();
        assert_eq!(
            later
                .iter()
                .filter(|e| matches!(e, ServerEvent::QueuedMessageSent { session_id: s, .. } if *s == session_id))
                .count(),
            2
        );
        assert!(later.iter().any(|e| matches!(e, ServerEvent::QueueDrained { session_id: s, turn_id: t, .. } if *s == session_id && *t == turn_id)));
        let session_event_kinds: Vec<&'static str> = later
            .into_iter()
            .map(|event| match event {
                ServerEvent::Token { .. } => "token",
                ServerEvent::TurnComplete { .. } => "turn_complete",
                _ => "other",
            })
            .collect();
        assert!(session_event_kinds.contains(&"token"));
        assert!(session_event_kinds.contains(&"turn_complete"));

        // Nothing left to drain.
        assert!(drain_queue(&state, session_id).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_consecutive_drain_waits_for_the_previous_turns_session_delivery() {
        let root = tempfile::tempdir().unwrap();
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_path_buf()),
        )
        .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (chunks, receiver) = mpsc::channel(10);
        let (later_chunks, later_receiver) = mpsc::channel(2);
        for chunk in reply("second reply") {
            later_chunks.try_send(chunk).unwrap();
        }
        drop(later_chunks);
        *state.runtime_provider.write().unwrap() = Arc::new(crate::fixtures::ChannelProvider::new(
            "mock-model",
            vec![receiver, later_receiver],
        ));
        let mut broadcasts = state.broadcast.subscribe();
        let (listener, mut events) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, listener).await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("first queued"),
            None,
        )
        .await
        .unwrap();
        state.vacate_session(session_id).await;
        let draining = state.clone();
        let trace = swage_agent::fixtures::TraceRecorder::default();
        let first =
            tokio::spawn(trace.capture(async move { drain_queue(&draining, session_id).await }));
        let first_turn = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::select! {
                    event = events.recv() => event.unwrap(),
                    event = broadcasts.recv() => event.unwrap(),
                }
            })
            .await
            .unwrap();
            if let ServerEvent::QueueDrained { turn_id, .. } = event {
                break turn_id;
            }
        };
        chunks
            .send(StreamChunk::Delta {
                content: "first reply".into(),
            })
            .await
            .unwrap();
        loop {
            if matches!(events.recv().await.unwrap(), ServerEvent::Token { .. }) {
                break;
            }
        }
        let second = queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("second queued"),
            None,
        )
        .await
        .unwrap();
        // Hold the real listener seam so the first turn's completion cannot enter it.
        let listeners = state.session_listeners.lock().await;
        chunks
            .send(StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            })
            .await
            .unwrap();
        drop(chunks);
        let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if state
                    .storage
                    .get_turn(first_turn)
                    .await
                    .unwrap()
                    .unwrap()
                    .state
                    == TurnState::Completed
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            settled.is_ok(),
            "the first turn must actually settle while delivery is blocked"
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if trace.messages().iter().any(|event| {
                    event.message() == Some("turn waiting to hand on")
                        && event.fields["step"] == "delivering session events"
                        && event.fields["turn_id"] == first_turn.to_string()
                        && event.fields["session_id"] == session_id.to_string()
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the journal identifies the session relay holding the completed turn");
        assert!(!first.is_finished());
        assert_eq!(
            state.turn_ownership.session(session_id).held_turn().await,
            Some(first_turn)
        );
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .iter()
                .map(|input| input.id)
                .collect::<Vec<_>>(),
            vec![second.id],
            "the next drain must not claim its input before the preceding completion is delivered"
        );
        drop(listeners);
        let ran = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("hand-off resumed")
            .unwrap()
            .unwrap();
        assert_eq!(ran, Some(first_turn));
        let mut delivered = Vec::new();
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                .await
                .unwrap()
                .unwrap();
            let done = matches!(&event, ServerEvent::TurnComplete { turn_id, .. } if *turn_id != first_turn);
            delivered.push(event);
            if done {
                break;
            }
        }
        let relevant: Vec<_> = delivered
            .iter()
            .filter_map(|event| match event {
                ServerEvent::TurnComplete { turn_id, .. } if *turn_id == first_turn => {
                    Some("first_complete")
                }
                ServerEvent::QueuedMessageSent { .. } => Some("next_row"),
                ServerEvent::QueueDrained { .. } => Some("next_drain"),
                ServerEvent::Token { .. } => Some("next_token"),
                ServerEvent::TurnComplete { .. } => Some("next_complete"),
                _ => None,
            })
            .collect();
        assert_eq!(
            relevant,
            vec![
                "first_complete",
                "next_row",
                "next_drain",
                "next_token",
                "next_complete"
            ]
        );
    }

    struct PauseFirstInbound {
        reached: tokio_util::sync::CancellationToken,
        proceed: tokio_util::sync::CancellationToken,
    }

    #[async_trait::async_trait]
    impl swage_hook::Hook for PauseFirstInbound {
        fn name(&self) -> &str {
            "pause-first-inbound"
        }
        async fn execute(&self, event: &swage_hook::HookEvent) -> swage_hook::HookOutcome {
            if matches!(event, swage_hook::HookEvent::BeforeInbound { content } if content == "first queued")
            {
                self.reached.cancel();
                self.proceed.cancelled().await;
            }
            swage_hook::HookOutcome::Continue
        }
    }

    #[tokio::test]
    async fn a_view_attached_after_a_rejected_approval_is_sent_the_running_turn_s_opening() {
        let (state, session_id) = make_state_with_session(vec![]).await;
        let turn_id = Uuid::new_v4();
        let thread_id = Uuid::new_v4();
        state
            .send_to_session(
                session_id,
                &ServerEvent::QueueDrained {
                    session_id,
                    turn_id,
                    thread_id,
                    queued_ids: vec![Uuid::new_v4()],
                    began_ms_ago: None,
                },
            )
            .await;
        state
            .send_to_session(
                session_id,
                &ServerEvent::ApprovalExpired {
                    approval_id: Uuid::new_v4(),
                    timeout_policy: "reject".into(),
                },
            )
            .await;

        let (view, mut events) = mpsc::unbounded_channel();
        state.attach_view(session_id, view, Vec::new()).await;
        assert!(matches!(
            events.try_recv(),
            Ok(ServerEvent::Attached { running_turn_id: Some(running), .. }) if running == turn_id
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(ServerEvent::TurnReplayStarted { turn_id: turn }) if turn == turn_id
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(ServerEvent::QueueDrained { turn_id: turn, thread_id: thread, .. })
                if turn == turn_id && thread == thread_id
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(ServerEvent::ApprovalExpired { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_setup_failure_waits_for_delivery_before_the_next_drain() {
        let root = tempfile::tempdir().unwrap();
        let (mut state, session_id) = crate::test_support::make_state_with_storage_and_root(
            reply("after failure"),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_path_buf()),
        )
        .await;
        let reached = CancellationToken::new();
        let proceed = CancellationToken::new();
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(Arc::new(
            PauseFirstInbound {
                reached: reached.clone(),
                proceed: proceed.clone(),
            },
        )));
        state.hook_registry = Some(Arc::new(hooks));
        // With the sandbox on, an attended setup failure would pause for a
        // degradation approval instead of failing the turn.
        state.runtime_config.write().unwrap().sandbox.enabled = false;
        state.fail_next_dispatcher_builds(1);
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (listener, mut events) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, listener).await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("first queued"),
            None,
        )
        .await
        .unwrap();
        state.vacate_session(session_id).await;
        let draining = state.clone();
        let mut first = tokio::spawn(async move { drain_queue(&draining, session_id).await });
        tokio::time::timeout(std::time::Duration::from_secs(10), reached.cancelled())
            .await
            .unwrap();
        let first_turn = loop {
            if let ServerEvent::QueueDrained { turn_id, .. } = events.recv().await.unwrap() {
                break turn_id;
            }
        };
        let (late_view, mut late_events) = mpsc::unbounded_channel();
        state.attach_view(session_id, late_view, Vec::new()).await;
        assert!(matches!(
            late_events.try_recv(),
            Ok(ServerEvent::Attached { running_turn_id: Some(running), .. }) if running == first_turn
        ));
        assert!(matches!(
            late_events.try_recv(),
            Ok(ServerEvent::TurnReplayStarted { turn_id }) if turn_id == first_turn
        ));
        assert!(matches!(
            late_events.try_recv(),
            Ok(ServerEvent::QueueDrained { turn_id, thread_id, .. })
                if turn_id == first_turn && thread_id == thread.id
        ));

        let second = queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("second queued"),
            None,
        )
        .await
        .unwrap();
        let delivery = state
            .turn_event_deliveries
            .lock()
            .await
            .get(&first_turn)
            .unwrap()
            .clone();
        let settling = delivery.lock().await.as_ref().unwrap().finish.clone();
        let listeners = state.session_listeners.lock().await;
        proceed.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if state
                    .storage
                    .get_turn(first_turn)
                    .await
                    .unwrap()
                    .unwrap()
                    .state
                    == TurnState::Failed
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut first)
                .await
                .is_err(),
            "a failed drained turn must deliver its setup error before releasing the session"
        );
        // The relay's own signal proves release has reached settlement. The
        // listener mutex keeps it there while we observe the product's guard.
        tokio::time::timeout(std::time::Duration::from_secs(10), settling.cancelled())
            .await
            .unwrap();
        assert!(
            state.session_is_occupied(session_id).await,
            "the session guard must remain held while the failed turn's relay settles"
        );
        assert!(
            drain_queue(&state, session_id).await.unwrap().is_none(),
            "an arriving drain must refuse the session while the failed relay is settling"
        );
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .iter()
                .map(|input| input.id)
                .collect::<Vec<_>>(),
            vec![second.id],
            "the next drain must leave its input queued until the setup error is delivered"
        );
        drop(listeners);
        let mut delivered = Vec::new();
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                .await
                .unwrap()
                .unwrap();
            let done = matches!(&event, ServerEvent::TurnComplete { .. });
            match event {
                ServerEvent::Error { code, .. } if code == "sandbox_unavailable" => {
                    delivered.push("setup_error")
                }
                ServerEvent::QueuedMessageSent { .. } => delivered.push("next_row"),
                ServerEvent::QueueDrained { .. } => delivered.push("next_drain"),
                ServerEvent::Token { .. } => delivered.push("next_token"),
                ServerEvent::TurnComplete { .. } => delivered.push("next_complete"),
                _ => {}
            }
            if done {
                break;
            }
        }
        assert_eq!(
            delivered,
            vec![
                "setup_error",
                "next_row",
                "next_drain",
                "next_token",
                "next_complete"
            ]
        );
        assert!(
            first.await.unwrap().is_err(),
            "the first drain must actually fail setup"
        );
    }

    /// A turn that fails before its agent runs is handed on by its owner as
    /// a completed one is, so the queue behind it runs rather than waiting
    /// for an unrelated message.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_that_fails_before_running_still_hands_the_session_to_its_queue() {
        use swage_storage::NewTurn;

        let (state, session_id) = make_state_with_session(reply("Ran after the failure.")).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let failing = state
            .storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Pending,
                user_input: Some("doomed".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let owner = state
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .unwrap()
            .start(failing.id, CancellationToken::new());
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("after you"),
            None,
        )
        .await
        .unwrap();

        crate::turn::turn_release::record_terminal_state(
            &state,
            session_id,
            failing.id,
            TurnState::Failed,
            None,
        )
        .await
        .unwrap();
        let permission = crate::turn::turn_release::hand_off(&state, owner, None)
            .await
            .expect("a failed turn hands its session to the queue");
        spawn_drain_after(state.clone(), permission);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
            if turns.iter().any(|turn| {
                turn.user_input.as_deref() == Some("after you")
                    && turn.state == TurnState::Completed
            }) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the queued message should have run as the next turn: {turns:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_queue_waits_while_a_turn_still_runs_and_a_stop_does_not_drain_it() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("later"),
            None,
        )
        .await
        .unwrap();

        assert!(
            drain_queue(&state, session_id).await.unwrap().is_none(),
            "a drain under a live turn leaves the queue to that turn's end"
        );
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .len(),
            1
        );
        // A stopped turn ends Interrupted: the queue stands.
        assert!(!drains_queue_after(TurnState::Interrupted));
        assert!(drains_queue_after(TurnState::Completed));
        assert!(drains_queue_after(TurnState::Failed));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_drains_every_queue_it_finds() {
        let (state, session_id) = make_state_with_session(reply("Caught up.")).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        state
            .storage
            .enqueue_turn_input(NewQueuedTurnInput {
                own_turn: false,
                requested_model: None,
                turn_options: None,
                skill_names: Vec::new(),
                delivery_targets: Vec::new(),
                attended: true,
                client_id: None,
                session_id,
                thread_id: thread.id,
                origin: MessageOrigin::User,
                content: "sent before the restart".into(),
                attachments: Vec::new(),
                schedule_run_id: None,
                channel_message_ids: Vec::new(),
                limits_handed_on: None,
            })
            .await
            .unwrap();

        let drained = drain_queues_at_startup(&state).await.unwrap();
        assert_eq!(drained, 1);
        // The drain runs on its own task: wait for the turn it started.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let messages = state
                .storage
                .list_messages_by_thread(thread.id)
                .await
                .unwrap();
            if messages.iter().any(|m| m.content == "Caught up.") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the queued turn did not run"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Rewrites `secret` and blocks a message that says `BLOCK`.
    struct InboundGuard;

    #[async_trait::async_trait]
    impl swage_hook::Hook for InboundGuard {
        fn name(&self) -> &str {
            "inbound-guard"
        }
        async fn execute(&self, event: &swage_hook::HookEvent) -> swage_hook::HookOutcome {
            match event {
                swage_hook::HookEvent::BeforeInbound { content } if content.contains("BLOCK") => {
                    swage_hook::HookOutcome::Block("blocked".into())
                }
                swage_hook::HookEvent::BeforeInbound { content } if content.contains("secret") => {
                    swage_hook::HookOutcome::ContinueModified(Box::new(
                        swage_hook::HookEvent::BeforeInbound {
                            content: content.replace("secret", "[redacted]"),
                        },
                    ))
                }
                _ => swage_hook::HookOutcome::Continue,
            }
        }
    }

    /// Every failed state the turns were given carried its reason as it was
    /// written: no reader found a turn failed without why.
    fn assert_every_failure_explained(storage: &crate::test_support::MockStorage) {
        for write in storage.terminal_writes() {
            assert!(
                write.state != TurnState::Failed || write.failure_message.is_some(),
                "a turn was failed before its reason was recorded"
            );
        }
    }

    /// The user text of each request the model was sent.
    fn user_texts(
        captured: &std::sync::Mutex<Vec<swage_core::CompletionRequest>>,
    ) -> Vec<Vec<String>> {
        captured
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .filter(|message| message.role() == Role::User)
                    // The turn's opening carries the time it began after
                    // what was said.
                    .map(crate::test_support::said)
                    .collect()
            })
            .collect()
    }

    /// Queue `input` behind a running turn, then let the queue run it.
    async fn queue_and_drain(
        state: &AppState,
        session_id: Uuid,
        thread_id: Uuid,
        input: TurnInput,
    ) -> Result<Option<Uuid>, GatewayError> {
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        queue_input(state, session_id, thread_id, input, None)
            .await
            .expect("queued");
        state.vacate_session(session_id).await;
        drain_queue(state, session_id).await
    }

    /// One queued message refused at admission takes a failed turn of its
    /// own with its cause; the messages queued beside it run as their turn,
    /// and each view learns what every row became.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_queued_message_does_not_take_its_neighbours_with_it() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let root = tempfile::tempdir().unwrap();
        let (provider, captured) =
            crate::test_support::CapturingMultiRoundProvider::new(vec![reply("answered")]);
        let (mut state, session_id) = crate::test_support::make_state_with_provider_and_root(
            Arc::new(provider),
            storage.clone(),
            Some(root.path().to_path_buf()),
        )
        .await;
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(Arc::new(InboundGuard)));
        state.hook_registry = Some(Arc::new(hooks));
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (listener, mut session_events) = mpsc::unbounded_channel::<ServerEvent>();
        state.listen_to_session(session_id, listener).await;
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        for input in [
            TurnInput::text("first"),
            TurnInput::text("BLOCK this"),
            TurnInput::with_attachments(
                "look at this",
                vec![swage_protocol::client::turn::MessageAttachment::ImageUrl {
                    url: "ftp://example.test/cat.png".into(),
                }],
            ),
            TurnInput::text("my secret plan"),
        ] {
            queue_input(&state, session_id, thread.id, input, None)
                .await
                .expect("queued");
        }
        state.vacate_session(session_id).await;
        let ran = drain_queue(&state, session_id)
            .await
            .expect("the admitted messages run")
            .expect("a turn ran");

        assert_eq!(
            user_texts(&captured),
            [vec!["first".to_owned(), "my [redacted] plan".to_owned()]],
            "only the admitted messages reach the model"
        );
        let users: Vec<swage_storage::Message> = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| message.role == Role::User)
            .collect();
        assert_eq!(
            users
                .iter()
                .map(|message| (message.content.as_str(), message.history))
                .collect::<Vec<_>>(),
            [
                ("first", swage_storage::MessageHistory::Replay),
                ("BLOCK this", swage_storage::MessageHistory::TranscriptOnly),
                (
                    "look at this",
                    swage_storage::MessageHistory::TranscriptOnly
                ),
                ("my [redacted] plan", swage_storage::MessageHistory::Replay),
            ]
        );
        assert_eq!(users[0].turn_id, Some(ran));
        assert_eq!(users[3].turn_id, Some(ran));
        assert_eq!(
            users[2].attachments.len(),
            1,
            "a refused message keeps its picture"
        );
        let mut causes = Vec::new();
        for refused in [&users[1], &users[2]] {
            let turn_id = refused.turn_id.expect("a refused row names its turn");
            assert_ne!(turn_id, ran, "a refused row takes a turn of its own");
            let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
            assert_eq!(turn.state, TurnState::Failed);
            causes.push(turn.failure_message.expect("a refused row's turn says why"));
        }
        assert!(causes[0].contains("blocked"), "{causes:?}");
        assert!(causes[1].contains("ftp"), "{causes:?}");
        let ran_turn = state.storage.get_turn(ran).await.unwrap().unwrap();
        assert_eq!(ran_turn.state, TurnState::Completed);

        let events: Vec<ServerEvent> =
            std::iter::from_fn(|| session_events.try_recv().ok()).collect();
        let recorded: Vec<(Uuid, String, Option<String>, Option<TurnStateView>)> = events
            .iter()
            .filter_map(|event| match event {
                ServerEvent::RequestRecorded { message, .. } => Some((
                    message.id,
                    message.content.clone(),
                    message.failure_message.clone(),
                    message.turn_state,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            recorded,
            [
                (
                    users[1].id,
                    "BLOCK this".to_owned(),
                    Some(causes[0].clone()),
                    Some(TurnStateView::Failed)
                ),
                (
                    users[2].id,
                    "look at this".to_owned(),
                    Some(causes[1].clone()),
                    Some(TurnStateView::Failed)
                ),
                (
                    users[3].id,
                    "my [redacted] plan".to_owned(),
                    None,
                    Some(TurnStateView::Pending)
                ),
            ],
            "each view learns what every row became, as stored"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                ServerEvent::Error { .. } | ServerEvent::TurnFailed { .. }
            )),
            "the turn the admitted messages ran did not fail"
        );
        assert_every_failure_explained(&storage);
        let failed: Vec<_> = state
            .storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|turn| turn.state == TurnState::Failed)
            .collect();
        assert!(
            !failed.is_empty(),
            "each refused message took a failed turn"
        );
        assert!(failed.iter().all(|turn| turn.failure_message.is_some()));
    }

    #[tokio::test]
    async fn a_queued_turn_that_loses_attendance_requires_a_deliberate_root() {
        let root = tempfile::tempdir().unwrap();
        let (provider, captured) =
            crate::test_support::CapturingMultiRoundProvider::new(vec![reply("answered")]);
        let (mut state, session_id) = crate::test_support::make_state_with_provider_and_root(
            Arc::new(provider),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(crate::test_support::relative_path_to(root.path())),
        )
        .await;
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(Arc::new(InboundGuard)));
        state.hook_registry = Some(Arc::new(hooks));
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();

        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("BLOCK this"),
            None,
        )
        .await
        .unwrap();
        queue_input_with_options(
            &state,
            session_id,
            thread.id,
            TurnInput::text("background brief").with_origin(swage_storage::MessageOrigin::Schedule),
            None,
            None,
            QueueAttendance::UnattendedUnlessBatched,
            None,
        )
        .await
        .unwrap();
        state.vacate_session(session_id).await;

        let error = drain_queue(&state, session_id)
            .await
            .expect_err("the remaining unattended input requires a deliberate root");
        assert!(
            error
                .to_string()
                .contains("unattended turn has no deliberate tool root"),
            "{error}"
        );
        assert!(user_texts(&captured).is_empty());
        let rows = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap();
        let background = rows
            .iter()
            .find(|row| row.content == "background brief")
            .unwrap();
        let turn = state
            .storage
            .get_turn(background.turn_id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(turn.state, TurnState::Failed);
        assert_eq!(
            turn.failure_message.as_deref(),
            Some(error.to_string().as_str())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_input_is_admitted_as_a_direct_message_is() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let root = tempfile::tempdir().unwrap();
        let (provider, captured) = crate::test_support::CapturingMultiRoundProvider::new(vec![
            reply("first answer"),
            reply("second answer"),
        ]);
        let (mut state, session_id) = crate::test_support::make_state_with_provider_and_root(
            Arc::new(provider),
            storage.clone(),
            Some(root.path().to_path_buf()),
        )
        .await;
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(Arc::new(InboundGuard)));
        state.hook_registry = Some(Arc::new(hooks));
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (listener, mut session_events) = mpsc::unbounded_channel::<ServerEvent>();
        state.listen_to_session(session_id, listener).await;

        // A rewrite is what the model reads and what the conversation keeps.
        let rewritten = queue_and_drain(
            &state,
            session_id,
            thread.id,
            TurnInput::text("my secret plan"),
        )
        .await
        .expect("the rewritten input runs")
        .expect("a turn ran");
        assert_eq!(
            user_texts(&captured),
            [vec!["my [redacted] plan".to_owned()]]
        );

        // A blocked input fails its turn with the cause, stays in the
        // transcript, and is not replayed.
        let blocked = queue_and_drain(&state, session_id, thread.id, TurnInput::text("BLOCK this"))
            .await
            .expect_err("the hook blocks the queued input");
        // A refused attachment fails its turn the same way, and stays with
        // its message for the person to send again.
        let refused = queue_and_drain(
            &state,
            session_id,
            thread.id,
            TurnInput::with_attachments(
                "look at this",
                vec![swage_protocol::client::turn::MessageAttachment::ImageUrl {
                    url: "ftp://example.test/cat.png".into(),
                }],
            ),
        )
        .await
        .expect_err("the attachment's scheme is refused");

        let messages = state
            .storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap();
        let users: Vec<_> = messages
            .iter()
            .filter(|message| message.role == Role::User)
            .collect();
        assert_eq!(
            users
                .iter()
                .map(|message| (message.content.as_str(), message.history))
                .collect::<Vec<_>>(),
            [
                ("my [redacted] plan", swage_storage::MessageHistory::Replay),
                ("BLOCK this", swage_storage::MessageHistory::TranscriptOnly),
                (
                    "look at this",
                    swage_storage::MessageHistory::TranscriptOnly
                ),
            ]
        );
        assert_eq!(users[0].turn_id, Some(rewritten));
        assert_eq!(users[2].attachments.len(), 1);
        for (message, error) in [(users[1], &blocked), (users[2], &refused)] {
            let turn = state
                .storage
                .get_turn(message.turn_id.unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(turn.state, TurnState::Failed);
            assert_eq!(turn.failure_message, Some(error.to_string()));
        }

        // Open views learn what each queued row became, and how each failed
        // queued turn ended, without a reload.
        let events: Vec<ServerEvent> =
            std::iter::from_fn(|| session_events.try_recv().ok()).collect();
        let recorded: Vec<(Uuid, String, Option<String>)> = events
            .iter()
            .filter_map(|event| match event {
                ServerEvent::RequestRecorded { message, .. } => Some((
                    message.id,
                    message.content.clone(),
                    message.failure_message.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            recorded,
            [
                (users[0].id, "my [redacted] plan".to_owned(), None),
                (
                    users[1].id,
                    "BLOCK this".to_owned(),
                    Some(blocked.to_string())
                ),
                (
                    users[2].id,
                    "look at this".to_owned(),
                    Some(refused.to_string())
                ),
            ]
        );
        let endings: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                ServerEvent::TurnFailed { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(endings, [blocked.to_string(), refused.to_string()]);

        crate::turn::process_person_turn(&state, session_id, None, TurnInput::text("next"))
            .await
            .expect("the next turn runs");
        assert_eq!(
            user_texts(&captured)[1],
            ["my [redacted] plan".to_owned(), "next".to_owned()],
            "refused queued input never reaches the model"
        );
        assert_every_failure_explained(&storage);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_queued_turn_ends_before_the_next_group_starts() {
        let root = tempfile::tempdir().unwrap();
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            reply("second answered"),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_path_buf()),
        )
        .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        // Two groups: a model the catalogue lacks refuses the first at
        // admission; the second asks for none and runs.
        queue_input_with_options(
            &state,
            session_id,
            thread.id,
            TurnInput::text("first"),
            Some("no-such-model".into()),
            None,
            QueueAttendance::Attended,
            None,
        )
        .await
        .unwrap();
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("second"),
            None,
        )
        .await
        .unwrap();
        let (listener, mut events) = mpsc::unbounded_channel::<ServerEvent>();
        state.listen_to_session(session_id, listener).await;
        state.vacate_session(session_id).await;

        let refused = drain_queue(&state, session_id)
            .await
            .expect_err("the first group is refused at admission");
        let mut order = Vec::new();
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                .await
                .expect("the second group runs")
                .unwrap();
            match event {
                ServerEvent::TurnFailed { message, .. } if message == refused.to_string() => {
                    order.push("first_failed")
                }
                ServerEvent::QueueDrained { .. } => order.push("drained"),
                ServerEvent::TurnComplete { .. } => {
                    order.push("completed");
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(order, ["drained", "first_failed", "drained", "completed"]);
    }

    /// Records of whose work a queued input came from are written once the
    /// store has taken the input and opened its turn. One that cannot be
    /// written ends that turn as any refused at admission, so the person sees
    /// what did not run and the next message does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_queued_turn_whose_origin_cannot_be_kept_ends_and_the_next_message_runs() {
        use swage_storage::{MessageStore, ScheduleStore, TurnQueueStore, TurnStore};
        for scheduled in [true, false] {
            let (mut state, _) = make_state_with_session(reply("next answered")).await;
            let root = tempfile::tempdir().unwrap();
            let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
            let topic = swage_storage::store::TopicStore::general_scope(storage.as_ref())
                .await
                .unwrap();
            state.storage = storage.clone();
            state.topic_store = storage.clone();
            state.config_root = root.path().to_path_buf();
            let session_id = swage_storage::store::SessionStore::create_session(
                storage.as_ref(),
                swage_storage::fixtures::new_session(topic.id),
            )
            .await
            .unwrap()
            .id;
            let thread = swage_storage::store::ThreadStore::create(
                storage.as_ref(),
                swage_storage::model::NewThread {
                    session_id,
                    agent_id: "gateway".into(),
                },
            )
            .await
            .unwrap();
            let work = crate::work_behind::Behind::of_one(session_id);
            let earlier = crate::automated_turn::create_placeholder_turn(
                &state, session_id, "gateway", "earlier",
            )
            .await
            .unwrap();
            crate::work_behind::keep(
                &state,
                Some(session_id),
                crate::work_behind::TURN,
                earlier,
                &work,
            )
            .await
            .unwrap();
            state
                .occupy_session(session_id, CancellationToken::new())
                .await;
            let run_id = if scheduled {
                use swage_protocol::client::schedule::{
                    CreateScheduleRequest, ScheduleCreator, ScheduleSpec, SessionPolicy,
                };
                let schedule = crate::schedule::create_schedule(
                    &state,
                    CreateScheduleRequest {
                        message: "first".into(),
                        spec: ScheduleSpec::Interval {
                            every: "every 5 hours".into(),
                        },
                        session: SessionPolicy::Continuation { session_id },
                        routing: None,
                        gate: None,
                        script: None,
                    },
                    ScheduleCreator::User,
                )
                .await
                .unwrap();
                crate::schedule::trigger_schedule(&state, schedule.id)
                    .await
                    .unwrap();
                let run_id = storage.list_queued_turn_inputs(session_id).await.unwrap()[0]
                    .schedule_run_id
                    .unwrap();
                crate::work_behind::keep(&state, Some(session_id), "schedule_run", run_id, &work)
                    .await
                    .unwrap();
                Some(run_id)
            } else {
                queue_input(
                    &state,
                    session_id,
                    thread.id,
                    TurnInput::text("first").with_origin(MessageOrigin::Delegation),
                    None,
                )
                .await
                .unwrap();
                None
            };
            state
                .storage
                .update_turn_state(earlier, TurnState::Failed)
                .await
                .unwrap();
            state.vacate_session(session_id).await;
            let (listener, mut events) = mpsc::unbounded_channel();
            state.listen_to_session(session_id, listener).await;
            storage
                .with_conn(|conn| {
                    conn.execute_batch(
                        "CREATE TRIGGER no_room BEFORE INSERT ON audit_events
                         WHEN NEW.event_kind = 'work_behind'
                         BEGIN SELECT RAISE(ABORT, 'no room for the record'); END;",
                    )
                })
                .await
                .unwrap();

            let error = drain_queue(&state, session_id)
                .await
                .expect_err("the origin could not be kept")
                .to_string();
            assert!(error.contains("no room for the record"), "{error}");

            let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
            let failed = turns.last().unwrap();
            assert_eq!(failed.state, TurnState::Failed, "scheduled: {scheduled}");
            assert!(
                failed
                    .failure_message
                    .as_deref()
                    .is_some_and(|reason| reason.contains("no room for the record"))
            );
            let shown = storage.list_messages_by_thread(thread.id).await.unwrap();
            assert!(
                shown
                    .iter()
                    .any(|message| message.turn_id == Some(failed.id)
                        && message.content.contains("first")),
                "the conversation keeps what did not run"
            );
            if let Some(run_id) = run_id {
                assert_eq!(
                    storage
                        .get_schedule_run(run_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .state,
                    swage_protocol::client::schedule::ScheduleRunState::Failed
                );
            }
            let mut told = false;
            while let Ok(event) = events.try_recv() {
                told |= matches!(event, ServerEvent::TurnFailed { turn_id, .. } if turn_id == failed.id);
            }
            assert!(told, "an open view hears that the turn failed");
            assert!(!state.session_is_occupied(session_id).await);

            storage
                .with_conn(|conn| conn.execute_batch("DROP TRIGGER no_room"))
                .await
                .unwrap();
            queue_input(&state, session_id, thread.id, TurnInput::text("next"), None)
                .await
                .unwrap();
            let next = completed_turn_on(&state, thread.id).await;
            assert_eq!(next.user_input.as_deref(), Some("next"));
            assert_eq!(
                storage.list_turns_by_thread(thread.id).await.unwrap().len(),
                turns.len() + 1,
                "the turn that failed is not run again"
            );
        }
    }

    /// A person's turn that fails tells the views so while the session is
    /// still its own: the queue behind it starts only afterwards, so the
    /// ending cannot be taken for the queued turn's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_person_turn_ends_before_the_queue_behind_it_starts() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let root = tempfile::tempdir().unwrap();
        let (mut state, session_id) = crate::test_support::make_state_with_storage_and_root(
            reply("queued answered"),
            storage.clone(),
            Some(root.path().to_path_buf()),
        )
        .await;
        let mut hooks = swage_hook::HookRegistry::new();
        hooks.register(swage_hook::HookRegistration::new(Arc::new(InboundGuard)));
        state.hook_registry = Some(Arc::new(hooks));
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (listener, mut events) = mpsc::unbounded_channel::<ServerEvent>();
        state.listen_to_session(session_id, listener).await;
        let person = TurnInput::text("BLOCK this");
        let Ok((turn, owner)) =
            crate::turn::claim_person_turn(&state, session_id, None, &person).await
        else {
            panic!("the person's message starts a turn of its own");
        };
        // A message arrives while the person's turn holds the session.
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("queued"),
            Some(turn.id),
        )
        .await
        .unwrap();

        let blocked = crate::turn::run_person_turn(&state, session_id, turn, owner, person)
            .await
            .expect_err("the hook blocks the person's message");
        let mut order = Vec::new();
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                .await
                .expect("the queued message runs without another send")
                .unwrap();
            match event {
                ServerEvent::TurnFailed { message, .. } if message == blocked.to_string() => {
                    order.push("person_failed")
                }
                ServerEvent::QueueDrained { .. } => order.push("drained"),
                ServerEvent::TurnComplete { .. } => {
                    order.push("completed");
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(order, ["person_failed", "drained", "completed"]);
        assert_every_failure_explained(&storage);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_a_queued_turn_leaves_the_next_group_queued() {
        assert_queued_turn_cancellation(CancellationPoint::Provider).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_a_queued_turn_during_inbound_admission_restores_its_group() {
        assert_queued_turn_cancellation(CancellationPoint::Inbound).await;
    }

    #[derive(Clone, Copy)]
    enum CancellationPoint {
        Inbound,
        Provider,
    }

    async fn assert_queued_turn_cancellation(point: CancellationPoint) {
        use swage_storage::store::{SessionStore, ThreadStore, TopicStore};

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let session_id = session.id;
        let new_thread = || swage_storage::NewThread {
            session_id,
            agent_id: session.agent_id.clone(),
        };
        let thread = ThreadStore::create(storage.as_ref(), new_thread())
            .await
            .unwrap();
        let sibling = ThreadStore::create(storage.as_ref(), new_thread())
            .await
            .unwrap();
        let stream_polled = Arc::new(tokio::sync::Notify::new());
        let inbound_reached = CancellationToken::new();
        let hooks = if matches!(point, CancellationPoint::Inbound) {
            let mut hooks = swage_hook::HookRegistry::new();
            hooks.register(swage_hook::HookRegistration::new(Arc::new(
                PauseFirstInbound {
                    reached: inbound_reached.clone(),
                    proceed: CancellationToken::new(),
                },
            )));
            Some(Arc::new(hooks))
        } else {
            None
        };
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::EmptyPendingProvider {
                stream_polled: stream_polled.clone(),
            }),
            crate::fixtures::unsandboxed_config_with_approvals(vec![]),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            hooks,
        );
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let first = queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("first queued"),
            None,
        )
        .await
        .unwrap();
        let second = queue_input(
            &state,
            session_id,
            sibling.id,
            TurnInput::text("second"),
            None,
        )
        .await
        .unwrap();
        state.vacate_session(session_id).await;

        let _ = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            let drain = drain_queue(&state, session_id);
            let stop = async {
                match point {
                    CancellationPoint::Inbound => inbound_reached.cancelled().await,
                    CancellationPoint::Provider => stream_polled.notified().await,
                }
                state
                    .session_turn_token(session_id)
                    .await
                    .expect("first group owns the session")
                    .cancel();
            };
            tokio::join!(drain, stop).0
        })
        .await
        .expect("the first drain settles after cancellation");

        let first_turn = state
            .storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(
            first_turn.state,
            TurnState::Cancelled,
            "cancellation must settle as stopped"
        );
        assert!(
            state
                .turn_ownership
                .session(session_id)
                .claim_arrival(Some(first_turn.id))
                .await
                .is_none(),
            "the ending leaves no drain permission for arrivals behind it"
        );
        let queued = state
            .storage
            .list_queued_turn_inputs(session_id)
            .await
            .unwrap();
        let expected = match point {
            CancellationPoint::Inbound => vec![first.id, second.id],
            CancellationPoint::Provider => vec![second.id],
        };
        assert_eq!(
            queued.iter().map(|input| input.id).collect::<Vec<_>>(),
            expected
        );
        assert!(
            state
                .storage
                .list_turns_by_thread(sibling.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(state.occupied_sessions().await.is_empty());
    }

    #[tokio::test]
    async fn a_recorded_cancellation_overrules_a_proposed_failure_at_handoff() {
        let (state, session_id) = make_state_with_session(Vec::new()).await;
        let Ok((turn, owner)) =
            crate::turn::claim_person_turn(&state, session_id, None, &TurnInput::text("first"))
                .await
        else {
            panic!("the turn should own its session")
        };
        assert_eq!(owner.conclude(TurnState::Failed).await, TurnState::Failed);
        state
            .storage
            .update_turn_state(turn.id, TurnState::Cancelled)
            .await
            .unwrap();

        assert!(
            crate::turn::turn_release::hand_off(&state, owner, None)
                .await
                .is_none()
        );
        assert!(
            state
                .turn_ownership
                .session(session_id)
                .claim_arrival(Some(turn.id))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn shutdown_wakes_a_failed_queue_take_before_waiting_for_its_claim() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) =
            crate::test_support::make_state_with_storage(reply("answered"), Arc::clone(&storage))
                .await;
        storage.fail_next_queue_take();
        let mut drain = std::pin::pin!(drain_queue(&state, session_id));
        assert!(futures::poll!(&mut drain).is_pending());
        let mut shutdown = std::pin::pin!(crate::shutdown::shutdown_active_turns(&state));
        assert!(futures::poll!(&mut shutdown).is_pending());
        assert!(!state.shutdown_signal.is_cancelled());
        assert!(matches!(
            futures::poll!(&mut drain),
            std::task::Poll::Ready(Ok(None))
        ));
        shutdown.await;
    }

    #[tokio::test]
    async fn shutdown_gives_a_delayed_handoff_one_last_attempt() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) =
            crate::test_support::make_state_with_storage(reply("answered"), Arc::clone(&storage))
                .await;
        let mut owner = state
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .unwrap()
            .start(Uuid::new_v4(), CancellationToken::new());
        let settlement = owner.observe_settlement();
        storage.fail_next_turn_read();
        assert!(
            crate::turn::turn_release::hand_off(&state, owner, None)
                .await
                .is_none()
        );
        // Fail the next read too. The observer is dropped if the final
        // attempt fails, instead of waiting for another retry.
        storage.fail_next_turn_read();
        crate::shutdown::shutdown_active_turns(&state).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), settlement)
                .await
                .expect("settlement ended with shutdown")
                .is_err()
        );
        assert!(!state.session_is_occupied(session_id).await);
    }

    #[tokio::test]
    async fn a_submission_cannot_claim_after_the_shutdown_snapshot() {
        use crate::handlers::turns::{SubmitTurnRequest, accept_submission};
        let (state, session_id) = make_state_with_session(reply("Answered.")).await;
        let request = SubmitTurnRequest {
            conversation_id: session_id,
            thread_id: None,
            message: "too late".into(),
            attachments: Vec::new(),
            output_schema: None,
            compaction_focus: None,
            model: None,
            retry_of: None,
        };
        let id = Uuid::new_v4();
        let claim = state
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .unwrap();
        let mut snapshot = std::pin::pin!(state.turn_ownership.held());
        assert!(futures::poll!(&mut snapshot).is_pending());
        let mut submission = std::pin::pin!(accept_submission(
            state.clone(),
            request,
            id,
            true,
            crate::turn::Limits::NONE,
        ));
        assert!(futures::poll!(&mut submission).is_pending());
        state
            .turn_shutdown_started
            .store(true, std::sync::atomic::Ordering::Release);
        drop(claim);
        assert!(snapshot.await.is_empty());
        let error = submission
            .await
            .expect_err("shutdown prevents a fresh claim");
        assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
        assert!(state.storage.get_turn(id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn hand_off_repairs_a_completed_turn_whose_thread_is_still_processing() {
        use swage_storage::ThreadState;
        let (state, session_id) = make_state_with_session(reply("Answered.")).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let turn = state
            .storage
            .create_turn(swage_storage::model::NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Pending,
                user_input: Some("first".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let owner = state
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .unwrap()
            .start(turn.id, CancellationToken::new());
        state
            .storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .unwrap();
        state
            .storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        assert!(
            crate::turn::turn_release::hand_off(&state, owner, None)
                .await
                .is_some()
        );
        assert_eq!(
            state.storage.get(thread.id).await.unwrap().unwrap().state,
            ThreadState::Idle
        );
    }

    /// A runtime that records its own ending never passes through
    /// `conclude`: a Stop acknowledged while it wrote that ending still keeps
    /// the queue standing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_acknowledged_while_the_runtime_records_its_ending_keeps_the_queue() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) =
            crate::test_support::make_state_with_storage(reply("Answered."), Arc::clone(&storage))
                .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let running = state
            .storage
            .create_turn(swage_storage::model::NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Pending,
                user_input: Some("first".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let owner = state
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .unwrap()
            .start(running.id, CancellationToken::new());
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("second"),
            Some(running.id),
        )
        .await
        .unwrap();

        // The runtime records its ending; the person's Stop lands before the
        // hand-off.
        state
            .storage
            .update_turn_state(running.id, TurnState::Completed)
            .await
            .unwrap();
        let stopped = state
            .turn_ownership
            .session(session_id)
            .stop(crate::turn::STOPPED_BY_PERSON.into(), async |_| {})
            .await;
        assert_eq!(stopped, Some(running.id), "the Stop is acknowledged");

        storage.fail_next_turn_read();
        let permission = crate::turn::turn_release::hand_off(&state, owner, None).await;
        assert!(
            permission.is_none(),
            "an acknowledged Stop hands nothing on"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while state.session_is_occupied(session_id).await {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the hand-off retries the failed read and frees the owner");
        assert_eq!(
            state
                .storage
                .get_turn(running.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            TurnState::Completed,
        );
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .len(),
            1,
            "the queue stands, as the Stop left it"
        );
    }

    /// Wait for the session's queue to run as a turn that ends completed.
    async fn completed_turn_on(state: &AppState, thread_id: Uuid) -> swage_storage::Turn {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(turn) = state
                    .storage
                    .list_turns_by_thread(thread_id)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|turn| turn.state == TurnState::Completed)
                {
                    break turn;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the queued input runs as a turn")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn input_queued_behind_a_turn_stopped_before_its_announcement_waits() {
        let (state, session_id) = make_state_with_session(reply("Answered.")).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        state
            .occupy_session(session_id, CancellationToken::new())
            .await;
        let holder = state.turn_ownership.session(session_id).holder().await;
        assert!(holder.is_some());
        // The person stops the turn after the message chose to queue behind
        // it and before the message is announced.
        state.vacate_session(session_id).await;
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("asked before the Stop"),
            holder,
        )
        .await
        .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .len(),
            1,
            "the queue stands, as the Stop left it"
        );
        assert!(
            state
                .storage
                .list_turns_by_thread(thread.id)
                .await
                .unwrap()
                .is_empty()
        );

        // A message that finds the session free takes the queue on.
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("asked after the Stop"),
            None,
        )
        .await
        .unwrap();
        let turn = completed_turn_on(&state, thread.id).await;
        assert_eq!(
            turn.user_input.as_deref(),
            Some("asked before the Stop\n\nasked after the Stop")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_queue_take_retries_after_announcing_the_arrival() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) =
            crate::test_support::make_state_with_storage(reply("answered"), Arc::clone(&storage))
                .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (send, mut receive) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, send).await;
        storage.fail_next_queue_take();
        let input = queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("waiting"),
            None,
        )
        .await
        .unwrap();
        let turn_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut announced = false;
            loop {
                match receive.recv().await.unwrap() {
                    ServerEvent::MessageQueued { queued, .. } if queued.id == input.id => {
                        announced = true
                    }
                    ServerEvent::QueueDrained {
                        turn_id,
                        queued_ids,
                        ..
                    } if queued_ids.contains(&input.id) => {
                        assert!(
                            announced,
                            "the view learns of a queue entry before its take"
                        );
                        break turn_id;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the failed take retries without another arrival");
        assert_eq!(completed_turn_on(&state, thread.id).await.id, turn_id);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_escaped_native_error_gets_a_terminal_event_from_handoff() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) = crate::test_support::make_state_with_storage(
            reply("partial answer"),
            Arc::clone(&storage),
        )
        .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        let (send, mut receive) = mpsc::unbounded_channel();
        state.listen_to_session(session_id, send).await;
        storage.fail_next_response_write();
        queue_input(
            &state,
            session_id,
            thread.id,
            TurnInput::text("wait for reply"),
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match receive.recv().await.unwrap() {
                    ServerEvent::TurnComplete { .. } => panic!("reply write failed"),
                    ServerEvent::TurnFailed {
                        turn_id, message, ..
                    } => {
                        let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
                        assert_eq!(turn.state, TurnState::Failed);
                        assert_eq!(turn.failure_message.as_deref(), Some(message.as_str()));
                        assert!(message.contains("injected reply write failure"));
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the escaped runtime error reaches the live view");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_submitter_dropped_after_its_row_is_committed_still_starts_the_drain() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let (state, session_id) = crate::test_support::make_state_with_config_and_storage(
            reply("Answered."),
            swage_config::ResolvedConfig::default(),
            Arc::clone(&storage),
        )
        .await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        storage.pause_after_enqueue();
        let submitter = tokio::spawn({
            let state = state.clone();
            async move {
                queue_input(
                    &state,
                    session_id,
                    thread.id,
                    TurnInput::text("still asked"),
                    None,
                )
                .await
            }
        });
        storage.wait_for_enqueue().await;
        // The submitter's connection drops: its request future goes with it.
        submitter.abort();
        let _ = submitter.await;
        storage.release_enqueue();

        let turn = completed_turn_on(&state, thread.id).await;
        assert_eq!(turn.user_input.as_deref(), Some("still asked"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_drain_after_shutdown_has_begun_starts_no_turn() {
        let (state, session_id) = make_state_with_session(reply("unused")).await;
        let thread = resolve_thread_for_session(state.storage.as_ref(), session_id, None)
            .await
            .unwrap();
        state
            .storage
            .enqueue_turn_input(NewQueuedTurnInput {
                own_turn: false,
                requested_model: None,
                turn_options: None,
                skill_names: Vec::new(),
                delivery_targets: Vec::new(),
                attended: true,
                client_id: None,
                session_id,
                thread_id: thread.id,
                origin: MessageOrigin::User,
                content: "waiting".into(),
                attachments: Vec::new(),
                schedule_run_id: None,
                channel_message_ids: Vec::new(),
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let claim = state.turn_ownership.session(session_id).claim().await;
        let arrival = state.queue_arrivals.lock().await;
        let mut drain = std::pin::pin!(drain_claimed(&state, claim));
        assert!(
            futures::poll!(drain.as_mut()).is_pending(),
            "the drain is waiting to take its rows"
        );
        state
            .turn_shutdown_started
            .store(true, std::sync::atomic::Ordering::Release);

        drop(arrival);
        assert_eq!(drain.await.unwrap(), None);
        assert!(!state.session_is_occupied(session_id).await);
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session_id)
                .await
                .unwrap()
                .len(),
            1,
            "the queue is kept for the next start"
        );
    }
}
