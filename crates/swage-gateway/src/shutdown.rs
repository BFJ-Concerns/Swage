//! Gateway shutdown and recovery.
//!
//! Signal handling begins before store admission. Once serving, shutdown
//! stops active turns and drains their work. Startup recovery settles work
//! that could not finish before the previous gateway exited.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time;
use tracing::{info, warn};

use swage_agent::{AgentError, MessageRouter};
use swage_core::{ApprovalTimeoutPolicy, MessageKind, StorageError};
use swage_storage::MessageOrigin;
use swage_storage::model::{
    ApprovalState, NewQueuedTurnInput, Session, ThreadState, Turn, TurnEnding, TurnState,
};
use swage_storage::store::{Storage, TopicStore};

use crate::state::AppState;

pub(crate) const TURN_SHUTDOWN_REASON: &str = "The gateway shut down while the turn was running.";

/// The one line added to a conversation after a restart its agent asked for
/// completes and the gateway is running again.
pub(crate) const RESTART_COMPLETED_LINE: &str = "Swage restarted and is running.";

const RESTART_NOTICE_FILE: &str = "restart-notice.json";

/// Persist the conversation turn that asked for a restart so the freshly
/// started gateway can post its confirmation line once running.
pub(crate) fn save_pending_restart_notice(
    config_root: &std::path::Path,
    requester: &crate::state::RestartRequester,
) {
    let path = config_root.join(RESTART_NOTICE_FILE);
    match serde_json::to_string(requester) {
        Ok(json) => {
            if let Err(error) = std::fs::write(&path, json) {
                warn!(path = %path.display(), %error, "failed to record pending restart notice");
            }
        }
        Err(error) => warn!(%error, "failed to serialise pending restart notice"),
    }
}

/// Remove any pending restart notice without posting it (e.g. when a stop
/// signal overtakes a restart).
pub(crate) fn clear_pending_restart_notice(config_root: &std::path::Path) {
    let path = config_root.join(RESTART_NOTICE_FILE);
    if let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %error, "failed to remove pending restart notice");
    }
}

/// Post the one confirmation line to the conversation whose agent asked for
/// this restart, if a pending notice was left by the previous run.
pub(crate) async fn announce_completed_restart(
    state: &AppState,
    config_root: &std::path::Path,
) -> Result<bool, StorageError> {
    let path = config_root.join(RESTART_NOTICE_FILE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            warn!(path = %path.display(), %error, "failed to read pending restart notice");
            return Ok(false);
        }
    };
    clear_pending_restart_notice(config_root);
    let requester: crate::state::RestartRequester = match serde_json::from_str(&raw) {
        Ok(requester) => requester,
        Err(error) => {
            warn!(%error, "ignoring unreadable pending restart notice");
            return Ok(false);
        }
    };
    if state
        .storage
        .get_session(requester.session_id)
        .await?
        .is_none()
        || state.storage.get(requester.thread_id).await?.is_none()
    {
        return Ok(false);
    }
    let existing = state
        .storage
        .list_messages_by_thread(requester.thread_id)
        .await?;
    let turn_has_reply = existing.iter().any(|message| {
        message.turn_id == Some(requester.turn_id) && message.role == swage_core::Role::Assistant
    });
    // When the turn had no assistant reply yet, attach this line to the turn
    // so its tool call (`settings(restart_gateway)`) and turn context remain
    // reachable on it. When the agent already wrote a reply, keep that reply
    // as the turn's own and append this confirmation line right after it.
    let message = state
        .storage
        .append_message(swage_storage::model::AppendMessage {
            client_id: None,
            thread_id: requester.thread_id,
            attachments: Vec::new(),
            turn_id: (!turn_has_reply).then_some(requester.turn_id),
            role: swage_core::Role::Assistant,
            origin: MessageOrigin::Platform,
            delivered: false,
            content: RESTART_COMPLETED_LINE.to_owned(),
            agent_id: requester.agent_id,
        })
        .await?;
    if !turn_has_reply {
        let _ = state
            .storage
            .update_response(requester.turn_id, RESTART_COMPLETED_LINE)
            .await;
    }
    if let Ok(view) = crate::service::message_view(
        message,
        Some(swage_protocol::client::conversation::TurnState::Completed),
        Vec::new(),
    ) {
        let _ = state
            .broadcast
            .send(crate::websocket::ServerEvent::MessageAppended {
                session_id: requester.session_id,
                message: view,
            });
    }
    crate::service::announce_session_updated(&state.broadcast, requester.session_id);
    Ok(true)
}

/// Why start-up recovery interrupted a turn: the gateway stopped under it
/// without recording its ending.
pub(crate) const TURN_RECOVERY_REASON: &str = "The gateway stopped while the turn was running, and the turn was interrupted when it started again.";

pub(crate) const SCHEDULE_INTERRUPTION_REASON: &str =
    "Swage stopped while this run was going, so it did not finish. It is not run again by itself.";

/// Install the process signal handlers before reading the store.
pub(crate) fn watch_startup_signals(
    stop: tokio_util::sync::CancellationToken,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        stop.cancel();
    }))
}

/// Whether a stop signal has reached the process, asked once it has settled
/// its work and is about to run afresh. From here the signals end the
/// process themselves, as they do before a gateway watches for them, so one
/// that comes while the process is replaced is a stop too.
pub(crate) async fn stop_signalled_by_now(stop: &tokio_util::sync::CancellationToken) -> bool {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: restores the default disposition, which runs no code of
        // this process.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
    // One already caught reaches the token through the watching task.
    time::timeout(Duration::from_millis(100), stop.cancelled())
        .await
        .is_ok()
}

/// Cancel all active turn tokens and wait briefly for their tasks to save state.
///
/// Called when a process signal or the HTTP shutdown request ends serving.
pub async fn shutdown_active_turns(state: &AppState) {
    // Order the flag with the queue transaction, including its commit.
    // Release the queue lock before waiting for claims held by drains.
    {
        let _arrivals = state.queue_arrivals.lock().await;
        state.turn_shutdown_started.store(true, Ordering::Release);
        state.queue_takes_stopped.cancel();
    }
    let turns = state.turn_ownership.held().await;
    let count = turns.len();
    let restart_turn = state.restart_requester().map(|req| req.turn_id);
    let mut sealed = std::collections::HashMap::with_capacity(count);
    for held in &turns {
        let session_id = held.session_id;
        let turn_id = held.turn_id;
        // Seal this turn's ending before waking its token. A Stop already
        // acknowledged keeps its cancellation and cannot resume delegation;
        // record it before shutdown's reason is published so the turn's own
        // ending keeps `Cancelled` and restores any unadmitted queue.
        // The turn that asked for a restart seals as Completed instead of
        // Interrupted so it ends without a fault.
        let desired_ending = if Some(turn_id) == restart_turn {
            swage_storage::TurnState::Completed
        } else {
            swage_storage::TurnState::Interrupted
        };
        let ending = state
            .turn_ownership
            .session(session_id)
            .conclude(turn_id, desired_ending)
            .await;
        if ending == swage_storage::TurnState::Cancelled
            && let Err(error) = crate::turn::turn_release::record_terminal_state(
                state,
                session_id,
                turn_id,
                swage_storage::TurnState::Cancelled,
                None,
            )
            .await
        {
            warn!(%session_id, %turn_id, %error, "failed to record acknowledged stop during shutdown");
        }
        sealed.insert(turn_id, ending);
    }
    // Shutdown owns interruption; a person's Stop owns cancellation. Each
    // turn learns shutdown's reason before its token wakes, so it records
    // the interruption itself, in the same write as its partial reply, its
    // calls and its thread, and nothing reads it ended without them.
    let _ = state.turn_interruption.set(TURN_SHUTDOWN_REASON.to_owned());
    // Halt workflow runs before cancelling held turns so their workers can
    // distinguish shutdown from failure.
    state.turn_endings_sealed.cancel();
    state.workflow_shutdown.cancel();
    // A question a turn waits on goes on waiting without it.
    for held in &turns {
        let kept = async {
            for question in state
                .storage
                .list_pending_by_session(held.session_id)
                .await?
            {
                crate::question::waiting::keep_through_restart(state.storage.as_ref(), &question)
                    .await?;
            }
            Ok::<_, swage_core::StorageError>(())
        };
        if let Err(error) = kept.await {
            warn!(session_id = %held.session_id, %error, "failed to keep a waiting question through shutdown");
        }
    }
    for held in &turns {
        held.token.cancel();
    }

    if count > 0 {
        // Give turn tasks a window to write partial responses and update their state.
        time::sleep(Duration::from_millis(500)).await;
        info!("Interrupted {count} active turns during shutdown");
    }
    // A turn whose task has not ended it by now — one waiting on a handler
    // that ignores its token — is ended here, in one write with its calls
    // and thread. Plugin invocations stop only after that: a handler the
    // stop ends — a wrapper around a turn's provider call among them — then
    // fails a turn whose ending is already the shutdown's.
    for session_id in turns.iter().map(|held| &held.session_id) {
        let interrupted: Result<(), StorageError> = async {
            for thread in state.storage.list_by_session(*session_id).await? {
                for turn in state.storage.list_turns_by_thread(thread.id).await? {
                    if !turn.state.is_terminal() {
                        if sealed.get(&turn.id) == Some(&TurnState::Cancelled) {
                            state
                                .storage
                                .end_turn(
                                    thread.id,
                                    turn.id,
                                    None,
                                    Vec::new(),
                                    TurnEnding::Cancelled,
                                )
                                .await?;
                        } else if Some(turn.id) == restart_turn {
                            state
                                .storage
                                .end_turn(
                                    thread.id,
                                    turn.id,
                                    None,
                                    Vec::new(),
                                    TurnEnding::Completed,
                                )
                                .await?;
                        } else if !state.storage.end_stopped_turn(thread.id, turn.id).await? {
                            state
                                .storage
                                .end_turn(
                                    thread.id,
                                    turn.id,
                                    None,
                                    Vec::new(),
                                    TurnEnding::ShutDown(TURN_SHUTDOWN_REASON.to_owned()),
                                )
                                .await?;
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = interrupted {
            warn!(%session_id, %error, "failed to record shutdown interruption");
        }
    }
    state.plugin_invocations.stop();
    // A record write a stopped turn left running on its own is waited for:
    // each is one write, so the wait is short.
    state.record_writes.close();
    if time::timeout(RECORD_WRITES_WAIT, state.record_writes.wait())
        .await
        .is_err()
    {
        warn!("record writes left by stopped turns were still running at shutdown");
    }
}

/// How long shutdown waits for record writes stopped turns left running.
const RECORD_WRITES_WAIT: Duration = Duration::from_secs(5);

/// Transition all in-progress turns to Interrupted.
///
/// Runs at startup — before the server begins accepting connections — to clean
/// up turns left dangling by a previous unclean shutdown, including delegated
/// child turns that run under their own agent IDs. The router must use the
/// gateway's storage.
///
/// Returns the number of turns recovered.
pub async fn recover_orphaned_turns(
    storage: &dyn Storage,
    topic_store: &dyn TopicStore,
    router: &MessageRouter,
) -> Result<usize, StorageError> {
    recover_orphaned_turns_with_lifetime(storage, topic_store, router, |_, _| {
        swage_config::CommunicationConfig::default().message_ttl_secs
    })
    .await
}

pub(crate) async fn recover_orphaned_turns_at_startup(
    state: &AppState,
) -> Result<usize, StorageError> {
    let install_lifetime = state.active_config().runtime.communication.message_ttl_secs;
    recover_orphaned_turns_with_lifetime(
        state.storage.as_ref(),
        state.topic_store.as_ref(),
        &state.message_router(),
        |scope, agent| match crate::turn::load_session_config(state, scope, agent) {
            Ok(config) => config.runtime.communication.message_ttl_secs,
            Err(error) => {
                tracing::warn!(
                    %error, ?scope, agent, install_lifetime,
                    "using the install message lifetime for a recovered delegation result"
                );
                install_lifetime
            }
        },
    )
    .await
}

async fn recover_orphaned_turns_with_lifetime(
    storage: &dyn Storage,
    topic_store: &dyn TopicStore,
    router: &MessageRouter,
    lifetime: impl Fn(&swage_core::ScopeLocation, &str) -> u64,
) -> Result<usize, StorageError> {
    let mut recovered_turns = 0;
    let mut seen_turn_ids = HashSet::new();
    // Parents cut off while waiting on a delegated child: interrupted like
    // any in-flight turn here, then resumed once every child's fate is
    // settled by this same pass (resume_delegating_parent).
    let mut delegating_parents: Vec<(Session, Turn)> = Vec::new();

    for topic in topic_store.list_scopes().await? {
        for session in storage.list_by_topic(topic.id).await? {
            for thread in storage.list_by_session(session.id).await? {
                let mut holds_open_parent = false;
                for turn in storage.list_turns_by_thread(thread.id).await? {
                    if !seen_turn_ids.insert(turn.id) {
                        continue;
                    }
                    // Copied turns are snapshots. Any unfinished calls in them
                    // describe the branch point and have no execution to recover.
                    if turn.branch_source_turn_id.is_some() {
                        continue;
                    }
                    // A delegating turn that is itself a child — a middle tier
                    // of a nested delegation — is its own parent's to return
                    // to: that parent is told it was cut off, and resuming it
                    // on its own would run beside the parent's return to it.
                    let delegating = turn.parent_turn_id.is_none()
                        && (turn.waits_for_helper() || turn.resume_delegation);
                    if delegating {
                        delegating_parents.push((session.clone(), turn.clone()));
                    }

                    if delegating && !turn.state.is_terminal() {
                        // A delegating parent stays open until it resumes:
                        // its ending — reason, calls and thread with it — is
                        // written with its continuation
                        // (resume_delegating_parent).
                        holds_open_parent = true;
                    } else if turn.state.is_terminal() {
                        // Every turn the gateway was stopping says why,
                        // whoever owned it: one shutdown interrupted says so
                        // (a store from before that write kept the reason may
                        // lack it). Record the missing reason before settling
                        // calls so each call's audit entry captures it.
                        let reason =
                            (turn.state == TurnState::Interrupted).then_some(TURN_SHUTDOWN_REASON);
                        if let Some(reason) = reason.filter(|_| turn.failure_message.is_none()) {
                            storage.record_turn_failure_message(turn.id, reason).await?;
                        }
                        // A settlement may have failed after a turn ended;
                        // its calls are settled as its ending settles them.
                        settle_recovered_calls(storage, turn.id, &turn.state).await?;
                    } else {
                        // A turn still open was cut off: it ends interrupted
                        // in one write with its reason, its calls and its
                        // thread, so a failure leaves all of it for the next
                        // start-up. One that had been stopped ends as stopped.
                        if !storage.end_stopped_turn(thread.id, turn.id).await? {
                            storage
                                .end_turn(
                                    thread.id,
                                    turn.id,
                                    None,
                                    Vec::new(),
                                    TurnEnding::Interrupted(TURN_RECOVERY_REASON.to_owned()),
                                )
                                .await?;
                        }
                    }
                    // A drain cut off before its turn admitted the queued
                    // messages leaves them unadmitted — whether the turn is
                    // still open or shutdown already ended it — and their
                    // accounts say so rather than wait on a turn that has
                    // ended. A delegating turn admitted its input before it
                    // delegated.
                    if !delegating {
                        storage
                            .settle_queued_input(
                                turn.id,
                                swage_storage::QueuedInputAdmission::Unreached,
                            )
                            .await?;
                    }
                    if turn.state.is_terminal() && !delegating {
                        continue;
                    }
                    recovered_turns += 1;

                    warn!(
                        agent_id = %turn.agent_id,
                        turn_id = %turn.id,
                        thread_id = %turn.thread_id,
                        "Recovered orphaned turn from a previous shutdown"
                    );
                }
                // Recovery runs before new work can begin, so a thread still
                // processing has no turn running behind it, whether or not
                // its last turn was marked ended before the process went: an
                // orphaned worker can only be replayed after its Processing →
                // Idle transition. An open turn's ending released its thread
                // above, and an open delegating parent's releases it when it
                // resumes; one whose turns had all ended is released here.
                if thread.state == ThreadState::Processing
                    && !holds_open_parent
                    && storage
                        .get(thread.id)
                        .await?
                        .is_some_and(|thread| thread.state == ThreadState::Processing)
                {
                    storage.update_state(thread.id, ThreadState::Idle).await?;
                }
            }
        }
    }

    for (session, parent) in delegating_parents {
        resume_delegating_parent(storage, topic_store, router, &session, &parent, &lifetime)
            .await?;
        settle_recovered_calls(storage, parent.id, &TurnState::Interrupted).await?;
    }
    answer_for_helpers(storage, topic_store, router, &lifetime).await?;

    Ok(recovered_turns)
}

// The ending is durable before calls settle so their audit entries can
// include its reason. A later startup retries any settlement left unfinished.
async fn settle_recovered_calls(
    storage: &dyn Storage,
    turn_id: uuid::Uuid,
    ending: &TurnState,
) -> Result<(), StorageError> {
    let (result, status) = swage_storage::store::started_call_settlement(ending);
    storage
        .settle_started_tool_calls(turn_id, result, status)
        .await?;
    Ok(())
}

/// Why an incomplete child stopped, as its own record says: the ending
/// account the runtime left on its thread when the response was cut short,
/// or the turn's failure message, or that it stopped short.
async fn incomplete_account(storage: &dyn Storage, child: &Turn) -> Result<String, StorageError> {
    let rows: Vec<_> = storage
        .list_messages_by_thread(child.thread_id)
        .await?
        .into_iter()
        .filter(|message| message.turn_id == Some(child.id))
        .collect();
    let start = swage_storage::model::ending_account_start(&rows, |message| {
        swage_storage::model::TurnRow {
            reply: message.role == swage_core::Role::Assistant,
            origin: message.origin,
            delivered: message.delivered,
        }
    });
    let account = (start < rows.len()).then(|| {
        rows[start..]
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(account
        .or_else(|| child.failure_message.clone())
        .unwrap_or_else(|| "the turn stopped short of completing".to_owned()))
}

/// Send each outstanding child's outcome through the mailbox, then queue the
/// conversation's continuation with its original attendance and destinations.
async fn resume_delegating_parent(
    storage: &dyn Storage,
    topic_store: &dyn TopicStore,
    router: &MessageRouter,
    session: &Session,
    parent: &Turn,
    lifetime: &impl Fn(&swage_core::ScopeLocation, &str) -> u64,
) -> Result<(), StorageError> {
    for child in storage.list_child_turns(parent.id).await? {
        let Some(delegate) = storage
            .find_delegate_for_thread(child.thread_id, child.created_at)
            .await?
        else {
            crate::record_durability::record_reconstruction_gap(
                storage,
                Some(session.id),
                parent.id,
                "delegation result after a restart",
                &format!(
                    "no delegate message names the child thread {}",
                    child.thread_id
                ),
            )
            .await
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
            continue;
        };
        if storage
            .list_by_correlation(delegate.id)
            .await?
            .iter()
            .any(|message| message.kind == MessageKind::Result)
        {
            continue;
        }

        send_child_outcome(
            storage,
            topic_store,
            router,
            (session.id, parent),
            &delegate,
            child,
            lifetime,
        )
        .await?;
    }

    // What the person stopped does not go on once Swage opens again.
    if storage
        .end_stopped_turn(parent.thread_id, parent.id)
        .await?
    {
        return Ok(());
    }

    if parent.attribution.automation_owned {
        // Automation recovery owns the next step for this turn, which ends
        // here in one write with its reason, its calls and its thread.
        storage
            .end_turn(
                parent.thread_id,
                parent.id,
                None,
                Vec::new(),
                TurnEnding::Interrupted(TURN_RECOVERY_REASON.to_owned()),
            )
            .await?;
        return Ok(());
    }

    // A parent that drained the queue continues for the inputs it admitted:
    // their attendance and destinations, not those of a neighbour refused
    // at admission. Any other parent keeps its own attribution.
    // Work it had taken up goes on under the Stops and for the schedules it
    // already had.
    let (attended, delivery_targets, turn_options) =
        match storage.admitted_queued_sources(parent.id).await? {
            Some(sources) => (
                sources.iter().any(|source| source.attended),
                sources
                    .iter()
                    .flat_map(|source| source.delivery_targets.iter().cloned())
                    .collect(),
                Some(crate::resumption::carried_by(storage, parent.id, &sources).await?)
                    .filter(swage_storage::QueuedTurnOptions::continues_work),
            ),
            None => (
                parent.attribution.attended,
                parent.attribution.delivery_targets.clone(),
                None,
            ),
        };
    let channel_message_ids = storage
        .list_channel_messages_by_turn(parent.id)
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();
    storage
        .enqueue_delegation_continuation(
            parent.id,
            TURN_RECOVERY_REASON,
            NewQueuedTurnInput {
                own_turn: false,
                requested_model: None,
                turn_options,
                skill_names: Vec::new(),
                delivery_targets,
                client_id: None,
                attended,
                session_id: session.id,
                thread_id: parent.thread_id,
                origin: MessageOrigin::Delegation,
                content: "The gateway restarted while this turn was waiting on a delegated agent. Continue from here.".to_owned(),
                attachments: Vec::new(),
                schedule_run_id: None,
                channel_message_ids,
                limits_handed_on: parent.attribution.limits_handed_on.clone(),
            },
        )
        .await?;
    Ok(())
}

/// Send the outcome of `child`, which `delegate` started for `parent`, as the
/// result its running would have sent.
async fn send_child_outcome(
    storage: &dyn Storage,
    topic_store: &dyn TopicStore,
    router: &MessageRouter,
    (parent_session, parent): (uuid::Uuid, &Turn),
    delegate: &swage_storage::AgentMessage,
    child: Turn,
    lifetime: &impl Fn(&swage_core::ScopeLocation, &str) -> u64,
) -> Result<(), StorageError> {
    let mut payload = match child.state {
        TurnState::Completed => serde_json::json!({
            "response": child.assistant_response.as_deref().unwrap_or_default(),
        }),
        TurnState::Incomplete => serde_json::json!({
            "response": child.assistant_response.as_deref().unwrap_or_default(),
            "incomplete_reason": incomplete_account(storage, &child).await?,
        }),
        TurnState::Refused => serde_json::json!({
            "error": "the delegated agent refused the task",
            "refused": true,
            "response": child.assistant_response,
        }),
        TurnState::Failed => serde_json::json!({
            "error": child.failure_message.as_deref().unwrap_or("the delegated turn failed"),
        }),
        TurnState::Cancelled => serde_json::json!({
            "error": swage_agent::STOPPED_DELEGATE,
            "stopped": true,
        }),
        _ => serde_json::json!({
            "error": "cut off by a gateway restart before completing; its work so far is on its thread",
        }),
    };
    if let Some(structured) = child.structured_output {
        payload["structured_output"] = structured;
    }
    let route = swage_agent::ResultRoute {
        child_session_id: storage
            .get(child.thread_id)
            .await?
            .map(|thread| thread.session_id),
        child_thread_id: child.thread_id,
        child_turn_id: child.id,
        parent_session_id: Some(parent_session),
        parent_thread_id: Some(parent.thread_id),
        parent_turn_id: Some(parent.id),
    };
    let scope = match delegate.topic_id {
        Some(id) => topic_store
            .get(id)
            .await?
            .ok_or_else(|| {
                StorageError::QueryFailed(format!("delegation topic {id} no longer exists"))
            })?
            .location(),
        None => swage_core::ScopeLocation::General,
    };
    router
        .send_message(route.answer(delegate, lifetime(&scope, &child.agent_id), payload))
        .await
        .map_err(|error| match error {
            AgentError::StorageFailed(error) => error,
            error => StorageError::QueryFailed(error.to_string()),
        })?;
    Ok(())
}

/// Tell each conversation what became of the helpers it had sent off to work
/// beside it when Swage closed. Every turn has been settled by now.
async fn answer_for_helpers(
    storage: &dyn Storage,
    topic_store: &dyn TopicStore,
    router: &MessageRouter,
    lifetime: &impl Fn(&swage_core::ScopeLocation, &str) -> u64,
) -> Result<(), StorageError> {
    for delegate in storage.list_unanswered_helpers().await? {
        let Some(child_turn) = delegate.payload["_turn_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        else {
            continue;
        };
        let Some(child) = storage.get_turn(child_turn).await? else {
            continue;
        };
        let Some(parent) = async {
            match child.parent_turn_id {
                Some(id) => storage.get_turn(id).await,
                None => Ok(None),
            }
        }
        .await?
        else {
            continue;
        };
        let Some(thread) = storage.get(parent.thread_id).await? else {
            continue;
        };
        send_child_outcome(
            storage,
            topic_store,
            router,
            (thread.session_id, &parent),
            &delegate,
            child,
            lifetime,
        )
        .await?;
    }
    Ok(())
}

/// Counts returned by [`recover_orphaned_background_runs`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BackgroundRunRecoveryCounts {
    pub schedule_runs_ended: u64,
    pub background_jobs_retried: u64,
}

/// Repair background maintenance rows left mid-run by an unclean shutdown.
///
/// A schedule run cannot go on, since it belongs to a previous process. It is
/// ended by what it had recorded: completed where its output had reached every
/// destination, and failed or stopped otherwise. Attachment jobs are moved back to
/// `retried`, which is already part of the runnable-job selector and lets
/// ingestion safely resume on the next tick.
pub async fn recover_orphaned_background_runs(
    storage: &dyn Storage,
) -> Result<BackgroundRunRecoveryCounts, StorageError> {
    Ok(BackgroundRunRecoveryCounts {
        schedule_runs_ended: storage
            .recover_incomplete_schedule_runs(SCHEDULE_INTERRUPTION_REASON)
            .await?,
        background_jobs_retried: storage
            .recover_running_background_jobs("gateway stopped while background job was running")
            .await?,
    })
}

/// Counts returned by [`recover_expired_approvals`].
#[derive(Debug, Default)]
pub struct ApprovalRecoveryCounts {
    /// Approvals that timed out and had the Reject policy applied (turn reset
    /// to Processing so the agent can continue with rejection feedback).
    pub rejected_by_timeout: u64,
    /// Approvals that timed out and had the Interrupt policy applied (turn
    /// set to Interrupted — no further agent execution).
    pub interrupted_by_timeout: u64,
    /// Questions still waiting for an answer when the gateway stopped,
    /// with no timer or one that had not run out (turn set to Interrupted).
    pub unanswered_at_restart: u64,
    /// Questions left open to their conversations, their turns ended.
    pub left_waiting: u64,
    /// Approvals cleaned up because their parent turn no longer exists
    /// (deleted during downtime).
    pub orphaned_cleaned: u64,
}

/// Expire questions whose turn or reply action stopped with the gateway,
/// interrupt any waiting turn and clean up questions whose parent was lost.
/// A session question is left as it is, also past its deadline: the timers
/// [`crate::question::deadline::restore_timers`] starts settle it, with what
/// follows from its running out.
///
/// Errors during individual approval/turn updates are logged and skipped
/// (fail-open) — a single storage problem should not prevent the rest of
/// recovery from proceeding. The function returns `Err` only if the initial
/// `list_all_pending` or `cleanup_orphaned_approvals` query fails.
pub async fn recover_expired_approvals(
    storage: &dyn Storage,
) -> Result<ApprovalRecoveryCounts, StorageError> {
    use swage_protocol::client::question::QuestionOwner;

    let mut counts = ApprovalRecoveryCounts::default();

    let pending = storage.list_all_pending().await?;
    let now = chrono::Utc::now();

    for approval in pending {
        let timed_out = approval.timeout_at.is_some_and(|deadline| deadline <= now);
        if matches!(approval.owner, QuestionOwner::Session(_)) {
            continue;
        }
        let reason = if timed_out {
            "approval timed out during gateway downtime"
        } else {
            "the gateway restarted before the question was answered"
        };

        // A question that can go on waiting is left to its conversation; the
        // turn that asked it still ends here.
        if !timed_out && let QuestionOwner::Turn(turn_id) = approval.owner {
            match crate::question::waiting::keep_through_restart(storage, &approval).await {
                Ok(true) => {
                    counts.left_waiting += 1;
                    if let Err(error) = storage
                        .end_turn_with_reason(
                            turn_id,
                            TurnState::Interrupted,
                            "the gateway restarted while the turn waited for an answer; the question is still open",
                        )
                        .await
                    {
                        warn!(approval_id = %approval.id, %turn_id, %error, "failed to interrupt the turn whose question is still open");
                    }
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    warn!(approval_id = %approval.id, %error, "failed to keep a question through the restart")
                }
            }
        }

        // Attempt to mark the approval as Expired. Returns false if it was
        // already in a terminal state (e.g., decided just before shutdown).
        let updated = match storage
            .update_approval_state(approval.id, ApprovalState::Expired, Some(reason))
            .await
        {
            Ok(did_update) => did_update,
            Err(e) => {
                warn!(
                    approval_id = %approval.id,
                    error = %e,
                    "failed to update approval state during startup recovery"
                );
                continue;
            }
        };

        if !updated {
            // Already in a terminal state — no turn state change needed.
            continue;
        }
        // A reply action's question has no turn to settle: the control's
        // request ended with the gateway.
        // Both policies result in Interrupted at startup — no live agent
        // exists to consume a rejection, so Processing would orphan the turn
        // permanently (blocking the conversation with TurnInProgress).
        if let QuestionOwner::Turn(turn_id) = approval.owner
            && let Err(e) = storage
                .end_turn_with_reason(turn_id, TurnState::Interrupted, reason)
                .await
        {
            warn!(
                approval_id = %approval.id,
                %turn_id,
                policy = ?approval.timeout_policy,
                error = %e,
                "failed to interrupt the turn whose question expired"
            );
            continue;
        }
        if !timed_out {
            counts.unanswered_at_restart += 1;
        } else {
            match approval.timeout_policy {
                ApprovalTimeoutPolicy::Reject => counts.rejected_by_timeout += 1,
                ApprovalTimeoutPolicy::Interrupt => counts.interrupted_by_timeout += 1,
            }
        }
    }

    // Clean up any approvals whose turns were deleted during downtime.
    counts.orphaned_cleaned = storage.cleanup_orphaned_approvals().await?;

    // Expire stale agent messages that outlived their TTL during downtime.
    match storage.expire_due_messages().await {
        Ok(0) => {}
        Ok(n) => {
            info!(
                expired = n,
                "expired stale agent messages during startup recovery"
            );
        }
        Err(e) => {
            warn!(error = %e, "failed to expire stale agent messages during startup");
        }
    }

    Ok(counts)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn shutdown_does_not_resume_a_delegating_turn_the_person_stopped() {
        use swage_storage::{NewTurn, TurnState};
        let (state, session_id) = crate::test_support::make_state_with_session(Vec::new()).await;
        let thread = crate::thread_selection::resolve_thread_for_session(
            state.storage.as_ref(),
            session_id,
            None,
        )
        .await
        .unwrap();
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Delegating,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let session = state.turn_ownership.session(session_id);
        let _owner = session
            .claim()
            .await
            .unwrap()
            .start(turn.id, Default::default());
        assert_eq!(
            session
                .stop(crate::turn::STOPPED_BY_PERSON.into(), async |_| {})
                .await,
            Some(turn.id)
        );
        shutdown_active_turns(&state).await;
        let turn = state.storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Cancelled);
        assert!(!turn.resume_delegation);
    }
    use std::sync::Arc;

    use swage_core::{MessageStatus, Role};
    use swage_storage::model::{NewSession, NewThread, NewTurn, TurnAttribution, TurnState};
    use swage_storage::store::{SessionStore, ThreadStore, TopicStore, TurnStore};

    use super::*;
    use crate::test_support::MockStorage;
    use uuid::Uuid;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Build a MockStorage pre-populated with in-progress and completed turns
    /// (all belonging to a single thread).
    async fn make_storage(
        processing: usize,
        delegating: usize,
        completed: usize,
    ) -> Arc<MockStorage> {
        let storage = Arc::new(MockStorage::new());

        // Create the topic → session → thread hierarchy required for FK integrity.
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".to_string(),
            },
        )
        .await
        .unwrap();
        let thread_id = thread.id;

        for _ in 0..processing {
            storage
                .create_turn(NewTurn {
                    thread_id,
                    agent_id: "gateway".to_string(),
                    state: TurnState::Processing,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap();
        }

        for _ in 0..delegating {
            storage
                .create_turn(NewTurn {
                    thread_id,
                    agent_id: "gateway".to_string(),
                    state: TurnState::Delegating,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap();
        }

        for _ in 0..completed {
            // Create as Processing (the normal pre-terminal state), then
            // immediately transition to Completed.
            let turn = storage
                .create_turn(NewTurn {
                    thread_id,
                    agent_id: "gateway".to_string(),
                    state: TurnState::Processing,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            storage
                .update_turn_state(turn.id, TurnState::Completed)
                .await
                .unwrap();
        }

        storage
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn recovery_marks_in_progress_interrupted_leaves_completed_untouched() {
        let storage = make_storage(2, 0, 1).await;

        let count = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert_eq!(count, 2, "should report 2 recovered turns");

        let db = storage.db.lock().await;
        let n_interrupted = db
            .turns
            .values()
            .filter(|t| t.state == TurnState::Interrupted)
            .count();
        let n_completed = db
            .turns
            .values()
            .filter(|t| t.state == TurnState::Completed)
            .count();
        let n_processing = db
            .turns
            .values()
            .filter(|t| t.state == TurnState::Processing)
            .count();

        assert_eq!(n_interrupted, 2, "2 orphaned turns should be Interrupted");
        assert_eq!(n_completed, 1, "Completed turn should be unchanged");
        assert_eq!(n_processing, 0, "no turns should remain Processing");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_accounts_queued_input_a_cut_off_drain_never_admitted() {
        recovery_accounts_a_cut_off_drain(false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_accounts_queued_input_of_a_turn_shutdown_interrupted() {
        recovery_accounts_a_cut_off_drain(true).await;
    }

    /// A drain whose turn never admitted its queued input — still open, or
    /// already interrupted by the shutdown that cut it off — leaves that
    /// input accounted refused after recovery, with its message kept.
    async fn recovery_accounts_a_cut_off_drain(interrupted_by_shutdown: bool) {
        use swage_storage::store::{
            MessageStore, SessionStore, ThreadStore, TopicStore, TurnQueueStore,
        };
        use swage_storage::turn_input_account::InputOutcome;

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::general_scope(storage.as_ref()).await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            swage_storage::model::NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap();
        storage
            .enqueue_turn_input(NewQueuedTurnInput {
                own_turn: false,
                requested_model: None,
                turn_options: None,
                skill_names: Vec::new(),
                delivery_targets: Vec::new(),
                attended: true,
                client_id: None,
                session_id: session.id,
                thread_id: thread.id,
                origin: MessageOrigin::User,
                content: "cut off".into(),
                attachments: Vec::new(),
                schedule_run_id: None,
                channel_message_ids: Vec::new(),
                limits_handed_on: None,
            })
            .await
            .unwrap();
        // The drain's transaction committed; the gateway stopped before its
        // turn admitted the input.
        let drained = storage
            .drain_queued_turn_inputs(session.id, "gateway")
            .await
            .unwrap()
            .unwrap();
        if interrupted_by_shutdown {
            storage
                .interrupt_turn_for_shutdown(drained.turn.id, TURN_SHUTDOWN_REASON)
                .await
                .unwrap();
        }

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .unwrap();

        assert_eq!(
            storage
                .get_turn(drained.turn.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            TurnState::Interrupted
        );
        let accounts = storage.turn_input_accounts(drained.turn.id).await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].outcome, InputOutcome::Refused);
        let kept = storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| message.turn_id == Some(drained.turn.id))
            .count();
        assert_eq!(kept, 1, "the unadmitted message stays in the transcript");
    }

    #[tokio::test]
    async fn recovery_with_no_orphans_returns_zero() {
        let storage = Arc::new(MockStorage::new());

        let count = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail on empty storage");

        assert_eq!(count, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_audits_why_started_calls_could_not_report() {
        use swage_storage::model::NewToolCall;
        use swage_storage::store::ToolCallStore;
        let (storage, thread_id) = make_sqlite_with_thread().await;
        for state in [
            TurnState::Completed,
            TurnState::Cancelled,
            TurnState::Interrupted,
            TurnState::Processing,
        ] {
            let turn = storage
                .create_turn(NewTurn {
                    thread_id,
                    agent_id: "gateway".into(),
                    state: TurnState::Processing,
                    user_input: None,
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            storage
                .create_tool_call(NewToolCall {
                    execution: None,
                    turn_id: turn.id,
                    agent_id: "gateway".into(),
                    call_id: turn.id.to_string(),
                    tool: "echo".into(),
                    arguments: "{}".into(),
                    result: None,
                    model_result: None,
                    status: None,
                    duration_ms: None,
                    truncated: false,
                    total_bytes: None,
                    provider_round: 1,
                    position: 0,
                    parent_call_id: None,
                    display_summary: None,
                })
                .await
                .unwrap();
            match state {
                TurnState::Interrupted => storage
                    .interrupt_turn_for_shutdown(turn.id, TURN_SHUTDOWN_REASON)
                    .await
                    .unwrap(),
                TurnState::Processing => {}
                _ => storage.update_turn_state(turn.id, state).await.unwrap(),
            }
        }
        assert_eq!(
            recover_orphaned_turns(
                storage.as_ref(),
                storage.as_ref(),
                &MessageRouter::new(storage.clone(), None)
            )
            .await
            .unwrap(),
            1
        );
        let mut interruption_reasons = Vec::new();
        for turn in storage.list_turns_by_thread(thread_id).await.unwrap() {
            let call = storage
                .list_tool_calls_by_turn(turn.id)
                .await
                .unwrap()
                .pop()
                .unwrap();
            let (expected_result, expected_status) = match turn.state {
                TurnState::Completed => (
                    swage_storage::store::TOOL_RESULT_UNAVAILABLE,
                    swage_storage::store::TOOL_RESULT_UNAVAILABLE_STATUS,
                ),
                TurnState::Cancelled => (
                    swage_storage::store::CANCELLED_TOOL_RESULT,
                    swage_storage::store::CANCELLED_TOOL_STATUS,
                ),
                _ => (
                    swage_storage::store::INTERRUPTED_TOOL_RESULT,
                    swage_storage::store::INTERRUPTED_TOOL_STATUS,
                ),
            };
            assert_eq!(
                call.status.as_deref(),
                Some(expected_status),
                "terminal turn {:?} settled a call with the wrong status",
                turn.state
            );
            assert_eq!(call.result.as_deref(), Some(expected_result));
            assert!(
                call.model_result
                    .as_deref()
                    .is_some_and(|result| result.contains(expected_result)),
                "replay must explain the missing result for {:?}",
                turn.state
            );
            let events = swage_storage::AuditStore::list_audit_events_filtered(
                &*storage,
                swage_storage::model::AuditEventFilter {
                    entity_kind: Some("tool_call".into()),
                    entity_id: Some(call.id.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let [event] = events.as_slice() else {
                panic!("expected one call settlement event: {events:?}");
            };
            if turn.state == TurnState::Interrupted {
                let reason = event.metadata["reason"].as_str().unwrap();
                assert_eq!(turn.failure_message.as_deref(), Some(reason));
                assert_interruption_audit(&storage, turn.id, reason).await;
                interruption_reasons.push(reason.to_owned());
            } else {
                assert!(event.metadata["reason"].is_null());
            }
        }
        interruption_reasons.sort_unstable();
        let mut expected = [TURN_RECOVERY_REASON, TURN_SHUTDOWN_REASON];
        expected.sort_unstable();
        assert_eq!(interruption_reasons, expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_leaves_a_branchs_unfinished_call_at_the_cut() {
        use swage_core::Role;
        use swage_storage::model::{NewMessage, NewToolCall};
        use swage_storage::store::{MessageStore, ToolCallStore};

        let (storage, thread_id) = make_sqlite_with_thread().await;
        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let call = storage
            .create_tool_call(NewToolCall {
                turn_id: turn.id,
                agent_id: "gateway".into(),
                call_id: "unfinished".into(),
                tool: "echo".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                execution: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        let reply = storage
            .create_message(NewMessage {
                thread_id,
                attachments: vec![],
                turn_id: Some(turn.id),
                role: Role::Assistant,
                origin: MessageOrigin::Assistant,
                delivered: false,
                content: "Still working".into(),
                position: 0,
                agent_id: "gateway".into(),
            })
            .await
            .unwrap();
        let branch = storage
            .create_branch(thread_id, reply.id, false)
            .await
            .unwrap();

        storage
            .update_tool_call_result(
                call.id,
                "successfully finished",
                "successfully finished",
                "success",
                1,
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        storage
            .update_turn_state(turn.id, TurnState::Completed)
            .await
            .unwrap();
        let copied = storage
            .list_turns_by_thread(branch.child_thread_id)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(copied.state, TurnState::BranchPrefix);

        recover_orphaned_turns(
            storage.as_ref(),
            storage.as_ref(),
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .unwrap();

        let calls = storage.list_tool_calls_by_turn(copied.id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("expected one copied call")
        };
        assert_eq!(call.call_id, "unfinished");
        assert!(call.status.is_none());
        assert!(call.result.is_none());
        assert!(call.model_result.is_none());
        let source = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
        assert_eq!(source[0].status.as_deref(), Some("success"));
    }

    #[tokio::test]
    async fn recovery_marks_delegating_turns_interrupted() {
        let storage = make_storage(0, 1, 0).await;

        let count = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert_eq!(count, 1, "delegating turn should be recovered");

        let db = storage.db.lock().await;
        let n_interrupted = db
            .turns
            .values()
            .filter(|t| t.state == TurnState::Interrupted)
            .count();
        let n_delegating = db
            .turns
            .values()
            .filter(|t| t.state == TurnState::Delegating)
            .count();

        assert_eq!(
            n_interrupted, 1,
            "delegating turn should become Interrupted"
        );
        assert_eq!(n_delegating, 0, "no turns should remain Delegating");
    }

    /// A parent cut off while delegating resumes: each child's fate reaches
    /// the parent agent's mailbox as a pending Result under the delegate that
    /// started it — the child's own result when it completed, a cut-off
    /// account when it was in flight — and a continuation input waits on the
    /// parent's session for the startup drain.
    #[tokio::test]
    async fn recovery_resumes_a_delegating_parent_with_its_childrens_fates() {
        use swage_core::{MessageKind, MessageStatus};
        use swage_storage::model::NewAgentMessage;
        use swage_storage::store::{AgentMessageStore, TurnQueueStore};

        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let parent = drained_delegating_parent(
            &storage,
            session.id,
            thread.id,
            &[(MessageOrigin::User, true, Vec::new())],
        )
        .await;

        // Four children: one completed before the restart, one that stopped
        // short, one cut off by the restart, and a detached one whose own
        // Result still waits in the mailbox.
        let mut delegates = Vec::new();
        for (agent, state, response) in [
            (
                "surveyor",
                TurnState::Completed,
                Some("The survey: three findings."),
            ),
            ("drafter", TurnState::Incomplete, Some("Half the draft.")),
            ("reviewer", TurnState::Processing, None),
            ("scout", TurnState::Completed, Some("Scouted.")),
            ("critic", TurnState::Refused, Some("I will not write that.")),
            ("builder", TurnState::Failed, None),
            ("stopped", TurnState::Cancelled, None),
        ] {
            let child_session = storage
                .create_session(NewSession {
                    agent_id: agent.to_string(),
                    ..swage_storage::fixtures::new_session(topic.id)
                })
                .await
                .unwrap();
            let child_thread = ThreadStore::create(
                &*storage,
                NewThread {
                    session_id: child_session.id,
                    agent_id: agent.to_string(),
                },
            )
            .await
            .unwrap();
            // The delegate starts the child: it is on the record before the
            // child's turn, as the executor writes them.
            let delegate = storage
                .create_agent_message(NewAgentMessage {
                    topic_id: None,
                    lifetime_secs: 86_400,
                    sender_agent_id: "lead".to_string(),
                    recipient_agent_id: agent.to_string(),
                    kind: MessageKind::Delegate,
                    correlation_id: None,
                    payload: serde_json::json!({
                        "task": "the task",
                        "_thread_id": child_thread.id.to_string(),
                    }),
                })
                .await
                .unwrap();
            let child = storage
                .create_turn(NewTurn {
                    thread_id: child_thread.id,
                    agent_id: agent.to_string(),
                    state,
                    user_input: Some("the task".to_string()),
                    parent_turn_id: Some(parent.id),
                })
                .await
                .unwrap();
            if let Some(response) = response {
                storage
                    .db
                    .lock()
                    .await
                    .turns
                    .get_mut(&child.id)
                    .unwrap()
                    .assistant_response = Some(response.to_string());
            }
            if agent == "builder" {
                storage
                    .db
                    .lock()
                    .await
                    .turns
                    .get_mut(&child.id)
                    .unwrap()
                    .failure_message = Some("the build tool crashed".to_string());
            }
            if agent == "surveyor" {
                storage
                    .db
                    .lock()
                    .await
                    .turns
                    .get_mut(&child.id)
                    .unwrap()
                    .structured_output = Some(serde_json::json!({ "findings": 3 }));
            }
            if agent == "scout" {
                // The detached child's own Result, written by its executor and
                // not yet claimed: the record of its fate already.
                storage
                    .create_agent_message(NewAgentMessage {
                        topic_id: None,
                        lifetime_secs: 86_400,
                        sender_agent_id: "scout".to_string(),
                        recipient_agent_id: "lead".to_string(),
                        kind: MessageKind::Result,
                        correlation_id: Some(delegate.id),
                        payload: serde_json::json!({
                            "response": "Scouted.",
                            "child_session_id": child_session.id,
                            "child_thread_id": child_thread.id,
                            "parent_session_id": session.id,
                            "parent_thread_id": thread.id,
                        }),
                    })
                    .await
                    .unwrap();
            }
            delegates.push((agent, delegate.id, child_session.id, child_thread.id));
        }

        let recovered = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");
        assert_eq!(recovered, 2, "the parent and the in-flight child");
        assert_eq!(
            storage.get_turn(parent.id).await.unwrap().unwrap().state,
            TurnState::Interrupted
        );

        // Each child's fate waits in the lead's mailbox under its delegate.
        let pending = storage.list_pending_for_agent("lead").await.unwrap();
        let results: Vec<_> = pending
            .iter()
            .filter(|m| m.kind == MessageKind::Result)
            .collect();
        assert_eq!(
            results.len(),
            7,
            "one Result per child, the scout's its own: {pending:?}"
        );
        for (agent, delegate_id, child_session_id, child_thread_id) in &delegates {
            let under: Vec<_> = results
                .iter()
                .filter(|m| m.correlation_id == Some(*delegate_id))
                .collect();
            assert_eq!(
                under.len(),
                1,
                "exactly one Result under {agent}'s delegate"
            );
            let result = under[0];
            if *agent == "scout" {
                assert_eq!(
                    result.payload["response"], "Scouted.",
                    "the scout's own Result stands; recovery wrote no second"
                );
                assert_eq!(
                    result.payload["parent_session_id"],
                    serde_json::json!(session.id),
                    "the child's original result already addresses the parent"
                );
                continue;
            }
            assert_eq!(result.sender_agent_id, *agent);
            assert_eq!(result.status, MessageStatus::Pending);
            assert_eq!(
                result.payload["child_session_id"],
                serde_json::json!(child_session_id)
            );
            assert_eq!(
                result.payload["child_thread_id"],
                serde_json::json!(child_thread_id)
            );
            assert_eq!(
                result.payload["parent_session_id"],
                serde_json::json!(session.id),
                "the Result names the parent's session, so only that session's turn delivers it"
            );
            assert_eq!(
                result.payload["parent_thread_id"],
                serde_json::json!(thread.id),
                "and the parent's thread, so no sibling thread of the session takes it"
            );
            match *agent {
                "surveyor" => {
                    assert_eq!(result.payload["response"], "The survey: three findings.");
                    assert_eq!(
                        result.payload["structured_output"],
                        serde_json::json!({ "findings": 3 })
                    );
                }
                "drafter" => {
                    assert_eq!(result.payload["response"], "Half the draft.");
                    assert!(
                        result.payload.get("structured_output").is_none(),
                        "a child with no structured output carries no key for it: {}",
                        result.payload
                    );
                    assert!(result.payload["incomplete_reason"].is_string());
                }
                "critic" => {
                    assert_eq!(result.payload["refused"], true);
                    assert_eq!(result.payload["response"], "I will not write that.");
                    assert!(result.payload["error"].is_string());
                }
                "stopped" => {
                    assert_eq!(result.payload["error"], swage_agent::STOPPED_DELEGATE);
                    assert_eq!(result.payload["stopped"], true);
                }
                "builder" => {
                    assert_eq!(result.payload["error"], "the build tool crashed");
                    assert!(result.payload.get("refused").is_none());
                }
                _ => assert!(
                    result.payload["error"]
                        .as_str()
                        .is_some_and(|e| e.contains("cut off by a gateway restart")),
                    "{:?}",
                    result.payload
                ),
            }
        }

        // The continuation waits on the parent's session for the startup
        // drain, attended: this is a person's session, not a worker's.
        let queued = storage.list_queued_turn_inputs(session.id).await.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].thread_id, thread.id);
        assert_eq!(queued[0].origin, swage_storage::MessageOrigin::Delegation);
        assert!(queued[0].attended);
        assert!(
            queued[0]
                .content
                .contains("The gateway restarted while this turn was waiting")
        );
    }

    /// A parent turn started from the queue — as a person's or a channel's
    /// turn is — from the inputs given as (origin, attended, delivery
    /// targets), and left `Delegating` as a restart would find it.
    async fn drained_delegating_parent(
        storage: &MockStorage,
        session_id: Uuid,
        thread_id: Uuid,
        inputs: &[(MessageOrigin, bool, Vec<serde_json::Value>)],
    ) -> Turn {
        use swage_storage::store::TurnQueueStore;
        for (origin, attended, delivery_targets) in inputs {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    own_turn: false,
                    requested_model: None,
                    turn_options: None,
                    skill_names: Vec::new(),
                    delivery_targets: delivery_targets.clone(),
                    client_id: None,
                    attended: *attended,
                    session_id,
                    thread_id,
                    origin: *origin,
                    content: format!("an input of origin {origin:?}"),
                    attachments: Vec::new(),
                    schedule_run_id: None,
                    channel_message_ids: Vec::new(),
                    limits_handed_on: None,
                })
                .await
                .unwrap();
        }
        let drained = storage
            .drain_queued_turn_inputs(session_id, "lead")
            .await
            .unwrap()
            .expect("the queued inputs drain into a turn");
        admit_drained(storage, &drained).await;
        storage
            .update_turn_state(drained.turn.id, TurnState::Delegating)
            .await
            .unwrap();
        storage.get_turn(drained.turn.id).await.unwrap().unwrap()
    }

    /// Admit every input of `drained`, as a turn that went on to delegate
    /// has.
    async fn admit_drained(
        storage: &dyn swage_storage::Storage,
        drained: &swage_storage::DrainedTurnQueue,
    ) {
        storage
            .settle_queued_input(
                drained.turn.id,
                swage_storage::QueuedInputAdmission::Admitted(
                    drained
                        .messages
                        .iter()
                        .map(|message| (message.id, message.content.clone()))
                        .collect(),
                ),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn startup_recovers_delegation_results_with_an_invalid_child_config() {
        use swage_storage::store::{AgentMessageStore, TurnQueueStore};

        let root = tempfile::tempdir().expect("configuration root");
        let storage = make_storage(0, 1, 0).await;
        let topic = storage.general_scope().await.expect("general scope");
        let session = storage
            .list_by_topic(topic.id)
            .await
            .expect("sessions")
            .remove(0);
        let thread = storage
            .list_by_session(session.id)
            .await
            .expect("threads")
            .remove(0);
        let parent = storage
            .list_turns_by_thread(thread.id)
            .await
            .expect("turns")
            .remove(0);
        let mut delegates = Vec::new();
        for (agent, settings, expected_lifetime) in [
            ("broken", "invalid TOML =", 3600),
            ("valid", "[communication]\nmessage_ttl_secs = 73\n", 73),
        ] {
            let dir = topic.location().agent_dir(root.path(), agent);
            std::fs::create_dir_all(&dir).expect("agent directory");
            std::fs::write(dir.join("config.toml"), settings).expect("agent configuration");
            let (_, delegate) =
                delegated_child(&storage, topic.id, &parent, agent, TurnState::Processing).await;
            delegates.push((delegate.id, expected_lifetime));
        }
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.communication.message_ttl_secs = 3600;
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );

        recover_orphaned_turns_at_startup(&state)
            .await
            .expect("startup recovery");
        recover_orphaned_turns_at_startup(&state)
            .await
            .expect("repeated startup recovery");

        for (delegate, expected_lifetime) in delegates {
            let messages = storage
                .list_by_correlation(delegate)
                .await
                .expect("correlated messages");
            let results: Vec<_> = messages
                .iter()
                .filter(|msg| msg.kind == MessageKind::Result)
                .collect();
            assert_eq!(results.len(), 1);
            let result = results[0];
            assert_eq!(
                result.expires_at_ms,
                Some(result.created_at.timestamp_millis() + expected_lifetime * 1000),
            );
            assert!(
                result.payload["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("gateway restart"))
            );
        }
        let queued = storage
            .list_queued_turn_inputs(session.id)
            .await
            .expect("continuation queue");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].thread_id, thread.id);
    }

    /// A child of `parent` on its own session: its delegate message, then
    /// its turn in `state`, as the executor writes them.
    async fn delegated_child(
        storage: &MockStorage,
        topic_id: Uuid,
        parent: &Turn,
        agent: &str,
        state: TurnState,
    ) -> (Turn, swage_storage::model::AgentMessage) {
        use swage_storage::model::NewAgentMessage;
        use swage_storage::store::AgentMessageStore;
        let child_session = storage
            .create_session(NewSession {
                agent_id: agent.to_string(),
                ..swage_storage::fixtures::new_session(topic_id)
            })
            .await
            .unwrap();
        let child_thread = ThreadStore::create(
            storage,
            NewThread {
                session_id: child_session.id,
                agent_id: agent.to_string(),
            },
        )
        .await
        .unwrap();
        let delegate = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: parent.agent_id.clone(),
                recipient_agent_id: agent.to_string(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({
                    "task": "work",
                    "_thread_id": child_thread.id.to_string(),
                }),
            })
            .await
            .unwrap();
        let child = storage
            .create_turn(NewTurn {
                thread_id: child_thread.id,
                agent_id: agent.to_string(),
                state,
                user_input: Some("work".to_string()),
                parent_turn_id: Some(parent.id),
            })
            .await
            .unwrap();
        (child, delegate)
    }

    /// A channel's turn resumes where it was going: the continuation
    /// carries the delivery targets the original input named and runs
    /// unattended, as the channel's own turns do.
    #[tokio::test]
    async fn recovery_continues_a_channel_turn_to_its_own_destinations() {
        use swage_storage::store::{ChannelQueueStore, TurnQueueStore};

        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        // The chat's message, presented by the parent's turn: the turn's
        // destination is the chat the row came from, resolved by the drain
        // from the row, so the row is what the continuation has to carry.
        storage
            .ingest_channel_inbound(
                vec![swage_storage::NewChannelInboundMessage {
                    integration: "telegram".into(),
                    account: "ops".into(),
                    conversation: "chat-7".into(),
                    external_id: "update-1".into(),
                    sender: "ben".into(),
                    content: "Delegate the survey.".into(),
                    ..Default::default()
                }],
                "telegram",
                "ops",
                "update-1",
            )
            .await
            .unwrap();
        let row = storage
            .list_pending_channel_messages()
            .await
            .unwrap()
            .remove(0);
        // A second input in the same batch with an explicit target, as a
        // schedule's delivery names one.
        let target = serde_json::json!({
            "integration": "telegram",
            "account": "ops",
            "conversation": "chat-9",
        });
        for (channel_message_ids, delivery_targets) in [
            (vec![row.id], Vec::new()),
            (Vec::new(), vec![target.clone()]),
        ] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    own_turn: false,
                    requested_model: None,
                    turn_options: None,
                    skill_names: Vec::new(),
                    delivery_targets,
                    client_id: None,
                    attended: false,
                    session_id: session.id,
                    thread_id: thread.id,
                    origin: MessageOrigin::User,
                    content: "an input".to_string(),
                    attachments: Vec::new(),
                    schedule_run_id: None,
                    channel_message_ids,
                    limits_handed_on: None,
                })
                .await
                .unwrap();
        }
        let drained = storage
            .drain_queued_turn_inputs(session.id, "lead")
            .await
            .unwrap()
            .expect("the queued inputs drain into a turn");
        admit_drained(&*storage, &drained).await;
        assert_eq!(
            drained.channel_origins.len(),
            1,
            "the drain resolved the chat"
        );
        storage
            .update_turn_state(drained.turn.id, TurnState::Delegating)
            .await
            .unwrap();
        let parent = storage.get_turn(drained.turn.id).await.unwrap().unwrap();
        delegated_child(&storage, topic.id, &parent, "worker", TurnState::Processing).await;

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        let queued = storage.list_queued_turn_inputs(session.id).await.unwrap();
        assert_eq!(queued.len(), 1);
        assert!(!queued[0].attended, "a channel's turn runs unattended");
        assert_eq!(
            queued[0].delivery_targets,
            vec![target],
            "the continuation delivers where the original input's explicit targets did"
        );
        assert_eq!(
            queued[0].channel_message_ids,
            vec![row.id],
            "and carries the chat's row, so the drain resolves the chat as it did for the original"
        );
        let presented = storage
            .list_channel_messages_by_turn(parent.id)
            .await
            .unwrap();
        assert_eq!(
            presented.len(),
            0,
            "the row has been handed to the queued continuation"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sqlite_recovery_resumes_a_chat_parent_with_its_inbox_rows() {
        use swage_storage::store::{AgentMessageStore, ChannelQueueStore, TurnQueueStore};

        let (storage, thread_id) = make_sqlite_with_thread().await;
        let thread = ThreadStore::get(&*storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        let session_id = thread.session_id;
        storage
            .ingest_channel_inbound(
                ["parent-input", "unrelated"]
                    .into_iter()
                    .map(|external_id| swage_storage::NewChannelInboundMessage {
                        integration: "telegram".into(),
                        account: "ops".into(),
                        conversation: "chat-7".into(),
                        external_id: external_id.into(),
                        sender: "ben".into(),
                        content: "Delegate the survey.".into(),
                        ..Default::default()
                    })
                    .collect(),
                "telegram",
                "ops",
                "1",
            )
            .await
            .unwrap();
        let rows = storage.list_pending_channel_messages().await.unwrap();
        let input = NewQueuedTurnInput {
            own_turn: false,
            requested_model: None,
            turn_options: None,
            skill_names: Vec::new(),
            delivery_targets: Vec::new(),
            client_id: None,
            attended: false,
            session_id,
            thread_id,
            origin: MessageOrigin::User,
            content: "Delegate the survey.".into(),
            attachments: Vec::new(),
            schedule_run_id: None,
            channel_message_ids: vec![rows[0].id],
            limits_handed_on: Some(serde_json::json!({"preset": "workspace"})),
        };
        storage.enqueue_turn_input(input).await.unwrap();
        let original = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        admit_drained(&*storage, &original).await;
        let call_id = start_delegate_call(&storage, original.turn.id, "gateway").await;
        storage
            .update_turn_state(original.turn.id, TurnState::Delegating)
            .await
            .unwrap();
        let parent_session = storage.get_session(session_id).await.unwrap().unwrap();
        let child_session = storage
            .create_session(NewSession {
                agent_id: "worker".into(),
                origin: swage_storage::SessionOrigin::Delegation {
                    parent_session_id: session_id,
                },
                ..swage_storage::fixtures::new_session(parent_session.topic_id)
            })
            .await
            .unwrap();
        let child_thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: child_session.id,
                agent_id: "worker".into(),
            },
        )
        .await
        .unwrap();
        storage
            .create_turn(NewTurn {
                thread_id: child_thread.id,
                agent_id: "worker".into(),
                state: TurnState::Processing,
                user_input: Some("survey".into()),
                parent_turn_id: Some(original.turn.id),
            })
            .await
            .unwrap();
        storage
            .create_agent_message(swage_storage::NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "gateway".into(),
                recipient_agent_id: "worker".into(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({"_thread_id": child_thread.id}),
            })
            .await
            .unwrap();
        assert_eq!(
            storage
                .list_channel_messages_by_turn(original.turn.id)
                .await
                .unwrap()
                .len(),
            1
        );

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("SQLite recovery must enqueue the chat continuation");

        assert_interruption_audit(&storage, original.turn.id, TURN_RECOVERY_REASON).await;
        assert_recovered_delegate_call(&storage, original.turn.id, call_id, TURN_RECOVERY_REASON)
            .await;

        let queued = storage.list_queued_turn_inputs(session_id).await.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].origin, MessageOrigin::Delegation);
        assert_eq!(queued[0].thread_id, thread_id);
        assert_eq!(queued[0].channel_message_ids, vec![rows[0].id]);
        assert_eq!(
            serde_json::to_value(storage.list_pending_channel_messages().await.unwrap()).unwrap(),
            serde_json::json!([rows[1]])
        );
        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .unwrap();
        assert_eq!(
            storage.list_queued_turn_inputs(session_id).await.unwrap(),
            queued
        );
        let continued = storage
            .drain_queued_turn_inputs(session_id, "gateway")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            continued.channel_origins, original.channel_origins,
            "the continuation's reply must reach the originating chat"
        );
        assert!(original.turn.attribution.limits_handed_on.is_some());
        assert_eq!(
            continued.turn.attribution.limits_handed_on, original.turn.attribution.limits_handed_on,
            "the continuation is held to the limits its work came with"
        );
        let linked = storage
            .list_channel_messages_by_turn(continued.turn.id)
            .await
            .unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].id, rows[0].id);
        assert_eq!(
            serde_json::to_value(storage.list_pending_channel_messages().await.unwrap()).unwrap(),
            serde_json::json!([rows[1]])
        );
    }

    /// A person's message batched with a scheduled brief is the person's
    /// turn: it resumes, rather than being left to a schedule's recovery
    /// that would never answer the person.
    #[tokio::test]
    async fn recovery_resumes_a_persons_turn_batched_with_a_scheduled_brief() {
        use swage_storage::store::TurnQueueStore;

        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let parent = drained_delegating_parent(
            &storage,
            session.id,
            thread.id,
            &[
                (MessageOrigin::Schedule, false, Vec::new()),
                (MessageOrigin::User, true, Vec::new()),
            ],
        )
        .await;
        delegated_child(&storage, topic.id, &parent, "worker", TurnState::Processing).await;

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        let queued = storage.list_queued_turn_inputs(session.id).await.unwrap();
        assert_eq!(queued.len(), 1, "the person's turn resumes");
        assert!(
            queued[0].attended,
            "and attended, as the person's input was"
        );
    }

    #[tokio::test]
    async fn recovery_resumes_a_continuation_batched_with_a_scheduled_brief() {
        use swage_storage::store::{MessageStore, TurnQueueStore};
        for origin in [
            MessageOrigin::User,
            MessageOrigin::Delegation,
            MessageOrigin::Schedule,
            MessageOrigin::Workflow,
        ] {
            for continuation_first in [false, true] {
                for attended in [false, true] {
                    let storage = Arc::new(MockStorage::new());
                    let topic = storage.general_scope().await.unwrap();
                    let session = storage
                        .create_session(NewSession {
                            agent_id: "lead".into(),
                            ..swage_storage::fixtures::new_session(topic.id)
                        })
                        .await
                        .unwrap();
                    let thread = ThreadStore::create(
                        &*storage,
                        NewThread {
                            session_id: session.id,
                            agent_id: "lead".into(),
                        },
                    )
                    .await
                    .unwrap();
                    let mut inputs = vec![
                        (MessageOrigin::Schedule, false, Vec::new()),
                        (origin, attended, Vec::new()),
                    ];
                    if continuation_first {
                        inputs.reverse();
                    }
                    let parent =
                        drained_delegating_parent(&storage, session.id, thread.id, &inputs).await;
                    // Mailbox output appended after the starter inputs cannot turn
                    // a schedule's or workflow's turn into a person's turn.
                    storage
                        .append_message(swage_storage::model::AppendMessage {
                            turn_id: Some(parent.id),
                            origin: MessageOrigin::Delegation,
                            agent_id: "lead".into(),
                            ..swage_storage::fixtures::append_message(
                                thread.id,
                                Role::User,
                                "A detached child's result.",
                            )
                        })
                        .await
                        .unwrap();
                    delegated_child(&storage, topic.id, &parent, "worker", TurnState::Processing)
                        .await;
                    recover_orphaned_turns(
                        &*storage,
                        &*storage,
                        &MessageRouter::new(storage.clone(), None),
                    )
                    .await
                    .unwrap();
                    let queued = storage.list_queued_turn_inputs(session.id).await.unwrap();
                    let persons = matches!(origin, MessageOrigin::User | MessageOrigin::Delegation);
                    assert_eq!(
                        queued.len(),
                        usize::from(persons),
                        "a person's continuation must resume beside a scheduled brief: {origin:?}, continuation_first={continuation_first}, attended={attended}"
                    );
                    if persons {
                        assert_eq!(queued[0].attended, attended);
                    }
                }
            }
        }
    }

    /// A child whose own result already reached the parent's thread before
    /// the restart gets no second result.
    #[tokio::test]
    async fn recovery_writes_no_second_result_for_a_child_already_delivered() {
        use swage_storage::model::NewAgentMessage;
        use swage_storage::store::{AgentMessageStore, TurnQueueStore};

        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let parent = drained_delegating_parent(
            &storage,
            session.id,
            thread.id,
            &[(MessageOrigin::User, true, Vec::new())],
        )
        .await;
        let (_, delegate) =
            delegated_child(&storage, topic.id, &parent, "scout", TurnState::Completed).await;
        let delivered = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "scout".to_string(),
                recipient_agent_id: "lead".to_string(),
                kind: MessageKind::Result,
                correlation_id: Some(delegate.id),
                payload: serde_json::json!({ "response": "Scouted." }),
            })
            .await
            .unwrap();
        storage
            .update_agent_message_status(delivered.id, MessageStatus::Delivered, None)
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        let results: Vec<_> = storage
            .list_by_correlation(delegate.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| message.kind == MessageKind::Result)
            .collect();
        assert_eq!(results.len(), 1, "no second result: {results:?}");
        assert_eq!(results[0].status, MessageStatus::Delivered);
        let queued = storage.list_queued_turn_inputs(session.id).await.unwrap();
        assert_eq!(queued.len(), 1);
    }

    /// An incomplete child's reason is the account its runtime left on its
    /// thread, not a generic stand-in.
    #[tokio::test]
    async fn recovery_carries_an_incomplete_childs_recorded_reason() {
        use swage_core::Role;
        use swage_storage::model::AppendMessage;
        use swage_storage::store::{AgentMessageStore, MessageStore};

        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let parent = drained_delegating_parent(
            &storage,
            session.id,
            thread.id,
            &[(MessageOrigin::User, true, Vec::new())],
        )
        .await;
        let (child, delegate) = delegated_child(
            &storage,
            topic.id,
            &parent,
            "drafter",
            TurnState::Incomplete,
        )
        .await;
        storage
            .append_message(AppendMessage {
                turn_id: Some(child.id),
                origin: MessageOrigin::Platform,
                delivered: true,
                agent_id: "drafter".to_string(),
                ..swage_storage::fixtures::append_message(
                    child.thread_id,
                    Role::User,
                    "The reply stopped early: output token limit reached (max_tokens).".to_string(),
                )
            })
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        let result = storage
            .list_by_correlation(delegate.id)
            .await
            .unwrap()
            .into_iter()
            .find(|message| message.kind == MessageKind::Result)
            .expect("the child's fate is on the record");
        assert_eq!(
            result.payload["incomplete_reason"],
            "The reply stopped early: output token limit reached (max_tokens)."
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_graceful_restart_resumes_an_attended_delegation() {
        use swage_storage::store::TurnQueueStore;

        let (storage, thread_id) = make_sqlite_with_thread().await;
        let thread = ThreadStore::get(&*storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        let parent = storage
            .create_attributed_turn(
                NewTurn {
                    thread_id,
                    agent_id: thread.agent_id,
                    state: TurnState::Delegating,
                    user_input: Some("delegate this survey".into()),
                    parent_turn_id: None,
                },
                TurnAttribution {
                    attended: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let call_id = start_delegate_call(&storage, parent.id, "gateway").await;
        storage
            .interrupt_turn_for_shutdown(parent.id, TURN_SHUTDOWN_REASON)
            .await
            .unwrap();
        let router = MessageRouter::new(storage.clone(), None);
        recover_orphaned_turns(&*storage, &*storage, &router)
            .await
            .unwrap();
        assert_recovered_delegate_call(&storage, parent.id, call_id, TURN_SHUTDOWN_REASON).await;
        recover_orphaned_turns(&*storage, &*storage, &router)
            .await
            .unwrap();

        assert_interruption_audit(&storage, parent.id, TURN_SHUTDOWN_REASON).await;
        assert_recovered_delegate_call(&storage, parent.id, call_id, TURN_SHUTDOWN_REASON).await;

        let queued = storage
            .list_queued_turn_inputs(thread.session_id)
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert!(queued[0].attended);
        assert_eq!(queued[0].thread_id, thread_id);
    }

    /// A parent that drained the queue continues for the inputs it
    /// admitted: with a person's input refused at admission, the
    /// unattended input left continues unattended, to its own destination
    /// alone, though the batch was attended and named both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_continues_a_drained_parent_for_its_admitted_inputs() {
        use swage_storage::store::{MessageStore, TurnQueueStore};

        let (storage, thread_id) = make_sqlite_with_thread().await;
        let thread = ThreadStore::get(&*storage, thread_id)
            .await
            .unwrap()
            .unwrap();
        let chat = |conversation: &str| {
            serde_json::json!({
                "integration": "telegram",
                "account": "ops",
                "conversation": conversation,
            })
        };
        for (attended, target) in [(true, chat("person")), (false, chat("channel"))] {
            storage
                .enqueue_turn_input(NewQueuedTurnInput {
                    own_turn: false,
                    requested_model: None,
                    turn_options: None,
                    skill_names: Vec::new(),
                    delivery_targets: vec![target],
                    client_id: None,
                    attended,
                    session_id: thread.session_id,
                    thread_id,
                    origin: MessageOrigin::User,
                    content: format!("an input, attended: {attended}"),
                    attachments: Vec::new(),
                    schedule_run_id: None,
                    channel_message_ids: Vec::new(),
                    limits_handed_on: None,
                })
                .await
                .unwrap();
        }
        let drained = storage
            .drain_queued_turn_inputs(thread.session_id, &thread.agent_id)
            .await
            .unwrap()
            .expect("the queued inputs drain into a turn");
        let (person, channel) = (&drained.messages[0], &drained.messages[1]);
        storage
            .refuse_queued_message(
                person.id,
                swage_storage::QueuedMessageRefusal::Kept,
                "refused",
            )
            .await
            .unwrap()
            .expect("the person's input takes a failed turn of its own");
        storage
            .settle_queued_input(
                drained.turn.id,
                swage_storage::QueuedInputAdmission::Admitted(vec![(
                    channel.id,
                    channel.content.clone(),
                )]),
            )
            .await
            .unwrap();
        storage
            .update_turn_state(drained.turn.id, TurnState::Delegating)
            .await
            .unwrap();
        assert!(
            drained.turn.attribution.attended,
            "the batch as drained was attended"
        );
        storage
            .interrupt_turn_for_shutdown(drained.turn.id, TURN_SHUTDOWN_REASON)
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .unwrap();

        let queued = storage
            .list_queued_turn_inputs(thread.session_id)
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert!(!queued[0].attended);
        assert_eq!(queued[0].delivery_targets, vec![chat("channel")]);
    }

    /// An automation's turn — a schedule's run, a workflow's call — that was
    /// delegating is left to its own recovery: its children's fates reach
    /// the record, and no continuation is queued beside the run's or the
    /// call's own.
    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_queues_no_continuation_for_an_automations_delegating_turn() {
        use swage_core::MessageKind;
        use swage_storage::model::NewAgentMessage;
        use swage_storage::store::{AgentMessageStore, TurnQueueStore};

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let parent = storage
            .create_attributed_turn(
                NewTurn {
                    thread_id: thread.id,
                    agent_id: "lead".to_string(),
                    state: TurnState::Delegating,
                    user_input: Some("the workflow's prompt".to_string()),
                    parent_turn_id: None,
                },
                TurnAttribution {
                    automation_owned: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let call_id = start_delegate_call(&storage, parent.id, "lead").await;
        let child_session = storage
            .create_session(NewSession {
                agent_id: "worker".into(),
                origin: swage_storage::SessionOrigin::Delegation {
                    parent_session_id: session.id,
                },
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let child_thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: child_session.id,
                agent_id: "worker".to_string(),
            },
        )
        .await
        .unwrap();
        storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "lead".to_string(),
                recipient_agent_id: "worker".to_string(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({ "task": "work", "_thread_id": child_thread.id.to_string() }),
            })
            .await
            .unwrap();
        storage
            .create_turn(NewTurn {
                thread_id: child_thread.id,
                agent_id: "worker".to_string(),
                state: TurnState::Processing,
                user_input: Some("work".to_string()),
                parent_turn_id: Some(parent.id),
            })
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert!(
            storage
                .list_queued_turn_inputs(session.id)
                .await
                .unwrap()
                .is_empty(),
            "the workflow owns its worker's replay"
        );
        assert_eq!(
            storage
                .list_pending_for_agent("lead")
                .await
                .unwrap()
                .iter()
                .filter(|m| m.kind == MessageKind::Result)
                .count(),
            1,
            "the child's fate is still on the record"
        );
        assert_eq!(
            storage.get_turn(parent.id).await.unwrap().unwrap().state,
            TurnState::Interrupted
        );
        assert_interruption_audit(&storage, parent.id, TURN_RECOVERY_REASON).await;
        assert_recovered_delegate_call(&storage, parent.id, call_id, TURN_RECOVERY_REASON).await;
    }

    /// A middle tier of a nested delegation — a delegating turn that is
    /// itself a child — is not resumed on its own: its parent is told it
    /// was cut off and returns to it; only the top-level parent resumes.
    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_resumes_only_the_top_of_a_nested_delegation() {
        use swage_core::MessageKind;
        use swage_storage::model::NewAgentMessage;
        use swage_storage::store::{AgentMessageStore, TurnQueueStore};

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let mut tiers: Vec<(&str, Uuid, Uuid)> = Vec::new();
        let mut parent_turn_id = None;
        for (agent, state) in [
            ("lead", TurnState::Delegating),
            ("middle", TurnState::Delegating),
            ("leaf", TurnState::Processing),
        ] {
            let session = storage
                .create_session(NewSession {
                    agent_id: agent.to_string(),
                    ..swage_storage::fixtures::new_session(topic.id)
                })
                .await
                .unwrap();
            let thread = ThreadStore::create(
                &*storage,
                NewThread {
                    session_id: session.id,
                    agent_id: agent.to_string(),
                },
            )
            .await
            .unwrap();
            if let Some((parent_agent, _, _)) = tiers.last() {
                storage
                    .create_agent_message(NewAgentMessage {
                        topic_id: None,
                        lifetime_secs: 86_400,
                        sender_agent_id: parent_agent.to_string(),
                        recipient_agent_id: agent.to_string(),
                        kind: MessageKind::Delegate,
                        correlation_id: None,
                        payload: serde_json::json!({
                            "task": "work",
                            "_thread_id": thread.id.to_string(),
                        }),
                    })
                    .await
                    .unwrap();
            }
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: agent.to_string(),
                    state,
                    user_input: Some("work".to_string()),
                    parent_turn_id,
                })
                .await
                .unwrap();
            tiers.push((agent, session.id, turn.id));
            parent_turn_id = Some(turn.id);
        }

        let (_, lead_session, lead_turn) = tiers[0];
        let (_, middle_session, middle_turn) = tiers[1];
        let lead_call = start_delegate_call(&storage, lead_turn, "lead").await;
        let middle_call = start_delegate_call(&storage, middle_turn, "middle").await;

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert_recovered_delegate_call(&storage, middle_turn, middle_call, TURN_RECOVERY_REASON)
            .await;
        assert_recovered_delegate_call(&storage, lead_turn, lead_call, TURN_RECOVERY_REASON).await;
        assert_eq!(
            storage
                .list_queued_turn_inputs(lead_session)
                .await
                .unwrap()
                .len(),
            1,
            "the lead resumes"
        );
        assert!(
            storage
                .list_queued_turn_inputs(middle_session)
                .await
                .unwrap()
                .is_empty(),
            "the middle tier is its parent's to return to, not resumed on its own"
        );
        assert_eq!(
            storage.get_turn(middle_turn).await.unwrap().unwrap().state,
            TurnState::Interrupted
        );
        let lead_results: Vec<_> = storage
            .list_pending_for_agent("lead")
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::Result)
            .collect();
        assert_eq!(lead_results.len(), 1);
        assert!(
            lead_results[0].payload["error"]
                .as_str()
                .is_some_and(|e| e.contains("cut off")),
            "the lead is told its child was cut off"
        );
        assert!(
            storage
                .list_pending_for_agent("middle")
                .await
                .unwrap()
                .iter()
                .all(|m| m.kind != MessageKind::Result),
            "no Result is written for the middle tier's own child"
        );
    }

    /// A child whose delegate message cannot be found is a gap in the record:
    /// recorded as a degraded turn record, the continuation still naming the
    /// child, so the parent resumes with what the record holds.
    #[tokio::test]
    async fn recovery_records_a_gap_for_a_child_without_its_delegate_and_still_resumes() {
        use swage_storage::store::TurnQueueStore;

        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let parent = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "lead".to_string(),
                state: TurnState::Delegating,
                user_input: Some("delegate".to_string()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let child_session = storage
            .create_session(NewSession {
                agent_id: "worker".into(),
                origin: swage_storage::SessionOrigin::Delegation {
                    parent_session_id: session.id,
                },
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let child_thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: child_session.id,
                agent_id: "worker".to_string(),
            },
        )
        .await
        .unwrap();
        storage
            .create_turn(NewTurn {
                thread_id: child_thread.id,
                agent_id: "worker".to_string(),
                state: TurnState::Processing,
                user_input: Some("the task".to_string()),
                parent_turn_id: Some(parent.id),
            })
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        let gaps: Vec<_> = storage
            .db
            .lock()
            .await
            .audit_events
            .iter()
            .filter(|event| event.event_kind == "turn_record_degraded")
            .cloned()
            .collect();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].entity_id, parent.id.to_string());
        assert_eq!(
            gaps[0].metadata["record"],
            "delegation result after a restart"
        );
        let queued = storage.list_queued_turn_inputs(session.id).await.unwrap();
        assert_eq!(queued.len(), 1);
    }

    #[tokio::test]
    async fn recovery_marks_pending_turns_interrupted() {
        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".to_string(),
            },
        )
        .await
        .unwrap();
        let pending_turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".to_string(),
                state: TurnState::Pending,
                user_input: Some("claimed but not processed".to_string()),
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let count = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert_eq!(count, 1, "pending channel placeholder should be recovered");
        let recovered = storage.get_turn(pending_turn.id).await.unwrap().unwrap();
        assert_eq!(recovered.state, TurnState::Interrupted);
        assert_eq!(
            recovered.failure_message.as_deref(),
            Some(TURN_RECOVERY_REASON),
            "the record, not only the process log, says why the turn ended"
        );
    }

    /// A turn the gateway was stopping says why after the restart whoever
    /// owned it: one shutdown ended without its reason says the gateway
    /// shut down, and a delegating parent recovery interrupts says the
    /// gateway stopped under it.
    #[tokio::test]
    async fn recovery_leaves_every_turn_the_gateway_was_stopping_with_its_reason() {
        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let mut turns = Vec::new();
        for state in [TurnState::Processing, TurnState::Delegating] {
            let thread = ThreadStore::create(
                &*storage,
                NewThread {
                    session_id: session.id,
                    agent_id: "gateway".to_string(),
                },
            )
            .await
            .unwrap();
            let turn = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".to_string(),
                    state,
                    user_input: Some("work".to_string()),
                    parent_turn_id: None,
                })
                .await
                .unwrap();
            turns.push(turn.id);
        }
        // Ended by a shutdown that kept no reason.
        storage
            .update_turn_state(turns[0], TurnState::Interrupted)
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        let reasons: Vec<_> =
            futures::future::join_all(turns.iter().map(|id| storage.get_turn(*id)))
                .await
                .into_iter()
                .map(|turn| turn.unwrap().unwrap().failure_message)
                .collect();
        assert_eq!(
            reasons,
            vec![
                Some(TURN_SHUTDOWN_REASON.to_owned()),
                Some(TURN_RECOVERY_REASON.to_owned())
            ]
        );
    }

    /// Recovery ends an open turn in one write: when the interrupted ending
    /// cannot be written, its calls and its thread are left as they were for
    /// the next start-up.
    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_that_cannot_end_a_turn_leaves_its_calls_and_thread() {
        unended_recovery_leaves_the_turn(TurnState::Processing, false).await;
    }

    /// A delegating parent's ending is written with its continuation, or
    /// with automation's interruption: when it cannot be, its calls and its
    /// thread are left as they were too.
    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_that_cannot_end_a_delegating_parent_leaves_its_calls_and_thread() {
        unended_recovery_leaves_the_turn(TurnState::Delegating, false).await;
        unended_recovery_leaves_the_turn(TurnState::Delegating, true).await;
    }

    async fn unended_recovery_leaves_the_turn(state: TurnState, automation_owned: bool) {
        use swage_storage::store::ToolCallStore;
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".to_string(),
            },
        )
        .await
        .unwrap();
        storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .unwrap();
        let turn = storage
            .create_attributed_turn(
                NewTurn {
                    thread_id: thread.id,
                    agent_id: "gateway".to_string(),
                    state: state.clone(),
                    user_input: Some("work".to_string()),
                    parent_turn_id: None,
                },
                TurnAttribution {
                    automation_owned,
                    ..TurnAttribution::default()
                },
            )
            .await
            .unwrap();
        storage
            .create_tool_call(swage_storage::model::NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "gateway".into(),
                call_id: "call-1".into(),
                tool: "shell".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: 0,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_interruption BEFORE UPDATE OF state ON turns
                     WHEN NEW.state = 'interrupted'
                     BEGIN SELECT RAISE(FAIL, 'injected ending failure'); END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect_err("the ending cannot be written");

        let turn = storage.get_turn(turn.id).await.unwrap().unwrap();
        assert_eq!(turn.state, state, "automation-owned: {automation_owned}");
        let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
        assert_eq!(
            calls[0].status, None,
            "{state:?}, automation-owned: {automation_owned}"
        );
        let thread = ThreadStore::get(&*storage, thread.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            thread.state,
            ThreadState::Processing,
            "{state:?}, automation-owned: {automation_owned}"
        );
    }

    #[tokio::test]
    async fn recovery_interrupts_orphaned_turns_for_non_gateway_agents() {
        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "reviewer".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "reviewer".to_string(),
            },
        )
        .await
        .unwrap();
        let delegated_turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "reviewer".to_string(),
                state: TurnState::Delegating,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let count = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert_eq!(count, 1, "delegated agent turn should be recovered");
        let recovered = storage.get_turn(delegated_turn.id).await.unwrap().unwrap();
        assert_eq!(recovered.state, TurnState::Interrupted);
    }

    #[tokio::test]
    async fn recovery_interrupts_detached_child_turn_left_in_flight() {
        let storage = Arc::new(MockStorage::new());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent-b".to_string(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "agent-b".to_string(),
            },
        )
        .await
        .unwrap();
        let parent_turn_id = uuid::Uuid::new_v4();
        let detached_child_turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent-b".to_string(),
                state: TurnState::Processing,
                user_input: Some("detached child work".to_string()),
                parent_turn_id: Some(parent_turn_id),
            })
            .await
            .unwrap();

        let count = recover_orphaned_turns(
            &*storage,
            &*storage,
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery should not fail");

        assert_eq!(count, 1, "detached child turn should be recovered");
        let recovered = storage
            .get_turn(detached_child_turn.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.state, TurnState::Interrupted);
        assert_eq!(recovered.parent_turn_id, Some(parent_turn_id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn startup_recovery_keeps_turn_non_terminal_when_worker_thread_release_fails() {
        use swage_storage::SqliteStorage;

        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(NewSession {
                agent_id: "worker".into(),
                metadata: Some(serde_json::json!({})),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("worker session");
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "worker".into(),
            },
        )
        .await
        .expect("worker thread");
        storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .expect("persist processing worker thread");
        let orphan = storage
            .create_turn(swage_storage::NewTurn {
                thread_id: thread.id,
                agent_id: "worker".into(),
                state: TurnState::Processing,
                user_input: Some("continue".into()),
                parent_turn_id: None,
            })
            .await
            .expect("orphaned worker turn");

        storage
            .with_conn(|connection| {
                connection.execute_batch(
                    "CREATE TEMP TRIGGER reject_orphaned_worker_thread_release
                 BEFORE UPDATE OF state ON threads
                 WHEN NEW.id = OLD.id AND NEW.state = 'idle'
                 BEGIN SELECT RAISE(FAIL, 'injected worker thread release failure'); END;",
                )
            })
            .await
            .expect("install thread release failure trigger");

        let error = crate::shutdown::recover_orphaned_turns(
            storage.as_ref(),
            storage.as_ref(),
            &swage_agent::MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect_err("thread release failure aborts recovery");
        assert!(
            error
                .to_string()
                .contains("injected worker thread release failure")
        );
        assert_eq!(
            storage.get_turn(orphan.id).await.unwrap().unwrap().state,
            TurnState::Processing,
            "a failed worker release must leave the turn recoverable on the next startup"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn startup_frees_a_thread_whose_turn_was_marked_interrupted_before_the_process_went() {
        use swage_storage::SqliteStorage;

        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .expect("session");
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .expect("thread");
        storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .expect("thread processing");
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("hello".into()),
                parent_turn_id: None,
            })
            .await
            .expect("turn");
        // The stop's first write landed; the turn's task never set the
        // thread idle.
        storage
            .interrupt_turn_for_shutdown(turn.id, TURN_SHUTDOWN_REASON)
            .await
            .expect("interrupt for shutdown");

        let recovered = recover_orphaned_turns(
            storage.as_ref(),
            storage.as_ref(),
            &MessageRouter::new(storage.clone(), None),
        )
        .await
        .expect("recovery");

        assert_eq!(recovered, 0, "the ended turn is not recovered again");
        assert_eq!(
            ThreadStore::get(storage.as_ref(), thread.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            ThreadState::Idle
        );
        storage
            .update_state(thread.id, ThreadState::Processing)
            .await
            .expect("the next turn begins on the thread");
    }

    // -----------------------------------------------------------------------
    // Approval startup recovery tests
    //
    // These tests use SqliteStorage::in_memory() because MockStorage does not
    // implement ApprovalStore (it panics on unimplemented!()).
    // -----------------------------------------------------------------------

    async fn start_delegate_call(
        storage: &swage_storage::SqliteStorage,
        turn_id: Uuid,
        agent_id: &str,
    ) -> Uuid {
        use swage_storage::{ToolCallStore, model::NewToolCall};

        storage
            .create_tool_call(NewToolCall {
                turn_id,
                agent_id: agent_id.into(),
                call_id: "delegate-1".into(),
                tool: "delegate".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 0,
                parent_call_id: None,
                display_summary: None,
                execution: None,
            })
            .await
            .unwrap()
            .id
    }

    async fn assert_recovered_delegate_call(
        storage: &swage_storage::SqliteStorage,
        turn_id: Uuid,
        call_id: Uuid,
        reason: &str,
    ) {
        use swage_storage::store::{
            INTERRUPTED_TOOL_RESULT, INTERRUPTED_TOOL_STATUS, ToolCallStore,
        };

        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        let [call] = calls.as_slice() else {
            panic!("expected the started delegate call: {calls:?}");
        };
        assert_eq!(call.id, call_id);
        assert_eq!(call.status.as_deref(), Some(INTERRUPTED_TOOL_STATUS));
        assert_eq!(call.result.as_deref(), Some(INTERRUPTED_TOOL_RESULT));
        let events = swage_storage::AuditStore::list_audit_events_filtered(
            storage,
            swage_storage::AuditEventFilter {
                entity_kind: Some("tool_call".into()),
                entity_id: Some(call_id.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let [event] = events.as_slice() else {
            panic!("expected one delegate settlement: {events:?}");
        };
        assert_eq!(event.metadata["status"], INTERRUPTED_TOOL_STATUS);
        assert_eq!(event.metadata["reason"], reason);
    }

    async fn assert_interruption_audit(
        storage: &swage_storage::SqliteStorage,
        turn_id: Uuid,
        reason: &str,
    ) {
        let events = swage_storage::AuditStore::list_audit_events_filtered(
            storage,
            swage_storage::model::AuditEventFilter {
                entity_kind: Some("turn".into()),
                entity_id: Some(turn_id.to_string()),
                event_kind: Some("state_transition".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let interruptions: Vec<_> = events
            .iter()
            .filter(|event| event.metadata["to_state"] == "interrupted")
            .collect();
        let [event] = interruptions.as_slice() else {
            panic!("expected one interruption: {events:?}");
        };
        assert_eq!(event.metadata["reason"], reason);
    }

    /// Helper: create an in-memory SqliteStorage with a single session and
    /// thread, returning `(storage, thread_id)`.
    async fn make_sqlite_with_thread() -> (Arc<swage_storage::SqliteStorage>, uuid::Uuid) {
        use swage_storage::model::{NewSession, NewThread};
        use swage_storage::store::{SessionStore, TopicStore};

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = swage_storage::store::ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "gateway".to_string(),
            },
        )
        .await
        .unwrap();
        (storage, thread.id)
    }

    /// Helper: create a turn in AwaitingApproval state, then create an approval
    /// for it with the given `timeout_at` and policy.
    async fn seed_approval(
        storage: &swage_storage::SqliteStorage,
        thread_id: uuid::Uuid,
        timeout_at: Option<chrono::DateTime<chrono::Utc>>,
        timeout_policy: swage_core::ApprovalTimeoutPolicy,
    ) -> (uuid::Uuid, uuid::Uuid) {
        // Returns (turn_id, approval_id).
        use swage_storage::model::{NewApprovalRequest, NewTurn, TurnState};
        use swage_storage::store::{ApprovalStore, TurnStore};

        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::AwaitingApproval,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let approval = storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".to_string(),
                subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                    tool: "write_file".to_string(),
                    action: None,
                },
                offered: vec![swage_protocol::client::question::AnswerScope::Once],
                tool_name: Some("write_file".to_string()),
                tool_arguments: None,
                hook_name: None,
                prompt: "Approve?".to_string(),
                context: None,
                timeout_at,
                timeout_policy,
                place: None,
            })
            .await
            .unwrap();

        (turn.id, approval.id)
    }

    /// An expired approval with the Reject policy should become Expired and the
    /// turn should transition back to Processing for continued agent execution.
    #[tokio::test(flavor = "multi_thread")]
    async fn expired_reject_policy_resets_turn_to_processing() {
        use swage_core::ApprovalTimeoutPolicy;
        use swage_storage::model::{ApprovalState, TurnState};
        use swage_storage::store::{ApprovalStore, TurnStore};

        let (storage, thread_id) = make_sqlite_with_thread().await;

        // Approval whose deadline was one hour ago.
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let (turn_id, approval_id) = seed_approval(
            &storage,
            thread_id,
            Some(past),
            ApprovalTimeoutPolicy::Reject,
        )
        .await;

        let counts = recover_expired_approvals(&*storage)
            .await
            .expect("recovery should not fail");

        // Approval must be Expired.
        let approval = storage.get_approval(approval_id).await.unwrap().unwrap();
        assert_eq!(approval.state, ApprovalState::Expired);

        // Both policies result in Interrupted at startup — no live agent
        // exists to consume a rejection, so Processing would orphan the turn.
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Interrupted);

        assert_eq!(counts.rejected_by_timeout, 1);
        assert_eq!(counts.interrupted_by_timeout, 0);
    }

    /// An expired approval with the Interrupt policy should become Expired and
    /// the turn should become Interrupted (no further agent execution).
    #[tokio::test(flavor = "multi_thread")]
    async fn expired_interrupt_policy_sets_turn_to_interrupted() {
        use swage_core::ApprovalTimeoutPolicy;
        use swage_storage::model::{ApprovalState, TurnState};
        use swage_storage::store::{ApprovalStore, TurnStore};

        let (storage, thread_id) = make_sqlite_with_thread().await;

        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let (turn_id, approval_id) = seed_approval(
            &storage,
            thread_id,
            Some(past),
            ApprovalTimeoutPolicy::Interrupt,
        )
        .await;

        let counts = recover_expired_approvals(&*storage)
            .await
            .expect("recovery should not fail");

        let approval = storage.get_approval(approval_id).await.unwrap().unwrap();
        assert_eq!(approval.state, ApprovalState::Expired);

        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Interrupted);

        assert_interruption_audit(
            &storage,
            turn_id,
            "approval timed out during gateway downtime",
        )
        .await;

        assert_eq!(counts.rejected_by_timeout, 0);
        assert_eq!(counts.interrupted_by_timeout, 1);
    }

    /// A question still waiting when the gateway stopped — within its timer
    /// or with none — has no gate left to answer: its turn is interrupted, and
    /// it goes on waiting in its conversation.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_left_waiting_is_still_open_after_a_restart() {
        use swage_core::ApprovalTimeoutPolicy;
        use swage_storage::model::{ApprovalState, TurnState};
        use swage_storage::store::{ApprovalStore, TurnStore};

        // One with an hour of its timer left, one with no timer.
        let future = chrono::Utc::now() + chrono::Duration::hours(1);
        for timeout_at in [Some(future), None] {
            let (storage, thread_id) = make_sqlite_with_thread().await;
            let (turn_id, approval_id) = seed_approval(
                &storage,
                thread_id,
                timeout_at,
                ApprovalTimeoutPolicy::Reject,
            )
            .await;

            let counts = recover_expired_approvals(&*storage)
                .await
                .expect("recovery should not fail");

            let approval = storage.get_approval(approval_id).await.unwrap().unwrap();
            assert_eq!(approval.state, ApprovalState::Pending);
            assert!(matches!(
                approval.owner,
                swage_protocol::client::question::QuestionOwner::Session(_)
            ));
            let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
            assert_eq!(turn.state, TurnState::Interrupted);
            assert_interruption_audit(
                &storage,
                turn_id,
                "the gateway restarted while the turn waited for an answer; the question is still open",
            )
            .await;

            assert_eq!(counts.left_waiting, 1);
            assert_eq!(counts.unanswered_at_restart, 0);
            assert_eq!(counts.rejected_by_timeout, 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expiring_a_turn_question_without_a_waiter_audits_the_timeout() {
        use swage_storage::ApprovalStore;

        let (storage, thread_id) = make_sqlite_with_thread().await;
        let (turn_id, approval_id) = seed_approval(
            &storage,
            thread_id,
            Some(chrono::Utc::now() - chrono::Duration::hours(1)),
            ApprovalTimeoutPolicy::Interrupt,
        )
        .await;
        let root = tempfile::tempdir().unwrap();
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all([]),
            None,
            root.path().to_path_buf(),
        );
        let approval = storage.get_approval(approval_id).await.unwrap().unwrap();
        let turn = storage.get_turn(turn_id).await.unwrap();

        crate::approval_scope::expire_approval(&state, &approval, turn)
            .await
            .unwrap();

        assert_interruption_audit(&storage, turn_id, "approval timed out").await;
    }

    /// Empty storage: recovery should succeed and return zero counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_pending_approvals_returns_zero_counts() {
        let storage = swage_storage::SqliteStorage::in_memory().unwrap();

        let counts = recover_expired_approvals(&storage)
            .await
            .expect("recovery on empty storage should not fail");

        assert_eq!(counts.rejected_by_timeout, 0);
        assert_eq!(counts.interrupted_by_timeout, 0);
        assert_eq!(counts.orphaned_cleaned, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_requester_turn_completes_cleanly_while_other_turns_are_interrupted() {
        use swage_storage::model::{NewThread, NewTurn};
        use swage_storage::store::{
            MessageStore, SessionStore, ThreadStore, TopicStore, TurnStore,
        };

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let req_session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let req_thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: req_session.id,
                agent_id: "default".into(),
            },
        )
        .await
        .unwrap();
        let req_turn = storage
            .create_turn(NewTurn {
                thread_id: req_thread.id,
                agent_id: "default".into(),
                state: TurnState::Processing,
                user_input: Some("Restart Swage".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let other_session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let other_thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: other_session.id,
                agent_id: "default".into(),
            },
        )
        .await
        .unwrap();
        let other_turn = storage
            .create_turn(NewTurn {
                thread_id: other_thread.id,
                agent_id: "default".into(),
                state: TurnState::Processing,
                user_input: Some("Unrelated work".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();

        let root = tempfile::tempdir().unwrap();
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all([]),
            None,
            root.path().to_path_buf(),
        );
        let _req_owner = state
            .turn_ownership
            .session(req_session.id)
            .claim()
            .await
            .unwrap()
            .start(req_turn.id, tokio_util::sync::CancellationToken::new());
        let _other_owner = state
            .turn_ownership
            .session(other_session.id)
            .claim()
            .await
            .unwrap()
            .start(other_turn.id, tokio_util::sync::CancellationToken::new());

        let requester = crate::state::RestartRequester {
            session_id: req_session.id,
            thread_id: req_thread.id,
            turn_id: req_turn.id,
            agent_id: "default".into(),
        };
        state.set_restart_requester(requester.clone());
        shutdown_active_turns(&state).await;

        let settled_req = storage.get_turn(req_turn.id).await.unwrap().unwrap();
        assert_eq!(settled_req.state, TurnState::Completed);
        assert_eq!(settled_req.failure_message, None);

        let settled_other = storage.get_turn(other_turn.id).await.unwrap().unwrap();
        assert_eq!(settled_other.state, TurnState::Interrupted);
        assert_eq!(
            settled_other.failure_message.as_deref(),
            Some(TURN_SHUTDOWN_REASON)
        );

        // Saving and announcing the restart notice posts one clean platform line
        // on the requesting conversation and consumes the file so it posts once.
        save_pending_restart_notice(root.path(), &requester);
        let mut events = state.broadcast.subscribe();
        assert!(
            announce_completed_restart(&state, root.path())
                .await
                .unwrap()
        );
        assert!(
            !announce_completed_restart(&state, root.path())
                .await
                .unwrap()
        );

        let messages = storage
            .list_messages_by_thread(req_thread.id)
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, RESTART_COMPLETED_LINE);
        assert_eq!(messages[0].role, swage_core::Role::Assistant);
        assert_eq!(messages[0].origin, MessageOrigin::Platform);
        assert_eq!(messages[0].turn_id, Some(req_turn.id));

        let announced = events
            .try_recv()
            .expect("expected MessageAppended broadcast");
        assert!(matches!(
            announced,
            crate::websocket::ServerEvent::MessageAppended { session_id, message }
                if session_id == req_session.id && message.content == RESTART_COMPLETED_LINE
        ));
    }
}
