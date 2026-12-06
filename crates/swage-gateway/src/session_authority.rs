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
    sync::{Arc, Mutex, Weak},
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
        let mut running = gate.lock().await;
        running.retain(|work| !work.ended.is_cancelled());
        running.push(RunningWork {
            stop,
            ended: ended.clone(),
        });
        drop(running);
        Arc::new(Admission {
            _gate: gate,
            _ended: ended.drop_guard(),
        })
    }

    pub(crate) async fn transition(&self, session: Uuid) -> SessionTransition {
        SessionTransition(self.gate(session).lock_owned().await)
    }
}

#[must_use = "hold the admission until the work and its children have ended"]
pub(crate) struct Admission {
    _gate: Arc<SessionGate>,
    _ended: DropGuard,
}

#[must_use = "hold the transition while reading and changing the session's authority"]
pub(crate) struct SessionTransition(OwnedMutexGuard<Vec<RunningWork>>);

impl SessionTransition {
    /// Cancel every admitted execution, including those still configuring
    /// themselves. New admissions wait at the gate. A cancelled caller
    /// leaves the registrations intact for the next transition to drain.
    pub(crate) async fn stop_and_drain(&mut self) {
        for work in self.0.iter().filter(|work| !work.ended.is_cancelled()) {
            work.stop.cancel();
        }
        for work in self.0.iter() {
            work.ended.cancelled().await;
        }
        self.0.clear();
    }
}
