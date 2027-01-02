//! The run's journal as the gateway writes and reads it.
//!
//! Every entry is written through `AppState`'s journal methods here, which
//! broadcast each write so a live view follows the record. An agent call's
//! attempts are opened and resolved on its entry. A stored entry reaches the
//! wire through `journal_wire`, which rejects a payload outside the contract
//! rather than passing it through, and the run detail's journal carries each
//! call's provider rounds and the liveness of a worker still running. Replay
//! reads the journal by position: `recorded_call` and
//! `is_positional_journal_entry` say which row governs a call.

use serde_json::Value;
use swage_core::StorageError;
use swage_protocol::client::workflow::{
    WorkflowAgentCallResolution, WorkflowAttemptCause, WorkflowJournalEntryKind,
    WorkflowJournalResult,
};
use swage_storage::{NewWorkflowJournalIntent, Storage, WorkflowJournalRecord};
use uuid::Uuid;

use crate::{state::AppState, websocket::ServerEvent};

use super::budget::{
    AttemptAdmission, AttemptSpend, CallSpend, RecordedCallSpend, recorded_failed_call_spend,
};
use super::private_replies::RunReader;

impl AppState {
    pub(super) async fn create_workflow_journal_intent(
        &self,
        intent: NewWorkflowJournalIntent,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let entry = self.storage.create_workflow_journal_intent(intent).await?;
        if let Ok(wire) = journal_wire(entry.clone(), None) {
            let _ = self.broadcast.send(ServerEvent::WorkflowEntryStarted {
                event: swage_protocol::client::workflow::WorkflowEntryEvent {
                    run_id: entry.run_id,
                    entry: wire,
                },
            });
        }
        Ok(entry)
    }

    pub(super) async fn complete_workflow_journal_entry(
        &self,
        id: Uuid,
        result: Value,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let entry = self
            .storage
            .complete_workflow_journal_entry(id, result)
            .await?;
        self.broadcast_terminal_workflow_entry(&entry);
        Ok(entry)
    }

    /// Complete an entry as the script hears it, ahead of the answers it has
    /// yet to hear.
    pub(super) async fn complete_heard_workflow_entry(
        &self,
        id: Uuid,
        result: Value,
        unheard: Vec<u64>,
        from: u64,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let entry = self
            .storage
            .complete_heard_workflow_entry(id, result, unheard, from)
            .await?;
        self.broadcast_terminal_workflow_entry(&entry);
        Ok(entry)
    }

    pub(super) async fn create_failed_workflow_journal_entry(
        &self,
        intent: NewWorkflowJournalIntent,
        error: &str,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let entry = self
            .storage
            .create_failed_workflow_journal_entry(intent, error)
            .await?;
        self.broadcast_terminal_workflow_entry(&entry);
        Ok(entry)
    }

    pub(super) async fn fail_workflow_journal_entry(
        &self,
        id: Uuid,
        error: &str,
    ) -> Result<WorkflowJournalRecord, StorageError> {
        let entry = self.storage.fail_workflow_journal_entry(id, error).await?;
        self.broadcast_terminal_workflow_entry(&entry);
        Ok(entry)
    }

    pub(super) async fn fail_workflow_worker(
        &self,
        id: Uuid,
        error: &str,
        request: Option<Value>,
        liveness: Option<swage_workflow::WorkerLiveness>,
        spend: &CallSpend,
    ) -> Result<(), StorageError> {
        let mut metadata = serde_json::json!({});
        record_worker_spend(&mut metadata, spend);
        if let Some(liveness) = liveness {
            metadata["liveness"] = serde_json::json!(liveness);
        }
        let entry = self
            .storage
            .fail_workflow_journal_entry_with_details(id, error, request, Some(metadata))
            .await?;
        self.broadcast_terminal_workflow_entry(&entry);
        Ok(())
    }

    pub(super) fn broadcast_terminal_workflow_entry(&self, entry: &WorkflowJournalRecord) {
        if let Ok(wire) = journal_wire(entry.clone(), None) {
            let _ = self.broadcast.send(ServerEvent::WorkflowEntryCompleted {
                event: swage_protocol::client::workflow::WorkflowEntryEvent {
                    run_id: entry.run_id,
                    entry: wire,
                },
            });
        }
    }
}

/// Pre-dispatch refusals occupy a script position without admitting a worker.
pub(super) fn is_agent_call_admission_refusal(entry: &WorkflowJournalRecord) -> bool {
    entry.kind == "agent_call"
        && entry.status == "failed"
        && entry.request["admission_refused"] == Value::Bool(true)
}

/// A refusal to redispatch can be recorded on a call whose earlier attempt ran.
pub(crate) fn has_workflow_worker(entry: &WorkflowJournalRecord) -> bool {
    entry.kind == "agent_call"
        && (!is_agent_call_admission_refusal(entry) || entry.dispatch_attempts.is_some())
}

fn refused_request(mut request: Value) -> Value {
    request["admission_refused"] = Value::Bool(true);
    request
}

pub(super) async fn settle_agent_call_refusal(
    state: &AppState,
    entry: &WorkflowJournalRecord,
    error: &str,
    legacy_admission: AttemptAdmission,
) -> Result<CallSpend, String> {
    let turns = agent_call_attempt_turns(entry)?;
    interrupt_outstanding_rounds(state.storage.as_ref(), turns.into_iter().flatten())
        .await
        .map_err(|problem| problem.to_string())?;
    let spend = worker_call_spend(state.storage.as_ref(), entry, &legacy_admission).await;
    state
        .fail_workflow_worker(
            entry.id,
            error,
            Some(refused_request(entry.request.clone())),
            None,
            &spend,
        )
        .await
        .map_err(|problem| problem.to_string())?;
    Ok(spend)
}

pub(super) fn record_worker_spend(metadata: &mut Value, spend: &CallSpend) {
    metadata["failed_call_spend"] = serde_json::json!(spend.aggregate());
    metadata["attempt_spend"] = serde_json::json!(spend.attempts);
}

/// Read the usage of every turn dispatched by this call. Unresolved attempts
/// cannot have sent a request.
pub(super) async fn worker_call_spend(
    storage: &dyn Storage,
    entry: &WorkflowJournalRecord,
    legacy_admission: &AttemptAdmission,
) -> CallSpend {
    let mut spend = CallSpend::default();
    let turns = match agent_call_attempt_turns(entry) {
        Ok(turns) => turns,
        Err(error) => {
            tracing::warn!(journal_entry_id = %entry.id, %error, "could not read worker attempts for token accounting");
            spend.attempts.push(AttemptSpend {
                admission: legacy_admission.clone(),
                usage: RecordedCallSpend::from_usage(None),
            });
            return spend;
        }
    };
    let mut seen = std::collections::HashSet::new();
    for (index, turn) in turns.into_iter().enumerate() {
        let Some(turn_id) = turn.filter(|turn_id| seen.insert(*turn_id)) else {
            continue;
        };
        let admission = entry
            .dispatch_attempts
            .as_ref()
            .and_then(|attempts| attempts.get(index))
            .and_then(|attempt| attempt.get("budget_admission"))
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_else(|| legacy_admission.clone());
        let usage = match worker_turn_spend(storage, turn_id).await {
            Ok(usage) => usage,
            Err(error) => {
                tracing::warn!(%turn_id, %error, "could not read worker turn spend");
                RecordedCallSpend::from_usage(None)
            }
        };
        spend.attempts.push(AttemptSpend { admission, usage });
    }
    spend
}

pub(super) async fn worker_turn_spend(
    storage: &dyn Storage,
    turn_id: Uuid,
) -> Result<RecordedCallSpend, StorageError> {
    use swage_protocol::client::context::{ProviderAttemptOutcome, ProviderAttemptRecord};

    let rounds = storage.list_provider_rounds_by_turn(turn_id).await?;
    // Retry layers can hold usage back from a failed stream. Their snapshot
    // retains that usage and distinguishes an attempt that sent nothing.
    if let Some(snapshot) = storage.get_snapshot(turn_id).await? {
        let mut snapshot: Value = serde_json::from_str(&snapshot)
            .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
        if let Some(attempts) = snapshot.get_mut("provider_attempts") {
            let attempts: Vec<ProviderAttemptRecord> = serde_json::from_value(attempts.take())
                .map_err(|error| StorageError::QueryFailed(error.to_string()))?;
            if !attempts.is_empty() {
                let mut spend = RecordedCallSpend {
                    incomplete: rounds.iter().any(|round| {
                        !attempts
                            .iter()
                            .any(|attempt| Some(attempt.round) == usize::try_from(round.round).ok())
                    }),
                    ..RecordedCallSpend::default()
                };
                for attempt in attempts {
                    if attempt.outcome == ProviderAttemptOutcome::NotSent {
                        continue;
                    }
                    match attempt.usage {
                        Some(usage) => {
                            for count in [usage.input_tokens, usage.output_tokens] {
                                if let Some(count) = count {
                                    spend.tokens = spend.tokens.saturating_add(u64::from(count));
                                    spend.reported_usage = true;
                                } else {
                                    spend.incomplete = true;
                                }
                            }
                        }
                        None => spend.incomplete = true,
                    }
                }
                return Ok(spend);
            }
        }
    }
    let turn = storage.get_turn(turn_id).await?;
    if let Some(turn) = turn
        && let (Some(input), Some(output)) = (turn.input_tokens, turn.output_tokens)
    {
        return Ok(RecordedCallSpend::from_usage(Some(
            (input.max(0) as u64).saturating_add(output.max(0) as u64),
        )));
    }
    Ok(if rounds.is_empty() {
        RecordedCallSpend::default()
    } else {
        RecordedCallSpend::from_usage(None)
    })
}

pub(super) async fn record_agent_call_refusal(
    state: &AppState,
    run_id: Uuid,
    seq: u64,
    request: Value,
    args_hash: String,
    error: &str,
) -> Result<(), String> {
    state
        .create_failed_workflow_journal_entry(
            NewWorkflowJournalIntent {
                run_id,
                seq,
                kind: "agent_call".into(),
                args_hash,
                request: refused_request(request),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            },
            error,
        )
        .await
        .map_err(|problem| problem.to_string())?;
    Ok(())
}

/// Open one attempt of an agent call on its journal entry before its turn
/// starts: the cause the run dispatches it for, and when. The turn resolves
/// it before any provider work (`resolve_agent_call_attempt`); an attempt
/// the gateway dies between the two writes of stays in the record with its
/// cause and no resolution.
///
/// Opening also settles what the attempts it supersedes left outstanding.
/// Replay re-dispatches an unfinished call under a new turn; the attempts
/// it follows can no longer receive a provider response, so their open
/// rounds end as interrupted here, the moment that becomes true — not when
/// the new turn resolves, which a dispatcher that cannot be built never
/// reaches. Leaving them outstanding would say a request might still come
/// back when nothing can answer it.
pub(super) async fn open_agent_call_attempt(
    storage: &dyn Storage,
    journal_entry_id: Uuid,
    cause: WorkflowAttemptCause,
    budget_admission: Option<&AttemptAdmission>,
) -> Result<(), swage_core::StorageError> {
    let opened = WorkflowAgentCallResolution {
        cause,
        opened_at: chrono::Utc::now(),
        model: None,
        effort: None,
        session_id: None,
        thread_id: None,
        turn_id: None,
    };
    let mut opened = serde_json::to_value(opened)
        .map_err(|error| swage_core::StorageError::QueryFailed(error.to_string()))?;
    if let Some(admission) = budget_admission {
        opened["budget_admission"] = serde_json::json!(admission);
    }
    let superseded = storage
        .open_workflow_call_attempt(journal_entry_id, opened)
        .await?;
    let superseded: Vec<WorkflowAgentCallResolution> = superseded
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .map_err(|error| {
            swage_core::StorageError::QueryFailed(format!(
                "workflow journal entry {journal_entry_id} carries an attempt record outside \
                 WorkflowAgentCallResolution: {error}"
            ))
        })?;
    interrupt_outstanding_rounds(
        storage,
        superseded.into_iter().filter_map(|attempt| attempt.turn_id),
    )
    .await
}

/// Resolve the open attempt of an agent call with what its turn resolved.
pub(crate) async fn resolve_agent_call_attempt(
    storage: &dyn Storage,
    journal_entry_id: Uuid,
    resolution: Value,
) -> Result<(), swage_core::StorageError> {
    storage
        .resolve_workflow_call_attempt(journal_entry_id, resolution)
        .await
}

/// What a provider round nothing can answer any more came to.
pub(super) fn interrupted_round() -> Value {
    serde_json::to_value(
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Interrupted,
    )
    .expect("a round's outcome serialises")
}

/// End every round still outstanding on these turns as interrupted.
///
/// A round the interruption catches ends at the moment nothing can answer it
/// any more — the re-dispatch, or the run's own end. That moment is observed,
/// so the round carries it as its end alongside the outcome naming what kind
/// of end it was; a round left without one would read as a request that had
/// never finished at all.
pub(super) async fn interrupt_outstanding_rounds(
    storage: &dyn Storage,
    turns: impl IntoIterator<Item = Uuid>,
) -> Result<(), swage_core::StorageError> {
    let interrupted = interrupted_round();
    for turn_id in turns {
        storage
            .interrupt_outstanding_provider_rounds(turn_id, interrupted.clone())
            .await?;
    }
    Ok(())
}

/// Read the attempt column without confusing absent history with corrupt history.
/// Absence leaves a caller's existing fallback available; a present column must
/// contain complete attempt records, including when the caller needs only a flag.
pub(super) fn recorded_dispatch_attempts(
    entry: &WorkflowJournalRecord,
) -> Result<Option<Vec<WorkflowAgentCallResolution>>, String> {
    entry
        .dispatch_attempts
        .as_ref()
        .map(|attempts| {
            serde_json::from_value(attempts.clone()).map_err(|error| {
                format!(
                    "workflow journal entry {} carries an attempt record outside \
                 WorkflowAgentCallResolution: {error}",
                    entry.id
                )
            })
        })
        .transpose()
}

/// Every turn an agent-call entry dispatched, oldest attempt first.
///
/// A call the run's end interrupted and replay re-dispatched ran more than
/// one turn under the same entry. Reading only the settled result's turn
/// would hide the interrupted attempt's provider rounds, so the attempt
/// records are the source and the settled result only adds a turn they did
/// not already name.
pub(super) fn agent_call_attempt_turns(
    entry: &WorkflowJournalRecord,
) -> Result<Vec<Option<Uuid>>, String> {
    // One slot per attempt, in the record's order: an attempt opened and
    // never resolved keeps its position with no turn, so the attempts after
    // it number as the record numbers them.
    let mut turns: Vec<Option<Uuid>> = Vec::new();
    if let Some(attempts) = recorded_dispatch_attempts(entry)? {
        turns.extend(attempts.into_iter().map(|attempt| attempt.turn_id));
    }
    let settled = entry
        .result
        .as_ref()
        .and_then(|result| result.get("turn_id"))
        .and_then(|value| serde_json::from_value::<Uuid>(value.clone()).ok());
    if let Some(settled) = settled
        && !turns.contains(&Some(settled))
    {
        turns.push(Some(settled));
    }
    Ok(turns)
}

/// Project one stored provider round onto the wire contract, rejecting an
/// outcome blob that is no longer in it. `attempt` is which attempt of the
/// call ran the round, counting from 1.
pub(super) fn provider_round_wire(
    round: swage_storage::ProviderRoundRecord,
    attempt: u32,
) -> Result<swage_protocol::client::workflow::WorkflowProviderRound, String> {
    Ok(swage_protocol::client::workflow::WorkflowProviderRound {
        attempt,
        round: round.round as u32,
        started_at: round.started_at,
        completed_at: round.completed_at,
        outcome: serde_json::from_value(round.outcome).map_err(|error| {
            format!(
                "provider round {} carries an outcome outside \
                 WorkflowProviderRoundOutcome: {error}",
                round.id
            )
        })?,
    })
}

/// Only the action belongs in a run's journal. Apply this at both
/// boundaries so a more detailed stored request cannot reach observers.
pub(super) fn board_request(request: &Value) -> Value {
    serde_json::json!({"action": request["action"].as_str()})
}

/// Project a stored journal record onto the wire contract.
///
/// `provider_rounds` is the rounds this entry's turn ran where the caller
/// loaded them, and `None` where this projection does not carry them (the
/// live entry event). An out-of-contract stored payload is rejected here
/// rather than passed through: the record and the contract it broke are both
/// named, because a blob that no longer parses is a bug to fix, not a shape
/// to tolerate.
pub(super) fn journal_wire(
    mut entry: WorkflowJournalRecord,
    provider_rounds: Option<Vec<swage_protocol::client::workflow::WorkflowProviderRound>>,
) -> Result<swage_protocol::client::workflow::WorkflowJournalEntry, String> {
    use swage_protocol::client::workflow::{
        WorkflowAgentCallDetail, WorkflowAgentCallDispatch, WorkflowCallUsage,
        WorkflowEffectDetail, WorkflowJournalEntry, WorkflowJournalEntryKind,
        WorkflowJournalEntryStatus, WorkflowUsageUnavailableReason, WorkflowWorkerTermination,
    };
    let kind = match entry.kind.as_str() {
        "agent_call" => WorkflowJournalEntryKind::AgentCall,
        "worker_placement" => WorkflowJournalEntryKind::WorkerPlacement,
        "effect" => WorkflowJournalEntryKind::Effect,
        "log" => WorkflowJournalEntryKind::Log,
        "phase" => WorkflowJournalEntryKind::Phase,
        "workflow_call" => WorkflowJournalEntryKind::WorkflowCall,
        "timer" => WorkflowJournalEntryKind::Timer,
        "event" => WorkflowJournalEntryKind::Event,
        "await_event" => WorkflowJournalEntryKind::AwaitEvent,
        "gate" => WorkflowJournalEntryKind::Gate,
        "hold" => WorkflowJournalEntryKind::Hold,
        "budget" => WorkflowJournalEntryKind::Budget,
        "terminal_budget" => WorkflowJournalEntryKind::TerminalBudget,
        "captured_sources" => WorkflowJournalEntryKind::CapturedSources,
        "wind_down" => WorkflowJournalEntryKind::WindDown,
        "worker" => WorkflowJournalEntryKind::Worker,
        "board" => {
            entry.request = board_request(&entry.request);
            WorkflowJournalEntryKind::Board
        }
        other => return Err(format!("unknown workflow entry kind: {other}")),
    };
    // The termination record is the authority on how the entry ended; the
    // stored status stays `failed` for a cut-short worker so replay keeps
    // treating it as terminal.
    let termination = match entry.termination.as_ref() {
        Some(termination) => serde_json::from_value::<WorkflowWorkerTermination>(
            termination.clone(),
        )
        .map_err(|error| {
            format!(
                "workflow journal entry {} carries a termination record outside \
                         WorkflowWorkerTermination: {error}",
                entry.id
            )
        })?,
        None => match entry.status.as_str() {
            "started" => WorkflowWorkerTermination::Outstanding,
            "completed" => WorkflowWorkerTermination::Settled,
            "failed" => WorkflowWorkerTermination::Failed {
                message: entry.error_message.clone().unwrap_or_default(),
            },
            other => return Err(format!("unknown workflow entry status: {other}")),
        },
    };
    let status = match (&termination, entry.status.as_str()) {
        (WorkflowWorkerTermination::CutShort { .. }, _) => WorkflowJournalEntryStatus::CutShort,
        (_, "started") => WorkflowJournalEntryStatus::Started,
        (_, "completed") => WorkflowJournalEntryStatus::Completed,
        (_, "failed") => WorkflowJournalEntryStatus::Failed,
        (_, other) => return Err(format!("unknown workflow entry status: {other}")),
    };
    let has_worker = has_workflow_worker(&entry);
    let worker_termination = if is_agent_call_admission_refusal(&entry) {
        WorkflowWorkerTermination::Unsettled
    } else {
        termination
    };
    let attempts = if has_worker {
        recorded_dispatch_attempts(&entry)?
    } else {
        None
    };
    let stored_result = entry.result.as_ref();
    let result = stored_result.and_then(|stored| {
        journal_result_from_storage(kind, stored)
            .map_err(|error| {
                tracing::warn!(
                    entry_id = %entry.id,
                    entry_kind = %entry.kind,
                    %error,
                    "excluding invalid workflow journal result from client projection"
                );
            })
            .ok()
    });
    let liveness = entry
        .terminal_metadata
        .as_ref()
        .and_then(|metadata| metadata.get("liveness"))
        .cloned()
        .map(serde_json::from_value::<swage_workflow::WorkerLiveness>)
        .transpose()
        .map_err(|error| error.to_string())?
        .map(workflow_worker_liveness_wire)
        .transpose()?;
    let agent_call = if has_worker {
        let agent_result = result.as_ref().and_then(|result| match result {
            WorkflowJournalResult::AgentCall {
                session_id,
                thread_id,
                turn_id,
                served_model,
                ..
            } => Some((session_id, thread_id, turn_id, served_model)),
            _ => None,
        });
        // What answered is read from the settled result alone: a call that
        // never settled has no model that answered it.
        let served_family = result.as_ref().and_then(|result| match result {
            WorkflowJournalResult::AgentCall { served_family, .. } => served_family.clone(),
            _ => None,
        });
        let usage = match status {
            WorkflowJournalEntryStatus::Completed => stored_result
                .and_then(|result| result.get("usage"))
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    format!(
                        "workflow journal entry {} carries a usage record outside WorkflowCallUsage: {error}",
                        entry.id
                    )
                })?,
            WorkflowJournalEntryStatus::Failed | WorkflowJournalEntryStatus::CutShort => {
                recorded_failed_call_spend(&entry).and_then(|spend| {
                    (spend.reported_usage || !spend.incomplete).then_some(
                        WorkflowCallUsage::RecordedSpend {
                            tokens: spend.tokens,
                            incomplete: spend.incomplete,
                        },
                    )
                })
            }
            WorkflowJournalEntryStatus::Started => None,
        }
        .unwrap_or(WorkflowCallUsage::Unavailable {
            reason: WorkflowUsageUnavailableReason::CallDidNotSettle,
        });
        let mut dispatch = entry
            .dispatch
            .as_ref()
            .map(|dispatch| {
                serde_json::from_value::<WorkflowAgentCallDispatch>(dispatch.clone()).map_err(
                    |error| {
                        format!(
                            "workflow journal entry {} carries a dispatch record outside \
                             WorkflowAgentCallDispatch: {error}",
                            entry.id
                        )
                    },
                )
            })
            .transpose()?;
        if let (Some(dispatch), Some(attempts)) = (dispatch.as_mut(), attempts) {
            dispatch.attempts = attempts;
        }
        // The last attempt is the one that ran to the entry's own ending;
        // the earlier ones are the interrupted attempts it followed.
        let resolved = dispatch
            .as_ref()
            .and_then(|dispatch| dispatch.attempts.last());
        Some(WorkflowAgentCallDetail {
            waiting_for_permission: None,
            agent_definition_id: entry
                .request
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string),
            session_id: stored_result
                .and_then(|result| result.get("session_id"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .or(agent_result
                    .and_then(|(session_id, _, _, _)| *session_id)
                    .or(resolved.and_then(|resolution| resolution.session_id))),
            thread_id: stored_result
                .and_then(|result| result.get("thread_id"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .or(agent_result
                    .and_then(|(_, thread_id, _, _)| *thread_id)
                    .or(resolved.and_then(|resolution| resolution.thread_id))),
            turn_id: stored_result
                .and_then(|result| result.get("turn_id"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .or(agent_result
                    .and_then(|(_, _, turn_id, _)| *turn_id)
                    .or(resolved.and_then(|resolution| resolution.turn_id))),
            liveness,
            served_model: stored_result
                .and_then(|result| result.get("served_model"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(agent_result.and_then(|(_, _, _, served_model)| (*served_model).clone())),
            served_family,
            worktree: result.as_ref().and_then(|result| match result {
                WorkflowJournalResult::AgentCall { worktree, .. } => worktree.clone(),
                _ => None,
            }),
            provider_route: result.as_ref().and_then(|result| match result {
                WorkflowJournalResult::AgentCall { provider_route, .. } => provider_route.clone(),
                _ => None,
            }),
            usage,
            termination: worker_termination,
            dispatch,
            provider_rounds,
        })
    } else {
        None
    };
    let effect = entry
        .idempotency_key
        .map(|idempotency_key| WorkflowEffectDetail {
            effect_kind: entry.effect_kind.unwrap_or_default(),
            target_kind: entry.target_kind.unwrap_or_default(),
            idempotency_key,
        });
    let label = entry
        .request
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(WorkflowJournalEntry {
        id: entry.id,
        seq: entry.seq,
        completed_order: entry.completed_order,
        kind,
        status,
        label,
        request: entry.request,
        result,
        private_exchange: None,
        error_message: entry.error_message,
        agent_call,
        effect,
        started_at: entry.started_at,
        completed_at: entry.completed_at,
    })
}

fn workflow_worker_liveness_wire(
    liveness: swage_workflow::WorkerLiveness,
) -> Result<swage_protocol::client::workflow::WorkflowWorkerLiveness, String> {
    Ok(swage_protocol::client::workflow::WorkflowWorkerLiveness {
        started_at: liveness
            .started_at
            .parse()
            .map_err(|error| format!("invalid workflow worker start timestamp: {error}"))?,
        first_evidence_at: liveness
            .first_evidence_at
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|error| format!("invalid workflow worker evidence timestamp: {error}"))?,
    })
}

pub(super) fn journal_result_from_storage(
    kind: WorkflowJournalEntryKind,
    stored: &Value,
) -> Result<WorkflowJournalResult, String> {
    let stored_tag = stored.get("kind").and_then(Value::as_str);
    if kind != WorkflowJournalEntryKind::WorkflowCall
        && let Some(tag) = stored_tag
        && is_journal_result_tag(tag)
        && !journal_result_tag_matches_kind(kind, tag)
    {
        return Err(format!(
            "stored workflow journal result tag {tag:?} does not match entry kind {kind:?}"
        ));
    }

    let tagged_object = |tag: &str| {
        let mut object = stored
            .as_object()
            .cloned()
            .ok_or_else(|| "workflow journal result is not an object".to_string())?;
        object.insert("kind".into(), Value::String(tag.into()));
        Ok::<_, String>(Value::Object(object))
    };
    let event_object = |tag: &str| {
        let mut object = stored
            .as_object()
            .cloned()
            .ok_or_else(|| "workflow journal result is not an object".to_string())?;
        let event_kind = object
            .remove("kind")
            .ok_or_else(|| "workflow journal event result has no kind".to_string())?;
        object.insert("event_kind".into(), event_kind);
        object.insert("kind".into(), Value::String(tag.into()));
        Ok::<_, String>(Value::Object(object))
    };

    let tagged = match kind {
        WorkflowJournalEntryKind::AgentCall => tagged_object("agent_call")?,
        WorkflowJournalEntryKind::WorkerPlacement if stored.get("paths").is_some() => {
            tagged_object("worker_placement_list")?
        }
        WorkflowJournalEntryKind::WorkerPlacement => tagged_object("worker_placement")?,
        WorkflowJournalEntryKind::Worker if stored.get("creation").is_some() => {
            tagged_object("worker_open")?
        }
        WorkflowJournalEntryKind::Worker if stored.get("closed_by").is_some() => {
            tagged_object("worker_close")?
        }
        WorkflowJournalEntryKind::Worker => tagged_object("worker_staleness")?,
        WorkflowJournalEntryKind::Effect => tagged_object("effect")?,
        WorkflowJournalEntryKind::Log => serde_json::json!({"kind": "log"}),
        WorkflowJournalEntryKind::Phase => serde_json::json!({"kind": "phase"}),
        WorkflowJournalEntryKind::WorkflowCall => {
            serde_json::json!({"kind": "workflow_call", "output": stored})
        }
        WorkflowJournalEntryKind::Timer => tagged_object("timer")?,
        WorkflowJournalEntryKind::Event if stored.get("delivered").is_some() => {
            tagged_object("event_delivery")?
        }
        WorkflowJournalEntryKind::Event => event_object("event")?,
        WorkflowJournalEntryKind::AwaitEvent => event_object("await_event")?,
        WorkflowJournalEntryKind::Gate => tagged_object("gate")?,
        WorkflowJournalEntryKind::Budget => tagged_object("budget")?,
        WorkflowJournalEntryKind::TerminalBudget => tagged_object("terminal_budget")?,
        WorkflowJournalEntryKind::Hold => tagged_object("hold")?,
        WorkflowJournalEntryKind::CapturedSources => tagged_object("captured_sources")?,
        WorkflowJournalEntryKind::WindDown => tagged_object("wind_down")?,
        WorkflowJournalEntryKind::Board => tagged_object("board")?,
    };

    serde_json::from_value(tagged)
        .map_err(|error| format!("invalid workflow journal result: {error}"))
}

fn is_journal_result_tag(tag: &str) -> bool {
    matches!(
        tag,
        "agent_call"
            | "worker_placement"
            | "worker_placement_list"
            | "worker_open"
            | "worker_close"
            | "worker_staleness"
            | "effect"
            | "log"
            | "phase"
            | "workflow_call"
            | "timer"
            | "event"
            | "event_delivery"
            | "await_event"
            | "gate"
            | "budget"
            | "terminal_budget"
            | "hold"
            | "captured_sources"
            | "wind_down"
            | "board"
    )
}

fn journal_result_tag_matches_kind(kind: WorkflowJournalEntryKind, tag: &str) -> bool {
    matches!(
        (kind, tag),
        (WorkflowJournalEntryKind::AgentCall, "agent_call")
            | (
                WorkflowJournalEntryKind::WorkerPlacement,
                "worker_placement" | "worker_placement_list"
            )
            | (
                WorkflowJournalEntryKind::Worker,
                "worker_open" | "worker_close" | "worker_staleness"
            )
            | (WorkflowJournalEntryKind::Effect, "effect")
            | (WorkflowJournalEntryKind::Log, "log")
            | (WorkflowJournalEntryKind::Phase, "phase")
            | (WorkflowJournalEntryKind::WorkflowCall, "workflow_call")
            | (WorkflowJournalEntryKind::Timer, "timer")
            | (WorkflowJournalEntryKind::Event, "event" | "event_delivery")
            | (WorkflowJournalEntryKind::AwaitEvent, "await_event")
            | (WorkflowJournalEntryKind::Gate, "gate")
            | (WorkflowJournalEntryKind::Budget, "budget")
            | (WorkflowJournalEntryKind::TerminalBudget, "terminal_budget")
            | (WorkflowJournalEntryKind::Hold, "hold")
            | (
                WorkflowJournalEntryKind::CapturedSources,
                "captured_sources"
            )
            | (WorkflowJournalEntryKind::WindDown, "wind_down")
            | (WorkflowJournalEntryKind::Board, "board")
    )
}

/// A child workflow that one of the script's specialists began.
pub(super) fn is_specialist_child(entry: &WorkflowJournalRecord) -> bool {
    entry.kind == "workflow_call" && !entry.request["specialist_request"].is_null()
}

pub(super) fn is_positional_journal_entry(entry: &WorkflowJournalRecord) -> bool {
    entry.kind != "terminal_budget"
}

/// Entries are ordered by sequence. A queued call may have no row yet when a
/// later parallel command records its outcome.
pub(super) fn journal_entry_at(
    replay: &[WorkflowJournalRecord],
    seq: u64,
) -> Option<&WorkflowJournalRecord> {
    replay
        .binary_search_by_key(&seq, |entry| entry.seq)
        .ok()
        .map(|index| &replay[index])
}

/// The journal row that governs a call at `seq`, if this call has one.
///
/// A call rejected before journalling consumes no sequence number, so the row
/// at its slot may belong to a later command. Only a row with the call's own
/// kind and arguments can replay it.
pub(super) fn recorded_call<'a>(
    replay: &'a [WorkflowJournalRecord],
    seq: u64,
    kind: &str,
    args_hash: &str,
) -> Option<&'a WorkflowJournalRecord> {
    journal_entry_at(replay, seq).filter(|entry| entry.kind == kind && entry.args_hash == args_hash)
}

async fn reconcile_workflow_worker_liveness(
    state: &AppState,
    run_id: Uuid,
    entries: &mut [WorkflowJournalRecord],
    live_workers: &std::collections::HashMap<Uuid, swage_workflow::WorkerLiveness>,
) -> Result<(), StorageError> {
    let lacks_live_or_durable_liveness = |entry: &WorkflowJournalRecord| {
        entry.kind == "agent_call"
            && entry.status == "started"
            && entry
                .terminal_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("liveness"))
                .is_none()
            && !live_workers.contains_key(&entry.id)
    };
    if !entries.iter().any(lacks_live_or_durable_liveness) {
        return Ok(());
    }

    let refreshed = state.storage.list_workflow_journal(run_id).await?;
    let refreshed = refreshed
        .into_iter()
        .map(|entry| (entry.id, entry))
        .collect::<std::collections::HashMap<_, _>>();
    for entry in entries
        .iter_mut()
        .filter(|entry| lacks_live_or_durable_liveness(entry))
    {
        if let Some(refreshed) = refreshed.get(&entry.id) {
            *entry = refreshed.clone();
        }
    }
    Ok(())
}

async fn journal_with_rounds(
    state: &AppState,
    entries: Vec<WorkflowJournalRecord>,
) -> Result<Vec<swage_protocol::client::workflow::WorkflowJournalEntry>, String> {
    let mut journal = Vec::with_capacity(entries.len());
    for entry in entries {
        let rounds = match has_workflow_worker(&entry) {
            true => {
                // An entry with no attempt turns resolved nothing and so ran
                // no rounds.
                let turns = agent_call_attempt_turns(&entry).map_err(|error| error.to_string())?;
                let mut rounds = Vec::new();
                for (index, turn_id) in turns.into_iter().enumerate() {
                    let attempt = index as u32 + 1;
                    let Some(turn_id) = turn_id else {
                        continue;
                    };
                    for round in state
                        .storage
                        .list_provider_rounds_by_turn(turn_id)
                        .await
                        .map_err(|error| error.to_string())?
                    {
                        rounds.push(
                            provider_round_wire(round, attempt)
                                .map_err(|error| error.to_string())?,
                        );
                    }
                }
                Some(rounds)
            }
            false => None,
        };
        journal.push(journal_wire(entry, rounds).map_err(|error| error.to_string())?);
    }
    Ok(journal)
}

pub(crate) async fn journal_with_live_workers(
    state: &AppState,
    run_id: Uuid,
    mut entries: Vec<WorkflowJournalRecord>,
    include_provider_rounds: bool,
    reader: RunReader,
) -> Result<Vec<swage_protocol::client::workflow::WorkflowJournalEntry>, String> {
    let live_workers = state
        .active_workflow_workers
        .lock()
        .expect("workflow worker liveness")
        .clone();
    reconcile_workflow_worker_liveness(state, run_id, &mut entries, &live_workers)
        .await
        .map_err(|error| error.to_string())?;
    let mut journal = if include_provider_rounds {
        journal_with_rounds(state, entries).await?
    } else {
        entries
            .into_iter()
            .map(|entry| journal_wire(entry, None))
            .collect::<Result<Vec<_>, _>>()?
    };
    for entry in &mut journal {
        if entry.status == swage_protocol::client::workflow::WorkflowJournalEntryStatus::Started
            && let Some(call) = entry.agent_call.as_mut()
            && let (Some(session), Some(turn)) = (call.session_id, call.turn_id)
            && super::worker_answers::pending(state.storage.as_ref(), session, turn).await?
        {
            call.waiting_for_permission = Some(true);
        }
        if let Some(liveness) = live_workers.get(&entry.id)
            && let Some(agent_call) = entry.agent_call.as_mut()
        {
            agent_call.liveness = Some(workflow_worker_liveness_wire(liveness.clone())?);
        }
    }
    super::private_replies::keep_from(state, run_id, reader, &mut journal)
        .await
        .map_err(|error| error.to_string())?;
    Ok(journal)
}

#[cfg(test)]
mod tests;
