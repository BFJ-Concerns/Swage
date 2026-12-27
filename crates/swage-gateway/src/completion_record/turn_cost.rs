//! What a turn cost, gathered call by call from before its context is
//! assembled until nothing more can be charged to it.
//!
//! The account is held by whatever can still add to it: the turn, the hooks
//! told of its end, and each call it has in flight ([`TurnCosts`], [`Call`]).
//! Letting go of the last of them settles it, so what a turn was charged is
//! kept however it ends: finished, refused, failed or stopped, with its hooks
//! still running or a parent no longer waiting for it. A turn the gateway
//! itself stopped under is settled as the gateway starts again, from the
//! calls on record ([`settle_after_restart`]).
//!
//! A call whose price is not known never passes for a free one, nor what a
//! call cut short had reported for all it cost: the turn's cost is then kept
//! as what is known of it, and not as a total.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};

use swage_config::PricingConfig;
use swage_protocol::hosting::ModelCallPurpose;
use swage_storage::{TurnCost, store::Storage};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use super::CompletionAccount;
use crate::state::AppState;

struct Charge {
    model: String,
    usage: swage_core::TokenUsage,
    cost_usd: Option<f64>,
    sent: bool,
    /// The call finished, so that what it reported is all it cost. One that
    /// failed or was stopped can have cost more than it had said.
    finished: bool,
}

impl Charge {
    fn whole(&self) -> bool {
        self.finished || !self.sent
    }

    fn price(&self, prices: &PricingConfig) -> Option<i64> {
        if !self.sent {
            return Some(0);
        }
        crate::model_calls::price(prices, &self.model, &self.usage, self.cost_usd)
    }
}

/// What part of the turn a call is, which says what else can tell its cost.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    /// A round of the reply, which the turn's record keeps an attempt of.
    Reply,
    /// A call an installed program told of, one of those behind the figures
    /// it gives for the whole reply.
    Program,
    /// A call no figure for the reply takes in, whoever made it.
    Beside,
}

/// One call of the turn, which stays unpriced until it has ended.
struct Listed {
    part: Part,
    charge: Arc<OnceLock<Charge>>,
    /// Cancelled once nothing more is to be done to record the call.
    recorded: CancellationToken,
}

/// A call in flight, holding its turn's account open until it is on record.
pub(super) struct Call {
    charge: Arc<OnceLock<Charge>>,
    _recorded: DropGuard,
    _account: Arc<Account>,
}

/// A reply the gateway made none of the calls of, as when an installed
/// program makes them.
#[derive(Clone, Copy, Default)]
enum UnrecordedReply {
    /// None that the turn has been told of.
    #[default]
    None,
    Unpriced,
    Cost(i64),
}

#[derive(Default)]
struct Figures {
    calls: Vec<Listed>,
    prices: PricingConfig,
    /// The reply's cost by its recorded attempts, which settle before its
    /// calls do.
    attempts: Option<i64>,
    unrecorded: UnrecordedReply,
    /// The turn goes on being charged once its reply is complete.
    more_to_come: bool,
    /// A total was told with the reply.
    total_told: bool,
}

/// A sum that remembers whether everything in it was known.
struct Sum(TurnCost);

impl Sum {
    /// Add what is known of one cost, and whether that is all of it.
    fn add(&mut self, cost: Option<i64>, whole: bool) {
        self.0.complete &= whole;
        match cost.and_then(|cost| cost.checked_add(self.0.known_microcents.unwrap_or(0))) {
            Some(sum) => self.0.known_microcents = Some(sum),
            None => self.0.complete = false,
        }
    }

    fn of(costs: impl IntoIterator<Item = (Option<i64>, bool)>) -> TurnCost {
        let mut sum = Self(TurnCost {
            known_microcents: None,
            complete: true,
        });
        for (cost, whole) in costs {
            sum.add(cost, whole);
        }
        if sum.0.complete {
            // A turn that asked no model anything cost nothing.
            sum.0.known_microcents.get_or_insert(0);
        }
        sum.0
    }
}

impl Figures {
    /// A reply attempt and its recorded call are the same request, so the
    /// reply is counted from one or the other. So is one an installed
    /// program made: by the figure it gave for the whole of it, or else by
    /// the calls it had told of. That figure is no total where a call behind
    /// it was cut short. Every other call, a failed try at a summary
    /// included, is counted beside it.
    fn cost(&self) -> TurnCost {
        let recorded = self.calls.iter().any(|call| call.part == Part::Reply);
        let mut told = self.calls.iter().filter(|call| call.part == Part::Program);
        let whole = told.all(|call| call.charge.get().is_some_and(Charge::whole));
        let reply = match self.attempts {
            Some(cost) => Some((Some(cost), whole)),
            None if recorded => None,
            None => match self.unrecorded {
                UnrecordedReply::None => None,
                UnrecordedReply::Unpriced => Some((None, false)),
                UnrecordedReply::Cost(cost) => Some((Some(cost), whole)),
            },
        };
        let told_whole = matches!(reply, Some((Some(_), _)));
        Sum::of(
            self.calls
                .iter()
                .filter(|call| call.part == Part::Beside || !told_whole)
                .map(|call| {
                    call.charge.get().map_or((None, false), |charge| {
                        (charge.price(&self.prices), charge.whole())
                    })
                })
                .chain(reply),
        )
    }

    /// The calls that have ended and are still being recorded.
    fn being_recorded(&self) -> Vec<CancellationToken> {
        self.calls
            .iter()
            .filter(|call| call.charge.get().is_some())
            .map(|call| call.recorded.clone())
            .collect()
    }
}

struct Account {
    turn: Uuid,
    storage: Arc<dyn Storage>,
    figures: Mutex<Figures>,
}

impl Account {
    fn figures(&self) -> std::sync::MutexGuard<'_, Figures> {
        self.figures.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The open accounts, and those whose cost is being written.
type Turns = HashMap<Uuid, Weak<Account>>;

fn turns() -> std::sync::MutexGuard<'static, Turns> {
    static ACTIVE: LazyLock<Mutex<Turns>> = LazyLock::new(Mutex::default);
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn account(turn: Uuid) -> Option<Arc<Account>> {
    turns().get(&turn)?.upgrade()
}

fn written(turn: Uuid) {
    let mut turns = turns();
    if turns
        .get(&turn)
        .is_some_and(|account| account.strong_count() == 0)
    {
        turns.remove(&turn);
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        let turn = self.turn;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(turn_id = %turn, "a turn's cost settled outside a runtime was not recorded");
            written(turn);
            return;
        };
        let cost = self.figures().cost();
        let storage = Arc::clone(&self.storage);
        super::RECORDS_BEING_WRITTEN.spawn_on(
            async move {
                if let Err(error) = storage.update_cost(turn, cost).await {
                    tracing::warn!(turn_id = %turn, %error, "failed to persist turn cost");
                }
                written(turn);
            },
            &runtime,
        );
    }
}

/// Holds a turn's account open: something of the turn can still be charged
/// for.
#[derive(Clone)]
pub(crate) struct TurnCosts {
    _account: Arc<Account>,
}

impl TurnCosts {
    /// Open the account of a turn that has just begun, or hold the one
    /// already open for it.
    pub(crate) fn watch(state: &AppState, turn: Uuid) -> Self {
        Self::of(turn).unwrap_or_else(|| {
            Self::open(
                Arc::clone(&state.storage),
                state.active_config().runtime.pricing,
                turn,
            )
        })
    }

    pub(super) fn open(storage: Arc<dyn Storage>, prices: PricingConfig, turn: Uuid) -> Self {
        let account = Arc::new(Account {
            turn,
            storage,
            figures: Mutex::new(Figures {
                prices,
                ..Figures::default()
            }),
        });
        turns().insert(turn, Arc::downgrade(&account));
        Self { _account: account }
    }

    /// Hold the account another holder opened for `turn`.
    pub(crate) fn of(turn: Uuid) -> Option<Self> {
        account(turn).map(|account| Self { _account: account })
    }
}

pub(super) fn started(completion: &CompletionAccount) -> Option<Call> {
    let account = account(completion.attribution?.turn_id?)?;
    let charge = Arc::default();
    let recorded = CancellationToken::new();
    let replies = completion
        .made_for
        .as_ref()
        .is_some_and(|made_for| made_for.purpose == ModelCallPurpose::Reply);
    account.figures().calls.push(Listed {
        part: if completion.streamed && replies {
            Part::Reply
        } else {
            Part::Beside
        },
        charge: Arc::clone(&charge),
        recorded: recorded.clone(),
    });
    Some(Call {
        charge,
        _recorded: recorded.drop_guard(),
        _account: account,
    })
}

/// An installed program told what one of its own calls for the turn used, or
/// had used when it was cut short where it was not `finished`.
pub(crate) fn program_call(
    turn: Uuid,
    part: Part,
    model: String,
    usage: swage_core::TokenUsage,
    finished: bool,
) {
    if let Some(account) = account(turn) {
        let recorded = CancellationToken::new();
        recorded.cancel();
        account.figures().calls.push(Listed {
            part,
            charge: Arc::new(OnceLock::from(Charge {
                model,
                usage,
                cost_usd: None,
                sent: true,
                finished,
            })),
            recorded,
        });
    }
}

/// An installed program was cut off where it can have made a call for the
/// turn that it never tells of, beside those of its reply: what is known of
/// the turn's cost is no total.
pub(crate) fn call_untold(turn: Uuid) {
    let usage = swage_core::TokenUsage::default();
    program_call(turn, Part::Beside, String::new(), usage, false);
}

/// Something was charged to the turn, or can have been. Where its total has
/// been told by then, the turn's record is put right now and not only as the
/// account closes: Swage may stop before that, and settles no turn again that
/// has a total.
pub(crate) async fn correct(turn: Uuid) {
    let Some(account) = account(turn) else {
        return;
    };
    let cost = {
        let figures = account.figures();
        if !figures.total_told {
            return;
        }
        figures.cost()
    };
    if let Err(error) = account.storage.update_cost(turn, cost).await {
        tracing::warn!(turn_id = %turn, %error, "failed to correct a turn's cost");
    }
}

pub(super) fn ended(completion: &CompletionAccount) {
    if let Some(call) = &completion.charge {
        call.charge.get_or_init(|| Charge {
            model: completion.model.clone(),
            usage: completion.usage.totals().unwrap_or_default(),
            cost_usd: completion.cost,
            sent: completion.may_have_been_sent(),
            finished: completion.error.is_none() && !completion.interrupted,
        });
    }
}

/// Something can still ask a model on the turn's behalf once its reply is
/// complete: a hook told of its end, or a step of the pass it serves. There
/// is then no total to announce with the reply, and the turn's cost is told
/// when its account closes.
pub(crate) fn expect_more_after_reply(turn: Uuid) {
    if let Some(account) = account(turn) {
        account.figures().more_to_come = true;
    }
}

/// The turn's reply comes from an installed program, which sends its own
/// calls: its cost is unknown until the program says what it used in all,
/// and the calls it tells of meanwhile are the least it came to.
pub(crate) fn reply_unrecorded(turn: Uuid) {
    if let Some(account) = account(turn) {
        let mut figures = account.figures();
        if matches!(figures.unrecorded, UnrecordedReply::None) {
            figures.unrecorded = UnrecordedReply::Unpriced;
        }
    }
}

pub(crate) fn more_to_come(turn: Uuid) -> bool {
    account(turn).is_some_and(|account| account.figures().more_to_come)
}

/// Whether something of the turn can still be charged for, or what it came
/// to is still being written. Read before the turn's record, so that a
/// settled answer is never paired with a record from before it settled.
pub(crate) fn pending(turn: Uuid) -> bool {
    turns().contains_key(&turn)
}

/// How long a finished turn waits for its last calls to be recorded before
/// it goes on without announcing its cost.
const RECORDING_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(1);

/// The turn's reply is complete. `attempts` is its cost by its recorded
/// attempts where all of them can be priced, and `unrecorded` its cost where
/// no call of it is on record. Returns the turn's total where nothing more
/// can be charged, all of it is known and the calls it is the sum of are on
/// record. Where there is none to return yet, the turn's cost is written as
/// its account closes.
pub(crate) async fn completed(
    turn: Uuid,
    prices: &PricingConfig,
    attempts: Option<i64>,
    unrecorded: Option<i64>,
) -> Option<i64> {
    let reply = Figures {
        prices: prices.clone(),
        attempts,
        unrecorded: unrecorded.map_or(UnrecordedReply::Unpriced, UnrecordedReply::Cost),
        ..Figures::default()
    };
    let Some(account) = account(turn) else {
        return reply.cost().total();
    };
    let (total, being_recorded) = {
        let mut figures = account.figures();
        figures.prices = reply.prices;
        figures.attempts = reply.attempts;
        figures.unrecorded = reply.unrecorded;
        if figures.more_to_come {
            return None;
        }
        let total = figures.cost().total()?;
        figures.total_told = true;
        (total, figures.being_recorded())
    };
    let recorded = async {
        for call in &being_recorded {
            call.cancelled().await;
        }
    };
    tokio::time::timeout(RECORDING_ALLOWANCE, recorded)
        .await
        .ok()
        .map(|()| total)
}

/// Settle the turns the gateway stopped under before their cost was
/// written. A call it stopped during left no record, so what is on record is
/// what is known of the cost and never the whole of it. Called at startup,
/// once those turns are recorded as ended and before any other begins.
pub(crate) async fn settle_after_restart(
    state: &AppState,
) -> Result<usize, swage_core::StorageError> {
    let prices = state.active_config().runtime.pricing;
    let mut turns: HashMap<Uuid, Vec<(Option<i64>, bool)>> = HashMap::new();
    for call in state.storage.list_calls_of_unsettled_turns().await? {
        if let Some(turn) = call.turn_id {
            turns
                .entry(turn)
                .or_default()
                .push((crate::model_calls::cost_microcents(&call, &prices), false));
        }
    }
    let settled = turns.len();
    for (turn, costs) in turns {
        state.storage.update_cost(turn, Sum::of(costs)).await?;
    }
    Ok(settled)
}
