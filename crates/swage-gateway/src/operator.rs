use std::collections::{HashMap, HashSet};

use swage_core::GatewayError;
use swage_protocol::{
    client::workflow::{WorkflowJournalEntryStatus, WorkflowRunTerminalAccount},
    hosting::OperatorSessionEnding,
};
use swage_storage::{ApprovalState, SessionListing, SessionOrigin, TurnState};

use crate::{
    channel_gateway::{ChannelStatusListResponse, list_channel_statuses},
    device::list_devices,
    handlers::approvals::ApprovalListResponse,
    presence::snapshot_presence,
    schedule::list_schedules,
    state::AppState,
    workflow::{ListedNames, RunName, question_line},
};

pub use swage_protocol::hosting::{
    OperatorDeviceSummary, OperatorGatewaySummary, OperatorOverviewResponse,
    OperatorSessionSummary, OperatorWorkflowQuestion, OperatorWorkflowRunSummary,
};

pub async fn operator_overview(state: &AppState) -> Result<OperatorOverviewResponse, GatewayError> {
    let presence = snapshot_presence(state).await;
    let channels = list_channel_statuses(state).await?;
    let approvals = list_pending_approvals(state).await?;
    let schedules = list_schedules(state).await?;
    let devices = list_devices(state).await;
    let sessions = list_operator_sessions(state).await?;
    let workflow_runs = list_operator_runs(state).await?;

    let devices: Vec<OperatorDeviceSummary> = devices
        .devices
        .into_iter()
        .map(|device| {
            let device_presence = presence
                .devices
                .iter()
                .find(|record| record.device_id == device.device_id);
            OperatorDeviceSummary {
                device_id: device.device_id,
                label: device
                    .label
                    .or_else(|| device_presence.and_then(|record| record.label.clone())),
                kind: device.kind,
                workspace_root: device.workspace_root,
                capabilities: device.capabilities,
                registered_at: device.registered_at,
                // A registered device with no presence record has never
                // dialled in since the gateway started.
                state: device_presence
                    .map(|record| record.state.clone())
                    .unwrap_or_else(|| "disconnected".to_string()),
                last_seen_at: device_presence.map(|record| record.last_seen_at),
                disconnected_at: device_presence.and_then(|record| record.disconnected_at),
            }
        })
        .collect();

    let active_turn_count = sessions
        .iter()
        .filter(|session| session.has_running_turn)
        .count();
    let gateway = OperatorGatewaySummary {
        status: presence.gateway.status.clone(),
        health: classify_gateway_health(&presence, &channels, &devices, active_turn_count)
            .to_string(),
        shutdown_requested: presence.gateway.shutdown_requested,
        seconds_since_activity: presence.gateway.seconds_since_activity,
        active_turn_count,
        active_connection_count: presence.gateway.active_connection_count,
    };

    Ok(OperatorOverviewResponse {
        agent_questions: state
            .storage
            .agent_questions(swage_storage::agent_questions::Scope::Open)
            .await?
            .into_iter()
            .map(|row| row.view)
            .collect(),
        gateway,
        sessions,
        workflow_runs,
        approvals: approvals.approvals,
        schedules,
        channels,
        devices,
    })
}

/// A registered device that is not connected — never dialled in, stale, or
/// disconnected — degrades the gateway, as does a degraded channel.
fn classify_gateway_health(
    presence: &crate::presence::PresenceSnapshotResponse,
    channels: &ChannelStatusListResponse,
    devices: &[OperatorDeviceSummary],
    active_turn_count: usize,
) -> &'static str {
    if presence.gateway.shutdown_requested
        || devices.iter().any(|device| device.state != "connected")
        || channels
            .channels
            .iter()
            .any(|channel| channel.status == "degraded")
    {
        "degraded"
    } else if active_turn_count > 0 {
        "busy"
    } else {
        "healthy"
    }
}

async fn list_operator_sessions(
    state: &AppState,
) -> Result<Vec<OperatorSessionSummary>, GatewayError> {
    let scopes: HashMap<_, _> = state
        .topic_store
        .list_scopes()
        .await?
        .into_iter()
        .map(|topic| (topic.id, topic))
        .collect();
    let active_connections = state.view_holds.sessions();
    let activities = state
        .storage
        .list_recent_sessions(SessionListing {
            include_archived: true,
            ..SessionListing::default()
        })
        .await?;
    let mut scheduled_turns = HashMap::new();
    let mut opened_by_schedule = HashMap::new();
    for schedule in state.storage.list_schedules().await? {
        for run in state.storage.list_schedule_runs(schedule.id).await? {
            if let Some(session_id) = run.session_id {
                opened_by_schedule
                    .entry((schedule.id, session_id))
                    .or_insert(run.trigger);
            }
            if run.state == swage_protocol::client::schedule::ScheduleRunState::Running
                && let Some(turn_id) = run.turn_id
            {
                scheduled_turns.insert(turn_id, (schedule.id, run.trigger));
            }
        }
    }
    let mut sessions = Vec::with_capacity(activities.len());
    let mut worker_endings = HashMap::new();
    let mut accounted_runs = HashSet::new();
    let mut names = ListedNames::new(state);

    for activity in activities {
        let session = activity.session;
        if let Some(topic) = scopes.get(&session.topic_id) {
            let current_turn = activity.active_turn.or(activity.latest_turn);
            let running = current_turn
                .as_ref()
                .and_then(|turn| scheduled_turns.get(&turn.id));
            let origin = running.map_or_else(
                || session.origin.clone(),
                |&(schedule_id, _)| SessionOrigin::ScheduleRun { schedule_id },
            );
            let schedule_trigger = match origin {
                SessionOrigin::ScheduleRun { schedule_id } => running
                    .map(|&(_, trigger)| trigger)
                    .or_else(|| opened_by_schedule.get(&(schedule_id, session.id)).copied()),
                _ => None,
            };
            // Ownership lasts through terminal delivery. Only an active
            // turn in this snapshot is evidence of work still executing.
            if matches!(session.origin, SessionOrigin::MemoryCuration { .. })
                && !activity.has_processing_turn
            {
                continue;
            }
            if let SessionOrigin::WorkflowWorker { run_id } = origin
                && accounted_runs.insert(run_id)
                && let Some(run) = state.storage.get_workflow_run(run_id).await?
            {
                let journal = crate::workflow::journal_with_live_workers(
                    state,
                    run_id,
                    state.storage.list_workflow_journal(run_id).await?,
                    false,
                    crate::workflow::RunReader::Person,
                )
                .await
                .map_err(GatewayError::ConfigError)?;
                if let Some(account) = run.terminal_account {
                    let account: WorkflowRunTerminalAccount = serde_json::from_value(account)
                        .map_err(|error| {
                            GatewayError::ConfigError(format!("invalid run account: {error}"))
                        })?;
                    let cancelled_workers = if matches!(
                        account.ending,
                        swage_protocol::client::workflow::WorkflowRunEnding::Cancelled
                    ) {
                        &account.workers.cut_short[..]
                    } else {
                        &[]
                    };
                    for (workers, ending) in [
                        (&account.workers.failed[..], OperatorSessionEnding::Failed),
                        (cancelled_workers, OperatorSessionEnding::Cancelled),
                    ] {
                        for worker in workers {
                            if let Some(worker_turn_id) = journal
                                .iter()
                                .find(|entry| entry.id == worker.journal_entry_id)
                                .and_then(|entry| entry.agent_call.as_ref())
                                .and_then(|call| call.turn_id)
                            {
                                worker_endings.insert(worker_turn_id, ending);
                            }
                        }
                    }
                } else {
                    // While the run is open its journal is the record: a
                    // worker whose call failed reads as failed even though
                    // its own turn was stopped by the call's deadline.
                    for entry in &journal {
                        if entry.status == WorkflowJournalEntryStatus::Failed
                            && let Some(turn_id) =
                                entry.agent_call.as_ref().and_then(|call| call.turn_id)
                        {
                            worker_endings.insert(turn_id, OperatorSessionEnding::Failed);
                        }
                    }
                }
            }
            // A held worker can serve several calls in the same session.
            let worker_ending = current_turn
                .as_ref()
                .and_then(|turn| worker_endings.get(&turn.id))
                .copied();
            let has_running_turn = activity.has_processing_turn && worker_ending.is_none();
            let ending = if has_running_turn {
                None
            } else {
                worker_ending.or_else(|| {
                    current_turn.as_ref().and_then(|turn| match turn.state {
                        TurnState::Cancelled => Some(OperatorSessionEnding::Cancelled),
                        TurnState::Failed => Some(OperatorSessionEnding::Failed),
                        TurnState::Interrupted => Some(OperatorSessionEnding::Interrupted),
                        _ => None,
                    })
                })
            };
            sessions.push(OperatorSessionSummary {
                id: session.id,
                topic_id: topic.client_topic_id(),
                topic_name: topic.display_name().to_owned(),
                created_at: session.created_at,
                last_activity: session.updated_at,
                message_preview: activity.latest_message,
                opening_message: activity.opening_message,
                has_interrupted_turn: matches!(ending, Some(OperatorSessionEnding::Interrupted)),
                has_active_connection: active_connections.contains(&session.id),
                has_running_turn,
                awaiting_approval: has_running_turn
                    && current_turn
                        .as_ref()
                        .is_some_and(|turn| turn.state == TurnState::AwaitingApproval),
                ending,
                agent_id: session.agent_id.clone(),
                agent_display_name: names.agent(&session.agent_id, session.topic_id).await?,
                parent_session_id: crate::session_lineage::parent_session(state, &origin)
                    .await?
                    .filter(|parent| *parent != session.id),
                origin: Some(crate::recent_sessions::wire_origin(&origin)),
                schedule_trigger,
                activity: if has_running_turn {
                    current_turn
                        .as_ref()
                        .map(|turn| turn.state.to_string())
                        .unwrap_or_else(|| "processing".into())
                } else {
                    "idle".into()
                },
                workflow_worker: match origin {
                    SessionOrigin::WorkflowWorker { run_id } => {
                        names
                            .worker(run_id, current_turn.as_ref().map(|turn| turn.id))
                            .await?
                    }
                    _ => None,
                },
                source: match origin {
                    SessionOrigin::MemoryCuration { .. } => Some("Memory curation".into()),
                    SessionOrigin::ScheduleRun { schedule_id } => {
                        Some(format!("Schedule {schedule_id}"))
                    }
                    SessionOrigin::WorkflowWorker { run_id } => {
                        Some(format!("Workflow run {run_id}"))
                    }
                    _ => None,
                },
            });
        }
    }

    sessions.sort_by_key(|session| {
        (
            !session.has_running_turn,
            std::cmp::Reverse(session.last_activity),
        )
    });
    Ok(sessions)
}

async fn list_operator_runs(
    state: &AppState,
) -> Result<Vec<OperatorWorkflowRunSummary>, GatewayError> {
    let mut runs = Vec::new();
    let mut names = ListedNames::new(state);
    for topic in state.topic_store.list_scopes().await? {
        for run in state.storage.list_workflow_runs(topic.id).await? {
            if crate::tool::workflow_run_status::never_goes_on(&run) {
                continue;
            }
            let parent_session_id = crate::workflow::dispatching_session(state, &run).await?;
            let agent_id = if let Some(parent_id) = parent_session_id {
                state
                    .storage
                    .get_session(parent_id)
                    .await?
                    .map(|session| session.agent_id)
            } else {
                run.dispatch_bound_agent_ids.last().cloned()
            };
            let agent_display_name = match &agent_id {
                Some(agent_id) => Some(names.agent(agent_id, topic.id).await?),
                None => None,
            };
            let questions = state
                .storage
                .open_workflow_questions(run.id)
                .await?
                .iter()
                .map(|question| OperatorWorkflowQuestion {
                    stage: question.stage.clone(),
                    asks: question_line(state, question),
                })
                .collect();
            let RunName { name, given } = RunName::of(state, &run);
            runs.push(OperatorWorkflowRunSummary {
                id: run.id,
                started_at: run.created_at,
                given,
                name,
                questions,
                activity: match run.state.as_str() {
                    "parked" => "Waiting",
                    "interrupted" => "Interrupted",
                    _ => "Executing",
                }
                .into(),
                state: run.state,
                agent_id,
                agent_display_name,
                parent_session_id,
                parent_run_id: run.parent_run_id,
            });
        }
    }
    Ok(runs)
}

async fn list_pending_approvals(state: &AppState) -> Result<ApprovalListResponse, GatewayError> {
    let approvals = state.storage.list_all_pending().await?;
    let summaries = approvals
        .into_iter()
        .filter(|approval| approval.state == ApprovalState::Pending)
        .map(crate::handlers::approvals::summary)
        .collect();
    Ok(ApprovalListResponse {
        approvals: summaries,
    })
}
