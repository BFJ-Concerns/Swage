//! The small part of each call needed to price its turn. The audit write
//! runs on another task and may still be pending at TurnCompleted. Keep
//! these figures from before context assembly through the last end hook,
//! even when the provider and the projection run on different tasks.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use swage_config::PricingConfig;
use swage_protocol::hosting::ModelCallPurpose;
use uuid::Uuid;

use super::CompletionAccount;

struct Charge {
    model: String,
    usage: swage_core::TokenUsage,
    cost_usd: Option<f64>,
}

#[derive(Clone)]
pub(super) struct Call {
    reply_round: bool,
    charge: Arc<OnceLock<Charge>>,
}
#[derive(Default)]
struct Account {
    calls: Vec<Call>,
    end_hooks: bool,
    pending: Option<(PricingConfig, i64)>,
}
type Turns = HashMap<Uuid, Account>;

fn turns() -> std::sync::MutexGuard<'static, Turns> {
    static ACTIVE: LazyLock<Mutex<Turns>> = LazyLock::new(Mutex::default);
    ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) struct TurnCosts(Uuid);

impl TurnCosts {
    pub(crate) fn watch(turn: Uuid) -> Self {
        turns().insert(turn, Account::default());
        Self(turn)
    }
}

impl Drop for TurnCosts {
    fn drop(&mut self) {
        turns().remove(&self.0);
    }
}

pub(super) fn started(account: &CompletionAccount) -> Option<Call> {
    let turn = account.attribution?.turn_id?;
    let mut active = turns();
    let calls = &mut active.get_mut(&turn)?.calls;
    let call = Call {
        reply_round: account.streamed
            && account
                .made_for
                .as_ref()
                .is_some_and(|made_for| made_for.purpose == ModelCallPurpose::Reply),
        charge: Arc::default(),
    };
    calls.push(call.clone());
    Some(call)
}

pub(super) fn ended(account: &CompletionAccount) {
    if let Some(call) = &account.charge {
        call.charge.get_or_init(|| Charge {
            model: account.model.clone(),
            usage: account.usage.totals().unwrap_or_default(),
            cost_usd: account.cost,
        });
    }
}

/// The reply can be delivered and the session released before these
/// hooks run. Until then neither the event nor the store has a final price.
pub(crate) fn wait_for_hooks(turn: Uuid) {
    if let Some(account) = turns().get_mut(&turn) {
        account.end_hooks = true;
    }
}

pub(crate) fn awaiting_hook_costs(turn: Uuid) -> bool {
    turns()
        .get(&turn)
        .is_some_and(|account| account.pending.is_some())
}

fn after_hooks(turn: Uuid) -> Option<i64> {
    let (prices, subtotal, calls) = {
        let mut active = turns();
        let account = active.get_mut(&turn)?;
        let (prices, subtotal) = account.pending.take()?;
        (prices, subtotal, std::mem::take(&mut account.calls))
    };
    calls
        .iter()
        .try_fold(subtotal, |sum, call| sum.checked_add(call.price(&prices)?))
}

pub(crate) async fn hooks_finished(state: &crate::state::AppState, turn: Uuid) {
    if let Some(cost) = after_hooks(turn)
        && let Err(error) = state.storage.update_cost(turn, cost).await
    {
        tracing::warn!(turn_id = %turn, %error, "failed to persist turn cost after end hooks");
    }
}

impl Call {
    fn price(&self, prices: &PricingConfig) -> Option<i64> {
        // An unfinished call cannot be counted as free.
        let charge = self.charge.get()?;
        crate::model_calls::price(prices, &charge.model, &charge.usage, charge.cost_usd)
    }
}

/// A reply attempt and its recorded completion describe the same request.
/// Prefer attempts for the reply (including their not-sent status), then
/// individual recorded rounds, then an aggregate for adapters without either.
/// All other calls, including failed retries of a summary, are additional.
pub(crate) fn total(
    turn: Uuid,
    prices: &PricingConfig,
    attempts: Option<i64>,
    aggregate: impl FnOnce() -> Option<i64>,
) -> Option<i64> {
    let calls = {
        let mut active = turns();
        match active.get_mut(&turn) {
            // Separate the calls already counted from those the hooks
            // will make, keeping the prices the turn ran under.
            Some(account) if account.end_hooks => std::mem::take(&mut account.calls),
            Some(account) => account.calls.clone(),
            None => Vec::new(),
        }
    };
    let mut rounds = attempts;
    let mut other = 0_i64;
    for call in calls {
        if call.reply_round && attempts.is_some() {
            continue;
        }
        let cost = call.price(prices)?;
        if call.reply_round {
            rounds = Some(rounds.unwrap_or(0).checked_add(cost)?);
        } else {
            other = other.checked_add(cost)?;
        }
    }
    let subtotal = other.checked_add(rounds.or_else(aggregate)?)?;
    if let Some(account) = turns().get_mut(&turn)
        && account.end_hooks
    {
        account.pending = Some((prices.clone(), subtotal));
        return None;
    }
    Some(subtotal)
}
