//! Order changes of a session's authority with work that reads it.
//!
//! Admit work before its first read of the session. Its admission travels
//! with any spawned task that can still start work under those permissions.
//! A preset writer takes the transition before reading the current preset
//! or confirmation. For a change that supersedes running work, it calls
//! `stop_and_drain` before committing, and holds the transition through
//! publication. Opening a confirmation alone needs no drain.
//!
//! Admitted work can change the authority it runs under: a tool call that
//! switches the preset of the session whose turn is running it. That writer
//! takes the transition from its own admission ([`Admission::transition`])
//! where another writer asks the session's authority for it, and then
//! follows the same order. `stop_and_drain` stops and waits for every other
//! admitted execution and spares the one making the transition, which would
//! otherwise wait for its own end; it marks that work superseded instead.
//! Superseded work finishes the call it is in — the one committing and
//! recording the change — and starts no other: whatever starts a call under
//! an admission asks [`Admission::is_superseded`] first and refuses the call
//! when the answer is yes. The work stays registered, so a later transition
//! stops and drains it like any other.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

type SessionGate = AsyncMutex<Vec<RunningWork>>;

#[derive(Default)]
pub(crate) struct SessionAuthority {
    gates: Mutex<HashMap<Uuid, Weak<SessionGate>>>,
    admitted: AtomicU64,
}

struct RunningWork {
    /// Which admission registered the work, unique within the gateway.
    admission: u64,
    stop: CancellationToken,
    /// Set when a transition stops the work, shared with its admission.
    stopped_by_transition: Arc<AtomicBool>,
    ended: CancellationToken,
}

impl SessionAuthority {
    fn gate(&self, session: Uuid) -> Arc<SessionGate> {
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(gate) = gates.get(&session).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() != 0);
        let gate = Arc::new(SessionGate::default());
        gates.insert(session, Arc::downgrade(&gate));
        gate
    }

    pub(crate) async fn admit(&self, session: Uuid, stop: CancellationToken) -> Arc<Admission> {
        let gate = self.gate(session);
        let ended = CancellationToken::new();
        let id = self.admitted.fetch_add(1, Ordering::Relaxed);
        let stopped_by_transition = Arc::new(AtomicBool::new(false));
        let mut running = gate.lock().await;
        running.retain(|work| !work.ended.is_cancelled());
        running.push(RunningWork {
            admission: id,
            stop,
            stopped_by_transition: Arc::clone(&stopped_by_transition),
            ended: ended.clone(),
        });
        drop(running);
        Arc::new(Admission {
            id,
            gate,
            superseded: AtomicBool::new(false),
            stopped_by_transition,
            _ended: ended.drop_guard(),
        })
    }

    pub(crate) async fn transition(&self, session: Uuid) -> SessionTransition {
        SessionTransition {
            running: self.gate(session).lock_owned().await,
            initiator: None,
        }
    }
}

#[must_use = "hold the admission until the work and its children have ended"]
pub(crate) struct Admission {
    id: u64,
    gate: Arc<SessionGate>,
    superseded: AtomicBool,
    stopped_by_transition: Arc<AtomicBool>,
    _ended: DropGuard,
}

impl Admission {
    /// Take the transition of the session this work was admitted to, from
    /// inside the work: the transition a call makes when it changes the
    /// authority of the session whose turn is running it.
    pub(crate) async fn transition(self: &Arc<Self>) -> SessionTransition {
        SessionTransition {
            running: Arc::clone(&self.gate).lock_owned().await,
            initiator: Some(Arc::clone(self)),
        }
    }

    /// Whether this work's own transition replaced the authority it was
    /// admitted under. Superseded work starts no further call.
    pub(crate) fn is_superseded(&self) -> bool {
        self.superseded.load(Ordering::Acquire)
    }

    /// Whether a change to the session's authority stopped this work, as
    /// against a person's Stop or a shutdown cancelling it.
    pub(crate) fn is_stopped_by_transition(&self) -> bool {
        self.stopped_by_transition.load(Ordering::Acquire)
    }
}

#[must_use = "hold the transition while reading and changing the session's authority"]
pub(crate) struct SessionTransition {
    running: OwnedMutexGuard<Vec<RunningWork>>,
    /// The admitted work making this transition, when the writer is itself
    /// work admitted to the session.
    initiator: Option<Arc<Admission>>,
}

impl SessionTransition {
    /// Cancel every admitted execution, including those still configuring
    /// themselves, and wait for each to end. New admissions wait at the
    /// gate. A cancelled caller leaves the registrations intact for the next
    /// transition to drain.
    ///
    /// Admitted work making the transition is neither cancelled nor waited
    /// for. It is superseded from here on, whether or not the change it
    /// goes on to make is committed, and stays registered.
    pub(crate) async fn stop_and_drain(&mut self) {
        let initiator = self.initiator.as_deref();
        let superseded_here =
            |work: &RunningWork| initiator.is_some_and(|own| own.id == work.admission);
        if let Some(own) = initiator {
            own.superseded.store(true, Ordering::Release);
        }
        for work in self
            .running
            .iter()
            .filter(|work| !work.ended.is_cancelled() && !superseded_here(work))
        {
            work.stopped_by_transition.store(true, Ordering::Release);
            work.stop.cancel();
        }
        for work in self.running.iter().filter(|work| !superseded_here(work)) {
            work.ended.cancelled().await;
        }
        self.running.retain(|work| superseded_here(work));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One session with a turn admitted to it and other work beside the
    /// turn, each with the token that stops it.
    async fn session_with_two_admissions() -> (
        SessionAuthority,
        Uuid,
        (Arc<Admission>, CancellationToken),
        (Arc<Admission>, CancellationToken),
    ) {
        let authority = SessionAuthority::default();
        let session = Uuid::new_v4();
        let turn_stop = CancellationToken::new();
        let turn = authority.admit(session, turn_stop.clone()).await;
        let other_stop = CancellationToken::new();
        let other = authority.admit(session, other_stop.clone()).await;
        (authority, session, (turn, turn_stop), (other, other_stop))
    }

    /// Let stopped work end the way a turn does: by dropping its admission.
    fn end_when_stopped(admission: Arc<Admission>, stop: CancellationToken) {
        tokio::spawn(async move {
            stop.cancelled().await;
            drop(admission);
        });
    }

    #[tokio::test]
    async fn work_changing_its_own_session_is_spared_and_superseded() {
        let (_authority, _session, (turn, turn_stop), (other, other_stop)) =
            session_with_two_admissions().await;
        end_when_stopped(other, other_stop.clone());

        let mut transition = turn.transition().await;
        assert!(!turn.is_superseded());
        // Returns while the turn is still running: the turn is not waited for.
        transition.stop_and_drain().await;

        assert!(other_stop.is_cancelled());
        assert!(!turn_stop.is_cancelled());
        assert!(turn.is_superseded());
    }

    #[tokio::test]
    async fn a_later_transition_stops_and_drains_superseded_work() {
        let (authority, session, (turn, turn_stop), (other, other_stop)) =
            session_with_two_admissions().await;
        end_when_stopped(other, other_stop);
        turn.transition().await.stop_and_drain().await;

        end_when_stopped(turn, turn_stop.clone());
        authority.transition(session).await.stop_and_drain().await;

        assert!(turn_stop.is_cancelled());
    }
}
