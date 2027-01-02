//! Admit one worker call in script order. Only an admitted call can
//! leave the loop, with its position and reservations already assigned.

use std::sync::{Arc, Mutex as StdMutex, atomic::Ordering};

use serde_json::Value;
use swage_protocol::client::workflow::WorkflowBudget;
use swage_storage::{NewWorkflowJournalIntent, WorkflowJournalRecord};
use swage_workflow::{
    AgentCallRequest, AgentCallResult, ResolvedWorkerPlacement, WorkflowHostError,
    journal_args_hash,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Outcome, Run};
use crate::state::AppState;
use crate::workflow::agent_call::{
    AgentCallRouteError, WorkerBudget, WorkerPlace, choose_worker_model,
    classify_agent_call_failure, complete_agent_entry, resolve_agent_admission,
    validate_agent_call,
};
use crate::workflow::budget::{
    AttemptAdmission, CallReservations, CallSpend, LiveBudgetReading, RouteAdmission,
    RouteTokenBudgetState, WORKING_ALLOWANCE_SPENT, fallback_agent_usage_before,
    record_agent_budget_refusal, route_is_exhausted, route_was_winding_down_before,
    wind_down_reading,
};
use crate::workflow::handover::FailedAgentCallRef;
use crate::workflow::held_worker::{HeldWorkerTurnState, check_held_worker_turn};
use crate::workflow::host::WORK_STOPPED;
use crate::workflow::journal::{
    is_agent_call_admission_refusal, journal_entry_at, record_agent_call_refusal, recorded_call,
    settle_agent_call_refusal,
};
use crate::workflow::worker_placement::{
    classify_agent_placement_error, resolve_agent_placement_command,
};

type CallResult = Result<AgentCallResult, WorkflowHostError>;

pub(super) async fn dispatch(
    run: &mut Run,
    request: AgentCallRequest,
    cancellation: CancellationToken,
) -> Outcome<CallResult, impl Future<Output = CallResult> + Send + 'static + use<>> {
    let worker_id = request.worker.or_else(|| worker_of_session(run, &request));
    let outcome = Box::pin(place(run, request, cancellation)).await;
    // A turn refused here has carried nothing, and the script may have been
    // told of the worker's mail and catch this. A turn that does start sees
    // to the same as it ends.
    if let Some(worker_id) = worker_id
        && matches!(
            outcome,
            Outcome::Direct(Err(_)) | Outcome::Ordered(_, Err(_))
        )
        && let Err(error) = run
            .state
            .storage
            .reconsider_board_wakes(Some(run.run_id), Some(worker_id))
            .await
    {
        tracing::warn!(run_id = %run.run_id, %worker_id, %error, "failed to reconsider board wakes after a refused turn");
    }
    outcome
}

/// The open worker whose session a call continues, where it names one.
fn worker_of_session(run: &Run, request: &AgentCallRequest) -> Option<Uuid> {
    let session = request.session.as_ref()?;
    run.held_workers.iter().find_map(|(worker_id, worker)| {
        let held_session = worker
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (held_session.as_ref() == Some(session)).then_some(*worker_id)
    })
}

/// Check a call and settle where it works, then admit it.
async fn place(
    run: &mut Run,
    mut request: AgentCallRequest,
    cancellation: CancellationToken,
) -> Outcome<CallResult, impl Future<Output = CallResult> + Send + 'static + use<>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    // A turn addressed to a held worker is checked against the
    // table before anything is journalled: the worker must be one
    // this run opened and has not closed, and the turn must not
    // ask for a bigger model or more effort than the worker was
    // opened with. Refusing here rather than in the shim means a
    // direct agent() call carrying a session token cannot walk
    // around it.
    let session_worker = worker_of_session(run, &request);
    if let (Some(explicit), Some(resolved)) = (request.worker, session_worker)
        && explicit != resolved
    {
        return Outcome::Direct(Err(WorkflowHostError::Message(format!(
            "HeldWorkerError: session token belongs to worker {resolved}, not {explicit}"
        ))));
    }
    let worker_id = request.worker.or(session_worker);
    if let Some(worker_id) = worker_id {
        let Some(worker) = run.held_workers.get(&worker_id) else {
            return Outcome::Direct(Err(WorkflowHostError::Message(format!(
                "HeldWorkerError: worker {worker_id} is not an open worker of this run"
            ))));
        };
        request.worker = Some(worker_id);
        let legacy = run
            .admission
            .lock()
            .expect("host command admission")
            .replaying_legacy_worker_options();
        if let Err(error) = check_held_worker_turn(worker, worker_id, &request, legacy) {
            return Outcome::Direct(Err(WorkflowHostError::Message(error)));
        }
    }
    // A requested placement consumes one sequence slot before the
    // agent call. Probe the following slot without provisioning so
    // fresh author errors are reported before any journal intent
    // or worktree work, while an already journalled call replays
    // from its own recorded row.
    let agent_call_seq =
        run.next_seq() + u64::from(request.isolation.is_some() || request.cwd.is_some());
    let request_hash =
        journal_args_hash(&serde_json::to_value(&request).expect("agent request serialises"));
    if recorded_call(&run.replay, agent_call_seq, "agent_call", &request_hash).is_none()
        && let Err(error) = validate_agent_call(&request)
    {
        return Outcome::Direct(Err(WorkflowHostError::Message(error)));
    }
    let placement_seq = run.next_seq();
    if agent_call_seq > placement_seq && request.session.is_none() {
        // The checkout is the call's own, so one that will not be made
        // needs none. A recorded refusal is heard again below.
        let placement = journal_entry_at(&run.replay, placement_seq);
        if run.withdraws(placement) {
            run.take_seq();
            return Outcome::Ordered(placement_seq, Err(WORK_STOPPED.into()));
        }
        if placement.is_some_and(|entry| entry.status == "completed")
            && run.withdraws(journal_entry_at(&run.replay, agent_call_seq))
        {
            run.take_seq();
            run.take_seq();
            return Outcome::Ordered(agent_call_seq, Err(WORK_STOPPED.into()));
        }
    }
    let resolved_working_directory = match resolve_agent_placement_command(
        &run.state,
        run_id,
        topic_id,
        &run.replay,
        &run.seq,
        run.inherited_worker_placement.as_ref(),
        &request,
        &cancellation,
    )
    .await
    {
        Ok(resolved) => resolved,
        Err(error) => {
            let refusal = Err(WorkflowHostError::Message(classify_agent_placement_error(
                error,
            )));
            // A placement that took a position is recorded there
            // as failed, so its answer has a place to keep.
            return if run.next_seq() == placement_seq {
                Outcome::Direct(refusal)
            } else {
                Outcome::Ordered(placement_seq, refusal)
            };
        }
    };
    admit(run, request, resolved_working_directory, cancellation).await
}

pub(super) async fn admit(
    run: &mut Run,
    request: AgentCallRequest,
    resolved_working_directory: Option<ResolvedWorkerPlacement>,
    cancellation: CancellationToken,
) -> Outcome<CallResult, impl Future<Output = CallResult> + Send + 'static + use<>> {
    let (run_id, topic_id) = (run.run_id, run.topic_id);
    let held_worker_turn = request.worker.and_then(|worker_id| {
        run.held_workers
            .get(&worker_id)
            .map(|worker| HeldWorkerTurnState {
                session: Arc::clone(&worker.session),
                selected_model: Arc::clone(&worker.selected_model),
                last_completed_at: Arc::clone(&worker.last_completed_at),
            })
    });
    let current_seq = run.next_seq();
    let existing_call = journal_entry_at(&run.replay, current_seq);
    let already_charged = existing_call.and_then(|entry| run.recovered_spend.get(&entry.id));
    let mut reservations = CallReservations::default();
    let mut route_call_uses_closing_partition = false;
    let request_json = serde_json::to_value(&request).expect("agent request serialises");
    let request_hash = journal_args_hash(&request_json);
    // Leave an occupied position available to its own command
    // before consulting the current agent or model catalogue.
    if existing_call.is_some_and(|entry| entry.args_hash != request_hash) {
        return Outcome::Direct(Err(WorkflowHostError::Message(
            "NondeterministicReplayError".into(),
        )));
    }
    // A finished call is given back as it was recorded. It asks no
    // model, so it neither resolves one nor takes one of the
    // run's places.
    if let Some(entry) = existing_call.filter(|entry| {
        entry.kind != "wind_down" && matches!(entry.status.as_str(), "completed" | "failed")
    }) {
        run.take_seq();
        let result =
            replayed_agent_call(entry, held_worker_turn.as_ref(), &run.failed_agent_calls).await;
        return Outcome::Ordered(current_seq, result);
    }
    // A wind-down in this place is the run's, and asks no model.
    if run.withdraws(existing_call) && existing_call.is_none_or(|entry| entry.kind != "wind_down") {
        run.take_seq();
        return Outcome::Ordered(current_seq, Err(WORK_STOPPED.into()));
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
    // An unfinished call needs a usable target even when
    // the journal already names the route used by its budget.
    let recheck_admission =
        existing_call.is_some_and(|entry| entry.kind == "agent_call" && entry.status == "started");
    // A recorded wind-down belongs to the ledger its intent names:
    // the route it carries, or the fallback where it carries none.
    // Resolving the call again could name a route the catalogue
    // has since moved it to.
    let recorded_wind_down = existing_call.is_some_and(|entry| entry.kind == "wind_down");
    let run_models = match run.state.storage.get_workflow_run(run_id).await {
        Ok(record) => record.map(|run| run.models).unwrap_or_default(),
        Err(error) => {
            return Outcome::Direct(Err(WorkflowHostError::Message(error.to_string())));
        }
    };
    // A new worker's model is chosen here, or was when its held
    // worker opened; a recorded call keeps the key it recorded.
    let worker_model = match (request.session.as_ref(), request.worker) {
        (Some(_), _) => None,
        (None, Some(worker_id)) => run
            .held_workers
            .get(&worker_id)
            .map(|worker| worker.model.clone()),
        (None, None) => Some(
            choose_worker_model(
                &run.state,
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
    let (budget_route, captured_model, call_admission) = if recorded_wind_down {
        (recorded_route.clone(), recorded_model, None)
    } else {
        match resolve_agent_admission(
            &run.state,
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
                            &run.state,
                            entry,
                            &error,
                            &run.budget,
                            &run.token_budget,
                            &run.live_budget,
                            &run.replay,
                            already_charged,
                        )
                        .await
                    }
                    None => {
                        record_agent_call_refusal(
                            &run.state,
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
                        run.agent_calls.fetch_sub(1, Ordering::SeqCst);
                    }
                    run.take_seq();
                    Err(error)
                });
                return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
            }
            Err(error) => {
                return Outcome::Direct(Err(WorkflowHostError::Message(error.to_string())));
            }
        }
    };
    let prior_admission =
        existing_call.and_then(|entry| AttemptAdmission::recorded(entry, budget_route.as_deref()));
    let route_changed = recheck_admission
        && prior_admission.is_none()
        && (budget_route != recorded_route)
        && (!run.budget.per_route.is_empty()
            || existing_call.is_some_and(|entry| entry.request.get("budget_admission").is_some()));
    let mut redispatch_admission = None;
    if route_changed {
        let admission = RouteAdmission {
            specialist: request.specialist_request.is_some(),
            budget: Arc::clone(&run.budget),
            accounting: Arc::clone(&run.token_budget),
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
                    &run.state,
                    existing_call.expect("a route change is a re-dispatch"),
                    &reason,
                    &run.budget,
                    &run.token_budget,
                    &run.live_budget,
                    &run.replay,
                    already_charged,
                )
                .await;
                let result = result.map_or_else(Err, |_| {
                    run.agent_calls.fetch_sub(1, Ordering::SeqCst);
                    run.take_seq();
                    Err(reason)
                });
                return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
            }
        }
    }
    let route_limit = budget_route
        .as_ref()
        .and_then(|route| run.budget.per_route.get(route).cloned());
    let mut journal_request = request_json.clone();
    if let Some(route) = &budget_route
        && !run.budget.per_route.is_empty()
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
        run.take_seq();
        if let Some(route_limit) = route_limit.as_ref()
            && let Some(route) = budget_route.as_deref()
        {
            let result = if entry.status == "completed" {
                Err(WORKING_ALLOWANCE_SPENT.into())
            } else if entry.status == "failed" {
                Err(entry
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "recorded wind-down failure".to_string()))
            } else {
                let mut accounting = run.token_budget.lock().await;
                let ledger = accounting.ledger_mut(route);
                let transition_spent = ledger.spent;
                let reserve = route_limit.reserved_closing_tokens.unwrap_or(0);
                let closing_limit = transition_spent.saturating_add(reserve);
                drop(accounting);
                let reading = wind_down_reading(Some(route), transition_spent, reserve);
                match run
                    .state
                    .complete_workflow_journal_entry(entry.id, reading)
                    .await
                {
                    Ok(_) => {
                        run.token_budget
                            .lock()
                            .await
                            .ledger_mut(route)
                            .closing_limit = Some(closing_limit);
                        Err(WORKING_ALLOWANCE_SPENT.into())
                    }
                    Err(error) => Err(error.to_string()),
                }
            };
            return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
        }
        let result = if entry.status == "completed" {
            run.winding_down = true;
            let mut accounting = run.token_budget.lock().await;
            if accounting.closing_limit.is_none() {
                accounting.closing_limit = Some(
                    fallback_agent_usage_before(&run.replay, current_seq, &run.budget)
                        .0
                        .saturating_add(run.budget.reserved_closing_tokens.unwrap_or(0))
                        .saturating_add(accounting.replayed_working_credit),
                );
                accounting.replayed_working_credit = 0;
            }
            *run.live_budget.lock().expect("live budget reading") =
                accounting.live_reading(&run.budget);
            Err(WORKING_ALLOWANCE_SPENT.into())
        } else if entry.status == "failed" {
            Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded wind-down failure".to_string()))
        } else {
            // The intent exists but its completion did not land.
            // Retry that idempotent completion and latch only once
            // the transition is durable.
            let mut accounting = run.token_budget.lock().await;
            let transition_spent =
                fallback_agent_usage_before(&run.replay, current_seq, &run.budget)
                    .0
                    .saturating_add(accounting.replayed_working_credit);
            let reserve = run.budget.reserved_closing_tokens.unwrap_or(0);
            let reading = wind_down_reading(None, transition_spent, reserve);
            match run
                .state
                .complete_workflow_journal_entry(entry.id, reading)
                .await
            {
                Ok(_) => {
                    run.winding_down = true;
                    accounting.closing_limit = Some(transition_spent.saturating_add(reserve));
                    accounting.replayed_working_credit = 0;
                    *run.live_budget.lock().expect("live budget reading") =
                        accounting.live_reading(&run.budget);
                    Err(WORKING_ALLOWANCE_SPENT.into())
                }
                Err(error) => Err(error.to_string()),
            }
        };
        return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
    }
    if existing_call.is_none()
        && run
            .budget
            .max_agent_calls
            .is_some_and(|limit| run.agent_calls.load(Ordering::SeqCst) >= limit)
    {
        let error = "BudgetExceededError: agent call limit reached";
        run.take_seq();
        let result = record_agent_budget_refusal(&run.state, run_id, current_seq, &request, error)
            .await
            .map_or_else(Err, |_| Err(error.into()));
        return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
    }
    if let Some(route_limit) = route_limit.as_ref()
        && let Some(route) = budget_route.as_deref()
    {
        let mut accounting = run.token_budget.lock().await;
        let ledger = accounting.ledger_mut(route);
        route_call_uses_closing_partition = if existing_call.is_some() && !route_changed {
            route_was_winding_down_before(&run.replay, current_seq, route)
        } else {
            ledger.closing_limit.is_some()
        };
        if existing_call.is_none() && ledger.usage_unavailable_calls > 0 {
            let unavailable = ledger.usage_unavailable_calls;
            drop(accounting);
            let error = format!(
                "BudgetUsageUnavailableError: token usage unavailable for {unavailable} call(s)"
            );
            run.take_seq();
            let result =
                record_agent_budget_refusal(&run.state, run_id, current_seq, &request, &error)
                    .await
                    .map_or_else(Err, |_| Err(error));
            return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
        }
        if existing_call.is_none() && route_is_exhausted(ledger, route_limit) {
            let reserve = route_limit.reserved_closing_tokens.unwrap_or(0);
            let transition = ledger.closing_limit.is_none() && reserve > 0;
            let transition_spent = ledger.spent;
            let closing_limit = transition_spent.saturating_add(reserve);
            run.take_seq();
            let result = if transition {
                let reading = wind_down_reading(Some(route), transition_spent, reserve);
                let recorded = match run
                    .state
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
                    Ok(intent) => run
                        .state
                        .complete_workflow_journal_entry(intent.id, reading)
                        .await
                        .map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                if recorded.is_ok() {
                    ledger.closing_limit = Some(closing_limit);
                }
                recorded.and(Err(WORKING_ALLOWANCE_SPENT.into()))
            } else {
                drop(accounting);
                let error = "BudgetExceededError: token limit reached";
                record_agent_budget_refusal(&run.state, run_id, current_seq, &request, error)
                    .await
                    .map_or_else(Err, |_| Err(error.into()))
            };
            return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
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
                    run.winding_down
                },
            });
    if primary_admission.closing && request.specialist_request.is_some() && existing_call.is_none()
    {
        let error = WORKING_ALLOWANCE_SPENT;
        run.take_seq();
        let result = record_agent_budget_refusal(&run.state, run_id, current_seq, &request, error)
            .await
            .map_or_else(Err, |_| Err(error.into()));
        return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
    }
    journal_request["budget_admission"] = serde_json::json!(primary_admission);
    if let Some(limit) = run.budget.max_total_tokens
        && route_limit.is_none()
        && !route_changed
        && existing_call.is_none_or(|entry| entry.status == "started")
    {
        let reservation = if primary_admission.closing {
            run.closing_token_reservation
        } else {
            run.working_token_reservation
        }
        .expect("a token limit has a reservation estimate");
        let mut accounting = run.token_budget.lock().await;
        if existing_call.is_none() {
            if accounting.usage_unavailable_calls > 0 {
                let unavailable = accounting.usage_unavailable_calls;
                drop(accounting);
                let error = format!(
                    "BudgetUsageUnavailableError: token usage unavailable for {unavailable} call(s)"
                );
                run.take_seq();
                let result =
                    record_agent_budget_refusal(&run.state, run_id, current_seq, &request, &error)
                        .await
                        .map_or_else(Err, |_| Err(error));
                return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
            }
            if !run.winding_down
                && let Some(reserve) = run
                    .budget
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
                    run.take_seq();
                    let transition_spent = accounting.spent;
                    let reading = wind_down_reading(None, transition_spent, reserve);
                    let recorded = match run
                        .state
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
                        Ok(intent) => match run
                            .state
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
                                let _ = run
                                    .state
                                    .fail_workflow_journal_entry(intent.id, &error)
                                    .await;
                                Err(error)
                            }
                        },
                        Err(error) => Err(error.to_string()),
                    };
                    if recorded.is_ok() {
                        run.winding_down = true;
                        accounting.closing_limit = Some(transition_spent.saturating_add(reserve));
                        accounting.replayed_working_credit = 0;
                        *run.live_budget.lock().expect("live budget reading") =
                            accounting.live_reading(&run.budget);
                    }
                    drop(accounting);
                    let result = recorded.and(Err(WORKING_ALLOWANCE_SPENT.into()));
                    return Outcome::Ordered(
                        current_seq,
                        result.map_err(WorkflowHostError::Message),
                    );
                }
            }
            let admission_limit = if run.winding_down {
                accounting.closing_limit.unwrap_or(limit)
            } else {
                limit
            };
            let reserved = if run.winding_down {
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
            let available =
                admission_limit.saturating_sub(accounting.spent.saturating_add(reserved));
            if available < reservation {
                drop(accounting);
                let error = "BudgetExceededError: token limit reached";
                run.take_seq();
                let result =
                    record_agent_budget_refusal(&run.state, run_id, current_seq, &request, error)
                        .await
                        .map_or_else(Err, |_| Err(error.into()));
                return Outcome::Ordered(current_seq, result.map_err(WorkflowHostError::Message));
            }
        }
        // A started replay is executing real provider work again. Its
        // original admission is already included in agent_calls, but
        // its token estimate must be held again until this attempt
        // settles so new calls cannot spend the same capacity.
        reservations.reserve(&mut accounting, primary_admission.closing, reservation);
    }
    if existing_call.is_none() {
        run.agent_calls.fetch_add(1, Ordering::SeqCst);
    }
    run.take_seq();
    let started_replay = existing_call.is_some_and(|entry| entry.status == "started");
    let state = run.state.clone();
    let dispatch_bound_agent_ids = run.dispatch_bound_agent_ids.clone();
    let dispatch_bound_task_definition_ids = run.dispatch_bound_task_definition_ids.clone();
    let replay = Arc::clone(&run.replay);
    let live_budget = Arc::clone(&run.live_budget);
    let admission_budget = Arc::clone(&run.budget);
    let token_budget = Arc::clone(&run.token_budget);
    let semaphore = Arc::clone(&run.semaphore);
    let failed_agent_calls = Arc::clone(&run.failed_agent_calls);
    let recovered_spend = Arc::clone(&run.recovered_spend);
    let held_worker_id = request.worker;
    let specialist = request.specialist_request.is_some();
    let stopped = cancellation.clone();

    Outcome::Pending(current_seq, async move {
        let mut place = match WorkerPlace::take(semaphore, &cancellation).await {
            Ok(place) => place,
            Err(error) => {
                reservations.release(&mut token_budget.lock().await.default);
                return Err(error);
            }
        };
        super::board::work_started(&state, run_id, request.specialist_request).await;
        let hash = request_hash;
        let existing = journal_entry_at(&replay, current_seq);
        let route_admission = RouteAdmission {
            specialist: request.specialist_request.is_some(),
            budget: Arc::clone(&admission_budget),
            accounting: Arc::clone(&token_budget),
        };
        let legacy_admission = existing.map_or_else(
            || primary_admission.clone(),
            |entry| AttemptAdmission::legacy(entry, &replay, &admission_budget),
        );
        let already_charged = existing.and_then(|entry| recovered_spend.get(&entry.id));
        let worker_budget = WorkerBudget {
            place: &mut place,
            routes: &route_admission,
            primary: &primary_admission,
            legacy: &legacy_admission,
            reservations: &mut reservations,
            already_charged,
        };
        let (journal_entry_id, (result, spend)) = if let Some(entry) = existing {
            let journal_entry_id = entry.id;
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
        let result = match (result, journal_entry_id) {
            (Err(error), Some(entry_id)) => {
                Err(
                    name_failed_call(&failed_agent_calls, entry_id, current_seq, error, false)
                        .await,
                )
            }
            (result, _) => result,
        };
        if let (Some(worker), Ok(completed)) = (&held_worker_turn, &result) {
            keep_held_worker_turn(worker, completed, chrono::Utc::now());
        }
        if let Some(worker_id) = held_worker_id {
            match state
                .storage
                .reconsider_board_wakes(Some(run_id), Some(worker_id))
                .await
            {
                Ok(woken) if !woken.is_empty() => {
                    crate::workflow::resumption::resume_owed_workflow_runs(&state).await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%run_id, %worker_id, %error, "failed to reconsider board wakes after worker turn");
                }
            }
        }
        // It may have asked something just as its script returned.
        if specialist && stopped.is_cancelled() {
            crate::workflow::engine_supervision::withdraw_ended_questions(&state, run_id).await;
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
        // A prior answer may need the same ledger or worker slot.
        drop(accounting);
        drop(place);
        result
    })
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

/// Keep a failed call by the reference its error carries, so that a run the
/// failure ends can say which call it was.
async fn name_failed_call(
    failed_agent_calls: &Mutex<std::collections::HashMap<String, FailedAgentCallRef>>,
    journal_entry_id: Uuid,
    seq: u64,
    error: WorkflowHostError,
    replayed: bool,
) -> WorkflowHostError {
    let failed = FailedAgentCallRef {
        journal_entry_id,
        seq,
    };
    failed_agent_calls
        .lock()
        .await
        .insert(failed.host_reference(), failed);
    classify_agent_call_failure(error, failed.host_reference(), replayed)
}

/// Keep what a held worker's finished turn leaves for its next one.
fn keep_held_worker_turn(
    worker: &HeldWorkerTurnState,
    completed: &AgentCallResult,
    completed_at: chrono::DateTime<chrono::Utc>,
) {
    if let (Some(session_id), Some(thread_id)) = (completed.session_id, completed.thread_id) {
        *worker
            .session
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(swage_workflow::AgentSessionRef {
            session_id,
            thread_id,
        });
    }
    if let Some(served_model) = completed.served_model.as_ref() {
        *worker
            .selected_model
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(served_model.clone());
    }
    *worker
        .last_completed_at
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = completed_at;
}

/// What a finished agent call answered: its result, or the failure the
/// script first met and may have caught.
async fn replayed_agent_call(
    entry: &WorkflowJournalRecord,
    held_worker_turn: Option<&HeldWorkerTurnState>,
    failed_agent_calls: &Mutex<std::collections::HashMap<String, FailedAgentCallRef>>,
) -> Result<AgentCallResult, WorkflowHostError> {
    if is_agent_call_admission_refusal(entry) {
        return Err(WorkflowHostError::Message(
            entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded agent admission refusal".into()),
        ));
    }
    let answer = if entry.status == "failed" {
        Err(entry
            .error_message
            .clone()
            .unwrap_or_else(|| "recorded agent failure".into()))
    } else {
        entry
            .result
            .clone()
            .ok_or_else(|| "completed agent entry has no result".to_string())
            .and_then(|value| {
                serde_json::from_value::<AgentCallResult>(value).map_err(|error| error.to_string())
            })
    };
    match answer {
        Ok(completed) => {
            if let Some(worker) = held_worker_turn {
                let completed_at = entry.completed_at.unwrap_or_else(chrono::Utc::now);
                keep_held_worker_turn(worker, &completed, completed_at);
            }
            Ok(completed)
        }
        Err(error) => Err(name_failed_call(
            failed_agent_calls,
            entry.id,
            entry.seq,
            WorkflowHostError::Message(error),
            entry.status == "failed",
        )
        .await),
    }
}
