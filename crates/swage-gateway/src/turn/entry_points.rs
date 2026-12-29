//! The ways a caller starts a turn.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: each entry point is one caller's shape of request —
//! a plain submission, an existing turn, a compaction focus, a requested
//! model, a dispatch composition — and supplies the defaults for every
//! option its caller does not carry before funnelling into the one
//! coordinator, `process_turn_with_composition_and_focus`.

use super::{
    AppState, Arc, CancellationToken, DispatchContextComposition, GatewayError, Mutex, ServerEvent,
    TurnAttendance, TurnAuthority, TurnEventReader, TurnInput, Uuid, WorkflowTurnObserver, mpsc,
    process_turn_with_composition_and_focus,
};
use crate::subscription::SubscriptionState;

/// Orchestrate a complete agent turn: user message → provider stream → storage.
///
/// # Flow
/// 1. Look up the session's default thread (created alongside the session).
/// 2. Guard: reject if a turn is already Processing for this thread.
/// 3. Resolve the topic for the session; load per-topic config and build ToolContext.
/// 4. Create a Turn record (state=Pending), immediately advance to Processing.
/// 5. Store the user message with thread_id and position.
/// 6. Build message history from the thread and send a streaming request to the provider.
/// 7. For each chunk: send Token events to the session's views, accumulate content.
/// 8. On Done: store the reply and any output-limit account, settle the turn, send TurnComplete.
/// 9. On Stop: store any partial response, mark the turn Cancelled, send Cancelled.
/// 10. On provider Error: mark the turn Failed, send an Error event.
/// 11. Cleanup: hand the session on, draining its queue unless the turn was stopped.
///
/// Every event reaches the views open on the session (`deliver_turn_to_session`);
/// `ws_tx` reads those `subscription` takes beside them.
pub async fn process_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: impl Into<TurnInput>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    subscription: Arc<Mutex<SubscriptionState>>,
    output_schema_override: Option<serde_json::Value>,
) -> Result<(), GatewayError> {
    // Keep the turn coordinator's state off the caller's async stack.
    Box::pin(process_turn_with_existing_turn(
        state,
        session_id,
        target_thread_id,
        input.into(),
        Some(TurnEventReader::new(ws_tx, subscription)),
        output_schema_override,
        None,
        None,
        TurnAuthority::New(None),
        TurnAttendance::Attended,
    ))
    .await
}

/// Claim and run a person's message as `run_person_turn` does, reporting a
/// message that cannot start a turn of its own as an error.
#[cfg(test)]
pub(crate) async fn process_person_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: TurnInput,
) -> Result<(), GatewayError> {
    let (turn, owner) = claim_person_turn(state, session_id, target_thread_id, &input)
        .await
        .map_err(|refusal| refusal.into_error(session_id))?;
    run_person_turn(state, session_id, turn, owner, input).await
}

/// Run the turn a person's message starts, which `claim_person_turn`
/// recorded and claimed.
pub(crate) async fn run_person_turn(
    state: &AppState,
    session_id: Uuid,
    turn: swage_storage::Turn,
    owner: super::ownership::OwnedTurn,
    input: TurnInput,
) -> Result<(), GatewayError> {
    Box::pin(process_turn_with_existing_turn(
        state,
        session_id,
        Some(turn.thread_id),
        input,
        None,
        None,
        None,
        None,
        TurnAuthority::Owned(owner),
        TurnAttendance::Attended,
    ))
    .await
}

/// Why a person's message could not start a turn of its own.
#[derive(Debug)]
pub(crate) enum PersonTurnRefusal {
    /// A turn holds the session; the message queues behind it.
    Held { turn_id: Uuid },
    /// The session is free but messages wait in its queue, or a turn is
    /// live there without holding it; the message queues behind them.
    Queued,
    /// The turn could not be recorded.
    Failed(GatewayError),
}

impl PersonTurnRefusal {
    /// The refusal as the error its caller reports.
    pub(crate) fn into_error(self, session_id: Uuid) -> GatewayError {
        match self {
            Self::Held { .. } | Self::Queued => GatewayError::TurnInProgress { session_id },
            Self::Failed(error) => error,
        }
    }
}

/// Reserve the session for a message a person sent in Swage, which runs as
/// theirs: attended, and carrying the submission's client id.
pub(crate) async fn claim_person_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: &TurnInput,
) -> Result<(swage_storage::Turn, super::ownership::OwnedTurn), PersonTurnRefusal> {
    claim_message_turn(
        state,
        session_id,
        target_thread_id,
        input,
        persons_attribution(input),
    )
    .await
}

/// Reserve the session across creation of the pending row. The returned
/// owner is already addressable by Stop before admission examines the input.
/// The store records the turn only where nothing waits in the session's
/// queue, so a message never runs ahead of one accepted before it.
pub(crate) async fn claim_message_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: &TurnInput,
    attribution: swage_storage::model::TurnAttribution,
) -> Result<(swage_storage::Turn, super::ownership::OwnedTurn), PersonTurnRefusal> {
    if state
        .turn_shutdown_started
        .load(std::sync::atomic::Ordering::Acquire)
        || state.shutdown_signal.is_cancelled()
    {
        return Err(PersonTurnRefusal::Failed(GatewayError::RuntimeError(
            "Your message was not sent, because the gateway is shutting down. Send it again once it is back.".into(),
        )));
    }
    let claim = state
        .turn_ownership
        .session(session_id)
        .claim_or_holder()
        .await
        .map_err(|turn_id| PersonTurnRefusal::Held { turn_id })?;
    let created = create_message_turn(
        state,
        claim.session_id(),
        target_thread_id,
        input,
        attribution,
    )
    .await;
    let turn = match created {
        Ok(turn) => turn,
        Err(GatewayError::TurnInProgress { .. }) => return Err(PersonTurnRefusal::Queued),
        Err(error) => return Err(PersonTurnRefusal::Failed(error)),
    };
    let owner = claim.start(turn.id, CancellationToken::new());
    Ok((turn, owner))
}

fn persons_attribution(input: &TurnInput) -> swage_storage::model::TurnAttribution {
    swage_storage::model::TurnAttribution {
        attended: true,
        client_id: input.client_id,
        ..Default::default()
    }
}

/// The pending turn a person's message runs as, on the thread it names or
/// the session's current one: attended, and carrying the submission's
/// client id. A turn a person starts by other means — a reply control's
/// fresh reply — is made here too, so it is recorded as theirs. An agent that
/// runs the control in the person's place gives the turn its `limits`.
pub(crate) async fn create_person_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: &TurnInput,
    limits: super::Limits,
) -> Result<swage_storage::Turn, GatewayError> {
    create_message_turn(
        state,
        session_id,
        target_thread_id,
        input,
        swage_storage::model::TurnAttribution {
            limits_handed_on: limits.stored(),
            ..persons_attribution(input)
        },
    )
    .await
}

async fn create_message_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: &TurnInput,
    attribution: swage_storage::model::TurnAttribution,
) -> Result<swage_storage::Turn, GatewayError> {
    let session = state
        .storage
        .get_session(session_id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id: session_id })?;
    let thread = crate::thread_selection::resolve_thread_for_session(
        state.storage.as_ref(),
        session_id,
        target_thread_id,
    )
    .await?;
    state
        .storage
        .create_attributed_turn(
            swage_storage::model::NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id,
                state: swage_storage::TurnState::Pending,
                user_input: Some(input.text.clone()),
                parent_turn_id: None,
            },
            attribution,
        )
        .await
        .map_err(|error| super::map_turn_creation_error(error, session_id))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_turn_with_existing_turn(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: impl Into<TurnInput>,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: TurnAuthority,
    attendance: TurnAttendance,
) -> Result<(), GatewayError> {
    process_turn_with_existing_turn_and_focus(
        state,
        session_id,
        target_thread_id,
        input.into(),
        reader,
        output_schema_override,
        max_output_retries_override,
        effort_override,
        authority,
        attendance,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_turn_with_existing_turn_and_focus(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: impl Into<TurnInput>,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: TurnAuthority,
    attendance: TurnAttendance,
    compaction_focus: Option<String>,
) -> Result<(), GatewayError> {
    process_turn_with_existing_turn_and_focus_and_model(
        state,
        session_id,
        target_thread_id,
        input.into(),
        reader,
        output_schema_override,
        max_output_retries_override,
        effort_override,
        authority,
        attendance,
        compaction_focus,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_turn_with_existing_turn_and_focus_and_model(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: impl Into<TurnInput>,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: TurnAuthority,
    attendance: TurnAttendance,
    compaction_focus: Option<String>,
    requested_model: Option<String>,
) -> Result<(), GatewayError> {
    process_turn_with_composition_and_focus(
        state,
        session_id,
        target_thread_id,
        input.into(),
        reader,
        output_schema_override,
        max_output_retries_override,
        effort_override,
        authority,
        attendance,
        DispatchContextComposition::default(),
        None,
        compaction_focus,
        requested_model,
        None,
        None,
        None,
        false,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_turn_with_composition(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: impl Into<TurnInput>,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: TurnAuthority,
    attendance: TurnAttendance,
    composition: DispatchContextComposition,
    agent_call_scope: Option<Uuid>,
) -> Result<(), GatewayError> {
    process_turn_with_composition_and_focus(
        state,
        session_id,
        target_thread_id,
        input.into(),
        reader,
        output_schema_override,
        max_output_retries_override,
        effort_override,
        authority,
        attendance,
        composition,
        agent_call_scope,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
}

/// Process a composed turn with a call-scoped model selection. Workflow calls
/// use this to make their journalled model choice explicit without changing
/// the session's durable selection for an ordinary one-off turn.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_turn_with_composition_and_model(
    state: &AppState,
    session_id: Uuid,
    target_thread_id: Option<Uuid>,
    input: impl Into<TurnInput>,
    reader: Option<TurnEventReader>,
    output_schema_override: Option<serde_json::Value>,
    max_output_retries_override: Option<u32>,
    effort_override: Option<swage_core::Effort>,
    authority: TurnAuthority,
    attendance: TurnAttendance,
    composition: DispatchContextComposition,
    agent_call_scope: Option<Uuid>,
    requested_model: Option<String>,
    admitted_workflow_model: Option<Box<crate::turn::WorkflowTurnModel>>,
    workflow_observer: Option<WorkflowTurnObserver>,
    workflow_run_id: Option<Uuid>,
    reuse_persisted_input: bool,
) -> Result<(), GatewayError> {
    process_turn_with_composition_and_focus(
        state,
        session_id,
        target_thread_id,
        input.into(),
        reader,
        output_schema_override,
        max_output_retries_override,
        effort_override,
        authority,
        attendance,
        composition,
        agent_call_scope,
        None,
        requested_model,
        admitted_workflow_model,
        workflow_observer,
        workflow_run_id,
        reuse_persisted_input,
    )
    .await
}
