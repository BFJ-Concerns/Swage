use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use swage_core::{GatewayError, StorageError};
use swage_protocol::client::schedule::MAX_SCRIPT_TIMEOUT_SECS;
use swage_protocol::hosting::{
    RunDetailResponse, RunKind, RunListQuery, RunListResponse, RunRecord, RunStatus, RunSummary,
    ScheduleRunDetail, TurnRunDetail,
};
use swage_storage::{Schedule, ScheduleRun, ScheduleRunState, SessionPolicy, Turn, TurnState};

use crate::{
    schedule::{client_topic_id, project_session_policy},
    state::AppState,
};

const STUCK_AFTER: Duration = Duration::minutes(5);

pub async fn list_runs(
    state: &AppState,
    query: RunListQuery,
) -> Result<RunListResponse, GatewayError> {
    let mut runs = gather_runs(state).await?;
    if query.active_only.unwrap_or(false) {
        runs.retain(|run| is_active_status(run.record.status));
    }
    runs.sort_by_key(|run| std::cmp::Reverse(run.record.updated_at));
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
                    runs.push(RunSummary {
                        kind: turn_kind(&turn),
                        record: summarise_turn(&turn, session.id, topic_id, now),
                    });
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
            let session_id = schedule_run_session_id(&run, &policy);
            let topic_id = match &policy {
                SessionPolicy::Fresh { topic_id, .. } => *topic_id,
                SessionPolicy::Continuation { .. } => {
                    session_id.and_then(|id| session_topics.get(&id).copied().flatten())
                }
            };
            runs.push(RunSummary {
                kind: RunKind::ScheduleRun,
                record: summarise_schedule_run(schedule, &run, session_id, topic_id, now),
            });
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
) -> RunRecord {
    RunRecord {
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
    let run = summarise_turn(&turn, session.id, topic_id, Utc::now());
    let detail = TurnRunDetail {
        thread_id: turn.thread_id,
        agent_id: turn.agent_id,
        user_input: turn.user_input,
        assistant_response: turn.assistant_response,
        failure_message: turn.failure_message,
        parent_turn_id: turn.parent_turn_id,
        input_tokens: turn.input_tokens,
        output_tokens: turn.output_tokens,
        cost_microcents: turn.cost_microcents,
        known_cost_microcents: turn.known_cost_microcents,
        structured_output: turn.structured_output,
    };
    Ok(if kind == RunKind::DelegatedTurn {
        RunDetailResponse::DelegatedTurn { run, detail }
    } else {
        RunDetailResponse::UserTurn { run, detail }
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
    let session_id = schedule_run_session_id(&run, &policy);
    let topic_id = match &policy {
        SessionPolicy::Fresh { topic_id, .. } => *topic_id,
        SessionPolicy::Continuation { .. } => {
            if let Some(session_id) = session_id
                && let Some(session) = state.storage.get_session(session_id).await?
            {
                client_topic_id(state, session.topic_id).await?
            } else {
                None
            }
        }
    };
    let record = summarise_schedule_run(&schedule, &run, session_id, topic_id, Utc::now());
    let detail = ScheduleRunDetail {
        schedule_id: run.schedule_id,
        trigger: run.trigger,
        scheduled_for: run.due_at,
        session_id: run.session_id,
        turn_id: run.turn_id,
        skip_reason: run.skip_reason,
        gate: run.gate,
        script: run.script,
        output_text: run.output_text,
        error_message: run.error_message,
        expression: schedule.expression,
        time_zone: schedule.terms.time_zone,
        session_policy: policy,
    };
    Ok(RunDetailResponse::ScheduleRun {
        run: record,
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
    session_id: Option<Uuid>,
    topic_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> RunRecord {
    RunRecord {
        id: run.id,
        status: classify_schedule_run_status(run.state, schedule_run_due_since(run), now),
        title: schedule.message.clone(),
        session_id,
        topic_id,
        started_at: run.created_at,
        updated_at: run
            .completed_at
            .or(run.started_at)
            .unwrap_or(run.created_at),
        completed_at: run.completed_at,
    }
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

/// The moment from which an unfinished run is expected to get on. A script
/// first has the time it may run for, and what follows it starts at its end.
/// Where a script has no limit of its own its agent's applies, which is not
/// kept with the run and is never longer than the longest a script can have.
fn schedule_run_due_since(run: &ScheduleRun) -> DateTime<Utc> {
    let Some(script) = &run.script else {
        return run.created_at;
    };
    script.ended_at.unwrap_or_else(|| {
        let limit = script
            .script
            .timeout_secs
            .unwrap_or(MAX_SCRIPT_TIMEOUT_SECS);
        script.started_at + Duration::seconds(limit as i64)
    })
}

fn classify_schedule_run_status(
    state: ScheduleRunState,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> RunStatus {
    match state {
        ScheduleRunState::Pending | ScheduleRunState::Running => {
            if now - since > STUCK_AFTER {
                RunStatus::Stuck
            } else {
                RunStatus::Running
            }
        }
        ScheduleRunState::Completed | ScheduleRunState::CompletedEmpty => RunStatus::Completed,
        ScheduleRunState::Failed => RunStatus::Failed,
        ScheduleRunState::Stopped => RunStatus::Cancelled,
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

#[cfg(test)]
mod tests {
    use swage_storage::{
        ScheduleRunTrigger, ScheduleScript, ScriptFollowUp, ScriptResult, ScriptRun,
    };

    use super::*;

    /// How a run is classed whose script was given `timeout_secs`, began
    /// `began` minutes ago and ended `ended` minutes ago.
    fn status(timeout_secs: Option<u64>, began: i64, ended: Option<i64>) -> RunStatus {
        let now = Utc::now();
        let ago = |minutes| now - Duration::minutes(minutes);
        let run = ScheduleRun {
            id: Uuid::new_v4(),
            schedule_id: Uuid::new_v4(),
            trigger: ScheduleRunTrigger::Tick,
            state: ScheduleRunState::Pending,
            skip_reason: None,
            scheduled_for: None,
            session_id: None,
            turn_id: None,
            gate: None,
            script: Some(ScriptRun {
                script: ScheduleScript {
                    command: "./check.sh".into(),
                    then: ScriptFollowUp::WakeAgent,
                    timeout_secs,
                    needs: Vec::new(),
                },
                started_at: ago(began),
                ended_at: ended.map(ago),
                result: ended.map(|_| ScriptResult::WakeAgent),
                exit_code: None,
                output: String::new(),
                errors: String::new(),
                problem: None,
            }),
            instructions: None,
            delivery_routing: None,
            sending_notice: false,
            delivery_interruption: None,
            output_text: None,
            error_message: None,
            created_at: ago(began),
            started_at: None,
            completed_at: None,
        };
        classify_schedule_run_status(run.state, schedule_run_due_since(&run), now)
    }

    #[test]
    fn a_run_is_not_stuck_while_its_script_is_within_its_time() {
        assert_eq!(status(Some(3600), 59, None), RunStatus::Running);
        assert_eq!(status(Some(3600), 66, None), RunStatus::Stuck);
        assert_eq!(status(Some(60), 7, None), RunStatus::Stuck);
        assert_eq!(status(None, 20, None), RunStatus::Running);
        // What follows a long script has the time any run has.
        assert_eq!(status(Some(3600), 50, Some(2)), RunStatus::Running);
        assert_eq!(status(Some(3600), 50, Some(6)), RunStatus::Stuck);
    }
}
