//! Token budgets and route admission.
//!
//! A run's budget is one ledger for the run and one for each provider
//! route it splits out. Admission reserves an estimate before a call and
//! settlement replaces it with what the call spent; a closing reserve is
//! held back for the calls after wind-down. A resumed run rebuilds its
//! ledgers from the journal, and every run ends with a terminal budget
//! entry.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_protocol::client::workflow::{
    WorkflowBudget, WorkflowBudgetLedger, WorkflowCallUsage, WorkflowJournalResult,
    WorkflowRouteBudget,
};
use swage_storage::{NewWorkflowJournalIntent, WorkflowJournalRecord};
use swage_workflow::{AgentCallRequest, WorkflowHostError, journal_args_hash};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

#[derive(Clone, Default)]
pub(super) struct TokenBudgetState {
    pub(super) spent: u64,
    pub(super) working_reserved: u64,
    pub(super) closing_reserved: u64,
    pub(super) closing_limit: Option<u64>,
    // A replayed started working call can settle before the replay cursor
    // reaches the recorded wind-down transition. Its actual spend was not in
    // the transition's recorded reading, so carry it forward until the
    // closing limit is reconstructed (or add it directly if already latched).
    pub(super) replayed_working_credit: u64,
    /// Calls whose spend the record could not vouch for. Their tokens are
    /// missing from `spent`, so a non-zero count is what tells a budget
    /// reading that is complete from one that merely looks it.
    pub(super) usage_unavailable_calls: u32,
}

impl TokenBudgetState {
    pub(super) fn remaining(&self, limit: Option<u64>, closing_limit: Option<u64>) -> Option<u64> {
        limit
            .filter(|_| self.usage_unavailable_calls == 0)
            .map(|limit| closing_limit.unwrap_or(limit).saturating_sub(self.spent))
    }

    pub(super) fn note_unavailable_usage(&mut self) {
        self.usage_unavailable_calls = self.usage_unavailable_calls.saturating_add(1);
    }

    pub(super) fn credit_working_spend(&mut self, spent: u64, replaying: bool) {
        if let Some(limit) = self.closing_limit.as_mut() {
            *limit = limit.saturating_add(spent);
        } else if replaying {
            self.replayed_working_credit = self.replayed_working_credit.saturating_add(spent);
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct RouteTokenBudgetState {
    pub(super) default: TokenBudgetState,
    pub(super) ledgers: std::collections::BTreeMap<String, TokenBudgetState>,
}

#[derive(Default)]
pub(super) struct LiveBudgetReading {
    pub(super) spent: u64,
    pub(super) remaining: Option<u64>,
}

impl RouteTokenBudgetState {
    pub(super) fn ledger_mut(&mut self, route: &str) -> &mut TokenBudgetState {
        self.ledgers.entry(route.to_string()).or_default()
    }

    /// What a script's synchronous `budget.spent()` and `budget.remaining()`
    /// read. `spent` adds every ledger's settled spend, routed calls
    /// included, since spend is a fact about the run. `remaining` is the
    /// fallback ledger's alone, the same figure `budgetSnapshot().remaining`
    /// reports: route ceilings are separate allowances and are never summed,
    /// so a route's headroom is read from that route's own entry in
    /// `budgetSnapshot().per_route`.
    pub(super) fn live_reading(&self, budget: &WorkflowBudget) -> LiveBudgetReading {
        let spent = budget
            .per_route
            .keys()
            .filter_map(|route| self.ledgers.get(route))
            .fold(self.default.spent, |spent, ledger| {
                spent.saturating_add(ledger.spent)
            });
        let remaining = self
            .default
            .remaining(budget.max_total_tokens, self.default.closing_limit);
        LiveBudgetReading { spent, remaining }
    }
}

pub(super) fn wind_down_reading(route: Option<&str>, spent: u64, reserve: u64) -> Value {
    let ledger = match route {
        Some(route) => WorkflowBudgetLedger::ProviderRoute {
            provider_route: route.into(),
        },
        None => WorkflowBudgetLedger::Fallback,
    };
    serde_json::to_value(WorkflowJournalResult::WindDown {
        ledger,
        spent,
        remaining: 0,
        working_remaining: 0,
        closing_remaining: reserve,
        closing_limit: route.map(|_| spent.saturating_add(reserve)),
        winding_down: true,
    })
    .expect("wind-down reading serialises")
}

impl std::ops::Deref for RouteTokenBudgetState {
    type Target = TokenBudgetState;

    fn deref(&self) -> &Self::Target {
        &self.default
    }
}

impl std::ops::DerefMut for RouteTokenBudgetState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.default
    }
}

fn route_budget(budget: &WorkflowBudget, route: &str) -> WorkflowRouteBudget {
    budget
        .per_route
        .get(route)
        .cloned()
        .unwrap_or(WorkflowRouteBudget {
            max_total_tokens: budget.max_total_tokens,
            reserved_closing_tokens: budget.reserved_closing_tokens,
        })
}

pub(super) fn route_is_exhausted(
    accounting: &TokenBudgetState,
    budget: &WorkflowRouteBudget,
) -> bool {
    let Some(limit) = budget.max_total_tokens else {
        return false;
    };
    match accounting.closing_limit {
        Some(closing_limit) => accounting.spent >= closing_limit,
        None => {
            accounting.spent >= limit.saturating_sub(budget.reserved_closing_tokens.unwrap_or(0))
        }
    }
}

#[derive(Clone)]
pub(super) struct RouteAdmission {
    pub(super) budget: Arc<WorkflowBudget>,
    pub(super) accounting: Arc<Mutex<RouteTokenBudgetState>>,
}

impl RouteAdmission {
    pub(super) async fn admit(&self, route: Option<&str>) -> Result<(), WorkflowHostError> {
        let mut accounting = self.accounting.lock().await;
        let explicit = route.and_then(|route| {
            self.budget
                .per_route
                .get(route)
                .map(|budget| (route, budget))
        });
        let fallback = WorkflowRouteBudget {
            max_total_tokens: self.budget.max_total_tokens,
            reserved_closing_tokens: self.budget.reserved_closing_tokens,
        };
        let (ledger, budget) = match explicit {
            Some((route, budget)) => (accounting.ledger_mut(route), budget),
            None => (&mut accounting.default, &fallback),
        };
        if (explicit.is_some() || budget.max_total_tokens.is_some())
            && ledger.usage_unavailable_calls > 0
        {
            Err(WorkflowHostError::Message(format!(
                "BudgetUsageUnavailableError: token usage unavailable for {} call(s)",
                ledger.usage_unavailable_calls
            )))
        } else if route_is_exhausted(ledger, budget) {
            Err(WorkflowHostError::Message(
                "BudgetExceededError: token limit reached".into(),
            ))
        } else {
            Ok(())
        }
    }
}

pub(super) fn route_was_winding_down_before(
    journal: &[WorkflowJournalRecord],
    sequence: u64,
    route: &str,
) -> bool {
    journal.iter().any(|entry| {
        entry.seq < sequence
            && entry.kind == "wind_down"
            && entry.status == "completed"
            && entry.request.get("provider_route").and_then(Value::as_str) == Some(route)
    })
}

fn budget_reading(accounting: &TokenBudgetState, budget: &WorkflowRouteBudget) -> Value {
    let spent = accounting.spent;
    let usage_complete = accounting.usage_unavailable_calls == 0;
    serde_json::json!({
        "spent": spent,
        "remaining": usage_complete.then(|| budget.max_total_tokens.map(|limit| limit.saturating_sub(spent))).flatten(),
        "closing_remaining": usage_complete.then(|| closing_partition_remaining(
            budget.max_total_tokens,
            budget.reserved_closing_tokens,
            accounting.closing_limit,
            spent,
        )).flatten(),
        "usage_unavailable_calls": accounting.usage_unavailable_calls,
    })
}

pub(super) fn closing_partition_remaining(
    max_total_tokens: Option<u64>,
    reserved_closing_tokens: Option<u64>,
    closing_limit: Option<u64>,
    spent: u64,
) -> Option<u64> {
    reserved_closing_tokens.map(|reserve| {
        closing_limit
            .map(|limit| limit.saturating_sub(spent))
            .unwrap_or_else(|| {
                reserve.min(
                    max_total_tokens
                        .map(|limit| limit.saturating_sub(spent))
                        .unwrap_or(0),
                )
            })
    })
}

pub(super) fn terminal_budget_reading(
    accounting: &RouteTokenBudgetState,
    budget: &WorkflowBudget,
) -> Value {
    let mut ledgers = accounting.ledgers.clone();
    for route in budget.per_route.keys() {
        ledgers.entry(route.clone()).or_default();
    }
    let per_route = ledgers
        .iter()
        .map(|(route, ledger)| {
            (
                route.clone(),
                budget_reading(ledger, &route_budget(budget, route)),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let spent = accounting.default.spent;
    let usage_complete = accounting.default.usage_unavailable_calls == 0;
    serde_json::json!({
        "spent": spent,
        "remaining": usage_complete.then(|| budget.max_total_tokens.map(|limit| limit.saturating_sub(spent))).flatten(),
        "closing_remaining": usage_complete.then(|| closing_partition_remaining(
                budget.max_total_tokens,
                budget.reserved_closing_tokens,
                accounting.default.closing_limit,
                spent,
            )).flatten(),
        "usage_unavailable_calls": accounting.default.usage_unavailable_calls,
        "per_route": per_route,
    })
}

pub(super) const TERMINAL_BUDGET_SEQUENCE: u64 = i64::MAX as u64;

const TERMINAL_BUDGET_WRITE_ATTEMPTS: usize = 3;

async fn complete_terminal_budget_entry(
    state: &AppState,
    entry_id: Uuid,
    reading: Value,
) -> Result<(), String> {
    let mut last_error = None;
    for _ in 0..TERMINAL_BUDGET_WRITE_ATTEMPTS {
        match state
            .complete_workflow_journal_entry(entry_id, reading.clone())
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    let error = last_error.expect("the bounded retry loop always attempts a write");
    state
        .fail_workflow_journal_entry(entry_id, &error)
        .await
        .map_err(|failure| {
            format!("{error}; could not mark terminal budget entry failed: {failure}")
        })?;
    Err(error)
}

pub(super) async fn record_terminal_budget(
    state: &AppState,
    run_id: Uuid,
    budget: &WorkflowBudget,
    accounting: &Mutex<RouteTokenBudgetState>,
    replayed_through: u64,
) -> Result<(), String> {
    let request = serde_json::json!({ "budget": "terminal" });
    let args_hash = journal_args_hash(&request);
    let journal = state
        .storage
        .list_workflow_journal(run_id)
        .await
        .map_err(|error| error.to_string())?;
    let reading = async {
        let mut accounting = accounting.lock().await.clone();
        let wind_down_seq = fallback_wind_down_seq(&journal, budget);
        // A cut-short worker is settled by the run, outside the live
        // command loop. Replay has already charged earlier settlements.
        for entry in &journal {
            if entry
                .completed_order
                .is_some_and(|order| order > replayed_through)
                && worker_was_cut_short(entry)
                && journal_entry_uses_fallback_budget(entry, budget)
                && let Some(spend) = recorded_failed_call_spend(entry)
            {
                spend.record(&mut accounting.default);
                if wind_down_seq.is_some_and(|seq| entry.seq < seq) {
                    accounting.default.credit_working_spend(spend.tokens, false);
                }
            }
        }
        terminal_budget_reading(&accounting, budget)
    };
    if let Some(entry) = journal.iter().find(|entry| entry.kind == "terminal_budget") {
        if entry.args_hash != args_hash {
            return Err("NondeterministicReplayError".into());
        }
        return match entry.status.as_str() {
            "completed" => entry
                .result
                .as_ref()
                .map(|_| ())
                .ok_or_else(|| "completed terminal budget entry has no result".into()),
            "failed" => Err(entry
                .error_message
                .clone()
                .unwrap_or_else(|| "recorded terminal budget failure".into())),
            "started" => {
                let reading = reading.await;
                complete_terminal_budget_entry(state, entry.id, reading).await
            }
            other => Err(format!("unknown terminal budget entry status: {other}")),
        };
    }

    // Reserve the largest SQLite-safe value for this out-of-band terminal
    // audit record so a recovered incomplete run can continue its script
    // sequence without colliding with the already-recorded balance.
    let seq = TERMINAL_BUDGET_SEQUENCE;
    let reading = reading.await;
    let intent = state
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq,
            kind: "terminal_budget".into(),
            args_hash,
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .map_err(|error| error.to_string())?;
    complete_terminal_budget_entry(state, intent.id, reading).await
}

pub(super) fn journal_entry_uses_fallback_budget(
    entry: &WorkflowJournalRecord,
    budget: &WorkflowBudget,
) -> bool {
    journal_entry_provider_route(entry).is_none_or(|route| !budget.per_route.contains_key(route))
}

/// Known spend can coexist with unknown usage when more than one attempt ran.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(super) struct FailedCallSpend {
    pub(super) tokens: u64,
    pub(super) incomplete: bool,
    // A provider can report zero tokens. An empty record also sums to zero.
    #[serde(default)]
    pub(super) reported_usage: bool,
}

impl FailedCallSpend {
    pub(super) fn from_usage(known: Option<u64>) -> Self {
        Self {
            tokens: known.unwrap_or(0),
            incomplete: known.is_none(),
            reported_usage: known.is_some(),
        }
    }

    pub(super) fn record(self, ledger: &mut TokenBudgetState) {
        ledger.spent = ledger.spent.saturating_add(self.tokens);
        if self.incomplete {
            ledger.note_unavailable_usage();
        }
    }
}

fn worker_was_cut_short(entry: &WorkflowJournalRecord) -> bool {
    entry.kind == "agent_call"
        && entry
            .termination
            .as_ref()
            .is_some_and(|termination| termination["termination"] == "cut_short")
}

pub(super) fn recorded_failed_call_spend(entry: &WorkflowJournalRecord) -> Option<FailedCallSpend> {
    entry
        .terminal_metadata
        .as_ref()
        .and_then(|metadata| metadata.get("failed_call_spend"))
        .and_then(|spend| serde_json::from_value(spend.clone()).ok())
}

fn journal_entry_provider_route(entry: &WorkflowJournalRecord) -> Option<&str> {
    let result = entry.result.as_ref();
    let ledger = result
        .and_then(|result| result.get("ledger"))
        .and_then(|ledger| WorkflowBudgetLedger::deserialize(ledger).ok());
    if matches!(ledger, Some(WorkflowBudgetLedger::Fallback)) {
        return None;
    }
    result
        .and_then(|result| result.get("provider_route"))
        .and_then(Value::as_str)
        .or_else(|| entry.request.get("provider_route").and_then(Value::as_str))
}

fn journal_result_known_usage(result: &Value) -> Option<u64> {
    result
        .get("usage")
        .and_then(|usage| serde_json::from_value::<WorkflowCallUsage>(usage.clone()).ok())
        .and_then(|usage| usage.known_total())
}

/// Rebuild the top-level balance at a journal position, including spend from
/// calls that failed after asking a provider.
pub(super) fn fallback_agent_usage_before(
    replay: &[WorkflowJournalRecord],
    transition_seq: u64,
    budget: &WorkflowBudget,
) -> (u64, u32) {
    let mut ledger = TokenBudgetState::default();
    for entry in replay
        .iter()
        .filter(|entry| entry.seq < transition_seq && entry.kind == "agent_call")
    {
        match (entry.status.as_str(), entry.result.as_ref()) {
            ("failed", _) if journal_entry_uses_fallback_budget(entry, budget) => {
                recorded_failed_call_spend(entry)
                    .unwrap_or_default()
                    .record(&mut ledger);
            }
            ("completed", Some(result)) if journal_entry_uses_fallback_budget(entry, budget) => {
                if let Some(spent) = journal_result_known_usage(result) {
                    ledger.spent = ledger.spent.saturating_add(spent);
                } else {
                    ledger.note_unavailable_usage();
                }
            }
            _ => {}
        }
    }
    (ledger.spent, ledger.usage_unavailable_calls)
}

#[cfg(test)]
fn fallback_spent_from_journal(journal: &[WorkflowJournalRecord], budget: &WorkflowBudget) -> u64 {
    fallback_agent_usage_before(journal, u64::MAX, budget).0
}

fn routed_working_tokens_settled_after(
    journal: &[WorkflowJournalRecord],
    transition: &WorkflowJournalRecord,
    route: &str,
) -> u64 {
    let Some(transition_order) = transition.completed_order else {
        return 0;
    };
    journal
        .iter()
        .filter(|entry| {
            entry.kind == "agent_call"
                && entry.status == "completed"
                && entry.seq < transition.seq
                && entry
                    .completed_order
                    .is_some_and(|order| order > transition_order)
                && journal_entry_provider_route(entry) == Some(route)
        })
        .filter_map(|entry| entry.result.as_ref())
        .filter_map(journal_result_known_usage)
        .fold(0_u64, u64::saturating_add)
}

pub(super) fn terminal_budget_accounting_from_journal(
    journal: &[WorkflowJournalRecord],
    budget: &WorkflowBudget,
) -> RouteTokenBudgetState {
    let mut accounting = RouteTokenBudgetState::default();
    for entry in journal.iter().filter(|entry| entry.kind == "agent_call") {
        if entry.status == "failed" && journal_entry_uses_fallback_budget(entry, budget) {
            recorded_failed_call_spend(entry)
                .unwrap_or_default()
                .record(&mut accounting.default);
        }
        if entry.status != "completed" {
            continue;
        }
        let known_usage = entry.result.as_ref().and_then(journal_result_known_usage);
        let ledger = match journal_entry_provider_route(entry) {
            Some(route) if budget.per_route.contains_key(route) => accounting.ledger_mut(route),
            _ => &mut accounting.default,
        };
        if let Some(spent) = known_usage {
            ledger.spent = ledger.spent.saturating_add(spent);
        } else {
            ledger.usage_unavailable_calls = ledger.usage_unavailable_calls.saturating_add(1);
        }
    }
    for route in budget.per_route.keys() {
        accounting.ledger_mut(route);
    }
    for entry in journal.iter().filter(|entry| {
        entry.kind == "wind_down"
            && entry.status == "completed"
            && entry
                .request
                .get("provider_route")
                .and_then(Value::as_str)
                .is_some_and(|route| budget.per_route.contains_key(route))
    }) {
        let route = entry.request["provider_route"]
            .as_str()
            .expect("filtered provider route");
        let route_budget = route_budget(budget, route);
        let closing_limit = entry
            .result
            .as_ref()
            .and_then(|reading| reading["closing_limit"].as_u64())
            .map(|limit| {
                limit.saturating_add(routed_working_tokens_settled_after(journal, entry, route))
            })
            .unwrap_or_else(|| {
                accounting
                    .ledger_mut(route)
                    .spent
                    .saturating_add(route_budget.reserved_closing_tokens.unwrap_or(0))
            });
        accounting.ledger_mut(route).closing_limit = Some(closing_limit);
    }
    accounting.default.closing_limit = fallback_wind_down_seq(journal, budget).map(|seq| {
        fallback_agent_usage_before(journal, seq, budget)
            .0
            .saturating_add(budget.reserved_closing_tokens.unwrap_or(0))
    });
    accounting
}

fn fallback_wind_down_seq(
    journal: &[WorkflowJournalRecord],
    budget: &WorkflowBudget,
) -> Option<u64> {
    journal
        .iter()
        .filter(|entry| {
            entry.status == "completed"
                && journal_entry_uses_fallback_budget(entry, budget)
                && (entry.kind == "wind_down"
                    || (entry.kind == "budget"
                        && entry
                            .result
                            .as_ref()
                            .is_some_and(|reading| reading["winding_down"] == true)))
        })
        .map(|entry| entry.seq)
        .min()
}

pub(super) async fn record_terminal_budget_from_journal(
    state: &AppState,
    run_id: Uuid,
    budget: &WorkflowBudget,
) -> Result<(), String> {
    let journal = state
        .storage
        .list_workflow_journal(run_id)
        .await
        .map_err(|error| error.to_string())?;
    let accounting = Mutex::new(terminal_budget_accounting_from_journal(&journal, budget));
    let replayed_through = journal
        .iter()
        .filter_map(|entry| entry.completed_order)
        .max()
        .unwrap_or(0);
    record_terminal_budget(state, run_id, budget, &accounting, replayed_through).await
}

pub(super) fn token_reservation_per_call(limit: u64, budget: &WorkflowBudget) -> u64 {
    let calls = budget
        .max_agent_calls
        .filter(|calls| *calls != 0)
        .unwrap_or_else(|| budget.max_concurrent_agent_calls.unwrap_or(4).max(1));
    (limit / u64::from(calls)).max(1)
}

pub(super) fn validate_budget(budget: &WorkflowBudget) -> Result<(), ApiError> {
    for (route, route_budget) in &budget.per_route {
        if route.trim().is_empty() {
            return Err(ApiError::validation(
                "per_route budget keys must name a provider entry".into(),
            ));
        }
        if let Some(reserve) = route_budget.reserved_closing_tokens {
            let ceiling = route_budget.max_total_tokens.ok_or_else(|| {
                ApiError::validation(format!(
                    "per_route.{route}.reserved_closing_tokens requires max_total_tokens"
                ))
            })?;
            if reserve > ceiling {
                return Err(ApiError::validation(format!(
                    "per_route.{route}.reserved_closing_tokens cannot exceed max_total_tokens"
                )));
            }
        }
    }
    if let Some(reserve) = budget.reserved_closing_tokens {
        let ceiling = budget.max_total_tokens.ok_or_else(|| {
            ApiError::validation("reserved_closing_tokens requires max_total_tokens".into())
        })?;
        if reserve > ceiling {
            return Err(ApiError::validation(
                "reserved_closing_tokens cannot exceed max_total_tokens".into(),
            ));
        }
    }
    Ok(())
}

pub(super) async fn record_agent_budget_refusal(
    state: &AppState,
    run_id: Uuid,
    seq: u64,
    request: &AgentCallRequest,
    error: &str,
) -> Result<(), String> {
    let request = serde_json::to_value(request).expect("agent request serialises");
    let args_hash = journal_args_hash(&request);
    super::journal::record_agent_call_refusal(state, run_id, seq, request, args_hash, error).await
}

#[cfg(test)]
mod tests;
