//! The loop that serves a run's host commands in order.
//!
//! One loop per engine generation takes each command, replays its recorded
//! outcome where the journal has one, and otherwise journals the intent and
//! does the work, spawning what may run beside other commands. It owns what
//! spans commands: sequence numbers, the order replayed replies are
//! released in, timers, and asking `parking` whether a wait may park. What
//! an arm does for its own subject is in that subject's module.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowBudget;
use swage_provider::live_work::carried;
use swage_storage::{NewWorkflowJournalIntent, NewWorkflowRunHold, WorkflowJournalRecord};
use swage_workflow::{
    HeldWorkerOpen, ResolvedWorkerPlacement, WorkflowHostError, journal_args_hash,
};
use tokio::sync::{Mutex, Notify, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_call::{
    AgentCallRouteError, WorkerBudget, classify_agent_call_failure, complete_agent_entry,
    resolve_agent_admission, validate_agent_call,
};
use super::budget::{
    AttemptAdmission, CallReservations, CallSpend, LiveBudgetReading, RouteAdmission,
    RouteTokenBudgetState, closing_partition_remaining, fallback_agent_usage_before,
    record_agent_budget_refusal, route_is_exhausted, route_was_winding_down_before,
    terminal_budget_reading, token_reservation_per_call, wind_down_reading,
};
use super::captured_sources::complete_captured_sources;
use super::child_run::{
    admit_child_workflow, complete_workflow_call_entry, find_composed_workflow,
    missing_composed_workflow,
};
use super::effect::complete_effect_entry;
use super::handover::FailedAgentCallRef;
use super::held_worker::{
    HeldWorker, HeldWorkerTurnState, check_held_worker_turn, complete_worker_close,
    complete_worker_open, held_worker_replay_matches, held_worker_staleness_reading,
    resolve_held_worker_open,
};
use super::hold::{replay_has_answered_concurrent_hold, settle_answered_hold};
use super::host::{HostCommand, HostCommandAdmission};
use super::journal::{
    is_agent_call_admission_refusal, journal_entry_at, record_agent_call_refusal, recorded_call,
    settle_agent_call_refusal,
};
use super::parking::{RunParking, WorkTicket};
use super::run_event::{
    complete_await_event, complete_event_post, complete_events_delivery, normalise_run_event_kind,
};
use super::wake_gate::complete_gate_entry;
use super::worker_placement::{
    classify_agent_placement_error, complete_worker_placement_listing, provision_worker_command,
    resolve_agent_placement_command, resolve_worker_directory_command,
};

use crate::state::AppState;
use crate::websocket::ServerEvent;
use crate::workflow_delivery::capability_from_grant;

#[cfg(test)]
use super::budget::TokenBudgetState;
#[cfg(test)]
use super::staged_pauses::{PAUSE_BEFORE_HOLD_PARK, workflow_pause_test_hook};

/// The shortest timer worth tearing an engine down for. Below it, an
/// in-process sleep is cheaper than a replay; above it, a parked run frees
/// its thread and survives restarts. Explicit here until workflow settings
/// join the resolved configuration model.
pub(super) const PARK_TIMER_THRESHOLD_MS: u64 = 60_000;

#[cfg(test)]
pub(super) fn run_host_commands(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    delivery_grant: Option<Value>,
    budget: WorkflowBudget,
    replay: Vec<WorkflowJournalRecord>,
    agent_calls: Arc<AtomicU32>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    failed_agent_calls: Arc<Mutex<std::collections::HashMap<String, FailedAgentCallRef>>>,
    park: CancellationToken,
    park_threshold_ms: u64,
    commands: mpsc::UnboundedReceiver<HostCommand>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    let initial_budget = RouteTokenBudgetState {
        default: TokenBudgetState {
            spent: live_budget.lock().expect("live budget reading").spent,
            ..Default::default()
        },
        ..Default::default()
    };
    *live_budget.lock().expect("live budget reading") = initial_budget.live_reading(&budget);
    let token_budget = Arc::new(Mutex::new(initial_budget));
    run_host_commands_with_budget(
        state,
        run_id,
        topic_id,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        inherited_worker_placement,
        delivery_grant,
        budget,
        replay,
        agent_calls,
        live_budget,
        token_budget,
        failed_agent_calls,
        park,
        park_threshold_ms,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        commands,
    )
}

// Child workflows construct another host-command loop. Erase the loop future at
// that recursive boundary so rustc can use the explicit `Send` contract instead
// of recursively inspecting the async function's opaque type.
pub(super) fn run_host_commands_with_budget(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    delivery_grant: Option<Value>,
    budget: WorkflowBudget,
    replay: Vec<WorkflowJournalRecord>,
    agent_calls: Arc<AtomicU32>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    token_budget: Arc<Mutex<RouteTokenBudgetState>>,
    failed_agent_calls: Arc<Mutex<std::collections::HashMap<String, FailedAgentCallRef>>>,
    park: CancellationToken,
    park_threshold_ms: u64,
    admission: Arc<StdMutex<HostCommandAdmission>>,
    commands: mpsc::UnboundedReceiver<HostCommand>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(run_host_commands_inner(
        state,
        run_id,
        topic_id,
        dispatch_bound_agent_ids,
        dispatch_bound_task_definition_ids,
        inherited_worker_placement,
        delivery_grant,
        budget,
        replay,
        agent_calls,
        live_budget,
        token_budget,
        failed_agent_calls,
        park,
        park_threshold_ms,
        admission,
        commands,
    ))
}

async fn record_redispatch_refusal(
    state: &AppState,
    entry: &WorkflowJournalRecord,
    reason: &str,
    budget: &WorkflowBudget,
    accounting: &Mutex<RouteTokenBudgetState>,
    live_budget: &StdMutex<LiveBudgetReading>,
    replay: &[WorkflowJournalRecord],
    already_charged: Option<&CallSpend>,
) -> Result<(), String> {
    let legacy_admission = AttemptAdmission::legacy(entry, replay, budget);
    let spend = settle_agent_call_refusal(state, entry, reason, legacy_admission).await?;
    let mut accounting = accounting.lock().await;
    spend.charge(&mut accounting, budget, true, already_charged);
    *live_budget.lock().expect("live budget reading") = accounting.live_reading(budget);
    Ok(())
}

async fn run_host_commands_inner(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    dispatch_bound_agent_ids: Vec<String>,
    dispatch_bound_task_definition_ids: Vec<String>,
    inherited_worker_placement: Option<ResolvedWorkerPlacement>,
    delivery_grant: Option<Value>,
    budget: WorkflowBudget,
    replay: Vec<WorkflowJournalRecord>,
    agent_calls: Arc<AtomicU32>,
    live_budget: Arc<StdMutex<LiveBudgetReading>>,
    token_budget: Arc<Mutex<RouteTokenBudgetState>>,
    failed_agent_calls: Arc<Mutex<std::collections::HashMap<String, FailedAgentCallRef>>>,
    park: CancellationToken,
    park_threshold_ms: u64,
    admission: Arc<StdMutex<HostCommandAdmission>>,
    mut commands: mpsc::UnboundedReceiver<HostCommand>,
) {
    // Working calls reserve one equal share of the working partition so the
    // closing reserve cannot crowd configured parallelism out. Once wind-down
    // begins, calls keep the full-ceiling estimate: shrinking the estimate a
    // second time would admit work that the closing partition cannot fund.
    // These are estimates, not provider caps; actual usage replaces the
    // reservation at settlement under the same accounting lock.
    let working_token_reservation = budget.max_total_tokens.map(|limit| {
        token_reservation_per_call(
            limit.saturating_sub(budget.reserved_closing_tokens.unwrap_or(0)),
            &budget,
        )
    });
    let closing_token_reservation = budget
        .max_total_tokens
        .map(|limit| token_reservation_per_call(limit, &budget));
    // Wind-down is replay position, not run end-state. A transition later in
    // the journal must not classify earlier started calls as closing work.
    let mut winding_down = false;
    // Held workers this run has open, by the journal entry id that opened
    // them. A resumed run rebuilds this table by replaying the script's own
    // session()/send()/close() calls, so it never needs to survive the
    // process — which is what keeps a parked run free of resident state.
    let mut held_workers: std::collections::HashMap<Uuid, HeldWorker> =
        std::collections::HashMap::new();
    // An effect's sequence is its place among the run's delivered effects.
    // A resumed run replays the script from its start, so the count starts
    // at zero and each delivered effect, replayed or new, takes the next.
    let effect_seq = Arc::new(AtomicU64::new(0));
    // The script must know which defaults to apply before it can issue a
    // command. Share the journal cursor, including positions taken by
    // placement, waits and other commands the script does not count.
    let seq = Arc::clone(&admission.lock().expect("host command admission").seq);
    let semaphore = Arc::new(Semaphore::new(
        budget.max_concurrent_agent_calls.unwrap_or(4).max(1) as usize,
    ));
    let budget = Arc::new(budget);
    let replay = Arc::new(replay);
    // An interrupted dispatch may already have spent tokens. Expose that
    // spend before replay admits any new work, then replace its charge when
    // the call settles with all attempts.
    let mut recovered_spend = std::collections::HashMap::new();
    for entry in replay
        .iter()
        .filter(|entry| entry.kind == "agent_call" && entry.status == "started")
    {
        let legacy = AttemptAdmission::legacy(entry, &replay, &budget);
        let spend = super::journal::worker_call_spend(state.storage.as_ref(), entry, &legacy).await;
        recovered_spend.insert(entry.id, spend);
    }
    if !recovered_spend.is_empty() {
        let mut accounting = token_budget.lock().await;
        for spend in recovered_spend.values() {
            spend.record(&mut accounting, &budget, true);
        }
        *live_budget.lock().expect("live budget reading") = accounting.live_reading(&budget);
    }
    let recovered_spend = Arc::new(recovered_spend);
    // Every spawned-reply kind — agent calls, child workflows, gate
    // evaluations — can be outstanding together, and the script observes
    // their completion order. Map their persisted completion order to a
    // dense rank so replay releases those replies in exactly the
    // interleaving the original run observed, irrespective of unrelated
    // log rows; without this, a replayed gate answering instantly beside
    // rank-gated agent replies would turn a wall-clock ordering into a
    // scheduler race and fail deterministic scripts with
    // NondeterministicReplayError.
    let mut replay_agent_orders = replay
        .iter()
        .filter(|entry| {
            matches!(
                entry.kind.as_str(),
                "agent_call" | "workflow_call" | "gate" | "await_event" | "hold"
            ) && entry.status == "completed"
        })
        .filter_map(|entry| entry.completed_order.map(|order| (entry.seq, order)))
        .collect::<Vec<_>>();
    replay_agent_orders.sort_by_key(|(_, order)| *order);
    let replay_order = Arc::new(ReplayOrder {
        ranks: replay_agent_orders
            .into_iter()
            .enumerate()
            .map(|(rank, (sequence, _))| (sequence, rank as u64))
            .collect(),
        next: AtomicU64::new(0),
        released: Notify::new(),
    });
    // Timer firing never writes the journal; the race's verdict does —
    // ConfirmTimer completes the entry (timer won), AbandonTimer cancels the
    // armed sleep and leaves it `started` (timer beaten) — so a completed
    // timer entry always means the timer won a wait, however close the race.
    // The entry id is None when replay found the entry already completed
    // (confirm is then a no-op).
    let mut timer_entries: std::collections::HashMap<u64, Option<Uuid>> =
        std::collections::HashMap::new();
    // Every live truth the durable park guard reads — armed timers,
    // unsettled spawned work, handed-back commands, admission, the recorded
    // wake — has one owner (workflow/parking.rs). The arms that can park
    // ask it; nothing else reads those truths.
    let mut parking = RunParking::new(Arc::clone(&admission), park);
    // Every spawned task that writes the journal — agent calls, child
    // workflows, gate evaluations, the watchers of an event or a hold — is
    // joined before the loop ends. The terminal handover is assembled only
    // after every accepted agent call has settled and registered its failure
    // reference, and nothing still writing can change the journal the run's
    // ending is written against. A timer's firing writes nothing.
    let mut host_tasks = tokio::task::JoinSet::new();
    loop {
        let command = match parking.next_deferred() {
            Some(command) => command,
            None => match commands.recv().await {
                Some(command) => command,
                None => break,
            },
        };
        let command = match command {
            HostCommand::DispatchAgent {
                mut request,
                cancellation,
                reply,
            } => {
                // A turn addressed to a held worker is checked against the
                // table before anything is journalled: the worker must be one
                // this run opened and has not closed, and the turn must not
                // ask for a bigger model or more effort than the worker was
                // opened with. Refusing here rather than in the shim means a
                // direct agent() call carrying a session token cannot walk
                // around it.
                let session_worker = request.session.as_ref().and_then(|session| {
                    held_workers.iter().find_map(|(worker_id, worker)| {
                        let held_session = worker
                            .session
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        (held_session.as_ref() == Some(session)).then_some(*worker_id)
                    })
                });
                if let (Some(explicit), Some(resolved)) = (request.worker, session_worker)
                    && explicit != resolved
                {
                    let _ = reply.send(Err(WorkflowHostError::Message(format!(
                        "HeldWorkerError: session token belongs to worker {resolved}, not {explicit}"
                    ))));
                    continue;
                }
                let worker_id = request.worker.or(session_worker);
                if let Some(worker_id) = worker_id {
                    let Some(worker) = held_workers.get(&worker_id) else {
                        let _ = reply.send(Err(WorkflowHostError::Message(format!(
                            "HeldWorkerError: worker {worker_id} is not an open worker of this run"
                        ))));
                        continue;
                    };
                    request.worker = Some(worker_id);
                    let legacy = admission
                        .lock()
                        .expect("host command admission")
                        .replaying_legacy_worker_options();
                    if let Err(error) = check_held_worker_turn(worker, worker_id, &request, legacy)
                    {
                        let _ = reply.send(Err(WorkflowHostError::Message(error)));
                        continue;
                    }
                }
                // A requested placement consumes one sequence slot before the
                // agent call. Probe the following slot without provisioning so
                // fresh author errors are reported before any journal intent
                // or worktree work, while an already journalled call replays
                // from its own recorded row.
                let agent_call_seq = seq.load(Ordering::SeqCst)
                    + u64::from(request.isolation.is_some() || request.cwd.is_some());
                let request_hash = journal_args_hash(
                    &serde_json::to_value(&request).expect("agent request serialises"),
                );
                if recorded_call(&replay, agent_call_seq, "agent_call", &request_hash).is_none()
                    && let Err(error) = validate_agent_call(&request)
                {
                    let _ = reply.send(Err(WorkflowHostError::Message(error)));
                    continue;
                }
                let resolved_working_directory = match resolve_agent_placement_command(
                    &state,
                    run_id,
                    topic_id,
                    &replay,
                    &seq,
                    inherited_worker_placement.as_ref(),
                    &request,
                )
                .await
                {
                    Ok(resolved) => resolved,
                    Err(error) => {
                        let _ = reply.send(Err(WorkflowHostError::Message(
                            classify_agent_placement_error(error),
                        )));
                        continue;
                    }
                };
                HostCommand::Agent {
                    request,
                    resolved_working_directory,
                    cancellation,
                    reply,
                }
            }
            command => command,
        };
        match command {
            HostCommand::Record { kind, message } => {
                let request = serde_json::json!({ "message": message });
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                // Replay check like every other journalled command: a resumed
                // script re-emits its logs, and the recorded row already
                // holds them — re-inserting would collide on (run_id, seq).
                if journal_entry_at(&replay, current_seq).is_some() {
                    continue;
                }
                if let Ok(intent) = state
                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                        run_id,
                        seq: current_seq,
                        kind,
                        args_hash: journal_args_hash(&request),
                        request,
                        effect_kind: None,
                        idempotency_key: None,
                        target_kind: None,
                    })
                    .await
                {
                    let _ = state
                        .complete_workflow_journal_entry(intent.id, Value::Null)
                        .await;
                }
            }
            HostCommand::ProvisionWorker {
                cwd,
                isolation,
                reply,
            } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let result = provision_worker_command(
                    &state,
                    run_id,
                    topic_id,
                    &replay,
                    current_seq,
                    inherited_worker_placement.as_ref(),
                    cwd,
                    isolation,
                )
                .await;
                let _ = reply.send(result);
            }
            HostCommand::ResolveWorkerDirectory { cwd, reply } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let result = resolve_worker_directory_command(
                    &state,
                    run_id,
                    topic_id,
                    &replay,
                    current_seq,
                    inherited_worker_placement.as_ref(),
                    cwd,
                )
                .await;
                let _ = reply.send(result);
            }
            HostCommand::ListWorkerPlacements { reply } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request = serde_json::json!({"action": "list"});
                let hash = journal_args_hash(&request);
                let existing = journal_entry_at(&replay, current_seq);
                let result = if let Some(entry) = existing {
                    if entry.kind != "worker_placement" || entry.args_hash != hash {
                        Err("NondeterministicReplayError".into())
                    } else if entry.status == "completed" {
                        entry
                            .result
                            .clone()
                            .ok_or_else(|| "completed placement listing has no result".into())
                    } else if entry.status == "failed" {
                        Err(entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "recorded placement listing failure".into()))
                    } else {
                        complete_worker_placement_listing(&state, run_id, entry.id).await
                    }
                } else {
                    match state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "worker_placement".into(),
                            args_hash: hash,
                            request,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(intent) => {
                            complete_worker_placement_listing(&state, run_id, intent.id).await
                        }
                        Err(error) => Err(error.to_string()),
                    }
                };
                let _ = reply.send(result);
            }
            HostCommand::CapturedSources { reply } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request = serde_json::json!({"action": "captured_sources"});
                let hash = journal_args_hash(&request);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.kind != "captured_sources" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed captured-sources entry has no result".into()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded captured-sources failure".into())),
                    Some(entry) => {
                        complete_captured_sources(&state, run_id, topic_id, entry.id).await
                    }
                    None => match state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "captured_sources".into(),
                            args_hash: hash,
                            request,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(intent) => {
                            complete_captured_sources(&state, run_id, topic_id, intent.id).await
                        }
                        Err(error) => Err(error.to_string()),
                    },
                };
                let _ = reply.send(result);
            }
            HostCommand::DispatchAgent { .. } => {
                unreachable!("dispatch commands are resolved before journal admission")
            }
            HostCommand::Agent {
                request,
                resolved_working_directory,
                cancellation,
                reply,
            } => {
                let held_worker_turn = request.worker.and_then(|worker_id| {
                    held_workers
                        .get(&worker_id)
                        .map(|worker| HeldWorkerTurnState {
                            session: Arc::clone(&worker.session),
                            selected_model: Arc::clone(&worker.selected_model),
                            last_completed_at: Arc::clone(&worker.last_completed_at),
                        })
                });
                let current_seq = seq.load(Ordering::SeqCst);
                let existing_call = journal_entry_at(&replay, current_seq);
                let already_charged =
                    existing_call.and_then(|entry| recovered_spend.get(&entry.id));
                let mut reservations = CallReservations::default();
                let mut route_call_uses_closing_partition = false;
                let request_json =
                    serde_json::to_value(&request).expect("agent request serialises");
                let request_hash = journal_args_hash(&request_json);
                // Leave an occupied position available to its own command
                // before consulting the current agent or model catalogue.
                if existing_call.is_some_and(|entry| entry.args_hash != request_hash) {
                    let _ = reply.send(Err(WorkflowHostError::Message(
                        "NondeterministicReplayError".into(),
                    )));
                    continue;
                }
                if let Some(entry) =
                    existing_call.filter(|entry| is_agent_call_admission_refusal(entry))
                {
                    seq.fetch_add(1, Ordering::SeqCst);
                    let error = entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded agent admission refusal".into());
                    let _ = reply.send(Err(WorkflowHostError::Message(error)));
                    continue;
                }
                let recorded_route = existing_call
                    .filter(|entry| matches!(entry.kind.as_str(), "agent_call" | "wind_down"))
                    .and_then(|entry| {
                        entry
                            .request
                            .pointer("/budget_admission/provider_route")
                            .or_else(|| entry.request.get("provider_route"))
                    })
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let recorded_model = existing_call
                    .and_then(|entry| entry.request.get("catalogue_model"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let recorded_choice = existing_call
                    .and_then(|entry| entry.request.get("model_choice"))
                    .cloned()
                    .and_then(|choice| serde_json::from_value(choice).ok());
                let settled_call = existing_call.is_some_and(|entry| {
                    entry.kind == "agent_call"
                        && matches!(entry.status.as_str(), "completed" | "failed")
                });
                // A settled call replays without consulting the live catalogue.
                // An unfinished call needs a usable target even when
                // the journal already names the route used by its budget.
                let recheck_admission = existing_call
                    .is_some_and(|entry| entry.kind == "agent_call" && entry.status == "started");
                // A recorded wind-down belongs to the ledger its intent names:
                // the route it carries, or the fallback where it carries none.
                // Resolving the call again could name a route the catalogue
                // has since moved it to.
                let recorded_wind_down =
                    existing_call.is_some_and(|entry| entry.kind == "wind_down");
                let run_models = match state.storage.get_workflow_run(run_id).await {
                    Ok(run) => run.map(|run| run.models).unwrap_or_default(),
                    Err(error) => {
                        let _ = reply.send(Err(WorkflowHostError::Message(error.to_string())));
                        continue;
                    }
                };
                // A new worker's model is chosen here, or was when its held
                // worker opened; a recorded call keeps the key it recorded.
                let worker_model = match (request.session.as_ref(), request.worker) {
                    (Some(_), _) => None,
                    (None, Some(worker_id)) => held_workers
                        .get(&worker_id)
                        .map(|worker| worker.model.clone()),
                    (None, None) => Some(
                        super::agent_call::choose_worker_model(
                            &state,
                            topic_id,
                            &run_models,
                            request.agent.as_deref(),
                            request.task.as_deref(),
                            request.model.as_deref(),
                        )
                        .await,
                    ),
                }
                .map(|mut chosen| {
                    // A recorded call keeps the catalogue it was admitted
                    // in, whatever its agent's settings say now.
                    if let Some(recorded) = recorded_model.clone() {
                        chosen.key = Some(recorded);
                    }
                    if let Some(recorded) = recorded_choice {
                        chosen.choice = recorded;
                    }
                    chosen
                });
                let (budget_route, captured_model, call_admission) = if settled_call
                    || recorded_wind_down
                    || (recorded_route.is_some() && !recheck_admission)
                {
                    (recorded_route.clone(), recorded_model, None)
                } else {
                    match resolve_agent_admission(
                        &state,
                        topic_id,
                        &run_models,
                        &request,
                        worker_model.as_ref(),
                    )
                    .await
                    {
                        Ok(admitted) => (
                            admitted.route.clone(),
                            admitted.primary_model.clone(),
                            Some(admitted),
                        ),
                        Err(AgentCallRouteError::Refused(error))
                            if existing_call.is_none_or(|entry| entry.kind == "agent_call") =>
                        {
                            let recorded = match existing_call {
                                Some(entry) => {
                                    record_redispatch_refusal(
                                        &state,
                                        entry,
                                        &error,
                                        &budget,
                                        &token_budget,
                                        &live_budget,
                                        &replay,
                                        already_charged,
                                    )
                                    .await
                                }
                                None => {
                                    record_agent_call_refusal(
                                        &state,
                                        run_id,
                                        current_seq,
                                        request_json,
                                        request_hash,
                                        &error,
                                    )
                                    .await
                                }
                            };
                            let result = recorded.map_or_else(Err, |_| {
                                if existing_call.is_some() {
                                    // This intent was counted when replay loaded it.
                                    agent_calls.fetch_sub(1, Ordering::SeqCst);
                                }
                                seq.fetch_add(1, Ordering::SeqCst);
                                Err(error)
                            });
                            let _ = reply.send(result.map_err(WorkflowHostError::Message));
                            continue;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(WorkflowHostError::Message(error.to_string())));
                            continue;
                        }
                    }
                };
                let prior_admission = existing_call
                    .and_then(|entry| AttemptAdmission::recorded(entry, budget_route.as_deref()));
                let route_changed = recheck_admission
                    && prior_admission.is_none()
                    && (budget_route != recorded_route)
                    && (!budget.per_route.is_empty()
                        || existing_call
                            .is_some_and(|entry| entry.request.get("budget_admission").is_some()));
                let mut redispatch_admission = None;
                if route_changed {
                    let admission = RouteAdmission {
                        budget: Arc::clone(&budget),
                        accounting: Arc::clone(&token_budget),
                    };
                    match admission
                        .admit(
                            budget_route.as_deref(),
                            &CallSpend::default(),
                            None,
                            Some(&mut reservations),
                        )
                        .await
                    {
                        Ok(admission) => redispatch_admission = Some(admission),
                        Err(error) => {
                            let reason = match &budget_route {
                                Some(route) => format!("{error} for provider '{route}'"),
                                None => error.to_string(),
                            };
                            let result = record_redispatch_refusal(
                                &state,
                                existing_call.expect("a route change is a re-dispatch"),
                                &reason,
                                &budget,
                                &token_budget,
                                &live_budget,
                                &replay,
                                already_charged,
                            )
                            .await;
                            let result = result.map_or_else(Err, |_| {
                                agent_calls.fetch_sub(1, Ordering::SeqCst);
                                seq.fetch_add(1, Ordering::SeqCst);
                                Err(reason)
                            });
                            let _ = reply.send(result.map_err(WorkflowHostError::Message));
                            continue;
                        }
                    }
                }
                let route_limit = budget_route
                    .as_ref()
                    .and_then(|route| budget.per_route.get(route).cloned());
                let mut journal_request = request_json.clone();
                if let Some(route) = &budget_route
                    && !budget.per_route.is_empty()
                {
                    journal_request["provider_route"] = Value::String(route.clone());
                }
                if let Some(model) = &captured_model {
                    journal_request["catalogue_model"] = Value::String(model.clone());
                }
                if let Some(chosen) = worker_model.as_ref() {
                    journal_request["model_choice"] = serde_json::json!(chosen.choice);
                }
                if let Some(entry) = existing_call
                    && entry.kind == "wind_down"
                {
                    seq.fetch_add(1, Ordering::SeqCst);
                    if let Some(route_limit) = route_limit.as_ref()
                        && let Some(route) = budget_route.as_deref()
                    {
                        let result = if entry.status == "completed" {
                            Err("BudgetWindDownError: working token allowance exhausted".into())
                        } else if entry.status == "failed" {
                            Err(entry
                                .error_message
                                .clone()
                                .unwrap_or_else(|| "recorded wind-down failure".to_string()))
                        } else {
                            let mut accounting = token_budget.lock().await;
                            let ledger = accounting.ledger_mut(route);
                            let transition_spent = ledger.spent;
                            let reserve = route_limit.reserved_closing_tokens.unwrap_or(0);
                            let closing_limit = transition_spent.saturating_add(reserve);
                            drop(accounting);
                            let reading = wind_down_reading(Some(route), transition_spent, reserve);
                            match state
                                .complete_workflow_journal_entry(entry.id, reading)
                                .await
                            {
                                Ok(_) => {
                                    token_budget.lock().await.ledger_mut(route).closing_limit =
                                        Some(closing_limit);
                                    Err("BudgetWindDownError: working token allowance exhausted"
                                        .into())
                                }
                                Err(error) => Err(error.to_string()),
                            }
                        };
                        let _ = reply.send(result.map_err(WorkflowHostError::Message));
                        continue;
                    }
                    let result = if entry.status == "completed" {
                        winding_down = true;
                        let mut accounting = token_budget.lock().await;
                        if accounting.closing_limit.is_none() {
                            accounting.closing_limit = Some(
                                fallback_agent_usage_before(&replay, current_seq, &budget)
                                    .0
                                    .saturating_add(budget.reserved_closing_tokens.unwrap_or(0))
                                    .saturating_add(accounting.replayed_working_credit),
                            );
                            accounting.replayed_working_credit = 0;
                        }
                        *live_budget.lock().expect("live budget reading") =
                            accounting.live_reading(&budget);
                        Err("BudgetWindDownError: working token allowance exhausted".into())
                    } else if entry.status == "failed" {
                        Err(entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "recorded wind-down failure".to_string()))
                    } else {
                        // The intent exists but its completion did not land.
                        // Retry that idempotent completion and latch only once
                        // the transition is durable.
                        let mut accounting = token_budget.lock().await;
                        let transition_spent =
                            fallback_agent_usage_before(&replay, current_seq, &budget)
                                .0
                                .saturating_add(accounting.replayed_working_credit);
                        let reserve = budget.reserved_closing_tokens.unwrap_or(0);
                        let reading = wind_down_reading(None, transition_spent, reserve);
                        match state
                            .complete_workflow_journal_entry(entry.id, reading)
                            .await
                        {
                            Ok(_) => {
                                winding_down = true;
                                accounting.closing_limit =
                                    Some(transition_spent.saturating_add(reserve));
                                accounting.replayed_working_credit = 0;
                                *live_budget.lock().expect("live budget reading") =
                                    accounting.live_reading(&budget);
                                Err("BudgetWindDownError: working token allowance exhausted".into())
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    };
                    let _ = reply.send(result.map_err(WorkflowHostError::Message));
                    continue;
                }
                if existing_call.is_none()
                    && budget
                        .max_agent_calls
                        .is_some_and(|limit| agent_calls.load(Ordering::SeqCst) >= limit)
                {
                    let error = "BudgetExceededError: agent call limit reached";
                    seq.fetch_add(1, Ordering::SeqCst);
                    let result =
                        record_agent_budget_refusal(&state, run_id, current_seq, &request, error)
                            .await
                            .map_or_else(Err, |_| Err(error.into()));
                    let _ = reply.send(result.map_err(WorkflowHostError::Message));
                    continue;
                }
                if let Some(route_limit) = route_limit.as_ref()
                    && let Some(route) = budget_route.as_deref()
                {
                    let mut accounting = token_budget.lock().await;
                    let ledger = accounting.ledger_mut(route);
                    route_call_uses_closing_partition = if existing_call.is_some() && !route_changed
                    {
                        route_was_winding_down_before(&replay, current_seq, route)
                    } else {
                        ledger.closing_limit.is_some()
                    };
                    if existing_call.is_none() && ledger.usage_unavailable_calls > 0 {
                        let unavailable = ledger.usage_unavailable_calls;
                        drop(accounting);
                        let error = format!(
                            "BudgetUsageUnavailableError: token usage unavailable for {unavailable} call(s)"
                        );
                        seq.fetch_add(1, Ordering::SeqCst);
                        let result = record_agent_budget_refusal(
                            &state,
                            run_id,
                            current_seq,
                            &request,
                            &error,
                        )
                        .await
                        .map_or_else(Err, |_| Err(error));
                        let _ = reply.send(result.map_err(WorkflowHostError::Message));
                        continue;
                    }
                    if existing_call.is_none() && route_is_exhausted(ledger, route_limit) {
                        let reserve = route_limit.reserved_closing_tokens.unwrap_or(0);
                        let transition = ledger.closing_limit.is_none() && reserve > 0;
                        let transition_spent = ledger.spent;
                        let closing_limit = transition_spent.saturating_add(reserve);
                        seq.fetch_add(1, Ordering::SeqCst);
                        let result = if transition {
                            let reading = wind_down_reading(Some(route), transition_spent, reserve);
                            let recorded = match state
                                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                    run_id,
                                    seq: current_seq,
                                    kind: "wind_down".into(),
                                    args_hash: request_hash,
                                    request: journal_request,
                                    effect_kind: None,
                                    idempotency_key: None,
                                    target_kind: None,
                                })
                                .await
                            {
                                Ok(intent) => state
                                    .complete_workflow_journal_entry(intent.id, reading)
                                    .await
                                    .map_err(|error| error.to_string()),
                                Err(error) => Err(error.to_string()),
                            };
                            if recorded.is_ok() {
                                ledger.closing_limit = Some(closing_limit);
                            }
                            recorded.and(Err(
                                "BudgetWindDownError: working token allowance exhausted".into(),
                            ))
                        } else {
                            drop(accounting);
                            let error = "BudgetExceededError: token limit reached";
                            record_agent_budget_refusal(
                                &state,
                                run_id,
                                current_seq,
                                &request,
                                error,
                            )
                            .await
                            .map_or_else(Err, |_| Err(error.into()))
                        };
                        let _ = reply.send(result.map_err(WorkflowHostError::Message));
                        continue;
                    }
                }
                let primary_admission =
                    redispatch_admission
                        .or(prior_admission)
                        .unwrap_or_else(|| AttemptAdmission {
                            provider_route: budget_route.clone(),
                            closing: if route_limit.is_some() {
                                route_call_uses_closing_partition
                            } else {
                                winding_down
                            },
                        });
                journal_request["budget_admission"] = serde_json::json!(primary_admission);
                if let Some(limit) = budget.max_total_tokens
                    && route_limit.is_none()
                    && !route_changed
                    && existing_call.is_none_or(|entry| entry.status == "started")
                {
                    let reservation = if primary_admission.closing {
                        closing_token_reservation
                    } else {
                        working_token_reservation
                    }
                    .expect("a token limit has a reservation estimate");
                    let mut accounting = token_budget.lock().await;
                    if existing_call.is_none() {
                        if accounting.usage_unavailable_calls > 0 {
                            let unavailable = accounting.usage_unavailable_calls;
                            drop(accounting);
                            let error = format!(
                                "BudgetUsageUnavailableError: token usage unavailable for {unavailable} call(s)"
                            );
                            seq.fetch_add(1, Ordering::SeqCst);
                            let result = record_agent_budget_refusal(
                                &state,
                                run_id,
                                current_seq,
                                &request,
                                &error,
                            )
                            .await
                            .map_or_else(Err, |_| Err(error));
                            let _ = reply.send(result.map_err(WorkflowHostError::Message));
                            continue;
                        }
                        if !winding_down
                            && let Some(reserve) = budget
                                .reserved_closing_tokens
                                .filter(|reserve| *reserve > 0)
                        {
                            let working_limit = limit.saturating_sub(reserve);
                            let committed = accounting
                                .spent
                                .saturating_add(accounting.working_reserved)
                                .saturating_add(accounting.closing_reserved);
                            let working_available = working_limit.saturating_sub(committed);
                            if working_available < reservation {
                                seq.fetch_add(1, Ordering::SeqCst);
                                let transition_spent = accounting.spent;
                                let reading = wind_down_reading(None, transition_spent, reserve);
                                let recorded = match state
                                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                        run_id,
                                        seq: current_seq,
                                        kind: "wind_down".into(),
                                        args_hash: request_hash,
                                        request: request_json,
                                        effect_kind: None,
                                        idempotency_key: None,
                                        target_kind: None,
                                    })
                                    .await
                                {
                                    Ok(intent) => match state
                                        .complete_workflow_journal_entry(intent.id, reading)
                                        .await
                                    {
                                        Ok(_) => Ok(()),
                                        Err(error) => {
                                            let error = error.to_string();
                                            // If completing the transition fails,
                                            // preserve the failure as its terminal
                                            // replay result. A resumed run must not
                                            // reinterpret this observed failure as a
                                            // completed wind-down latch.
                                            let _ = state
                                                .fail_workflow_journal_entry(intent.id, &error)
                                                .await;
                                            Err(error)
                                        }
                                    },
                                    Err(error) => Err(error.to_string()),
                                };
                                if recorded.is_ok() {
                                    winding_down = true;
                                    accounting.closing_limit =
                                        Some(transition_spent.saturating_add(reserve));
                                    accounting.replayed_working_credit = 0;
                                    *live_budget.lock().expect("live budget reading") =
                                        accounting.live_reading(&budget);
                                }
                                drop(accounting);
                                let result = recorded.and(Err(
                                    "BudgetWindDownError: working token allowance exhausted".into(),
                                ));
                                let _ = reply.send(result.map_err(WorkflowHostError::Message));
                                continue;
                            }
                        }
                        let admission_limit = if winding_down {
                            accounting.closing_limit.unwrap_or(limit)
                        } else {
                            limit
                        };
                        let reserved = if winding_down {
                            // Working calls admitted before wind-down settle
                            // against the working partition. Their actual spend
                            // extends closing_limit below, so their estimates
                            // must not consume the reserved closing allowance.
                            accounting.closing_reserved
                        } else {
                            accounting
                                .working_reserved
                                .saturating_add(accounting.closing_reserved)
                        };
                        let available = admission_limit
                            .saturating_sub(accounting.spent.saturating_add(reserved));
                        if available < reservation {
                            drop(accounting);
                            let error = "BudgetExceededError: token limit reached";
                            seq.fetch_add(1, Ordering::SeqCst);
                            let result = record_agent_budget_refusal(
                                &state,
                                run_id,
                                current_seq,
                                &request,
                                error,
                            )
                            .await
                            .map_or_else(Err, |_| Err(error.into()));
                            let _ = reply.send(result.map_err(WorkflowHostError::Message));
                            continue;
                        }
                    }
                    // A started replay is executing real provider work again. Its
                    // original admission is already included in agent_calls, but
                    // its token estimate must be held again until this attempt
                    // settles so new calls cannot spend the same capacity.
                    reservations.reserve(&mut accounting, primary_admission.closing, reservation);
                }
                if existing_call.is_none() {
                    agent_calls.fetch_add(1, Ordering::SeqCst);
                }
                seq.fetch_add(1, Ordering::SeqCst);
                let started_replay = existing_call.is_some_and(|entry| entry.status == "started");
                let state = state.clone();
                let dispatch_bound_agent_ids = dispatch_bound_agent_ids.clone();
                let dispatch_bound_task_definition_ids = dispatch_bound_task_definition_ids.clone();
                let replay = Arc::clone(&replay);
                let live_budget = Arc::clone(&live_budget);
                let admission_budget = Arc::clone(&budget);
                let token_budget = Arc::clone(&token_budget);
                let semaphore = Arc::clone(&semaphore);
                let replay_order = Arc::clone(&replay_order);
                let failed_agent_calls = Arc::clone(&failed_agent_calls);
                let work = parking.begin_work();
                let recovered_spend = Arc::clone(&recovered_spend);
                // The channel is the deterministic boundary. Assigning sequence
                // numbers inside spawned tasks would make scheduler timing part of
                // the journal, which is an especially unhelpful kind of experiment.
                host_tasks.spawn(carried(async move {
                    let _permit = match semaphore.acquire().await {
                        Ok(permit) => permit,
                        Err(_) => {
                            reservations.release(&mut token_budget.lock().await.default);
                            // A refusal is a reply like any other: the
                            // ticket settles before it, or the run could
                            // never park again.
                            let settled = work.settle();
                            let _ = reply.send(Err(WorkflowHostError::Message(
                                "workflow concurrency gate closed".into(),
                            )));
                            settled.hand_off(run_id).await;
                            return;
                        }
                    };
                    let hash = request_hash;
                    let existing = journal_entry_at(&replay, current_seq);
                    let failed_replay = existing.is_some_and(|entry| entry.status == "failed");
                    let route_admission = RouteAdmission {
                        budget: Arc::clone(&admission_budget),
                        accounting: Arc::clone(&token_budget),
                    };
                    let legacy_admission = existing.map_or_else(
                        || primary_admission.clone(),
                        |entry| AttemptAdmission::legacy(entry, &replay, &admission_budget),
                    );
                    let already_charged = existing.and_then(|entry| recovered_spend.get(&entry.id));
                    let worker_budget = WorkerBudget {
                        routes: &route_admission,
                        primary: &primary_admission,
                        legacy: &legacy_admission,
                        reservations: &mut reservations,
                        already_charged,
                    };
                    let (journal_entry_id, (result, spend)) = if let Some(entry) = existing {
                        let journal_entry_id = entry.id;
                        if entry.status == "failed" {
                            // The original run observed this failure (and may
                            // have caught it); replay returns the recorded
                            // error rather than re-executing the call.
                            (
                                Some(journal_entry_id),
                                (
                                    Err(WorkflowHostError::Message(
                                        entry.error_message.clone().unwrap_or_else(|| {
                                            "recorded agent failure".to_string()
                                        }),
                                    )),
                                    CallSpend::default(),
                                ),
                            )
                        } else if entry.status == "completed" {
                            let result = entry
                                .result
                                .clone()
                                .ok_or_else(|| "completed agent entry has no result".to_string())
                                .and_then(|value| {
                                    serde_json::from_value(value).map_err(|error| error.to_string())
                                })
                                .map_err(WorkflowHostError::Message);
                            replay_order.take_turn(current_seq).await;
                            (Some(journal_entry_id), (result, CallSpend::default()))
                        } else {
                            (
                                Some(journal_entry_id),
                                Box::pin(complete_agent_entry(
                                    &state,
                                    run_id,
                                    topic_id,
                                    &dispatch_bound_agent_ids,
                                    &dispatch_bound_task_definition_ids,
                                    entry,
                                    request,
                                    resolved_working_directory,
                                    cancellation,
                                    worker_budget,
                                    call_admission,
                                    worker_model,
                                ))
                                .await,
                            )
                        }
                    } else {
                        match state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "agent_call".into(),
                                args_hash: hash,
                                request: journal_request,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                let journal_entry_id = intent.id;
                                (
                                    Some(journal_entry_id),
                                    Box::pin(complete_agent_entry(
                                        &state,
                                        run_id,
                                        topic_id,
                                        &dispatch_bound_agent_ids,
                                        &dispatch_bound_task_definition_ids,
                                        &intent,
                                        request,
                                        resolved_working_directory,
                                        cancellation,
                                        worker_budget,
                                        call_admission,
                                        worker_model,
                                    ))
                                    .await,
                                )
                            }
                            Err(error) => (
                                None,
                                (
                                    Err(WorkflowHostError::Message(error.to_string())),
                                    CallSpend::default(),
                                ),
                            ),
                        }
                    };
                    let result = if result.is_err()
                        && let Some(journal_entry_id) = journal_entry_id
                    {
                        let failed_call_ref = FailedAgentCallRef {
                            journal_entry_id,
                            seq: current_seq,
                        };
                        failed_agent_calls
                            .lock()
                            .await
                            .insert(failed_call_ref.host_reference(), failed_call_ref);
                        result.map_err(|error| {
                            classify_agent_call_failure(
                                error,
                                failed_call_ref.host_reference(),
                                failed_replay,
                            )
                        })
                    } else {
                        result
                    };
                    if let Some(worker) = held_worker_turn.as_ref()
                        && let Ok(completed) = result.as_ref()
                    {
                        if let (Some(session_id), Some(thread_id)) =
                            (completed.session_id, completed.thread_id)
                        {
                            *worker
                                .session
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) =
                                Some(swage_workflow::AgentSessionRef {
                                    session_id,
                                    thread_id,
                                });
                        }
                        if let Some(served_model) = completed.served_model.as_ref() {
                            *worker
                                .selected_model
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) =
                                Some(served_model.clone());
                        }
                        let completed_at = existing
                            .and_then(|entry| entry.completed_at)
                            .unwrap_or_else(chrono::Utc::now);
                        *worker
                            .last_completed_at
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) = completed_at;
                    }
                    let mut accounting = token_budget.lock().await;
                    reservations.release(&mut accounting);
                    spend.charge(
                        &mut accounting,
                        &admission_budget,
                        started_replay,
                        already_charged,
                    );
                    *live_budget.lock().expect("live budget reading") =
                        accounting.live_reading(&admission_budget);
                    let settled = work.settle();
                    let _ = reply.send(result);
                    settled.hand_off(run_id).await;
                }));
            }
            HostCommand::Workflow {
                request,
                cancellation,
                reply,
            } => {
                let request_json =
                    serde_json::to_value(&request).expect("workflow request serialises");
                let hash = journal_args_hash(&request_json);
                let current_seq = seq.load(Ordering::SeqCst);
                let (entry, resolved) = if let Some(entry) =
                    recorded_call(&replay, current_seq, "workflow_call", &hash)
                {
                    (entry.clone(), None)
                } else {
                    if journal_entry_at(&replay, current_seq).is_some() {
                        let _ = reply.send(Err("NondeterministicReplayError".into()));
                        continue;
                    }
                    let admission = match find_composed_workflow(&state, run_id, topic_id, &request)
                        .await
                    {
                        Ok(Some(script)) => {
                            admit_child_workflow(&state, run_id, topic_id, &request, script).await
                        }
                        Ok(None) => Ok(Err(missing_composed_workflow(&request.name))),
                        Err(error) => Err(error),
                    };
                    let admission = match admission {
                        Ok(admission) => admission,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    };
                    let intent = NewWorkflowJournalIntent {
                        run_id,
                        seq: current_seq,
                        kind: "workflow_call".into(),
                        args_hash: hash,
                        request: request_json,
                        effect_kind: None,
                        idempotency_key: None,
                        target_kind: None,
                    };
                    // A caught admission refusal occupies the same position on replay.
                    // Only an admitted child gets an intent the gateway can restart.
                    let saved = match admission {
                        Ok(script) => state
                            .create_workflow_journal_intent(intent)
                            .await
                            .map(|entry| (entry, Some(script))),
                        Err(error) => state
                            .create_failed_workflow_journal_entry(intent, &error)
                            .await
                            .map(|entry| (entry, None)),
                    };
                    match saved {
                        Ok(call) => call,
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    }
                };
                seq.fetch_add(1, Ordering::SeqCst);
                if entry.status == "failed" {
                    let error = entry
                        .error_message
                        .unwrap_or_else(|| "recorded child workflow failure".into());
                    let _ = reply.send(Err(error));
                    continue;
                }

                let state = state.clone();
                let work = parking.begin_work();
                let replay_order = Arc::clone(&replay_order);
                // A slow child must leave the host loop free to serve other commands.
                host_tasks.spawn(async move {
                    let result = if entry.status == "completed" {
                        replay_order.take_turn(current_seq).await;
                        entry
                            .result
                            .ok_or_else(|| "completed workflow entry has no result".to_string())
                    } else {
                        complete_workflow_call_entry(
                            &state,
                            run_id,
                            topic_id,
                            entry.id,
                            current_seq,
                            request,
                            cancellation,
                            resolved,
                        )
                        .await
                    };
                    let settled = work.settle();
                    let _ = reply.send(result);
                    settled.hand_off(run_id).await;
                });
            }
            HostCommand::AbandonTimer { timer_id } => {
                if let Some(token) = parking.disarm_timer(timer_id) {
                    token.cancel();
                }
            }
            HostCommand::Timer {
                ms,
                timer_id,
                cancellation,
                reply,
            } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request_json = serde_json::json!({ "ms": ms });
                let hash = journal_args_hash(&request_json);
                // A completed timer entry replays instantly, so a wait the
                // timer won wakes the same way on resume. A started entry is
                // re-armed with its REMAINING time from the recorded start —
                // durable waits are wall-clock, so a four-hour sleep
                // interrupted at hour three owes one hour, not four (a
                // parked run's wake replays through exactly this arm). The
                // intent is written here, in the loop, so timer_entries is
                // populated before any ConfirmTimer can arrive.
                let (entry_id, effective_ms) =
                    match journal_entry_at(&replay, current_seq) {
                        Some(entry) if entry.args_hash != hash => {
                            let _ = reply.send(Err("NondeterministicReplayError".into()));
                            continue;
                        }
                        Some(entry) if entry.status == "completed" => {
                            timer_entries.insert(timer_id, None);
                            let _ =
                                reply.send(entry.result.clone().ok_or_else(|| {
                                    "completed timer entry has no result".to_string()
                                }));
                            continue;
                        }
                        Some(entry) => {
                            let elapsed = (chrono::Utc::now() - entry.started_at)
                                .num_milliseconds()
                                .max(0) as u64;
                            (entry.id, ms.saturating_sub(elapsed))
                        }
                        None => {
                            match state
                                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                    run_id,
                                    seq: current_seq,
                                    kind: "timer".into(),
                                    args_hash: hash,
                                    request: request_json,
                                    effect_kind: None,
                                    idempotency_key: None,
                                    target_kind: None,
                                })
                                .await
                            {
                                Ok(intent) => (intent.id, ms),
                                Err(error) => {
                                    let _ = reply.send(Err(error.to_string()));
                                    continue;
                                }
                            }
                        }
                    };
                timer_entries.insert(timer_id, Some(entry_id));
                let due = chrono::Utc::now()
                    + chrono::Duration::milliseconds(effective_ms.min(i64::MAX as u64) as i64);
                // Once parked, every further timer draining from the queue
                // joins the park — a run wakes at its EARLIEST due, so a
                // later, shorter timer lowers wake_at and a longer one
                // changes nothing.
                let reply = match parking.join_park(reply) {
                    Ok(()) => {
                        if let Some(current_due) = parking.parked_due()
                            && due < current_due
                        {
                            if let Err(error) =
                                state.storage.set_workflow_run_parked(run_id, due).await
                            {
                                tracing::warn!(%run_id, %error, "could not lower a parked run's wake time");
                            } else {
                                parking.lower_wake(due);
                            }
                        }
                        continue;
                    }
                    Err(reply) => reply,
                };
                // A durable parked wait: a long enough sleep, with nothing
                // alive the park would lose (the guard in
                // workflow/parking.rs), tears the engine down instead of
                // holding an OS thread on a timer. The run records when it
                // is due; the waker resumes it by replay, and this same arm
                // then fires the remainder.
                let reply = if effective_ms >= park_threshold_ms {
                    match parking.try_park(&commands) {
                        Ok(attempt) => {
                            let park_result =
                                state.storage.set_workflow_run_parked(run_id, due).await;
                            let landed = match park_result {
                                Ok(()) => Some(due),
                                Err(error) => {
                                    // Park bookkeeping failed: fall through
                                    // to an in-process wait — slower, never
                                    // wrong.
                                    tracing::warn!(%run_id, %error, "could not park workflow run; keeping its engine");
                                    None
                                }
                            };
                            match parking.settle_park(attempt, landed, reply) {
                                None => continue,
                                Some(reply) => reply,
                            }
                        }
                        Err(_refusal) => reply,
                    }
                } else {
                    reply
                };
                let abandon = CancellationToken::new();
                parking.arm_timer(timer_id, abandon.clone());
                // The firing only reports; it writes nothing. The journal
                // settles on the race's verdict via ConfirmTimer.
                tokio::spawn(async move {
                    tokio::select! {
                        () = tokio::time::sleep(std::time::Duration::from_millis(effective_ms)) => {
                            // Reporting only — the entry is completed by
                            // ConfirmTimer once the race declares this
                            // firing the winner. A firing the race ignores
                            // (its wait() already took a completion) leaves
                            // the entry `started`.
                            let _ = reply.send(Ok(serde_json::json!({ "fired": true })));
                        }
                        () = abandon.cancelled() => {}
                        () = cancellation.cancelled() => {
                            let _ = reply.send(Err("WorkflowCancelledError: timer cancelled".into()));
                        }
                    }
                });
            }
            HostCommand::ConfirmTimer { timer_id, reply } => {
                parking.disarm_timer(timer_id);
                let result = match timer_entries.get(&timer_id) {
                    // Replayed-completed: nothing to write.
                    Some(None) => Ok(()),
                    Some(Some(entry_id)) => state
                        .complete_workflow_journal_entry(
                            *entry_id,
                            serde_json::json!({"fired": true}),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                    None => Err("WaitTimerError: unknown timer id".into()),
                };
                let _ = reply.send(result);
            }
            HostCommand::PostEvent { mut event, reply } => {
                // Kind validation consumes no journal seq, so it is
                // deterministic across live runs and replays alike.
                event.kind = match normalise_run_event_kind(&event.kind) {
                    Ok(kind) => kind,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request_json = serde_json::json!({
                    "action": "post", "kind": event.kind, "payload": event.payload,
                });
                let hash = journal_args_hash(&request_json);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed event entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded event failure".to_string())),
                    // Started: the original run crashed between intent and
                    // completion. The row insert is idempotent on the entry
                    // id, so re-completing never duplicates the event.
                    Some(entry) => complete_event_post(&state, run_id, entry.id, event).await,
                    None => {
                        match state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "event".into(),
                                args_hash: hash,
                                request: request_json,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                complete_event_post(&state, run_id, intent.id, event).await
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                let _ = reply.send(result);
            }
            HostCommand::AwaitEvent { request, reply } => {
                if request.kinds.is_empty() {
                    let _ = reply.send(Err(
                        "RunEventError: kinds must contain at least one namespaced event kind"
                            .into(),
                    ));
                    continue;
                }
                let kinds = match request
                    .kinds
                    .iter()
                    .map(|kind| normalise_run_event_kind(kind))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(kinds) => kinds,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request_json = serde_json::json!({"action": "await", "kinds": kinds});
                let hash = journal_args_hash(&request_json);
                let existing = journal_entry_at(&replay, current_seq).cloned();
                if existing
                    .as_ref()
                    .is_some_and(|entry| entry.args_hash != hash)
                {
                    let _ = reply.send(Err("NondeterministicReplayError".into()));
                    continue;
                }
                if let Some(entry) = existing
                    .as_ref()
                    .filter(|entry| entry.status == "completed")
                {
                    let result = entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed await-event entry has no result".to_string());
                    if replay_order.try_take_turn(current_seq) {
                        let _ = reply.send(result);
                    } else {
                        let work = parking.begin_work();
                        host_tasks.spawn(give_back_in_turn(
                            Arc::clone(&replay_order),
                            current_seq,
                            work,
                            reply,
                            result,
                            run_id,
                        ));
                    }
                    continue;
                }
                if let Some(entry) = existing.as_ref().filter(|entry| entry.status == "failed") {
                    let _ = reply.send(Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded await-event failure".into())));
                    continue;
                }
                let entry_id = match existing {
                    Some(entry) => entry.id,
                    None => match state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "await_event".into(),
                            args_hash: hash,
                            request: request_json,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(entry) => entry.id,
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    },
                };
                let reply =
                    match complete_await_event(&state, run_id, entry_id, current_seq, &kinds).await
                    {
                        Ok(Some(result)) => {
                            let _ = reply.send(Ok(result));
                            continue;
                        }
                        Ok(None) => reply,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    };
                // Already parked by a sibling wait: this wait joins the park.
                // A post wakes the parked run, and the replay re-reads here.
                let mut reply = match parking.join_park(reply) {
                    Ok(()) => continue,
                    Err(reply) => reply,
                };
                // The same guard a timer or a hold honours (workflow/parking.rs)
                // — a wait beside live work watches in process instead.
                if let Ok(attempt) = parking.try_park(&commands) {
                    let distant = chrono::Utc::now() + chrono::Duration::days(36500);
                    let park_result = state
                        .storage
                        .park_workflow_run_if_no_matching_events(run_id, distant, &kinds)
                        .await;
                    let landed = matches!(park_result, Ok(true)).then_some(distant);
                    let Some(returned) = parking.settle_park(attempt, landed, reply) else {
                        continue;
                    };
                    reply = returned;
                    match park_result {
                        Ok(true) => unreachable!("a landed park holds its reply"),
                        Ok(false) => {
                            // The pending read and park are deliberately
                            // separated by script work. The storage CAS
                            // closes that window: if a matching post won,
                            // consume it now instead of sleeping past it.
                            match complete_await_event(
                                &state,
                                run_id,
                                entry_id,
                                current_seq,
                                &kinds,
                            )
                            .await
                            {
                                Ok(Some(result)) => {
                                    let _ = reply.send(Ok(result));
                                }
                                Ok(None) => {
                                    let _ = reply.send(Err(
                                        "WorkflowCancelledError: run changed state before event wait could park"
                                            .into(),
                                    ));
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(error));
                                }
                            }
                            continue;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    }
                }
                // The guard refused: watch for the post in process. The
                // watcher ends when the script stops waiting (its receiver
                // is dropped on cancellation or engine teardown).
                let watch_state = state.clone();
                host_tasks.spawn(async move {
                    loop {
                        tokio::select! {
                            () = reply.closed() => return,
                            () = tokio::time::sleep(std::time::Duration::from_millis(
                                REFUSED_PARK_WATCH_INTERVAL_MS,
                            )) => {}
                        }
                        match complete_await_event(
                            &watch_state,
                            run_id,
                            entry_id,
                            current_seq,
                            &kinds,
                        )
                        .await
                        {
                            Ok(Some(result)) => {
                                let _ = reply.send(Ok(result));
                                return;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                let _ = reply.send(Err(error));
                                return;
                            }
                        }
                    }
                });
            }
            HostCommand::Hold {
                request,
                cancellation,
                reply,
            } => {
                // The raise-time rule is checked before a seq is consumed,
                // so a refused hold is deterministic across live runs and
                // replays alike and leaves the journal's sequence alone.
                let verdicts = match request.validated_verdicts() {
                    Ok(verdicts) => verdicts,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                };
                let content = request.content.trim().to_owned();
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request_json = serde_json::json!({
                    "action": "raise", "content": content, "verdicts": verdicts,
                });
                let hash = journal_args_hash(&request_json);
                let existing = journal_entry_at(&replay, current_seq).cloned();
                if existing
                    .as_ref()
                    .is_some_and(|entry| entry.args_hash != hash)
                {
                    let _ = reply.send(Err("NondeterministicReplayError".into()));
                    continue;
                }
                if let Some(entry) = existing
                    .as_ref()
                    .filter(|entry| entry.status == "completed")
                {
                    let result = entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed hold entry has no result".to_string());
                    if replay_order.try_take_turn(current_seq) {
                        let _ = reply.send(result);
                    } else {
                        let work = parking.begin_work();
                        host_tasks.spawn(give_back_in_turn(
                            Arc::clone(&replay_order),
                            current_seq,
                            work,
                            reply,
                            result,
                            run_id,
                        ));
                    }
                    continue;
                }
                if let Some(entry) = existing.as_ref().filter(|entry| entry.status == "failed") {
                    let _ = reply.send(Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded hold failure".into())));
                    continue;
                }
                let entry_id = match existing {
                    Some(entry) => entry.id,
                    None => match state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "hold".into(),
                            args_hash: hash,
                            request: request_json,
                            effect_kind: None,
                            idempotency_key: None,
                            target_kind: None,
                        })
                        .await
                    {
                        Ok(entry) => entry.id,
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    },
                };
                // Opening the hold is idempotent on the raising entry, so a
                // started entry redone after a crash reads its own decision
                // back instead of opening a second one.
                let hold = match state
                    .storage
                    .create_workflow_run_hold(NewWorkflowRunHold {
                        run_id,
                        journal_entry_id: entry_id,
                        content,
                        verdicts,
                    })
                    .await
                {
                    Ok(hold) => hold,
                    Err(error) => {
                        let _ = reply.send(Err(error.to_string()));
                        continue;
                    }
                };
                // The journal intent can reach readers before the hold exists.
                // Announce the open decision even when the run cannot park.
                let _ = state
                    .broadcast
                    .send(ServerEvent::WorkflowRunUpdated { run_id });
                match settle_answered_hold(&state, entry_id, hold.id).await {
                    Ok(Some(result)) => {
                        let _ = reply.send(Ok(result));
                        continue;
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        continue;
                    }
                    Ok(None) => {}
                }
                // Already parked by a sibling wait: this hold joins the park
                // rather than lowering the run's wake, which nothing but an
                // answer can bring forward.
                let reply = match parking.join_park(reply) {
                    Ok(()) => continue,
                    Err(reply) => reply,
                };
                // Parking honours the guards a durable timer wait does (the
                // model in workflow/parking.rs), plus one of its own: an
                // answered sibling must reach the script first, since it may
                // be the winner of a concurrent race while this hold remains
                // open. Raising a hold is itself idempotent, so when a guard
                // refuses the park the engine simply stays up and watches
                // the decision in process.
                let answered_concurrent_hold = replay_has_answered_concurrent_hold(
                    &state,
                    run_id,
                    replay.as_ref(),
                    current_seq,
                )
                .await;
                let admitted = if answered_concurrent_hold {
                    None
                } else {
                    parking.try_park(&commands).ok()
                };
                let mut reply = if let Some(attempt) = admitted {
                    let distant = chrono::Utc::now() + chrono::Duration::days(36500);
                    #[cfg(test)]
                    workflow_pause_test_hook::pause(PAUSE_BEFORE_HOLD_PARK, run_id).await;
                    let park_result = state
                        .storage
                        .park_workflow_run_if_hold_open(run_id, distant, hold.id)
                        .await;
                    let landed = matches!(park_result, Ok(true)).then_some(distant);
                    let Some(reply) = parking.settle_park(attempt, landed, reply) else {
                        continue;
                    };
                    match park_result {
                        Ok(true) => unreachable!("a landed park holds its reply"),
                        Ok(false) => {
                            // The storage CAS closes the window between
                            // opening the hold and parking on it: an answer
                            // that won the race is taken now instead of
                            // being slept past.
                            match settle_answered_hold(&state, entry_id, hold.id).await {
                                Ok(Some(result)) => {
                                    let _ = reply.send(Ok(result));
                                }
                                Ok(None) => {
                                    let _ = reply.send(Err(
                                        "WorkflowCancelledError: run changed state before the hold could park"
                                            .into(),
                                    ));
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(error));
                                }
                            }
                            continue;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error.to_string()));
                            continue;
                        }
                    }
                } else {
                    reply
                };
                let watch_state = state.clone();
                let hold_id = hold.id;
                host_tasks.spawn(async move {
                    loop {
                        tokio::select! {
                            () = cancellation.cancelled() => {
                                let _ = reply.send(Err(
                                    "WorkflowCancelledError: hold cancelled".into(),
                                ));
                                return;
                            }
                            // The script stopped waiting: its engine is gone.
                            () = reply.closed() => return,
                            () = tokio::time::sleep(std::time::Duration::from_millis(
                                REFUSED_PARK_WATCH_INTERVAL_MS,
                            )) => {}
                        }
                        match settle_answered_hold(&watch_state, entry_id, hold_id).await {
                            Ok(Some(result)) => {
                                let _ = reply.send(Ok(result));
                                return;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                let _ = reply.send(Err(error));
                                return;
                            }
                        }
                    }
                });
            }
            HostCommand::DeliverEvents { selection, reply } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let mut request_json = serde_json::to_value(&selection).expect("event selection");
                request_json["action"] = serde_json::json!("deliver");
                let hash = journal_args_hash(&request_json);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed event entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded event failure".to_string())),
                    // Started: the stamp is idempotent, so redoing it is safe.
                    Some(entry) => {
                        complete_events_delivery(&state, run_id, entry.id, current_seq, &selection)
                            .await
                    }
                    None => {
                        match state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "event".into(),
                                args_hash: hash,
                                request: request_json,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                complete_events_delivery(
                                    &state,
                                    run_id,
                                    intent.id,
                                    current_seq,
                                    &selection,
                                )
                                .await
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                let _ = reply.send(result);
            }
            HostCommand::OpenHeldWorker { open, reply } => {
                let requested_agent = open.agent.clone();
                let current_seq = seq.load(Ordering::SeqCst);
                let run_models = match state.storage.get_workflow_run(run_id).await {
                    Ok(run) => run.map(|run| run.models).unwrap_or_default(),
                    Err(error) => {
                        let _ = reply.send(Err(format!("HeldWorkerError: {error}")));
                        continue;
                    }
                };
                // The worker's model is chosen from what the script asked
                // for; a replayed opening keeps the choice it recorded, so
                // its names are read in the catalogues they were read in
                // even where its agent's settings have changed since.
                let mut chosen = super::agent_call::choose_worker_model(
                    &state,
                    topic_id,
                    &run_models,
                    open.agent.as_deref(),
                    open.task.as_deref(),
                    open.model.as_deref(),
                )
                .await;
                // A refused open leaves no row. The next recorded open may
                // belong to a later request naming a different agent.
                let open = match journal_entry_at(&replay, current_seq) {
                    Some(entry)
                        if entry.kind == "worker"
                            && entry.request.get("action").and_then(Value::as_str)
                                == Some("open")
                            && entry.request["open"]["agent"].as_str() == open.agent.as_deref() =>
                    {
                        let recorded = entry
                            .request
                            .get("open")
                            .cloned()
                            .ok_or_else(|| {
                                "recorded worker open has no creation envelope".to_string()
                            })
                            .and_then(|value| {
                                serde_json::from_value::<HeldWorkerOpen>(value)
                                    .map_err(|error| error.to_string())
                            });
                        let recorded = match recorded {
                            Ok(recorded) => recorded,
                            Err(error) => {
                                let _ = reply.send(Err(error));
                                continue;
                            }
                        };
                        if let Some(choice) = entry
                            .request
                            .get("model_choice")
                            .cloned()
                            .and_then(|choice| serde_json::from_value(choice).ok())
                        {
                            chosen.choice = choice;
                        }
                        // The opening settled the worker's model, so what
                        // its task names now is left unread.
                        chosen.key.clone_from(&recorded.model);
                        chosen.opened_on = entry
                            .request
                            .get("opened_on")
                            .cloned()
                            .and_then(|identity| serde_json::from_value(identity).ok());
                        // The script's names are read again in the
                        // catalogues the opening read them in.
                        let resolved_agent = entry.request["resolved_agent"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| recorded.agent.clone())
                            .unwrap_or_else(|| {
                                super::agent_call::BARE_WORKFLOW_AGENT_ID.to_owned()
                            });
                        let catalogues = match super::held_worker::held_worker_catalogues(
                            &state,
                            topic_id,
                            &run_models,
                            &chosen,
                            &resolved_agent,
                            recorded.task.as_deref(),
                            recorded.fallback_model.is_some(),
                        )
                        .await
                        {
                            Ok(catalogues) => catalogues,
                            Err(error) => {
                                let _ = reply.send(Err(format!("HeldWorkerError: {error}")));
                                continue;
                            }
                        };
                        if !held_worker_replay_matches(&catalogues, &open, &recorded) {
                            let _ = reply.send(Err("NondeterministicReplayError".into()));
                            continue;
                        }
                        let mut creation = recorded;
                        if let Some(id) = entry.request["resolved_agent"].as_str() {
                            creation.agent = Some(id.to_owned());
                        }
                        creation
                    }
                    _ => {
                        match resolve_held_worker_open(&state, topic_id, &run_models, &chosen, open)
                            .await
                        {
                            Ok((open, opened_on)) => {
                                chosen.opened_on = opened_on;
                                open
                            }
                            Err(error) => {
                                let _ = reply.send(Err(format!("HeldWorkerError: {error}")));
                                continue;
                            }
                        }
                    }
                };
                let mut request = serde_json::json!({
                    "action": "open",
                    "open": serde_json::to_value(&open).expect("held worker open serialises"),
                });
                if open.agent != requested_agent {
                    // Match the script's selector on replay and keep the identity chosen at open.
                    request["open"]["agent"] = serde_json::json!(requested_agent);
                    request["resolved_agent"] = serde_json::json!(open.agent);
                }
                let hash = journal_args_hash(&request);
                // Who chose the model, and which model its key named, are a
                // record of the opening, not part of what the script asked
                // for.
                request["model_choice"] = serde_json::json!(chosen.choice);
                request["opened_on"] = serde_json::json!(chosen.opened_on);
                seq.fetch_add(1, Ordering::SeqCst);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed worker entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded worker failure".to_string())),
                    // Started: the original run crashed between intent and
                    // completion. The worker id is the entry id, so
                    // re-completing lands the same identity it would have.
                    Some(entry) => complete_worker_open(&state, entry.id, &open).await,
                    None => {
                        match state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "worker".into(),
                                args_hash: hash,
                                request,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => complete_worker_open(&state, intent.id, &open).await,
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                if let Ok(value) = result.as_ref()
                    && let Some(worker_id) = value
                        .get("worker_id")
                        .and_then(Value::as_str)
                        .and_then(|id| Uuid::parse_str(id).ok())
                {
                    held_workers.insert(
                        worker_id,
                        HeldWorker {
                            model: super::agent_call::WorkerModel {
                                choice: chosen.choice,
                                key: open.model.clone(),
                                opened_on: chosen.opened_on,
                            },
                            selected_model: Arc::new(std::sync::Mutex::new(open.model.clone())),
                            open,
                            session: Arc::new(std::sync::Mutex::new(None)),
                            last_completed_at: Arc::new(std::sync::Mutex::new(chrono::Utc::now())),
                        },
                    );
                }
                let _ = reply.send(result);
            }
            HostCommand::CloseHeldWorker { worker_id, reply } => {
                // Closing a worker that was never open, or is already closed,
                // is a script error and consumes no journal seq — the same
                // treatment event-kind validation gets, so the verdict is
                // identical live and on replay.
                if !held_workers.contains_key(&worker_id) {
                    let _ = reply.send(Err(format!(
                        "HeldWorkerError: worker {worker_id} is not an open worker of this run"
                    )));
                    continue;
                }
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request = serde_json::json!({
                    "action": "close", "worker_id": worker_id, "closed_by": "script",
                });
                let hash = journal_args_hash(&request);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed worker entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded worker failure".to_string())),
                    Some(entry) => {
                        complete_worker_close(&state, entry.id, worker_id, "script").await
                    }
                    None => {
                        match state
                            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                run_id,
                                seq: current_seq,
                                kind: "worker".into(),
                                args_hash: hash,
                                request,
                                effect_kind: None,
                                idempotency_key: None,
                                target_kind: None,
                            })
                            .await
                        {
                            Ok(intent) => {
                                complete_worker_close(&state, intent.id, worker_id, "script").await
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }
                };
                if result.is_ok() {
                    held_workers.remove(&worker_id);
                }
                let _ = reply.send(result);
            }
            HostCommand::HeldWorkerStaleness { worker_id, reply } => {
                let Some(worker) = held_workers.get(&worker_id) else {
                    let _ = reply.send(Err(format!(
                        "HeldWorkerError: worker {worker_id} is not an open worker of this run"
                    )));
                    continue;
                };
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request = serde_json::json!({
                    "action": "staleness", "worker_id": worker_id,
                });
                let hash = journal_args_hash(&request);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.kind != "worker" || entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    // Replay returns the RECORDED reading. Idle time is
                    // wall-clock, so a fresh measurement here would differ
                    // from the one the script branched on live.
                    Some(entry) if entry.status == "completed" => entry
                        .result
                        .clone()
                        .ok_or_else(|| "completed worker entry has no result".to_string()),
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded worker failure".to_string())),
                    existing => {
                        let reading = held_worker_staleness_reading(&state.active_config(), worker);
                        match existing {
                            Some(entry) => state
                                .complete_workflow_journal_entry(entry.id, reading.clone())
                                .await
                                .map(|_| reading)
                                .map_err(|error| error.to_string()),
                            None => {
                                match state
                                    .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                        run_id,
                                        seq: current_seq,
                                        kind: "worker".into(),
                                        args_hash: hash,
                                        request,
                                        effect_kind: None,
                                        idempotency_key: None,
                                        target_kind: None,
                                    })
                                    .await
                                {
                                    Ok(intent) => state
                                        .complete_workflow_journal_entry(intent.id, reading.clone())
                                        .await
                                        .map(|_| reading)
                                        .map_err(|error| error.to_string()),
                                    Err(error) => Err(error.to_string()),
                                }
                            }
                        }
                    }
                };
                let _ = reply.send(result);
            }
            HostCommand::BudgetSnapshot { reply } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request_json = serde_json::json!({ "budget": "snapshot" });
                let hash = journal_args_hash(&request_json);
                let result = match journal_entry_at(&replay, current_seq) {
                    Some(entry) if entry.args_hash != hash => {
                        Err("NondeterministicReplayError".into())
                    }
                    // Replay returns the RECORDED reading: the live counters
                    // hold end-state by now, and a script that branched on
                    // this value live must branch the same way again.
                    Some(entry) if entry.status == "completed" => {
                        let reading = entry
                            .result
                            .clone()
                            .ok_or_else(|| "completed budget entry has no result".to_string());
                        if reading
                            .as_ref()
                            .is_ok_and(|reading| reading["winding_down"] == true)
                        {
                            winding_down = true;
                            let mut accounting = token_budget.lock().await;
                            if accounting.closing_limit.is_none() && reading.is_ok() {
                                accounting.closing_limit = Some(
                                    fallback_agent_usage_before(&replay, current_seq, &budget)
                                        .0
                                        .saturating_add(budget.reserved_closing_tokens.unwrap_or(0))
                                        .saturating_add(accounting.replayed_working_credit),
                                );
                                accounting.replayed_working_credit = 0;
                                *live_budget.lock().expect("live budget reading") =
                                    accounting.live_reading(&budget);
                            }
                        }
                        reading
                    }
                    Some(entry) if entry.status == "failed" => Err(entry
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "recorded budget failure".to_string())),
                    existing => {
                        let mut accounting = token_budget.lock().await;
                        let spent = accounting.spent;
                        let committed = spent
                            .saturating_add(accounting.working_reserved)
                            .saturating_add(accounting.closing_reserved);
                        let snapshot_starts_wind_down = !winding_down
                            && accounting.usage_unavailable_calls == 0
                            && budget
                                .reserved_closing_tokens
                                .filter(|reserve| *reserve > 0)
                                .is_some_and(|reserve| {
                                    let working_limit = budget
                                        .max_total_tokens
                                        .unwrap_or(0)
                                        .saturating_sub(reserve);
                                    working_limit.saturating_sub(committed)
                                        < working_token_reservation.unwrap_or(0)
                                });
                        let reading_winding_down = winding_down || snapshot_starts_wind_down;
                        let usage_complete = accounting.usage_unavailable_calls == 0;
                        let working_remaining = usage_complete
                            .then(|| {
                                budget.max_total_tokens.map(|limit| {
                                    limit
                                        .saturating_sub(budget.reserved_closing_tokens.unwrap_or(0))
                                        .saturating_sub(spent)
                                })
                            })
                            .flatten();
                        let proposed_closing_limit = snapshot_starts_wind_down.then(|| {
                            spent.saturating_add(budget.reserved_closing_tokens.unwrap_or(0))
                        });
                        let closing_limit = proposed_closing_limit.or(accounting.closing_limit);
                        let remaining =
                            accounting.remaining(budget.max_total_tokens, closing_limit);
                        let closing_remaining = usage_complete
                            .then(|| {
                                closing_partition_remaining(
                                    budget.max_total_tokens,
                                    budget.reserved_closing_tokens,
                                    closing_limit,
                                    spent,
                                )
                            })
                            .flatten();
                        let working_remaining = if !usage_complete {
                            None
                        } else if reading_winding_down {
                            budget.max_total_tokens.map(|_| 0)
                        } else {
                            working_remaining
                        };
                        let mut reading = serde_json::json!({
                            "spent": spent,
                            "remaining": remaining,
                            "working_remaining": working_remaining,
                            "closing_remaining": closing_remaining,
                            "winding_down": reading_winding_down,
                            "usage_unavailable_calls": accounting.usage_unavailable_calls,
                        });
                        reading["per_route"] =
                            terminal_budget_reading(&accounting, &budget)["per_route"].clone();
                        let entry_id = match existing {
                            Some(entry) => Ok(entry.id),
                            None => state
                                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                    run_id,
                                    seq: current_seq,
                                    kind: "budget".into(),
                                    args_hash: hash,
                                    request: request_json,
                                    effect_kind: None,
                                    idempotency_key: None,
                                    target_kind: None,
                                })
                                .await
                                .map(|intent| intent.id)
                                .map_err(|error| error.to_string()),
                        };
                        match entry_id {
                            Ok(entry_id) => match state
                                .complete_workflow_journal_entry(entry_id, reading.clone())
                                .await
                            {
                                Ok(_) => {
                                    if snapshot_starts_wind_down {
                                        winding_down = true;
                                        accounting.closing_limit = proposed_closing_limit;
                                        accounting.replayed_working_credit = 0;
                                        *live_budget.lock().expect("live budget reading") =
                                            accounting.live_reading(&budget);
                                    }
                                    Ok(reading)
                                }
                                Err(error) => Err(error.to_string()),
                            },
                            Err(error) => Err(error),
                        }
                    }
                };
                let _ = reply.send(result);
            }
            HostCommand::Gate {
                request,
                cancellation,
                reply,
            } => {
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let request_json = serde_json::to_value(&request).expect("gate request serialises");
                let hash = journal_args_hash(&request_json);
                let existing = journal_entry_at(&replay, current_seq).cloned();
                let state = state.clone();
                let work = parking.begin_work();
                let replay_order = Arc::clone(&replay_order);
                // Spawned like agent calls: a model evaluation must not block
                // log records and timer arms.
                host_tasks.spawn(carried(async move {
                    let result = match existing {
                        Some(entry) if entry.args_hash != hash => {
                            Err("NondeterministicReplayError".into())
                        }
                        Some(entry) if entry.status == "completed" => {
                            let result = entry
                                .result
                                .clone()
                                .ok_or_else(|| "completed gate entry has no result".to_string());
                            replay_order.take_turn(current_seq).await;
                            result
                        }
                        Some(entry) if entry.status == "failed" => Err(entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "recorded gate failure".to_string())),
                        Some(entry) => {
                            complete_gate_entry(&state, run_id, entry.id, request, cancellation)
                                .await
                        }
                        None if request.criteria.trim().is_empty() => Err(
                            "RunEventError: gate() needs `criteria`, a sentence saying what would be worth waking for"
                                .into(),
                        ),
                        None => {
                            match state
                                .create_workflow_journal_intent(NewWorkflowJournalIntent {
                                    run_id,
                                    seq: current_seq,
                                    kind: "gate".into(),
                                    args_hash: hash,
                                    request: request_json,
                                    effect_kind: None,
                                    idempotency_key: None,
                                    target_kind: None,
                                })
                                .await
                            {
                                Ok(intent) => {
                                    complete_gate_entry(
                                        &state,
                                        run_id,
                                        intent.id,
                                        request,
                                        cancellation,
                                    )
                                    .await
                                }
                                Err(error) => Err(error.to_string()),
                            }
                        }
                    };
                    let settled = work.settle();
                    let _ = reply.send(result);
                    settled.hand_off(run_id).await;
                }));
            }
            HostCommand::Deliver {
                payload,
                cancellation,
                reply,
            } => {
                let request_json =
                    serde_json::to_value(&payload).expect("effect payload serialises");
                let hash = journal_args_hash(&request_json);
                let current_seq = seq.fetch_add(1, Ordering::SeqCst);
                let current_effect = effect_seq.load(Ordering::SeqCst);
                let existing = journal_entry_at(&replay, current_seq);
                let result = if let Some(entry) = existing {
                    if entry.args_hash != hash {
                        Err("NondeterministicReplayError".into())
                    } else if entry.status == "failed" {
                        // A terminal effect failure is part of the observed
                        // run. Only a started effect enters recovery.
                        Err(entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "recorded effect failure".to_string()))
                    } else if entry.status == "completed" {
                        entry
                            .result
                            .clone()
                            .ok_or_else(|| "completed effect entry has no result".to_string())
                            .and_then(|value| {
                                serde_json::from_value(value).map_err(|error| error.to_string())
                            })
                    } else if let Some(key) = entry.idempotency_key {
                        let capability = match capability_from_grant(
                            Some(state.clone()),
                            run_id,
                            topic_id,
                            Arc::clone(&state.storage),
                            delivery_grant.as_ref(),
                            payload.target.as_deref(),
                        )
                        .await
                        {
                            Ok(capability) => capability,
                            Err(error) => {
                                let _ = reply.send(Err(error));
                                continue;
                            }
                        };
                        complete_effect_entry(
                            &state,
                            capability,
                            entry.id,
                            payload,
                            cancellation,
                            current_effect,
                            key,
                        )
                        .await
                    } else {
                        Err("effect intent has no idempotency key".into())
                    }
                } else {
                    let key = Uuid::new_v4();
                    let capability = match capability_from_grant(
                        Some(state.clone()),
                        run_id,
                        topic_id,
                        Arc::clone(&state.storage),
                        delivery_grant.as_ref(),
                        payload.target.as_deref(),
                    )
                    .await
                    {
                        Ok(capability) => capability,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                    };
                    let effect_kind = match capability.effect_kind() {
                        swage_workflow::EffectKind::IdempotencyKey => "idempotency_key",
                        swage_workflow::EffectKind::CheckBeforeRedo => "check_before_redo",
                    };
                    match state
                        .create_workflow_journal_intent(NewWorkflowJournalIntent {
                            run_id,
                            seq: current_seq,
                            kind: "effect".into(),
                            args_hash: hash,
                            request: request_json,
                            effect_kind: Some(effect_kind.into()),
                            idempotency_key: Some(key),
                            target_kind: Some(capability.kind().into()),
                        })
                        .await
                    {
                        Ok(intent) => {
                            complete_effect_entry(
                                &state,
                                capability,
                                intent.id,
                                payload,
                                cancellation,
                                current_effect,
                                key,
                            )
                            .await
                        }
                        Err(error) => Err(error.to_string()),
                    }
                };
                if result.is_ok() {
                    effect_seq.fetch_add(1, Ordering::SeqCst);
                }
                let _ = reply.send(result);
            }
        }
    }
    replay_order.end();
    while host_tasks.join_next().await.is_some() {}
}

/// The order in which a resumed run's finished calls are given back: the one
/// in which the script first had them.
struct ReplayOrder {
    /// Each finished call's place, by its sequence in the journal.
    ranks: std::collections::HashMap<u64, u64>,
    next: AtomicU64,
    released: Notify,
}

impl ReplayOrder {
    /// `next` once the script is gone and there is no order left to keep.
    const OVER: u64 = u64::MAX;

    /// Take the turn of the call at `seq`, if everything that finished before
    /// it has been given back. A call with no place needs none.
    fn try_take_turn(&self, seq: u64) -> bool {
        let Some(&rank) = self.ranks.get(&seq) else {
            return true;
        };
        match self
            .next
            .compare_exchange(rank, rank + 1, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {
                self.released.notify_waiters();
                true
            }
            Err(next) => next == Self::OVER,
        }
    }

    async fn take_turn(&self, seq: u64) {
        loop {
            // Made before the check, so a release between the two is heard.
            let released = self.released.notified();
            if self.try_take_turn(seq) {
                return;
            }
            released.await;
        }
    }

    /// Let every call waiting for its turn go: the script has ended, and what
    /// they wait for may never be asked for.
    fn end(&self) {
        self.next.store(Self::OVER, Ordering::SeqCst);
        self.released.notify_waiters();
    }
}

/// Answer a finished wait once its turn comes. What finished before it may be
/// asked for by a command still to be read, so this runs beside the command
/// loop, which goes on reading.
async fn give_back_in_turn(
    order: Arc<ReplayOrder>,
    seq: u64,
    work: WorkTicket,
    reply: oneshot::Sender<Result<Value, String>>,
    result: Result<Value, String>,
    run_id: Uuid,
) {
    order.take_turn(seq).await;
    let settled = work.settle();
    let _ = reply.send(result);
    settled.hand_off(run_id).await;
}

/// How often a wait that could not park — a hold, an event wait — re-reads
/// what it waits for. Only reached when the park guard refused; a parked run
/// is woken by the answer or the post itself.
const REFUSED_PARK_WATCH_INTERVAL_MS: u64 = 200;

#[cfg(test)]
mod tests;
