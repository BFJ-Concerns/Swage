//! Order changes of a session's authority with work that reads it.
//!
//! Admit work before its first read of the session. Its admission travels
//! with any spawned task that can still start work under those permissions.
//! A preset writer takes the transition before reading the current preset
//! or confirmation. For a change that supersedes running work, it calls
//! `stop_and_drain` before committing, and holds the transition through
//! publication. Opening a confirmation alone needs no drain.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

type SessionGate = AsyncMutex<Vec<RunningWork>>;

#[derive(Default)]
pub(crate) struct SessionAuthority {
    gates: Mutex<HashMap<Uuid, Weak<SessionGate>>>,
}

struct RunningWork {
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
        let stopped_by_transition = Arc::new(AtomicBool::new(false));
        let mut running = gate.lock().await;
        running.retain(|work| !work.ended.is_cancelled());
        running.push(RunningWork {
            stop,
            stopped_by_transition: Arc::clone(&stopped_by_transition),
            ended: ended.clone(),
        });
        drop(running);
        Arc::new(Admission {
            _gate: gate,
            stopped_by_transition,
            _ended: ended.drop_guard(),
        })
    }

    pub(crate) async fn transition(&self, session: Uuid) -> SessionTransition {
        SessionTransition {
            running: self.gate(session).lock_owned().await,
            stopped: 0,
        }
    }
}

#[must_use = "hold the admission until the work and its children have ended"]
pub(crate) struct Admission {
    /// Keeps the session's gate, and the work registered at it, for as long
    /// as the work runs: the session's authority holds it only weakly.
    _gate: Arc<SessionGate>,
    stopped_by_transition: Arc<AtomicBool>,
    _ended: DropGuard,
}

impl Admission {
    /// Whether a change to the session's authority stopped this work, as
    /// against a person's Stop or a shutdown cancelling it.
    pub(crate) fn is_stopped_by_transition(&self) -> bool {
        self.stopped_by_transition.load(Ordering::Acquire)
    }
}

#[must_use = "hold the transition while reading and changing the session's authority"]
pub(crate) struct SessionTransition {
    running: OwnedMutexGuard<Vec<RunningWork>>,
    /// How many executions this transition has stopped.
    stopped: usize,
}

impl SessionTransition {
    /// Cancel every admitted execution, including those still configuring
    /// themselves, and wait for each to end. New admissions wait at the
    /// gate. A cancelled caller leaves the registrations intact for the next
    /// transition to drain. Returns how many were still running and were
    /// stopped.
    pub(crate) async fn stop_and_drain(&mut self) -> usize {
        let mut stopped = 0;
        for work in self
            .running
            .iter()
            .filter(|work| !work.ended.is_cancelled())
        {
            work.stopped_by_transition.store(true, Ordering::Release);
            work.stop.cancel();
            stopped += 1;
        }
        for work in self.running.iter() {
            work.ended.cancelled().await;
        }
        self.running.clear();
        self.stopped += stopped;
        stopped
    }

    /// Whether this transition stopped work that was still running, so that
    /// whoever made the change can say it was what stopped the work.
    pub(crate) fn stopped_running_work(&self) -> bool {
        self.stopped > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_transition_stops_every_admission_and_waits_for_each_to_end() {
        let authority = SessionAuthority::default();
        let session = Uuid::new_v4();
        let mut stops = Vec::new();
        for _ in 0..2 {
            let stop = CancellationToken::new();
            let admission = authority.admit(session, stop.clone()).await;
            stops.push(stop.clone());
            // Work ends the way a turn does: by dropping its admission.
            tokio::spawn(async move {
                stop.cancelled().await;
                assert!(admission.is_stopped_by_transition());
                drop(admission);
            });
        }

        authority.transition(session).await.stop_and_drain().await;

        assert!(stops.iter().all(CancellationToken::is_cancelled));
    }

    #[tokio::test]
    async fn a_transition_says_whether_it_stopped_running_work() {
        let authority = SessionAuthority::default();
        let session = Uuid::new_v4();

        // Nothing was running, so nothing was stopped.
        let mut idle = authority.transition(session).await;
        assert_eq!(idle.stop_and_drain().await, 0);
        assert!(!idle.stopped_running_work());
        drop(idle);

        let stop = CancellationToken::new();
        let admission = authority.admit(session, stop.clone()).await;
        tokio::spawn(async move {
            stop.cancelled().await;
            drop(admission);
        });
        let mut transition = authority.transition(session).await;
        assert!(!transition.stopped_running_work());
        assert_eq!(transition.stop_and_drain().await, 1);
        assert!(transition.stopped_running_work());
    }
}
