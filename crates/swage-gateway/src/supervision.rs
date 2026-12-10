use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_protocol::hosting::{
    RunDetail, RunDetailResponse, RunKind, RunListQuery, RunListResponse, RunStatus, RunSummary,
    ScheduleRunDetail, TurnRunDetail,
};
use swage_storage::{Schedule, ScheduleRun, ScheduleRunState, SessionPolicy, Turn, TurnState};

use crate::{schedule::project_session_policy, state::AppState};

const STUCK_AFTER: Duration = Duration::minutes(5);

pub async fn list_runs(
    state: &AppState,
    query: RunListQuery,
) -> Result<RunListResponse, GatewayError> {
    let mut runs = gather_runs(state).await?;
    if query.active_only.unwrap_or(false) {
        runs.retain(|run| is_active_status(run.status));
    }
    runs.sort_by_key(|run| std::cmp::Reverse(run.updated_at));
    if let Some(limit) = query.limit {
        runs.truncate(limit);
    }
    Ok(RunListResponse { runs })
}

pub async fn get_run_detail(
    state: &AppState,
    kind: RunKind,
    id: Uuid,
) -> Result<RunDetailResponse, GatewayError> {
    match kind {
        RunKind::UserTurn | RunKind::DelegatedTurn => get_turn_detail(state, id, kind).await,
        RunKind::ScheduleRun => get_schedule_run_detail(state, id).await,
    }
}

async fn gather_runs(state: &AppState) -> Result<Vec<RunSummary>, GatewayError> {
    let now = Utc::now();
    let mut session_topics = HashMap::new();
    let mut runs = Vec::new();

    for topic in state.topic_store.list_scopes().await? {
        let topic_id = topic.client_topic_id();
        for session in state.storage.list_by_topic(topic.id).await? {
            session_topics.insert(session.id, topic_id);

            for thread in state.storage.list_by_session(session.id).await? {
                for turn in state.storage.list_turns_by_thread(thread.id).await? {
                    if turn.branch_source_turn_id.is_some() {
                        continue;
                    }
                    runs.push(summarise_turn(&turn, session.id, topic_id, now));
                }
            }
        }
    }

    let schedules = state.storage.list_schedules().await?;
    for schedule in &schedules {
        let schedule_runs = state.storage.list_schedule_runs(schedule.id).await?;
        if schedule_runs.is_empty() {
            continue;
        }
        let policy = project_session_policy(state, schedule.session_policy.clone()).await?;
        for run in schedule_runs {
            let continuation_topic = schedule_run_session_id(&run, &policy)
                .and_then(|id| session_topics.get(&id).copied().flatten());
            runs.push(summarise_schedule_run(
                schedule,
                &run,
                &policy,
                continuation_topic,
                now,
            ));
        }
    }

    Ok(runs)
}

fn turn_kind(turn: &Turn) -> RunKind {
    if turn.parent_turn_id.is_some() {
        RunKind::DelegatedTurn
    } else {
        RunKind::UserTurn
    }
}

fn summarise_turn(
    turn: &Turn,
    session_id: Uuid,
    topic_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> RunSummary {
    RunSummary {
        kind: turn_kind(turn),
        id: turn.id,
        status: classify_turn_status(turn.state.clone(), turn.created_at, now),
        title: turn
            .user_input
            .clone()
            .or_else(|| turn.assistant_response.clone())
            .unwrap_or_else(|| "turn".to_string()),
        session_id: Some(session_id),
        topic_id,
        started_at: turn.created_at,
        updated_at: turn.completed_at.unwrap_or(turn.created_at),
        completed_at: turn.completed_at,
    }
}

async fn get_turn_detail(
    state: &AppState,
    id: Uuid,
    kind: RunKind,
) -> Result<RunDetailResponse, GatewayError> {
    let turn = state
        .storage
        .get_turn(id)
        .await?
        .filter(|turn| turn_kind(turn) == kind)
        .ok_or_else(|| not_found("turn", id))?;
    let thread = state
        .storage
        .get(turn.thread_id)
        .await?
        .ok_or_else(|| not_found("thread", turn.thread_id))?;
    let session = state
        .storage
        .get_session(thread.session_id)
        .await?
        .ok_or_else(|| not_found("session", thread.session_id))?;
    let topic_id = client_topic_id(state, session.topic_id).await?;
    let summary = summarise_turn(&turn, session.id, topic_id, Utc::now());
    let payload = TurnRunDetail {
        thread_id: turn.thread_id,
        agent_id: turn.agent_id,
        user_input: turn.user_input,
        assistant_response: turn.assistant_response,
        parent_turn_id: turn.parent_turn_id,
        input_tokens: turn.input_tokens,
        output_tokens: turn.output_tokens,
        cost_microcents: turn.cost_microcents,
        structured_output: turn.structured_output,
    };
    Ok(RunDetailResponse {
        run: summary,
        detail: RunDetail::Turn(payload),
    })
}

async fn get_schedule_run_detail(
    state: &AppState,
    id: Uuid,
) -> Result<RunDetailResponse, GatewayError> {
    let run = state
        .storage
        .get_schedule_run(id)
        .await?
        .ok_or_else(|| not_found("schedule_run", id))?;
    let schedule = state
        .storage
        .get_schedule(run.schedule_id)
        .await?
        .ok_or_else(|| not_found("schedule", run.schedule_id))?;
    let policy = project_session_policy(state, schedule.session_policy.clone()).await?;
    let continuation_topic = if let SessionPolicy::Continuation { .. } = &policy
        && let Some(session_id) = schedule_run_session_id(&run, &policy)
        && let Some(session) = state.storage.get_session(session_id).await?
    {
        client_topic_id(state, session.topic_id).await?
    } else {
        None
    };
    let summary = summarise_schedule_run(&schedule, &run, &policy, continuation_topic, Utc::now());
    let detail = RunDetail::ScheduleRun(ScheduleRunDetail {
        schedule_id: run.schedule_id,
        trigger: run.trigger,
        scheduled_for: run.scheduled_for,
        session_id: run.session_id,
        turn_id: run.turn_id,
        skip_reason: run.skip_reason,
        gate: run.gate,
        output_text: run.output_text,
        error_message: run.error_message,
        expression: schedule.expression,
        session_policy: policy,
    });
    Ok(RunDetailResponse {
        run: summary,
        detail,
    })
}

fn schedule_run_session_id(run: &ScheduleRun, policy: &SessionPolicy) -> Option<Uuid> {
    run.session_id.or(match policy {
        SessionPolicy::Continuation { session_id } => Some(*session_id),
        SessionPolicy::Fresh { .. } => None,
    })
}

fn summarise_schedule_run(
    schedule: &Schedule,
    run: &ScheduleRun,
    policy: &SessionPolicy,
    continuation_topic: Option<Uuid>,
    now: DateTime<Utc>,
) -> RunSummary {
    RunSummary {
        kind: RunKind::ScheduleRun,
        id: run.id,
        status: classify_schedule_run_status(run.state, run.created_at, now),
        title: schedule.message.clone(),
        session_id: schedule_run_session_id(run, policy),
        topic_id: match policy {
            SessionPolicy::Fresh { topic_id, .. } => *topic_id,
            SessionPolicy::Continuation { .. } => continuation_topic,
        },
        started_at: run.created_at,
        updated_at: run
            .completed_at
            .or(run.started_at)
            .unwrap_or(run.created_at),
        completed_at: run.completed_at,
    }
}

async fn client_topic_id(state: &AppState, scope_id: Uuid) -> Result<Option<Uuid>, StorageError> {
    Ok(state
        .topic_store
        .get(scope_id)
        .await?
        .and_then(|scope| scope.client_topic_id()))
}

fn classify_turn_status(
    state: TurnState,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> RunStatus {
    match state {
        TurnState::Pending | TurnState::Processing => {
            if now - created_at > STUCK_AFTER {
                RunStatus::Stuck
            } else {
                RunStatus::Running
            }
        }
        TurnState::AwaitingApproval => RunStatus::AwaitingApproval,
        TurnState::Delegating => RunStatus::Delegating,
        TurnState::Completed => RunStatus::Completed,
        TurnState::Refused => RunStatus::Refused,
        TurnState::Incomplete => RunStatus::Incomplete,
        TurnState::Failed => RunStatus::Failed,
        TurnState::Interrupted => RunStatus::Interrupted,
        TurnState::Cancelled => RunStatus::Cancelled,
        TurnState::BranchPrefix => RunStatus::BranchPrefix,
    }
}

fn classify_schedule_run_status(
    state: ScheduleRunState,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> RunStatus {
    match state {
        ScheduleRunState::Pending | ScheduleRunState::Running => {
            if now - created_at > STUCK_AFTER {
                RunStatus::Stuck
            } else {
                RunStatus::Running
            }
        }
        ScheduleRunState::Completed | ScheduleRunState::CompletedEmpty => RunStatus::Completed,
        ScheduleRunState::Failed => RunStatus::Failed,
        ScheduleRunState::Skipped => RunStatus::Skipped,
    }
}

fn is_active_status(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Running | RunStatus::AwaitingApproval | RunStatus::Delegating | RunStatus::Stuck
    )
}

fn not_found(entity: &str, id: Uuid) -> GatewayError {
    GatewayError::Storage(StorageError::NotFound {
        entity: entity.to_string(),
        id: id.to_string(),
    })
}
