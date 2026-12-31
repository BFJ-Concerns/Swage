//! Deleting a conversation, or a topic with every conversation in it.
//!
//! Deleting the rows ends nothing that is running: a turn holds a provider
//! request open and goes on paying for it, with nowhere left to write its
//! reply. So whatever runs in a conversation is stopped, and waited for,
//! while the conversation is still there to record how it ended
//! ([`stop_work`]).
//!
//! Work may begin between that stop and the deletion, from a message queued
//! behind the turn that was stopped. It was admitted before the rows went,
//! so stopping the conversations that were deleted again afterwards reaches
//! it, and nothing is admitted later: admission reads the conversation first.
//!
//! Whoever asked for the deletion is told what it did besides: whether work
//! was stopped, which schedules went with it, what became of the folders
//! Swage made for the conversations' agents ([`folders`]), and which change of
//! an agent's stays though nobody is left to be asked about it
//! ([`undo_what_nobody_can_answer`]). None of that can stop the deletion.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;
use swage_core::GatewayError;
use swage_protocol::client::conversation::{
    ConversationDeletionResponse, DeletedSchedule, KeptFolder,
};
use swage_protocol::client::schedule::SessionPolicy;
use swage_protocol::client::topic::TopicDeletionResponse;
use swage_protocol::client::workflow::WorkflowRunCancellation;
use uuid::Uuid;

mod folders;

use crate::{
    config_change::{Changed, RouteCaller, record_callers_change},
    question::keep_change::undo_what_nobody_can_answer,
    service::{ConversationService, TopicService},
    state::AppState,
};

/// Delete a conversation, stopping what runs in it, and record the deletion
/// as `caller`'s. The record is filed under no conversation, since the
/// deletion would take one filed under this. Returns what the deletion did
/// besides.
pub(crate) async fn delete_conversation(
    state: &AppState,
    id: Uuid,
    caller: &RouteCaller,
) -> Result<ConversationDeletionResponse, GatewayError> {
    let session = state
        .storage
        .get_session(id)
        .await?
        .ok_or(GatewayError::ConversationNotFound { id })?;

    let scope = state
        .topic_store
        .get(session.topic_id)
        .await?
        .ok_or(GatewayError::TopicNotFound {
            id: session.topic_id,
        })?
        .location();
    let attached = folders::attached_folders(state).await?;
    let schedules_deleted = schedules_running_in(
        state,
        |policy| matches!(policy, SessionPolicy::Continuation { session_id } if *session_id == id),
    )
    .await?;
    let mut stopped_work = stop_work(state, id, "conversation").await?;
    let own_folders = folders::of_session(&state.config_root, &scope, &session);
    let deleting = state.clone();
    let changes_kept = finished(state, async move {
        ConversationService::new(deleting.storage.clone(), deleting.topic_store.clone())
            .with_broadcast(deleting.broadcast.clone())
            .delete_conversation(id)
            .await?;
        Ok(undo_what_nobody_can_answer(&deleting).await)
    })
    .await?;
    // A schedule's run working in it ended with it.
    crate::schedule::notify_schedules_changed(state);
    withdraw_questions_about(state, &schedules_deleted).await;
    stopped_work |= stop_work(state, id, "conversation").await?;
    state.turn_ownership.forget_stopped(id);
    let folders = folders::remove(state, own_folders, &HashSet::from([id]), &attached).await;
    let deletion = ConversationDeletionResponse {
        stopped_work,
        folders_removed: folders.removed,
        folders_kept: folders.kept,
        schedules_deleted,
        changes_kept,
    };
    record_callers_change(
        state,
        caller,
        Changed {
            entity_kind: swage_tool::configuration::CONVERSATION.kind(),
            entity_id: id,
            conversation: Some(id),
        },
        "delete_conversation",
        &in_words(
            "Deleted a conversation",
            deletion
                .stopped_work
                .then(|| "stopped the work running in it".to_owned()),
            &deletion.folders_removed,
            &deletion.folders_kept,
            &deletion.schedules_deleted,
            &deletion.changes_kept,
        ),
        Some(json!({
            "agent_id": session.agent_id,
            "topic_id": session.topic_id,
            "created_at": session.created_at,
        })),
        None,
    )
    .await?;
    Ok(deletion)
}

/// `deleted`, with what the deletion did besides, as the audit trail's
/// record of it says it.
pub(crate) fn in_words(
    deleted: &str,
    stopped: Option<String>,
    folders_removed: &[String],
    folders_kept: &[KeptFolder],
    schedules_deleted: &[DeletedSchedule],
    changes_kept: &[String],
) -> String {
    let mut parts = vec![deleted.to_owned()];
    parts.extend(stopped);
    if !folders_removed.is_empty() {
        parts.push(format!(
            "removed the folders made for it: {}",
            folders_removed.join(", ")
        ));
    }
    parts.extend(
        folders_kept
            .iter()
            .map(|folder| format!("kept {}, because {}", folder.path, folder.because)),
    );
    if !schedules_deleted.is_empty() {
        let schedules: Vec<_> = schedules_deleted
            .iter()
            .map(|schedule| format!("“{}”", schedule.message))
            .collect();
        parts.push(format!(
            "deleted the schedules that ran in it: {}",
            schedules.join(", ")
        ));
    }
    parts.extend(changes_kept.iter().cloned());
    parts.join("; ")
}

/// The schedules whose runs go to a session `runs_in` picks out, which a
/// deletion of that session or of its topic takes with it.
async fn schedules_running_in(
    state: &AppState,
    runs_in: impl Fn(&SessionPolicy) -> bool,
) -> Result<Vec<DeletedSchedule>, GatewayError> {
    Ok(state
        .storage
        .list_schedules()
        .await?
        .into_iter()
        .filter(|schedule| runs_in(&schedule.session_policy))
        .map(|schedule| DeletedSchedule {
            id: schedule.id,
            message: schedule.message,
        })
        .collect())
}

/// Close the questions other conversations still have open about `deleted`.
/// The deletion is done, so a failure here does not fail it.
async fn withdraw_questions_about(state: &AppState, deleted: &[DeletedSchedule]) {
    let ids: Vec<_> = deleted.iter().map(|schedule| schedule.id).collect();
    if let Err(error) = crate::question::for_schedule::withdraw_about(state, &ids).await {
        tracing::warn!(%error, "could not close the questions about deleted schedules");
    }
}

/// How long a topic's deletion waits for the workflow runs in it to end.
const RUNS_END_WITHIN: Duration = Duration::from_secs(30);

/// The pause between looks at a topic whose workflow runs are ending.
const RUNS_END_POLL: Duration = Duration::from_millis(25);

/// Delete a topic with its conversations and workflow runs, stopping those
/// still running, and say what the deletion did besides. A topic that cannot
/// be deleted is refused before anything in it is stopped.
pub(crate) async fn remove_topic(
    state: &AppState,
    id: Uuid,
    caller: &RouteCaller,
) -> Result<TopicDeletionResponse, GatewayError> {
    TopicService::for_gateway(state)
        .check_deletable(id)
        .await
        .map_err(|refused| match refused {
            GatewayError::TopicConflict(why) => {
                GatewayError::TopicConflict(format!("{why} Nothing in it was stopped."))
            }
            other => other,
        })?;
    let scope = state
        .topic_store
        .get(id)
        .await?
        .ok_or(GatewayError::TopicNotFound { id })?
        .location();
    // A folder a person attached to the topic is theirs after it has gone.
    let attached = folders::attached_folders(state).await?;
    let mut own_folders: HashMap<Uuid, Vec<PathBuf>> = HashMap::new();
    let mut conversations_stopped = BTreeSet::new();
    let mut workflow_runs_stopped = BTreeSet::new();
    // A run goes on in its record until it has wound down, and is the
    // topic's until then. Each pass also stops what began since the last.
    let deadline = Instant::now() + RUNS_END_WITHIN;
    let (sessions, changes_kept, schedules_deleted) = loop {
        // A run starts conversations of its own, so the runs go first.
        let unstopped = stop_workflow_runs(state, id, caller, &mut workflow_runs_stopped).await?;
        let in_topic = state.storage.list_by_topic(id).await?;
        for session in &in_topic {
            if stop_work(state, session.id, "topic").await? {
                conversations_stopped.insert(session.id);
            }
            own_folders.insert(
                session.id,
                folders::of_session(&state.config_root, &scope, session),
            );
        }
        let in_topic: Vec<Uuid> = in_topic.iter().map(|session| session.id).collect();
        let schedules = schedules_running_in(state, |policy| match policy {
            SessionPolicy::Fresh { topic_id, .. } => *topic_id == Some(id),
            SessionPolicy::Continuation { session_id } => in_topic.contains(session_id),
        })
        .await?;
        let deleting = state.clone();
        let deleted = finished(state, async move {
            let Some(sessions) = crate::plugin::installation::delete_topic(&deleting, id).await?
            else {
                return Ok(None);
            };
            Ok(Some((
                sessions,
                undo_what_nobody_can_answer(&deleting).await,
            )))
        });
        if let Some((sessions, changes_kept)) = deleted.await? {
            crate::schedule::notify_schedules_changed(state);
            break (sessions, changes_kept, schedules);
        }
        if Instant::now() >= deadline {
            return Err(GatewayError::TopicConflict(format!(
                "The topic was not deleted, because a workflow run in it has not ended{}. \
                 What was running in it has been told to stop. Try again shortly.",
                unstopped.map_or_else(String::new, |why| format!(" ({why})"))
            )));
        }
        tokio::time::sleep(RUNS_END_POLL).await;
    };
    withdraw_questions_about(state, &schedules_deleted).await;
    for session_id in &sessions {
        // A page open on a conversation reads it again on this, as it does
        // for one deleted by itself, and finds it gone.
        crate::service::announce_session_updated(&state.broadcast, *session_id);
        if stop_work(state, *session_id, "topic").await? {
            conversations_stopped.insert(*session_id);
        }
        state.turn_ownership.forget_stopped(*session_id);
    }
    let deleted: HashSet<Uuid> = sessions.iter().copied().collect();
    let own_folders = sessions
        .iter()
        .filter_map(|session_id| own_folders.remove(session_id))
        .flatten()
        .collect();
    let mut folders = folders::remove(state, own_folders, &deleted, &attached).await;
    folders::report_topic(&state.config_root, &scope, &mut folders);
    Ok(TopicDeletionResponse {
        conversations_deleted: u32::try_from(sessions.len()).unwrap_or(u32::MAX),
        conversations_stopped: conversations_stopped.into_iter().collect(),
        workflow_runs_stopped: workflow_runs_stopped.into_iter().collect(),
        folders_removed: folders.removed,
        folders_kept: folders.kept,
        schedules_deleted,
        changes_kept,
    })
}

/// `work` done whole, though the page that asked for it is closed meanwhile:
/// a deletion, and the undoing of what an agent changed that nobody is left
/// to answer for.
async fn finished<T: Send + 'static>(
    state: &AppState,
    work: impl Future<Output = Result<T, GatewayError>> + Send + 'static,
) -> Result<T, GatewayError> {
    state
        .committed_changes
        .spawn(work)
        .await
        .map_err(|error| GatewayError::RuntimeError(format!("Deleting was cut off: {error}")))?
}

/// Ask every workflow run open in the topic to stop, for `caller`, adding
/// each that was asked to `stopped`. Returns why one could not be asked,
/// such as a run between two states: the next pass asks it again.
async fn stop_workflow_runs(
    state: &AppState,
    topic_id: Uuid,
    caller: &RouteCaller,
    stopped: &mut BTreeSet<Uuid>,
) -> Result<Option<String>, GatewayError> {
    let mut unstopped = None;
    for run in state.storage.list_workflow_runs(topic_id).await? {
        if crate::tool::workflow_run_status::never_goes_on(&run) {
            continue;
        }
        let asked = crate::workflow::cancel_workflow_run(
            state,
            run.id,
            WorkflowRunCancellation {
                source: "topic deletion".into(),
                session_id: caller.session_id(),
                actor: caller.agent().map(|agent| agent.agent_id.to_string()),
                requested_at: chrono::Utc::now(),
            },
        )
        .await;
        match asked {
            Ok(_) => {
                stopped.insert(run.id);
            }
            Err(error) => unstopped = Some(error.message().to_owned()),
        }
    }
    Ok(unstopped)
}

/// Stop every turn and reply control running in a conversation, wait for
/// each to end, and stop its plugin processes. Returns whether any work was
/// running there.
async fn stop_work(
    state: &AppState,
    session_id: Uuid,
    deleting: &'static str,
) -> Result<bool, GatewayError> {
    // A turn's Stop leaves the hooks told of its end running, and the turn
    // is not over until they are.
    let _closed = state.plugin_invocations.close_session(session_id);
    // Record only the ID and reason outside the session, before a follower
    // can see cancellation and before deletion takes the turn itself.
    let reason = format!("The reply was stopped to delete the {deleting}.");
    let mut recorded = Ok(());
    let turn = state
        .turn_ownership
        .session(session_id)
        .stop(reason.clone().into(), async |turn_id| {
            recorded = state
                .storage
                .create_audit_event(swage_storage::NewAuditEvent {
                    id: Uuid::new_v4().to_string(),
                    session_id: None,
                    entity_kind: "turn".into(),
                    entity_id: turn_id.to_string(),
                    event_kind: DELETION_STOP.into(),
                    summary: reason.clone(),
                    metadata: json!({}),
                })
                .await
                .map(|_| ());
            crate::turn::record_questions_stopped(state, turn_id, &reason).await;
        })
        .await;
    let stopped = state
        .session_authority
        .transition(session_id)
        .await
        .stop_and_drain(
            crate::session_authority::AuthorityChange::Removal,
            &state.active_helpers,
        )
        .await;
    state.plugins.stop_session(session_id).await;
    if let Some(turn_id) = turn {
        crate::resumption::stop_what_follows(state, turn_id, None).await;
    }
    recorded?;
    Ok(turn.is_some() || stopped > 0)
}

const DELETION_STOP: &str = "stopped_for_deletion";

pub(crate) async fn stop_reason(
    state: &AppState,
    turn_id: Uuid,
) -> Result<Option<String>, GatewayError> {
    let events = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some("turn".into()),
            entity_id: Some(turn_id.to_string()),
            event_kind: Some(DELETION_STOP.into()),
            limit: 1,
            ..Default::default()
        })
        .await?;
    Ok(events.into_iter().next().map(|event| event.summary))
}

#[cfg(test)]
mod tests;
