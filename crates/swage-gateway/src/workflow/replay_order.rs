//! The order in which a run's script hears its answers, first and again.
//!
//! A run that is taken up again runs its script from the start, and its
//! journal answers for what it had finished. A script may go by whichever
//! answer came first, so it has to hear them in the same order both times.
//! The rule is: **answers reach the script one at a time, each once the
//! script has done all that the one before led it to; the journal records
//! them in the order they were given; a run taken up again gives what its
//! journal holds in that order, and nothing new before the last of it; and an
//! answer waiting its turn holds nothing that another command needs.**
//! [`ReplayOrder`] keeps the order, and the command loop sends every answer
//! through it.
//!
//! Without the pause between two answers, what the first led the script to
//! ask for and what the second did could take their positions in the journal
//! either way round. The script has done all it can once its engine goes idle.
//!
//! An answer has been heard once the script's side has taken it, not once it
//! was sent, since two answers sent together can be taken in either order.
//!
//! A result is entered in the journal some time before the script can have it,
//! and another answer may be given in between. So before an answer goes, the
//! journal puts behind it every result the script has yet to hear. What has
//! been heard comes first there at every moment, whenever the run stops.
//!
//! What an earlier answer waits on may never be asked for: the script has
//! ended, or it took another way than it first did. A run never stands still
//! for that. A position the script has gone past is waited for no longer,
//! and where the script asks for nothing in the time its engine would let it
//! think, skip missing calls while keeping the order of the rest.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use swage_storage::{Storage, WorkflowJournalRecord};
use swage_workflow::EngineLimits;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::host::HostCommandAdmission;
use super::parking::{RunParking, WorkTicket};

/// The order in which one engine generation's answers reach its script.
pub(super) struct ReplayOrder {
    state: StdMutex<Unheard>,
    /// Told of every change to `state`.
    moved: Notify,
    /// Whether the script has done all it can, where its engine tells.
    script_idle: Option<watch::Receiver<bool>>,
    /// How long the script may ask for nothing before what it has not asked
    /// for is taken never to come: an engine ends a script that thinks for
    /// longer.
    longest_thought: Duration,
}

/// The journal's answers the script has not heard yet, by their positions in
/// the journal, and the answer it is hearing now.
#[derive(Default)]
struct Unheard {
    /// The one heard first is at the front.
    due: VecDeque<u64>,
    /// Those the script has asked for in this generation.
    asked: HashSet<u64>,
    /// After a gap times out, only requested answers hold up the script.
    /// Keep the other positions in case hearing one leads it to ask for more.
    skip_unasked: bool,
    /// The script can be idle with follow-up calls still in the queue or
    /// in the loop's hand. Only a caught-up loop can tell which are absent.
    commands_pending: Arc<AtomicBool>,
    /// An answer is with the script, which may not be done with it.
    giving: Option<u64>,
    /// Once the script has gone, draining commands can settle their work
    /// but cannot change what it heard.
    ended: bool,
    /// The commands whose answers may be in the journal and have yet to be
    /// given.
    waiting: HashSet<u64>,
    /// The first position the loop has yet to be done with. The result of the
    /// command it has in hand may be in the journal too.
    in_hand: u64,
}

impl Unheard {
    /// A timeout can skip a missing command, never a hand-off or an
    /// answer whose task has yet to run.
    fn missing_command(&self) -> Option<u64> {
        if self.ended
            || self.giving.is_some()
            || self.skip_unasked
            || self.commands_pending.load(Ordering::SeqCst)
        {
            return None;
        }
        self.due
            .front()
            .copied()
            .filter(|seq| !self.asked.contains(seq))
    }

    /// The script has heard the answer at `seq`, or is about to.
    fn is_heard(&mut self, seq: u64) {
        self.waiting.remove(&seq);
        self.in_hand = self.in_hand.max(seq + 1);
    }

    /// Take the turn for the answer at `seq`, if it has come. Says whether
    /// the journal held that answer already.
    fn take_turn(&mut self, seq: u64) -> Option<bool> {
        if self.ended {
            // Draining has no script left to hear an answer. Keep every
            // journal position and release all waiting tasks together.
            return Some(true);
        }
        if self.giving.is_some() {
            return None;
        }
        let skip = self.skip_unasked && !self.commands_pending.load(Ordering::SeqCst);
        let first = self
            .due
            .iter()
            .copied()
            .find(|due| !skip || self.asked.contains(due));
        if first.is_some_and(|due| due != seq) {
            return None;
        }
        self.giving = Some(seq);
        self.is_heard(seq);
        Some(first.is_some())
    }
}

impl ReplayOrder {
    pub(super) fn new(
        replay: &[WorkflowJournalRecord],
        admission: &StdMutex<HostCommandAdmission>,
    ) -> Self {
        let mut settled = replay
            .iter()
            .filter(|entry| matches!(entry.status.as_str(), "completed" | "failed"))
            .filter_map(|entry| entry.completed_order.map(|order| (order, entry.seq)))
            .collect::<Vec<_>>();
        settled.sort_unstable();
        Self::first_heard(
            settled.into_iter().map(|(_, seq)| seq).collect(),
            &admission.lock().expect("host command admission"),
        )
    }

    fn first_heard(due: VecDeque<u64>, admission: &HostCommandAdmission) -> Self {
        Self {
            state: StdMutex::new(Unheard {
                due,
                commands_pending: admission.commands_pending.clone(),
                ..Default::default()
            }),
            moved: Notify::new(),
            script_idle: admission.script_idle.clone(),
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
            unheard.in_hand = next;
            let Unheard { due, asked, .. } = unheard;
            due.retain(|seq| *seq >= next || asked.contains(seq));
        });
    }

    /// Whether the run must stay awake for a command still to come.
    pub(super) fn expects_a_command(&self) -> bool {
        let unheard = self.state.lock().expect("replay order");
        !unheard.skip_unasked && unheard.due.iter().any(|seq| !unheard.asked.contains(seq))
    }

    /// The script has asked for the answer at `seq`, which may be entered in
    /// the journal from now on.
    pub(super) fn ask(&self, seq: u64) {
        let mut unheard = self.state.lock().expect("replay order");
        // Polling the same open question is not progress by the script.
        if unheard.waiting.insert(seq) {
            if unheard.due.contains(&seq) {
                unheard.asked.insert(seq);
            }
            self.moved.notify_waiters();
        }
    }

    /// Take the turn for the answer at `seq` if it can go at once. Says
    /// whether the journal held that answer already.
    fn take_turn_at_once(&self, seq: u64) -> Option<bool> {
        self.state.lock().expect("replay order").take_turn(seq)
    }

    /// What the script has yet to hear as it takes the answer at `seq`: the
    /// positions asked for, and the first the loop has yet to be done with.
    pub(super) fn still_unheard(&self, seq: u64) -> (Vec<u64>, u64) {
        let mut unheard = self.state.lock().expect("replay order");
        unheard.is_heard(seq);
        (unheard.waiting.iter().copied().collect(), unheard.in_hand)
    }

    /// Have the journal hold the result at `seq` before all those the script
    /// has yet to hear. An answer still goes to the script where that could
    /// not be recorded.
    pub(super) async fn put_before_the_unheard(
        &self,
        storage: &dyn Storage,
        run_id: Uuid,
        seq: u64,
    ) {
        if self.state.lock().expect("replay order").ended {
            return;
        }
        let (unheard, from) = self.still_unheard(seq);
        if let Err(error) = storage
            .order_workflow_answer(run_id, seq, unheard, from)
            .await
        {
            tracing::warn!(%run_id, seq, %error, "could not record when a workflow's script heard an answer");
        }
    }

    /// Wait until `ready` gives something, and return it.
    async fn when<T>(&self, seq: u64, ready: impl Fn(&mut Unheard) -> Option<T>) -> T {
        loop {
            // Made before the check, so a change between the two is heard.
            let moved = self.moved.notified();
            let missing = {
                let mut unheard = self.state.lock().expect("replay order");
                if let Some(result) = ready(&mut unheard) {
                    return result;
                }
                unheard.missing_command()
            };
            let Some(missing) = missing else {
                moved.await;
                continue;
            };
            if tokio::time::timeout(self.longest_thought, moved)
                .await
                .is_err()
            {
                let mut unheard = self.state.lock().expect("replay order");
                if unheard.missing_command() == Some(missing) {
                    tracing::warn!(
                        seq,
                        missing,
                        "a workflow script did not ask for its next recorded answer"
                    );
                    unheard.skip_unasked = true;
                    self.moved.notify_waiters();
                }
            }
        }
    }

    /// A timer takes its turn when it fires and keeps it until the script
    /// confirms or abandons it. Otherwise a watched answer could overtake
    /// the timer in the journal after losing the race in the script.
    pub(super) async fn fire(&self, seq: u64, abandon: &CancellationToken) -> bool {
        self.when(seq, |unheard| {
            if abandon.is_cancelled() || unheard.ended {
                Some(false)
            } else {
                unheard.take_turn(seq).map(|_| true)
            }
        })
        .await
    }

    pub(super) fn release(&self, seq: u64) {
        self.change(|unheard| {
            if unheard.giving == Some(seq) {
                unheard.giving = None;
            }
            unheard.waiting.remove(&seq);
            unheard.due.retain(|due| *due != seq);
            unheard.asked.remove(&seq);
        });
    }

    /// The script has the answer at `seq`: the next may go once it has done
    /// all it can with this one.
    pub(super) async fn heard(&self, seq: u64, heard: Option<CancellationToken>) {
        if let Some(heard) = heard {
            heard.cancelled().await;
        }
        if let Some(mut idle) = self.script_idle.clone() {
            // An engine that has ended counts as idle, and none is at work for
            // longer than it lets a script think.
            let _ = tokio::time::timeout(self.longest_thought, idle.wait_for(|idle| *idle)).await;
        }
        self.release(seq);
    }

    /// Let every waiting answer go: there is no order left to keep.
    pub(super) fn end(&self) {
        self.change(|unheard| {
            unheard.ended = true;
        });
    }
}

/// One command's way to answer the script: its position in the journal, and
/// when the script's side has taken the answer, where that side says so.
#[derive(Clone)]
pub(super) struct Answering {
    storage: Arc<dyn Storage>,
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
        storage: Arc<dyn Storage>,
        run_id: Uuid,
        order: Arc<ReplayOrder>,
        seq: u64,
        heard: Option<CancellationToken>,
    ) -> Self {
        order.ask(seq);
        Self {
            storage,
            run_id,
            order,
            seq,
            heard,
        }
    }

    /// Answer from the command loop: at once if the turn has come, and
    /// otherwise beside the loop, which goes on reading, since what must be
    /// heard first may be asked for by a command still to be read.
    pub(super) async fn answer<T: Send + 'static>(
        self,
        reply: oneshot::Sender<T>,
        answer: T,
        parking: &RunParking,
        beside: &mut JoinSet<()>,
    ) {
        let Some(in_the_journal) = self.order.take_turn_at_once(self.seq) else {
            let work = parking.begin_work();
            #[cfg(test)]
            let run_id = self.run_id;
            beside.spawn(self.give(work, reply, answer));
            #[cfg(test)]
            super::staged_pauses::workflow_pause_test_hook::pause(
                super::staged_pauses::PAUSE_REPLAY_WAIT,
                run_id,
            )
            .await;
            return;
        };
        self.settle_its_place(in_the_journal, &reply).await;
        let _ = reply.send(answer);
        beside.spawn(self.pass_the_turn_on());
    }

    /// Answer from beside the command loop, once the turn has come. `work`
    /// settles before the answer goes, so that a script which hears it and
    /// asks to park finds nothing in flight.
    pub(super) async fn give<T>(self, work: WorkTicket, reply: oneshot::Sender<T>, answer: T) {
        let seq = self.seq;
        let in_the_journal = self.order.when(seq, |unheard| unheard.take_turn(seq)).await;
        self.settle_its_place(in_the_journal, &reply).await;
        let run_id = self.run_id;
        let settled = work.settle();
        let _ = reply.send(answer);
        self.pass_the_turn_on().await;
        settled.hand_off(run_id).await;
    }

    async fn settle_its_place<T>(&self, in_the_journal: bool, reply: &oneshot::Sender<T>) {
        if !reply.is_closed() && !in_the_journal {
            self.order
                .put_before_the_unheard(self.storage.as_ref(), self.run_id, self.seq)
                .await;
        }
    }

    async fn pass_the_turn_on(self) {
        self.order.heard(self.seq, self.heard).await;
        #[cfg(test)]
        super::staged_pauses::workflow_pause_test_hook::pause(
            super::staged_pauses::PAUSE_AFTER_ANSWER,
            self.run_id,
        )
        .await;
    }
}

#[cfg(test)]
mod tests;
