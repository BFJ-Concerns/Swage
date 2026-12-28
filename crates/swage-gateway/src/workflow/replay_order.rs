//! What a run taken up again hears, and in what order.
//!
//! A run that is taken up again runs its script from the start, and its
//! journal answers for what it had finished. A script may go by whichever
//! answer came first, so the rule is: **the answers the journal holds reach
//! the script one at a time, in the order it first heard them; nothing new
//! reaches it before the last of them; and an answer waiting its turn holds
//! nothing that another command needs.** [`ReplayOrder`] keeps the order,
//! and the command loop sends every answer through it.
//!
//! An answer has been heard once the script's side has taken it, not once it
//! was sent, since two answers sent together can be taken in either order.
//!
//! What an earlier answer waits on may never be asked for: the script has
//! ended, or it took another way than it first did. A run never stands still
//! for that. A position the script has gone past is waited for no longer,
//! and where the script asks for nothing in the time its engine would let it
//! think, the order is given up and every waiting answer goes.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use swage_storage::WorkflowJournalRecord;
use swage_workflow::EngineLimits;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::parking::{RunParking, WorkTicket};

/// The order in which one engine generation's answers reach its script.
pub(super) struct ReplayOrder {
    state: StdMutex<Unheard>,
    /// Told of every change to `state`.
    moved: Notify,
    /// How long the script may ask for nothing before what it has not asked
    /// for is taken never to come: an engine ends a script that thinks for
    /// longer.
    longest_thought: Duration,
}

/// The journal's answers the script has not heard yet, by their positions in
/// the journal.
#[derive(Default)]
struct Unheard {
    /// The one heard first is at the front.
    due: VecDeque<u64>,
    /// Those the script has asked for in this generation.
    asked: HashSet<u64>,
}

impl ReplayOrder {
    pub(super) fn new(replay: &[WorkflowJournalRecord]) -> Self {
        let mut settled = replay
            .iter()
            .filter(|entry| matches!(entry.status.as_str(), "completed" | "failed"))
            .filter_map(|entry| entry.completed_order.map(|order| (order, entry.seq)))
            .collect::<Vec<_>>();
        settled.sort_unstable();
        Self::first_heard(settled.into_iter().map(|(_, seq)| seq).collect())
    }

    fn first_heard(due: VecDeque<u64>) -> Self {
        Self {
            state: StdMutex::new(Unheard {
                due,
                asked: HashSet::new(),
            }),
            moved: Notify::new(),
            longest_thought: EngineLimits::default().continuous_execution,
        }
    }

    fn change<T>(&self, change: impl FnOnce(&mut Unheard) -> T) -> T {
        let changed = change(&mut self.state.lock().expect("replay order"));
        self.moved.notify_waiters();
        changed
    }

    /// The script's next command takes position `next`. What it has gone past
    /// without asking for its answer, a log line among them, is waited for no
    /// longer.
    pub(super) fn reached(&self, next: u64) {
        self.change(|unheard| {
            let Unheard { due, asked } = unheard;
            due.retain(|seq| *seq >= next || asked.contains(seq));
        });
    }

    /// Whether the journal holds an answer the script has yet to ask for.
    pub(super) fn expects_a_command(&self) -> bool {
        let unheard = self.state.lock().expect("replay order");
        unheard.due.iter().any(|seq| !unheard.asked.contains(seq))
    }

    /// The script has asked for the answer at `seq`. Whether it may have it
    /// now: the journal's answer in its turn, a new one after them all.
    fn ask(&self, seq: u64) -> bool {
        self.change(|unheard| {
            if unheard.due.contains(&seq) {
                unheard.asked.insert(seq);
            }
        });
        self.is_turn_of(seq)
    }

    fn is_turn_of(&self, seq: u64) -> bool {
        let unheard = self.state.lock().expect("replay order");
        match unheard.due.front() {
            Some(first) => *first == seq,
            None => true,
        }
    }

    /// Wait until the answer at `seq` may go to the script.
    pub(super) async fn turn_of(&self, seq: u64) {
        let mut may_go = self.ask(seq);
        while !may_go {
            // Made before the check, so a change between the two is heard.
            let moved = self.moved.notified();
            if self.is_turn_of(seq) {
                return;
            }
            if tokio::time::timeout(self.longest_thought, moved)
                .await
                .is_err()
            {
                tracing::warn!(
                    seq,
                    "a workflow run taken up again asks no more for what it had finished; giving it its answers as they come"
                );
                self.end();
            }
            may_go = self.is_turn_of(seq);
        }
    }

    /// Whether the answer at `seq` is one the journal held and the script has
    /// asked for and not heard.
    fn is_owed(&self, seq: u64) -> bool {
        let unheard = self.state.lock().expect("replay order");
        unheard.asked.contains(&seq)
    }

    /// The script has the answer at `seq`: the next may go.
    fn heard(&self, seq: u64) {
        self.change(|unheard| {
            unheard.due.retain(|due| *due != seq);
            unheard.asked.remove(&seq);
        });
    }

    /// Let every waiting answer go: there is no order left to keep.
    pub(super) fn end(&self) {
        self.change(|unheard| *unheard = Unheard::default());
    }
}

/// One command's way to answer the script: its position in the journal, and
/// when the script's side has taken the answer, where that side says so.
#[derive(Clone)]
pub(super) struct Answering {
    run_id: Uuid,
    order: Arc<ReplayOrder>,
    seq: u64,
    heard: Option<CancellationToken>,
}

impl Answering {
    /// Claims the answer's place at once. A task that is to give it may run
    /// only after the command loop has gone past its position, which would
    /// take it for one never asked for.
    pub(super) fn new(
        run_id: Uuid,
        order: Arc<ReplayOrder>,
        seq: u64,
        heard: Option<CancellationToken>,
    ) -> Self {
        order.ask(seq);
        Self {
            run_id,
            order,
            seq,
            heard,
        }
    }

    /// Answer from the command loop: at once if the turn has come, and
    /// otherwise beside the loop, which goes on reading, since what must be
    /// heard first may be asked for by a command still to be read.
    pub(super) fn answer<T: Send + 'static>(
        self,
        reply: oneshot::Sender<T>,
        answer: T,
        parking: &RunParking,
        beside: &mut JoinSet<()>,
    ) {
        if !self.order.is_turn_of(self.seq) {
            let work = parking.begin_work();
            beside.spawn(self.give(work, reply, answer));
            return;
        }
        let _ = reply.send(answer);
        if self.order.is_owed(self.seq) {
            beside.spawn(self.pass_the_turn_on());
        }
    }

    /// Answer from beside the command loop, once the turn has come. `work`
    /// settles before the answer goes, so that a script which hears it and
    /// asks to park finds nothing in flight.
    pub(super) async fn give<T>(self, work: WorkTicket, reply: oneshot::Sender<T>, answer: T) {
        self.order.turn_of(self.seq).await;
        let run_id = self.run_id;
        let settled = work.settle();
        let _ = reply.send(answer);
        self.pass_the_turn_on().await;
        settled.hand_off(run_id).await;
    }

    async fn pass_the_turn_on(self) {
        if self.order.is_owed(self.seq) {
            if let Some(heard) = self.heard {
                heard.cancelled().await;
            }
            self.order.heard(self.seq);
        }
    }
}

#[cfg(test)]
mod tests;
