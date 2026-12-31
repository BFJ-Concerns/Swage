//! Schedules (`/api/schedules`): creating, editing, pausing, resuming,
//! triggering and deleting them, and reading their runs.

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use swage_protocol::client::schedule as schedule_wire;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    state::AppState,
};

/// `POST /api/schedules` — create a durable schedule.
pub async fn create_schedule(
    State(state): State<AppState>,
    Json(req): Json<schedule_wire::CreateScheduleRequest>,
) -> Result<(StatusCode, Json<schedule_wire::Schedule>), ApiError> {
    // Creation over the HTTP surface is a person's action.
    let response =
        crate::schedule::create_schedule(&state, req, schedule_wire::ScheduleCreator::User).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// `GET /api/schedules` — list all configured schedules.
pub async fn list_schedules(
    State(state): State<AppState>,
) -> Result<Json<schedule_wire::ScheduleListResponse>, ApiError> {
    Ok(Json(crate::schedule::list_schedules(&state).await?))
}

/// `PUT /api/time-zone` — say which time zone the person is in.
pub async fn set_time_zone(
    State(state): State<AppState>,
    Json(req): Json<schedule_wire::PersonTimeZone>,
) -> Result<StatusCode, ApiError> {
    crate::schedule::set_person_time_zone(&state, req).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/schedules/:id` — edit an existing schedule.
pub async fn update_schedule(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(req): Json<schedule_wire::UpdateScheduleRequest>,
) -> Result<Json<schedule_wire::Schedule>, ApiError> {
    Ok(Json(
        crate::schedule::update_schedule(&state, id, req).await?,
    ))
}

/// `POST /api/schedules/:id/pause` — pause a schedule.
pub async fn pause_schedule(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<schedule_wire::Schedule>, ApiError> {
    Ok(Json(crate::schedule::pause_schedule(&state, id).await?))
}

/// `POST /api/schedules/:id/resume` — resume a paused schedule.
pub async fn resume_schedule(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<schedule_wire::Schedule>, ApiError> {
    Ok(Json(crate::schedule::resume_schedule(&state, id).await?))
}

/// `POST /api/schedules/:id/trigger` — fire a schedule immediately.
///
/// The response carries the run as it was recorded, as soon as it is:
/// pending, or skipped where an earlier run still holds the schedule. The run
/// goes on by itself, whatever becomes of the request, and its record in the
/// schedule's runs says how it ended.
pub async fn trigger_schedule(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<schedule_wire::TriggerScheduleResponse>), ApiError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(schedule_wire::TriggerScheduleResponse {
            run: crate::schedule::fire_now(&state, id, caller)
                .await?
                .recorded(),
        }),
    ))
}

/// `POST /api/schedules/:id/script/stop` — stop the script the schedule is
/// running and leave the schedule as it is.
pub async fn stop_schedule_script(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<schedule_wire::ScheduleRun>), ApiError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(crate::schedule::stop_script(&state, id, caller).await?),
    ))
}

/// `POST /api/schedules/:id/runs/:run_id/send` — send again what a run could
/// not send, to each destination it did not reach or to the one named.
pub async fn send_schedule_run_again(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((id, run_id)): Path<(Uuid, Uuid)>,
    payload: Option<Json<schedule_wire::SendRunAgainRequest>>,
) -> Result<Json<schedule_wire::ScheduleRun>, ApiError> {
    let request = payload.map(|Json(request)| request).unwrap_or_default();
    Ok(Json(
        crate::schedule::send_run_again(&state, id, run_id, request, caller).await?,
    ))
}

/// `GET /api/schedules/:id/runs` — list recorded runs for a schedule.
pub async fn list_schedule_runs(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<schedule_wire::ScheduleRunListResponse>, ApiError> {
    Ok(Json(crate::schedule::list_schedule_runs(&state, id).await?))
}

/// `DELETE /api/schedules/:id` — delete a schedule and its recorded runs.
pub async fn delete_schedule(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    if crate::schedule::delete_schedule(&state, id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("schedule", id))
    }
}
