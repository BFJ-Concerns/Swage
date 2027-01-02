//! Events posted to a run, awaited and delivered.
//!
//! A script posts events and waits for them by kind; an operator or an
//! agent posts from outside, which wakes a parked run. Each event is
//! claimed once, and a delivery records which events it carried.

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, PostWorkflowRunEventResponse, WorkflowRunEvent,
    WorkflowRunEventSource,
};
use swage_storage::{
    BOARD_SPECIALIST_REQUESTED_EVENT, NewWorkflowRunEvent, WorkflowRunEventRecord,
};
use swage_workflow::{EventDelivery, RunEventPost};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::internal;
use super::resumption::resume_owed_workflow_runs;
use super::run_projection::dispatching_session;
use super::store_retry::StepRetry;

use crate::config_change::RouteCaller;
use crate::error::{ApiError, Json, Path};
use crate::stand_in;
use crate::state::AppState;
use crate::websocket::ServerEvent;

pub(super) async fn complete_event_post(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
    event: RunEventPost,
) -> Result<Value, String> {
    let record = state
        .storage
        .create_workflow_run_event(NewWorkflowRunEvent {
            run_id,
            journal_entry_id: entry_id,
            kind: event.kind,
            payload: event.payload,
            source_surface: "script".into(),
            source_agent_id: None,
            source_session_id: None,
            source_turn_id: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    let result = serde_json::json!({
        "seq": record.seq, "kind": record.kind, "payload": record.payload,
        "source": {"surface": record.source_surface, "agent_id": record.source_agent_id,
            "session_id": record.source_session_id, "turn_id": record.source_turn_id},
    });
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(result)
}

#[derive(Clone)]
pub(crate) struct RunEventSource {
    pub surface: &'static str,
    pub agent_id: Option<String>,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
}

impl RunEventSource {
    /// The source of what `caller` sends through a route: the person, or the
    /// agent whose granted tool called it.
    pub(crate) fn of(caller: &RouteCaller) -> Self {
        match caller.agent() {
            Some(agent) => Self {
                surface: "agent",
                agent_id: Some(agent.agent_id.to_string()),
                session_id: Some(agent.session_id),
                turn_id: agent.turn_id,
            },
            None => Self {
                surface: "operator",
                agent_id: None,
                session_id: None,
                turn_id: None,
            },
        }
    }
}

/// What a sender can tell about the queue before posting. A script
/// may start or finish waiting between this reading and delivery.
pub(crate) async fn awaits_event(
    state: &AppState,
    run_id: Uuid,
    kind: &str,
) -> Result<bool, swage_core::StorageError> {
    Ok(state
        .storage
        .list_workflow_journal(run_id)
        .await?
        .iter()
        .any(|entry| {
            entry.kind == "await_event"
                && entry.status == "started"
                && entry.request["kinds"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|awaited| awaited == kind))
        }))
}

/// The one external post service used by operator, agent, and future posters.
pub(crate) async fn post_external_run_event(
    state: &AppState,
    run_id: Uuid,
    request: PostWorkflowRunEventRequest,
    source: RunEventSource,
    topic_scope: Option<Uuid>,
    question_seq: Option<u64>,
) -> Result<PostWorkflowRunEventResponse, ApiError> {
    let kind = normalise_run_event_kind(&request.kind).map_err(ApiError::validation)?;
    if matches!(
        kind.as_str(),
        "board.worker_due" | BOARD_SPECIALIST_REQUESTED_EVENT
    ) {
        return Err(ApiError::validation(format!(
            "{kind} is reserved for the workflow board."
        )));
    }
    let run = state
        .storage
        .get_workflow_run(run_id)
        .await
        .map_err(internal)?
        .filter(|run| topic_scope.is_none_or(|topic_id| run.topic_id == topic_id))
        .ok_or_else(|| ApiError::not_found("workflow run", run_id))?;
    if crate::tool::workflow_run_status::never_goes_on(&run) {
        if matches!(run.state.as_str(), "parked" | "interrupted") {
            return Err(ApiError::conflict(
                "This workflow cannot resume. Start a new run to continue.".into(),
            ));
        }
        return Err(ApiError::conflict(format!(
            "workflow run {run_id} is already {}",
            run.state
        )));
    }
    let (record, wake_provisioned) = state
        .storage
        .post_external_workflow_run_event(
            NewWorkflowRunEvent {
                run_id,
                journal_entry_id: Uuid::new_v4(),
                kind,
                payload: request.payload,
                source_surface: source.surface.into(),
                source_agent_id: source.agent_id,
                source_session_id: source.session_id,
                source_turn_id: source.turn_id,
            },
            question_seq,
        )
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            ApiError::conflict(if question_seq.is_some() {
                "This question has already been answered or the run has ended.".to_owned()
            } else {
                format!("workflow run {run_id} has ended")
            })
        })?;
    let _ = state
        .broadcast
        .send(ServerEvent::WorkflowRunUpdated { run_id });
    if wake_provisioned {
        resume_owed_workflow_runs(state).await;
    }
    Ok(PostWorkflowRunEventResponse {
        event: WorkflowRunEvent {
            seq: record.seq,
            kind: record.kind,
            payload: record.payload,
            source: WorkflowRunEventSource {
                surface: record.source_surface,
                agent_id: record.source_agent_id,
                agent_display_name: None,
                session_id: record.source_session_id,
                turn_id: record.source_turn_id,
            },
        },
        wake_provisioned,
    })
}

/// `POST /api/workflow-runs/{id}/events` — post an event to a run in any
/// topic. An agent posting one stands in for the person
/// ([`crate::stand_in`]): it is refused a run of its own work, and the
/// event and the record both name it.
pub async fn post_run_event(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<PostWorkflowRunEventRequest>,
) -> Result<Json<PostWorkflowRunEventResponse>, ApiError> {
    post_for_person(state, caller, id, request, None).await
}

pub(crate) async fn post_for_person(
    state: AppState,
    caller: RouteCaller,
    id: Uuid,
    request: PostWorkflowRunEventRequest,
    question_seq: Option<u64>,
) -> Result<Json<PostWorkflowRunEventResponse>, ApiError> {
    let run = state
        .storage
        .get_workflow_run(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", id))?;
    stand_in::refuse_own_run(&state, &caller, &run).await?;
    let dispatching = dispatching_session(&state, &run).await.map_err(internal)?;
    stand_in::to_its_end(async move {
        let response = post_external_run_event(
            &state,
            id,
            request,
            RunEventSource::of(&caller),
            None,
            question_seq,
        )
        .await?;
        stand_in::record(
            &state,
            &caller,
            stand_in::Act {
                session_id: dispatching,
                outlasts_session: true,
                entity_kind: "workflow_run",
                entity_id: id.to_string(),
                action: "post_workflow_run_event",
                summary: format!(
                    "{} sent a workflow run the event {}",
                    caller.author(),
                    response.event.kind
                ),
                detail: serde_json::json!({
                    "dispatching_session_id": dispatching,
                    "seq": response.event.seq,
                    "kind": response.event.kind,
                    "payload": response.event.payload,
                }),
            },
        )
        .await?;
        Ok(Json(response))
    })
    .await
}

pub(super) fn normalise_run_event_kind(kind: &str) -> Result<String, String> {
    let kind = kind.trim();
    let segments = kind.split(['.', ':', '/']).collect::<Vec<_>>();
    let namespaced = segments.len() >= 2 && segments.iter().all(|segment| !segment.is_empty());
    let valid_chars = kind.chars().all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '.' | ':' | '/' | '_' | '-')
    });
    if kind.is_empty() || !namespaced || !valid_chars {
        return Err(format!(
            "RunEventError: event kind {kind:?} must be a non-empty namespaced name using letters, numbers, '.', ':', '/', '_' or '-'"
        ));
    }
    Ok(kind.to_string())
}

/// Answer an event wait if the event has come. The wait that serves a
/// board's specialists lasts as long as the run, so a store that fails is
/// tried again: ending the wait would leave every later request unheard.
pub(super) async fn answer_await_event(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
    delivery_seq: u64,
    kinds: &[String],
    stop: &CancellationToken,
) -> Result<Option<Value>, String> {
    let mut retry = StepRetry::default();
    loop {
        match complete_await_event(state, run_id, entry_id, delivery_seq, kinds).await {
            Err(error) if serves_specialists(kinds) => {
                retry
                    .failed(state, run_id, "hear of a request", error, stop)
                    .await?;
            }
            answer => return answer,
        }
    }
}

/// Whether an event wait is the one that takes up requests to specialists.
pub(super) fn serves_specialists(kinds: &[String]) -> bool {
    kinds
        .iter()
        .any(|kind| kind == BOARD_SPECIALIST_REQUESTED_EVENT)
}

async fn complete_await_event(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
    delivery_seq: u64,
    kinds: &[String],
) -> Result<Option<Value>, String> {
    // Delivery and journal settlement are separate writes. If the process
    // stopped between them, the delivery stamp identifies the event this
    // started await already claimed; settle it before considering newer
    // pending rows.
    let events = state
        .storage
        .list_workflow_run_events(run_id)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(claimed) = events
        .iter()
        .find(|event| event.delivered_wake_seq == Some(delivery_seq))
    {
        let result = await_event_result(claimed);
        state
            .complete_workflow_journal_entry(entry_id, result.clone())
            .await
            .map_err(|error| error.to_string())?;
        return Ok(Some(result));
    }
    let pending = state
        .storage
        .list_pending_workflow_run_events(run_id)
        .await
        .map_err(|error| error.to_string())?;
    let Some(matched) = pending.iter().find(|event| kinds.contains(&event.kind)) else {
        return Ok(None);
    };
    let delivered = state
        .storage
        .mark_workflow_run_event_delivered(run_id, matched.seq, delivery_seq)
        .await
        .map_err(|error| error.to_string())?;
    if !delivered {
        return Err(format!(
            "RunEventError: event {} was delivered concurrently",
            matched.seq
        ));
    }
    let result = await_event_result(matched);
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(Some(result))
}

fn await_event_result(event: &WorkflowRunEventRecord) -> Value {
    serde_json::json!({
        "seq": event.seq,
        "kind": event.kind,
        "payload": event.payload,
        "source": {"surface": event.source_surface, "agent_id": event.source_agent_id,
            "session_id": event.source_session_id, "turn_id": event.source_turn_id},
    })
}

pub(super) async fn complete_events_delivery(
    state: &AppState,
    run_id: Uuid,
    entry_id: Uuid,
    delivery_seq: u64,
    selection: &EventDelivery,
) -> Result<Value, String> {
    match selection {
        EventDelivery::Through { up_to_seq } => {
            state
                .storage
                .mark_workflow_run_events_delivered(run_id, *up_to_seq, delivery_seq)
                .await
                .map_err(|error| error.to_string())?;
        }
        EventDelivery::One { event_seq } => {
            state
                .storage
                .mark_workflow_run_event_delivered(run_id, *event_seq, delivery_seq)
                .await
                .map_err(|error| error.to_string())?;
        }
    }
    // Recover the same result if delivery committed before journal settlement.
    let delivered = state
        .storage
        .list_workflow_run_events(run_id)
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .filter(|event| event.delivered_wake_seq == Some(delivery_seq))
        .count();
    let result = serde_json::json!({ "delivered": delivered });
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(result)
}

#[cfg(test)]
mod tests;
