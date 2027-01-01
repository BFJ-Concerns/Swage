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
    sync::{Arc, Mutex, OnceLock, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use crate::turn::ActiveHelpers;

type SessionGate = AsyncMutex<Vec<RunningWork>>;

#[derive(Default)]
pub(crate) struct SessionAuthority {
    gates: Mutex<HashMap<Uuid, Weak<SessionGate>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthorityChange {
    Permissions,
    Removal,
}

/// A delegated turn inherits cancellation from its starter. Retain just
/// the cause, so a detached child never holds its starter's gate open.
#[derive(Clone, Debug, Default)]
pub(crate) struct AuthorityStop {
    own: Arc<OnceLock<AuthorityChange>>,
    starter: Option<Arc<AuthorityStop>>,
}

impl AuthorityStop {
    pub(crate) fn child(&self) -> Self {
        Self {
            starter: Some(Arc::new(self.clone())),
            ..Self::default()
        }
    }

    /// Record what stopped this work after its admission had ended. The first
    /// cause stands.
    pub(crate) fn stopped_by(&self, change: AuthorityChange) {
        self.own.get_or_init(|| change);
    }

    pub(crate) fn permission_message(&self) -> Option<&'static str> {
        if let Some(change) = self.own.get() {
            return (*change == AuthorityChange::Permissions)
                .then_some(crate::permission_preset::STOPPED_BY_SWITCH);
        }
        let mut current = self.starter.as_deref()?;
        loop {
            match current.own.get() {
                Some(AuthorityChange::Permissions) => {
                    return Some(
                        "Stopped because permissions changed in a conversation that started this work.",
                    );
                }
                Some(AuthorityChange::Removal) => return None,
                None => current = current.starter.as_deref()?,
            }
        }
    }
}

struct RunningWork {
    stop: CancellationToken,
    /// Set when a transition stops the work, shared with its admission.
    stopped_by_transition: Arc<OnceLock<AuthorityChange>>,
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
        self.admit_with_stop(session, stop, &AuthorityStop::default())
            .await
    }

    pub(crate) async fn admit_with_stop(
        &self,
        session: Uuid,
        stop: CancellationToken,
        cause: &AuthorityStop,
    ) -> Arc<Admission> {
        let gate = self.gate(session);
        let ended = CancellationToken::new();
        let stopped_by_transition = Arc::clone(&cause.own);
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
            session,
            running: self.gate(session).lock_owned().await,
        }
    }
}

#[must_use = "hold the admission until the work and its children have ended"]
pub(crate) struct Admission {
    /// Keeps the session's gate, and the work registered at it, for as long
    /// as the work runs: the session's authority holds it only weakly.
    _gate: Arc<SessionGate>,
    stopped_by_transition: Arc<OnceLock<AuthorityChange>>,
    _ended: DropGuard,
}

impl Admission {
    pub(crate) fn authority_stop(&self) -> AuthorityStop {
        AuthorityStop {
            own: self.stopped_by_transition.clone(),
            starter: None,
        }
    }

    /// Which change to the session's authority stopped this work, as
    /// against a person's Stop or a shutdown cancelling it.
    pub(crate) fn stopped_by(&self) -> Option<AuthorityChange> {
        self.stopped_by_transition.get().copied()
    }
}

#[must_use = "hold the transition while reading and changing the session's authority"]
pub(crate) struct SessionTransition {
    session: Uuid,
    running: OwnedMutexGuard<Vec<RunningWork>>,
}

impl SessionTransition {
    /// Cancel every admitted execution, including those still configuring
    /// themselves, and wait for each to end. New admissions wait at the
    /// gate. The `helpers` working beside the session are stopped too, those
    /// whose sender has ended among them, but not waited for: one of them may
    /// be what asked for the change. A cancelled caller leaves the registrations intact for the next
    /// transition to drain. Returns how many were still running and were
    /// stopped.
    pub(crate) async fn stop_and_drain(
        &mut self,
        change: AuthorityChange,
        helpers: &ActiveHelpers,
    ) -> usize {
        let mut stopped = 0;
        for work in self
            .running
            .iter()
            .filter(|work| !work.ended.is_cancelled())
        {
            // Keep the first cause, including a Stop already in progress.
            if !work.stop.is_cancelled() {
                work.stopped_by_transition.get_or_init(|| change);
                work.stop.cancel();
            }
            stopped += 1;
        }
        for work in self.running.iter() {
            work.ended.cancelled().await;
        }
        self.running.clear();
        // Whatever could send off another has ended.
        stopped + helpers.stop_with_session(self.session, change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn helpers_inherit_the_permission_stop_without_holding_the_starter_open() {
        let authority = SessionAuthority::default();
        let session = Uuid::new_v4();
        let stop = CancellationToken::new();
        let admission = authority.admit(session, stop.clone()).await;
        let starter = admission.authority_stop();
        let helper = starter.child();
        let nested = helper.child();
        let sibling = starter.child();
        let removed = sibling.child();
        removed.own.set(AuthorityChange::Removal).unwrap();
        assert_eq!(nested.permission_message(), None);
        tokio::spawn(async move {
            stop.cancelled().await;
            drop(admission);
        });
        authority
            .transition(session)
            .await
            .stop_and_drain(AuthorityChange::Permissions, &ActiveHelpers::default())
            .await;
        assert_eq!(
            starter.permission_message(),
            Some(crate::permission_preset::STOPPED_BY_SWITCH)
        );
        assert_eq!(
            nested.permission_message(),
            Some("Stopped because permissions changed in a conversation that started this work.")
        );
        assert_eq!(helper.permission_message(), nested.permission_message());
        assert_eq!(sibling.permission_message(), nested.permission_message());
        assert_eq!(removed.permission_message(), None);
        let next = authority.admit(session, CancellationToken::new()).await;
        assert_eq!(next.authority_stop().child().permission_message(), None);
    }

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
                assert_eq!(admission.stopped_by(), Some(AuthorityChange::Removal));
                drop(admission);
            });
        }

        authority
            .transition(session)
            .await
            .stop_and_drain(AuthorityChange::Removal, &ActiveHelpers::default())
            .await;

        assert!(stops.iter().all(CancellationToken::is_cancelled));
    }

    #[tokio::test]
    async fn a_permissions_change_does_not_claim_a_stop_already_in_progress() {
        let authority = SessionAuthority::default();
        let session = Uuid::new_v4();
        let stop = CancellationToken::new();
        let admission = authority.admit(session, stop.clone()).await;
        stop.cancel();
        let mut transition = authority.transition(session).await;
        let helpers = ActiveHelpers::default();
        let drain = transition.stop_and_drain(AuthorityChange::Permissions, &helpers);
        tokio::pin!(drain);
        assert!(futures::poll!(&mut drain).is_pending());
        assert_eq!(admission.stopped_by(), None);
        drop(admission);
        drain.await;
    }
}
