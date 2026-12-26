//! The small part of each call needed to price its turn. The audit write
//! runs on another task and may still be pending at TurnCompleted. Keep
//! these figures from before context assembly until the coordinator exits,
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
type Turns = HashMap<Uuid, Vec<Call>>;

fn turns() -> std::sync::MutexGuard<'static, Turns> {
    static ACTIVE: LazyLock<Mutex<Turns>> = LazyLock::new(Mutex::default);
    ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) struct TurnCosts(Uuid);

impl TurnCosts {
    pub(crate) fn watch(turn: Uuid) -> Self {
        turns().insert(turn, Vec::new());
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
    let calls = active.get_mut(&turn)?;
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
    let calls = turns().get(&turn).cloned().unwrap_or_default();
    let mut rounds = attempts;
    let mut other = 0_i64;
    for call in calls {
        if call.reply_round && attempts.is_some() {
            continue;
        }
        // An unfinished call cannot be counted as free.
        let charge = call.charge.get()?;
        let cost =
            crate::model_calls::price(prices, &charge.model, &charge.usage, charge.cost_usd)?;
        if call.reply_round {
            rounds = Some(rounds.unwrap_or(0).checked_add(cost)?);
        } else {
            other = other.checked_add(cost)?;
        }
    }
    other.checked_add(rounds.or_else(aggregate)?)
}
