//! Decisions a run raises and waits on.
//!
//! A hold names a decision and the answers it accepts. An answer is
//! attributed to whoever gave it; one outside the set is recorded and
//! refused, and one inside settles the hold and wakes the run. The wire
//! form of a hold, with its refused answers, is here.

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    AnswerWorkflowRunHoldRequest, AnswerWorkflowRunHoldResponse, WorkflowRunEventSource,
    WorkflowRunHold, WorkflowRunHoldRejection, WorkflowRunHoldState,
};
use swage_storage::{
    NewWorkflowRunHoldRejection, WorkflowJournalRecord, WorkflowRunHoldAnswer,
    WorkflowRunHoldRecord, WorkflowRunHoldRejectionRecord,
};
use uuid::Uuid;

use super::internal;
use super::resumption::resume_owed_workflow_runs;
use super::run_event::RunEventSource;
use super::run_projection::{dispatching_session, run_wire};

use crate::config_change::RouteCaller;
use crate::error::{ApiError, Json, Path};
use crate::stand_in;
use crate::state::AppState;
use crate::websocket::ServerEvent;

#[cfg(test)]
use super::staged_pauses::{PAUSE_AFTER_HOLD_SETTLEMENT, workflow_pause_test_hook};

/// Whether this replayed hold has an answered sibling that was open alongside
/// it. The answer is runnable work: keeping the engine alive lets it reach
/// the script and win any concurrent composition it belongs to. A sibling
/// settled before this hold was raised is sequential, not concurrent — its
/// answer already reaches the script through its own completed entry, so a
/// hold raised after it can park normally. Storage uncertainty refuses the
/// durable park because parking could hide a valid answer behind an open
/// sibling.
pub(super) async fn replay_has_answered_concurrent_hold(
    state: &AppState,
    run_id: Uuid,
    replay: &[WorkflowJournalRecord],
    current_seq: u64,
) -> bool {
    let Some(current) = replay
        .iter()
        .find(|entry| entry.seq == current_seq && entry.kind == "hold")
    else {
        return false;
    };
    let settled_before_this_hold = |entry: &WorkflowJournalRecord| {
        entry.status == "completed"
            && entry
                .completed_at
                .is_some_and(|completed_at| completed_at <= current.started_at)
    };
    let sibling_hold_entries = replay
        .iter()
        .filter(|entry| entry.seq != current_seq && entry.kind == "hold")
        .filter(|entry| !settled_before_this_hold(entry))
        .map(|entry| entry.id)
        .collect::<std::collections::HashSet<_>>();
    if sibling_hold_entries.is_empty() {
        return false;
    }
    match state.storage.list_workflow_run_holds(run_id).await {
        Ok(holds) => holds.iter().any(|hold| {
            hold.state == "answered" && sibling_hold_entries.contains(&hold.journal_entry_id)
        }),
        Err(error) => {
            tracing::warn!(
                %run_id,
                %error,
                "could not inspect answered replay holds; keeping the workflow engine"
            );
            true
        }
    }
}

/// What a settled hold resolves to in the script.
fn hold_answer_value(hold: &WorkflowRunHoldRecord) -> Value {
    serde_json::json!({
        "hold_id": hold.id,
        "content": hold.content,
        "verdict": hold.verdict,
        "note": hold.answer_note,
        "answered_by": {
            "surface": hold.answer_surface, "agent_id": hold.answer_agent_id,
            "session_id": hold.answer_session_id, "turn_id": hold.answer_turn_id,
        },
    })
}

/// Settle the raising journal entry if the hold has been answered. The
/// waiting run settles its own journal, never the answerer: the answer is
/// durable in the hold row, so a crash between the two leaves the entry
/// started and replay finds the same verdict waiting.
pub(super) async fn settle_answered_hold(
    state: &AppState,
    entry_id: Uuid,
    hold_id: Uuid,
) -> Result<Option<Value>, String> {
    let hold = state
        .storage
        .get_workflow_run_hold(hold_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("HoldError: hold {hold_id} vanished while it was waiting"))?;
    if hold.state != "answered" {
        return Ok(None);
    }
    let result = hold_answer_value(&hold);
    state
        .complete_workflow_journal_entry(entry_id, result.clone())
        .await
        .map_err(|error| error.to_string())?;
    Ok(Some(result))
}

/// A hold as the run record and the answering tool both show it: the
/// decision, its accepted answers, and every answer refused along the way.
pub(crate) async fn hold_projection(
    state: &AppState,
    hold: WorkflowRunHoldRecord,
) -> Result<WorkflowRunHold, ApiError> {
    let rejections = state
        .storage
        .list_workflow_run_hold_rejections(hold.id)
        .await
        .map_err(internal)?;
    Ok(project_hold(hold, rejections))
}

fn project_hold(
    hold: WorkflowRunHoldRecord,
    rejections: Vec<WorkflowRunHoldRejectionRecord>,
) -> WorkflowRunHold {
    WorkflowRunHold {
        id: hold.id,
        run_id: hold.run_id,
        seq: hold.seq,
        content: hold.content,
        verdicts: hold.verdicts,
        state: match hold.state.as_str() {
            "answered" => WorkflowRunHoldState::Answered,
            "closed" => WorkflowRunHoldState::Closed,
            _ => WorkflowRunHoldState::Open,
        },
        verdict: hold.verdict,
        note: hold.answer_note,
        answered_by: hold.answer_surface.map(|surface| WorkflowRunEventSource {
            surface,
            agent_id: hold.answer_agent_id,
            agent_display_name: None,
            session_id: hold.answer_session_id,
            turn_id: hold.answer_turn_id,
        }),
        raised_at: hold.raised_at,
        answered_at: hold.answered_at,
        rejections: rejections
            .into_iter()
            .map(|rejection| WorkflowRunHoldRejection {
                id: rejection.id,
                attempted_verdict: rejection.attempted_verdict,
                feedback: rejection.feedback,
                source: WorkflowRunEventSource {
                    surface: rejection.source_surface,
                    agent_id: rejection.source_agent_id,
                    agent_display_name: None,
                    session_id: rejection.source_session_id,
                    turn_id: rejection.source_turn_id,
                },
                rejected_at: rejection.rejected_at,
            })
            .collect(),
    }
}

/// The run's holds as the run detail projection carries them.
pub(super) async fn run_hold_projections(
    state: &AppState,
    run_id: Uuid,
) -> Result<Vec<WorkflowRunHold>, ApiError> {
    let holds = state
        .storage
        .list_workflow_run_holds(run_id)
        .await
        .map_err(internal)?;
    let mut projected = Vec::with_capacity(holds.len());
    for hold in holds {
        projected.push(hold_projection(state, hold).await?);
    }
    Ok(projected)
}

/// `POST /api/workflow-runs/{id}/holds` — answer a decision a run in any
/// topic is waiting on. An agent answering one stands in for the person
/// ([`crate::stand_in`]): it is refused a run of its own work, and the hold
/// and the record both name it.
pub async fn answer_hold(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(request): Json<AnswerWorkflowRunHoldRequest>,
) -> Result<Json<AnswerWorkflowRunHoldResponse>, ApiError> {
    let run = state
        .storage
        .get_workflow_run(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", id))?;
    stand_in::refuse_own_run(&state, &caller, &run).await?;
    state
        .storage
        .get_workflow_run_hold(request.hold_id)
        .await
        .map_err(internal)?
        .filter(|hold| hold.run_id == id)
        .ok_or_else(|| ApiError::not_found("workflow run hold", request.hold_id))?;
    let dispatching = dispatching_session(&state, &run).await.map_err(internal)?;
    stand_in::to_its_end(async move {
        let response = Box::pin(answer_run_hold(
            &state,
            request,
            None,
            RunEventSource::of(&caller),
        ))
        .await?;
        let verdict = response.hold.verdict.as_deref().unwrap_or_default();
        stand_in::record(
            &state,
            &caller,
            stand_in::Act {
                session_id: dispatching,
                outlasts_session: true,
                entity_kind: "workflow_run",
                entity_id: id.to_string(),
                action: "answer_workflow_run_hold",
                summary: format!(
                    "{} answered a workflow run's decision with {verdict}",
                    caller.author()
                ),
                detail: serde_json::json!({
                    "dispatching_session_id": dispatching,
                    "hold_id": response.hold.id,
                    "content": response.hold.content,
                    "verdict": verdict,
                    "note": response.hold.note,
                }),
            },
        )
        .await?;
        Ok(Json(response))
    })
    .await
}

/// Settle a hold with a verdict, attributed to whoever offered it. An
/// answer outside the hold's set is recorded and refused with feedback
/// rather than reaching the script. A note given with the verdict is kept
/// with it and reaches the script beside it; an empty one is no note.
///
/// `caller_topic` is the topic the answerer is confined to; a hold on a run
/// in any other topic is not theirs to settle and reads as absent, exactly
/// as it does when they list. `None` is for surfaces that are not confined
/// to one topic at all.
pub(crate) async fn answer_run_hold(
    state: &AppState,
    request: AnswerWorkflowRunHoldRequest,
    caller_topic: Option<Uuid>,
    source: RunEventSource,
) -> Result<AnswerWorkflowRunHoldResponse, ApiError> {
    let hold = state
        .storage
        .get_workflow_run_hold(request.hold_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run hold", request.hold_id))?;
    let run = state
        .storage
        .get_workflow_run(hold.run_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", hold.run_id))?;
    if caller_topic.is_some_and(|topic_id| topic_id != run.topic_id) {
        return Err(ApiError::not_found("workflow run hold", request.hold_id));
    }
    if matches!(run.state.as_str(), "completed" | "failed" | "cancelled") {
        return Err(ApiError::conflict(format!(
            "The run is already {}, so it takes no answer.",
            run.state
        )));
    }
    if hold.state == "answered" {
        return Err(ApiError::conflict(format!(
            "This question was already answered, with {}.",
            hold.verdict.as_deref().unwrap_or("another verdict")
        )));
    }
    if hold.state != "open" {
        return Err(ApiError::conflict(
            "This question is closed and takes no answer.".into(),
        ));
    }
    let verdict = request.verdict.trim().to_owned();
    let note = request
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
        .map(str::to_owned);
    if !hold.verdicts.iter().any(|accepted| accepted == &verdict) {
        let feedback = format!(
            "'{verdict}' is not one of this hold's accepted verdicts ({}). The hold is still open; answer it with one of them.",
            hold.verdicts.join(", ")
        );
        let recorded = state
            .storage
            .create_workflow_run_hold_rejection(NewWorkflowRunHoldRejection {
                hold_id: hold.id,
                attempted_verdict: verdict,
                feedback: feedback.clone(),
                source_surface: source.surface.into(),
                source_agent_id: source.agent_id,
                source_session_id: source.session_id,
                source_turn_id: source.turn_id,
            })
            .await
            .map_err(internal)?;
        if recorded.is_none() {
            return Err(ApiError::conflict(
                "This question is closed and takes no answer.".into(),
            ));
        }
        let _ = state.broadcast.send(ServerEvent::WorkflowRunUpdated {
            run_id: hold.run_id,
        });
        return Err(ApiError::validation(feedback));
    }
    // The verdict and the parked run's wake are one write: whatever happens
    // next — this call returning, or the process dying here — the decision
    // and the run's readiness to act on it are durable together, so a wake
    // pass alone carries the verdict to the script.
    let settlement = state
        .storage
        .answer_workflow_run_hold(
            hold.id,
            WorkflowRunHoldAnswer {
                verdict,
                note,
                surface: source.surface.into(),
                agent_id: source.agent_id,
                session_id: source.session_id,
                turn_id: source.turn_id,
            },
        )
        .await
        .map_err(internal)?;
    if !settlement.settled {
        let settled_run = state
            .storage
            .get_workflow_run(hold.run_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| ApiError::not_found("workflow run", hold.run_id))?;
        return Err(ApiError::conflict(format!(
            "The answer was not taken: the question was settled first, or the run is {}.",
            settled_run.state
        )));
    }
    #[cfg(test)]
    workflow_pause_test_hook::pause(PAUSE_AFTER_HOLD_SETTLEMENT, hold.id).await;
    let wake_provisioned = settlement.wake_provisioned;
    let _ = state.broadcast.send(ServerEvent::WorkflowRunUpdated {
        run_id: hold.run_id,
    });
    if wake_provisioned {
        // Relaunching is a claim on the run's state, so a cancellation that
        // got there first simply refuses this resume: the verdict stands on
        // the record and nothing runs.
        Box::pin(resume_owed_workflow_runs(state)).await;
    }
    let answered = state
        .storage
        .get_workflow_run_hold(hold.id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run hold", hold.id))?;
    let settled_run = state
        .storage
        .get_workflow_run(hold.run_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("workflow run", hold.run_id))?;
    Ok(AnswerWorkflowRunHoldResponse {
        hold: hold_projection(state, answered).await?,
        wake_provisioned,
        run_state: run_wire(settled_run)?.state,
    })
}

#[cfg(test)]
mod tests;
