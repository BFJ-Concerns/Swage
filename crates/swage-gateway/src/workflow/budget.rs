//! Token budgets and route admission.
//!
//! A run's budget is one ledger for the run and one for each provider
//! route it splits out. Admission reserves an estimate before a call and
//! settlement replaces it with what the call spent; a closing reserve is
//! held back for the calls after wind-down. A resumed run rebuilds its
//! ledgers from the journal, and every run ends with a terminal budget
//! entry.

use std::collections::{BTreeMap, HashMap};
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

    pub(super) fn ledger_for(&mut self, route: Option<&str>) -> &mut TokenBudgetState {
        match route {
            Some(route) => self.ledger_mut(route),
            None => &mut self.default,
        }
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

fn route_budget(budget: &WorkflowBudget, route: Option<&str>) -> WorkflowRouteBudget {
    route
        .and_then(|route| budget.per_route.get(route))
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

#[derive(Default)]
pub(super) struct CallReservations {
    working: u64,
    closing: u64,
}

impl CallReservations {
    pub(super) fn reserve(&mut self, ledger: &mut TokenBudgetState, closing: bool, tokens: u64) {
        if closing {
            self.closing = self.closing.saturating_add(tokens);
            ledger.closing_reserved = ledger.closing_reserved.saturating_add(tokens);
        } else {
            self.working = self.working.saturating_add(tokens);
            ledger.working_reserved = ledger.working_reserved.saturating_add(tokens);
        }
    }

    pub(super) fn release(self, ledger: &mut TokenBudgetState) {
        ledger.working_reserved = ledger.working_reserved.saturating_sub(self.working);
        ledger.closing_reserved = ledger.closing_reserved.saturating_sub(self.closing);
    }
}

pub(super) const WORKING_ALLOWANCE_SPENT: &str =
    "BudgetWindDownError: working token allowance exhausted";

#[derive(Clone)]
pub(super) struct RouteAdmission {
    /// Only the script can spend what it kept back for closing.
    pub(super) specialist: bool,
    pub(super) budget: Arc<WorkflowBudget>,
    pub(super) accounting: Arc<Mutex<RouteTokenBudgetState>>,
}

impl RouteAdmission {
    pub(super) async fn admit(
        &self,
        provider_route: Option<&str>,
        pending: &CallSpend,
        already_charged: Option<&CallSpend>,
        reservations: Option<&mut CallReservations>,
    ) -> Result<AttemptAdmission, WorkflowHostError> {
        let mut accounting = self.accounting.lock().await;
        let route = budget_route(&self.budget, provider_route);
        let budget = route_budget(&self.budget, route);
        let ledger = accounting.ledger_for(route);
        let closing = ledger.closing_limit.is_some();
        if closing && self.specialist {
            return Err(WORKING_ALLOWANCE_SPENT.into());
        }
        let mut committed = ledger.clone();
        pending.record_after(
            already_charged,
            &self.budget,
            |charged_route, spend, earlier| {
                if charged_route == route {
                    spend.update(&mut committed, earlier, false);
                }
            },
        );
        if (route.is_some() || budget.max_total_tokens.is_some())
            && committed.usage_unavailable_calls > 0
        {
            return Err(WorkflowHostError::Message(format!(
                "BudgetUsageUnavailableError: token usage unavailable for {} call(s)",
                committed.usage_unavailable_calls
            )));
        }
        let exhausted = if let Some(limit) = budget.max_total_tokens.filter(|_| route.is_none()) {
            let ceiling = if closing {
                committed.closing_limit.unwrap_or(limit)
            } else {
                limit.saturating_sub(budget.reserved_closing_tokens.unwrap_or(0))
            };
            let reservation =
                token_reservation_per_call(if closing { limit } else { ceiling }, &self.budget);
            let other_closing = ledger
                .closing_reserved
                .saturating_sub(reservations.as_ref().map_or(0, |own| own.closing));
            let other_working = ledger
                .working_reserved
                .saturating_sub(reservations.as_ref().map_or(0, |own| own.working));
            let other_reserved = if closing {
                other_closing
            } else {
                other_working.saturating_add(other_closing)
            };
            let headroom = ceiling.saturating_sub(committed.spent.saturating_add(other_reserved));
            if headroom < reservation {
                true
            } else {
                if let Some(reservations) = reservations {
                    reservations.reserve(ledger, closing, reservation);
                }
                false
            }
        } else {
            route_is_exhausted(&committed, &budget)
        };
        if exhausted {
            return Err("BudgetExceededError: token limit reached".into());
        }
        Ok(AttemptAdmission {
            provider_route: provider_route.map(str::to_owned),
            closing,
        })
    }
}

fn budget_route<'a>(budget: &WorkflowBudget, provider_route: Option<&'a str>) -> Option<&'a str> {
    provider_route.filter(|route| budget.per_route.contains_key(*route))
}

/// The provider route and partition are fixed before the turn can send a request.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(super) struct AttemptAdmission {
    pub(super) provider_route: Option<String>,
    pub(super) closing: bool,
}

impl AttemptAdmission {
    pub(super) fn legacy(
        entry: &WorkflowJournalRecord,
        journal: &[WorkflowJournalRecord],
        budget: &WorkflowBudget,
    ) -> Self {
        Self {
            provider_route: entry.request["provider_route"].as_str().map(str::to_owned),
            closing: entry_used_closing_partition(journal, budget, entry),
        }
    }

    pub(super) fn recorded(entry: &WorkflowJournalRecord, route: Option<&str>) -> Option<Self> {
        entry
            .dispatch_attempts
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|attempt| attempt.get("budget_admission"))
            .chain(entry.request.get("budget_admission"))
            .filter_map(|value| Self::deserialize(value).ok())
            .find(|admission| admission.provider_route.as_deref() == route)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct AttemptSpend {
    pub(super) admission: AttemptAdmission,
    pub(super) usage: RecordedCallSpend,
}

#[derive(Default)]
struct LedgerSpend {
    usage: RecordedCallSpend,
    working: u64,
}

impl LedgerSpend {
    fn update(&self, ledger: &mut TokenBudgetState, earlier: &Self, replaying: bool) {
        ledger.spent = ledger
            .spent
            .saturating_sub(earlier.usage.tokens)
            .saturating_add(self.usage.tokens);
        ledger.usage_unavailable_calls = ledger
            .usage_unavailable_calls
            .saturating_sub(u32::from(earlier.usage.incomplete))
            .saturating_add(u32::from(self.usage.incomplete));
        ledger.credit_working_spend(self.working.saturating_sub(earlier.working), replaying);
    }
}

#[derive(Default)]
pub(super) struct CallSpend {
    pub(super) attempts: Vec<AttemptSpend>,
}

impl CallSpend {
    fn by_ledger<'a>(&'a self, budget: &WorkflowBudget) -> BTreeMap<Option<&'a str>, LedgerSpend> {
        let mut ledgers: BTreeMap<_, LedgerSpend> = BTreeMap::new();
        for attempt in &self.attempts {
            let route = budget_route(budget, attempt.admission.provider_route.as_deref());
            let spend = ledgers.entry(route).or_default();
            spend.usage = spend.usage.with_attempt(attempt.usage);
            if !attempt.admission.closing {
                spend.working = spend.working.saturating_add(attempt.usage.tokens);
            }
        }
        ledgers
    }

    pub(super) fn aggregate(&self) -> RecordedCallSpend {
        self.attempts
            .iter()
            .fold(RecordedCallSpend::default(), |sum, attempt| {
                sum.with_attempt(attempt.usage)
            })
    }

    pub(super) fn record(
        &self,
        accounting: &mut RouteTokenBudgetState,
        budget: &WorkflowBudget,
        replaying: bool,
    ) {
        self.charge(accounting, budget, replaying, None);
    }

    pub(super) fn charge(
        &self,
        accounting: &mut RouteTokenBudgetState,
        budget: &WorkflowBudget,
        replaying: bool,
        already_charged: Option<&Self>,
    ) {
        self.record_after(already_charged, budget, |route, spend, earlier| {
            spend.update(
                accounting.ledger_for(route),
                earlier,
                replaying && route.is_none(),
            );
        });
    }

    fn record_after(
        &self,
        already_charged: Option<&Self>,
        budget: &WorkflowBudget,
        mut apply: impl FnMut(Option<&str>, &LedgerSpend, &LedgerSpend),
    ) {
        let earlier = already_charged.map_or_else(BTreeMap::new, |spend| spend.by_ledger(budget));
        let zero = LedgerSpend::default();
        for (route, spend) in self.by_ledger(budget) {
            apply(route, &spend, earlier.get(&route).unwrap_or(&zero));
        }
    }

    fn from_metadata(metadata: &Value) -> Option<Self> {
        let attempts = Vec::deserialize(metadata.get("attempt_spend")?).ok()?;
        Some(Self { attempts })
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
                budget_reading(ledger, &route_budget(budget, Some(route))),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let spent = accounting.default.spent;
    let usage_complete = accounting.default.usage_unavailable_calls == 0;
    serde_json::json!({
        "spent": spent,
        "remaining": accounting.default.remaining(budget.max_total_tokens, accounting.default.closing_limit),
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

pub(super) fn terminal_budget_intent(run_id: Uuid) -> NewWorkflowJournalIntent {
    let request = serde_json::json!({ "budget": "terminal" });
    NewWorkflowJournalIntent {
        run_id,
        seq: TERMINAL_BUDGET_SEQUENCE,
        kind: "terminal_budget".into(),
        args_hash: journal_args_hash(&request),
        request,
        effect_kind: None,
        idempotency_key: None,
        target_kind: None,
    }
}

pub(super) fn terminal_reading_with_settlements(
    journal: &[WorkflowJournalRecord],
    budget: &WorkflowBudget,
    settlements: &HashMap<Uuid, Value>,
) -> Value {
    let mut accounting = terminal_budget_accounting_from_journal(journal, budget);
    for entry in journal.iter().filter(|entry| entry.status == "started") {
        let Some(metadata) = settlements.get(&entry.id) else {
            continue;
        };
        if let Some(spend) = CallSpend::from_metadata(metadata) {
            spend.record(&mut accounting, budget, false);
        } else if let Some(spend) = metadata
            .get("failed_call_spend")
            .and_then(|value| RecordedCallSpend::deserialize(value).ok())
        {
            let route = journal_entry_budget_route(entry, budget);
            let ledger = accounting.ledger_for(route);
            spend.record(ledger);
            if !entry_used_closing_partition(journal, budget, entry) {
                ledger.credit_working_spend(spend.tokens, false);
            }
        }
    }
    terminal_budget_reading(&accounting, budget)
}

pub(super) fn entry_used_closing_partition(
    journal: &[WorkflowJournalRecord],
    budget: &WorkflowBudget,
    entry: &WorkflowJournalRecord,
) -> bool {
    match journal_entry_budget_route(entry, budget) {
        Some(route) => route_was_winding_down_before(journal, entry.seq, route),
        None => fallback_wind_down_entry(journal, budget)
            .is_some_and(|wind_down| wind_down.seq < entry.seq),
    }
}

pub(super) fn journal_entry_uses_fallback_budget(
    entry: &WorkflowJournalRecord,
    budget: &WorkflowBudget,
) -> bool {
    journal_entry_budget_route(entry, budget).is_none()
}

pub(super) fn journal_entry_budget_route<'a>(
    entry: &'a WorkflowJournalRecord,
    budget: &WorkflowBudget,
) -> Option<&'a str> {
    journal_entry_provider_route(entry).filter(|route| budget.per_route.contains_key(*route))
}

/// Known spend can coexist with unknown usage when more than one attempt ran.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(super) struct RecordedCallSpend {
    pub(super) tokens: u64,
    pub(super) incomplete: bool,
    // A provider can report zero tokens. An empty record also sums to zero.
    #[serde(default)]
    pub(super) reported_usage: bool,
}

impl RecordedCallSpend {
    pub(super) fn from_usage(known: Option<u64>) -> Self {
        Self {
            tokens: known.unwrap_or(0),
            incomplete: known.is_none(),
            reported_usage: known.is_some(),
        }
    }

    pub(super) fn from_call_usage(usage: &WorkflowCallUsage) -> Self {
        match usage {
            WorkflowCallUsage::RecordedSpend { tokens, incomplete } => Self {
                tokens: *tokens,
                incomplete: *incomplete,
                reported_usage: true,
            },
            _ => Self::from_usage(usage.known_total()),
        }
    }

    pub(super) fn with_attempt(self, attempt: Self) -> Self {
        Self {
            tokens: self.tokens.saturating_add(attempt.tokens),
            incomplete: self.incomplete || attempt.incomplete,
            reported_usage: self.reported_usage || attempt.reported_usage,
        }
    }

    pub(super) fn record(self, ledger: &mut TokenBudgetState) {
        ledger.spent = ledger.spent.saturating_add(self.tokens);
        if self.incomplete {
            ledger.note_unavailable_usage();
        }
    }
}

pub(super) fn recorded_failed_call_spend(
    entry: &WorkflowJournalRecord,
) -> Option<RecordedCallSpend> {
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

fn journal_call_spend(entry: &WorkflowJournalRecord) -> Option<RecordedCallSpend> {
    match entry.status.as_str() {
        "failed" => recorded_failed_call_spend(entry).or_else(|| {
            (!super::journal::is_agent_call_admission_refusal(entry))
                .then(|| RecordedCallSpend::from_usage(None))
        }),
        "completed" => Some(
            entry
                .result
                .as_ref()
                .and_then(|result| result.get("usage"))
                .and_then(|usage| WorkflowCallUsage::deserialize(usage).ok())
                .as_ref()
                .map_or_else(
                    || RecordedCallSpend::from_usage(None),
                    RecordedCallSpend::from_call_usage,
                ),
        ),
        _ => None,
    }
}

/// Rebuild the top-level balance at a journal position, including spend from
/// calls that failed after asking a provider.
pub(super) fn fallback_agent_usage_before(
    replay: &[WorkflowJournalRecord],
    transition_seq: u64,
    budget: &WorkflowBudget,
) -> (u64, u32) {
    let prefix = replay.iter().filter(|entry| entry.seq < transition_seq);
    let ledger = working_usage(prefix, transition_seq, budget, None);
    (ledger.spent, ledger.usage_unavailable_calls)
}

#[cfg(test)]
fn fallback_spent_from_journal(journal: &[WorkflowJournalRecord], budget: &WorkflowBudget) -> u64 {
    fallback_agent_usage_before(journal, u64::MAX, budget).0
}

fn working_usage<'a>(
    entries: impl Iterator<Item = &'a WorkflowJournalRecord>,
    transition_seq: u64,
    budget: &WorkflowBudget,
    route: Option<&str>,
) -> TokenBudgetState {
    let mut ledger = TokenBudgetState::default();
    for entry in entries.filter(|entry| entry.kind == "agent_call") {
        if let Some(spend) = settled_attempt_spend(entry) {
            if let Some(spend) = spend.by_ledger(budget).get(&route) {
                ledger.spent = ledger.spent.saturating_add(spend.working);
                if spend.usage.incomplete {
                    ledger.note_unavailable_usage();
                }
            }
        } else if entry.seq < transition_seq
            && journal_entry_budget_route(entry, budget) == route
            && let Some(spend) = journal_call_spend(entry)
        {
            spend.record(&mut ledger);
        }
    }
    ledger
}

fn settled_attempt_spend(entry: &WorkflowJournalRecord) -> Option<CallSpend> {
    match entry.status.as_str() {
        "completed" => entry.result.as_ref().and_then(CallSpend::from_metadata),
        "failed" => entry
            .terminal_metadata
            .as_ref()
            .and_then(CallSpend::from_metadata),
        _ => None,
    }
}

pub(super) fn terminal_budget_accounting_from_journal(
    journal: &[WorkflowJournalRecord],
    budget: &WorkflowBudget,
) -> RouteTokenBudgetState {
    let mut accounting = RouteTokenBudgetState::default();
    for entry in journal.iter().filter(|entry| entry.kind == "agent_call") {
        if let Some(spend) = settled_attempt_spend(entry) {
            spend.record(&mut accounting, budget, false);
        } else if let Some(spend) = journal_call_spend(entry) {
            spend.record(accounting.ledger_for(journal_entry_budget_route(entry, budget)));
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
        let working_spend = working_usage(journal.iter(), entry.seq, budget, Some(route)).spent;
        let reserve = route_budget(budget, Some(route))
            .reserved_closing_tokens
            .unwrap_or(0);
        accounting.ledger_mut(route).closing_limit = Some(working_spend.saturating_add(reserve));
    }
    accounting.default.closing_limit = fallback_wind_down_entry(journal, budget).map(|entry| {
        working_usage(journal.iter(), entry.seq, budget, None)
            .spent
            .saturating_add(budget.reserved_closing_tokens.unwrap_or(0))
    });
    accounting
}

fn fallback_wind_down_entry<'a>(
    journal: &'a [WorkflowJournalRecord],
    budget: &WorkflowBudget,
) -> Option<&'a WorkflowJournalRecord> {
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
        .min_by_key(|entry| entry.seq)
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
