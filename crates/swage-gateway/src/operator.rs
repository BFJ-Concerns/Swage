use std::collections::HashMap;

use serde_json::Value;
use uuid::Uuid;

use swage_core::{
    GatewayError,
    secret_masking::{mask_answer, mask_record_text},
};
use swage_protocol::{
    client::workflow::{WorkflowJournalEntryStatus, WorkflowRunTerminalAccount},
    hosting::OperatorSessionEnding,
};
use swage_storage::{ApprovalState, SessionListing, SessionOrigin, TurnState};

use crate::{
    channel_gateway::{ChannelStatusListResponse, list_channel_statuses},
    device::list_devices,
    handlers::approvals::{ApprovalListResponse, ApprovalSummary},
    presence::snapshot_presence,
    schedule::list_schedules,
    state::AppState,
};

pub use swage_protocol::hosting::{
    OperatorDeviceSummary, OperatorGatewaySummary, OperatorOverviewResponse,
    OperatorSessionSummary, OperatorWorkflowRunSummary, OperatorWorkflowWorker,
};

pub async fn operator_overview(state: &AppState) -> Result<OperatorOverviewResponse, GatewayError> {
    let presence = snapshot_presence(state).await;
    let channels = list_channel_statuses(state).await;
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

/// A run some listed session works for, as its workers' rows tell of it.
struct WorkedRun {
    name: String,
    given: Option<String>,
    /// What the run calls each piece of work, by the turn that does it.
    labels: HashMap<Uuid, String>,
}

fn run_name(script_name: Option<String>) -> String {
    script_name.unwrap_or_else(|| "Inline workflow".into())
}

/// The most of a run's input a list shows: enough to tell two runs apart.
const RUN_GIVEN_CHARS: usize = 200;

/// What a run was started with, as a person would say it in a line: a lone
/// value by itself, several each after its name, and one with parts of its
/// own as JSON.
fn run_given(state: &AppState, args: &Value) -> Option<String> {
    fn plain(value: &Value) -> Option<String> {
        let text = match value {
            Value::Null => return None,
            Value::Object(fields) if fields.is_empty() => return None,
            Value::String(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
            Value::Array(items)
                if !items
                    .iter()
                    .any(|item| item.is_null() || item.is_array() || item.is_object()) =>
            {
                items
                    .iter()
                    .filter_map(plain)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
            value => value.to_string(),
        };
        (!text.is_empty()).then_some(text)
    }

    // A stored secret is recognised only as it was stored, so it is masked
    // in what was given, before that is laid out in a line.
    let secrets = state.storage.registered_secret_values().current();
    let mut args = args.clone();
    mask_answer(&mut args, &secrets, &Default::default());
    let mut given = match &args {
        Value::Object(fields) => {
            let named: Vec<(&String, String)> = fields
                .iter()
                .filter_map(|(name, value)| Some((name, plain(value)?)))
                .collect();
            match &named[..] {
                [] => return None,
                [(_, only)] => only.clone(),
                several => several
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect::<Vec<_>>()
                    .join(" · "),
            }
        }
        value => plain(value)?,
    };
    // One the layout itself brought together, before the line is cut within it.
    mask_record_text(&mut given, &secrets);
    if let Some((end, _)) = given.char_indices().nth(RUN_GIVEN_CHARS) {
        given.truncate(end);
        given.push('…');
    }
    Some(given)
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
    for schedule in state.storage.list_schedules().await? {
        for run in state.storage.list_schedule_runs(schedule.id).await? {
            if run.state == swage_protocol::client::schedule::ScheduleRunState::Running
                && let Some(turn_id) = run.turn_id
            {
                scheduled_turns.insert(turn_id, schedule.id);
            }
        }
    }
    let mut sessions = Vec::with_capacity(activities.len());
    let mut worker_endings = HashMap::new();
    let mut worked_runs: HashMap<Uuid, WorkedRun> = HashMap::new();

    for activity in activities {
        let session = activity.session;
        if let Some(topic) = scopes.get(&session.topic_id) {
            let current_turn = activity.active_turn.or(activity.latest_turn);
            let origin = current_turn
                .as_ref()
                .and_then(|turn| scheduled_turns.get(&turn.id))
                .map(|schedule_id| SessionOrigin::ScheduleRun {
                    schedule_id: *schedule_id,
                })
                .unwrap_or_else(|| session.origin.clone());
            // Ownership lasts through terminal delivery. Only an active
            // turn in this snapshot is evidence of work still executing.
            if matches!(session.origin, SessionOrigin::MemoryCuration { .. })
                && !activity.has_processing_turn
            {
                continue;
            }
            if let SessionOrigin::WorkflowWorker { run_id } = origin
                && !worked_runs.contains_key(&run_id)
                && let Some(run) = state.storage.get_workflow_run(run_id).await?
            {
                let journal = crate::workflow::journal_with_live_workers(
                    state,
                    run_id,
                    state.storage.list_workflow_journal(run_id).await?,
                    false,
                )
                .await
                .map_err(GatewayError::ConfigError)?;
                worked_runs.insert(
                    run_id,
                    WorkedRun {
                        given: run_given(state, &run.args),
                        name: run_name(run.script_name),
                        labels: journal
                            .iter()
                            .filter_map(|entry| {
                                let turn_id = entry.agent_call.as_ref()?.turn_id?;
                                Some((turn_id, entry.label.clone()?))
                            })
                            .collect(),
                    },
                );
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
                has_interrupted_turn: matches!(ending, Some(OperatorSessionEnding::Interrupted)),
                has_active_connection: active_connections.contains(&session.id),
                has_running_turn,
                awaiting_approval: has_running_turn
                    && current_turn
                        .as_ref()
                        .is_some_and(|turn| turn.state == TurnState::AwaitingApproval),
                ending,
                agent_id: session.agent_id.clone(),
                parent_session_id: crate::session_lineage::parent_session(state, &origin).await?,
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
                        worked_runs.get(&run_id).map(|run| OperatorWorkflowWorker {
                            run_id,
                            run_name: run.name.clone(),
                            run_given: run.given.clone(),
                            label: current_turn
                                .as_ref()
                                .and_then(|turn| run.labels.get(&turn.id))
                                .cloned(),
                        })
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
    for topic in state.topic_store.list_scopes().await? {
        for run in state.storage.list_workflow_runs(topic.id).await? {
            if !matches!(run.state.as_str(), "running" | "parked") {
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
            runs.push(OperatorWorkflowRunSummary {
                id: run.id,
                started_at: run.created_at,
                given: run_given(state, &run.args),
                name: run_name(run.script_name),
                activity: if run.state == "parked" {
                    "Waiting"
                } else {
                    "Executing"
                }
                .into(),
                state: run.state,
                agent_id,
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
        .map(|approval| ApprovalSummary {
            id: approval.id,
            owner: approval.owner,
            agent_id: approval.agent_id,
            subject: approval.subject,
            offered: approval.offered,
            tool_name: approval.tool_name,
            tool_arguments: approval.tool_arguments,
            prompt: approval.prompt,
            timeout_at: approval.timeout_at.map(|at| at.to_rfc3339()),
        })
        .collect();
    Ok(ApprovalListResponse {
        approvals: summaries,
    })
}
