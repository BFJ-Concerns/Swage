//! State shared by the calls made for one live piece of work.
//!
//! Start one [`LiveWork`] before the initiating turn selects a model.
//! Delegated turns inherit it, including during preparation. A later
//! independent message starts fresh, even in the same session. Attribution,
//! cost and cancellation still belong to the turn or call they describe.
//!
//! Awaited calls inherit the scope. At a task boundary capture it on the
//! sending side, e.g. `tokio::spawn(work.within(child))`. Keep the handle
//! on a plugin invocation or pending ending and restore it around its
//! callbacks. A detached child or a hook waiting for an ending to be
//! recorded can outlive the parent. State expires with its last owner.
//! A cached provider or a durable record must never own it.
//!
//! A check serving several callers uses a [`SharedCall`]. Consult its
//! participants at the point of use. A result from an actual shared
//! request belongs to each participant. One caller's earlier result stays
//! its own, even if that result prevents the shared request from leaving.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

/// One root's state. Give each concern its own synchronised field here.
/// Account-specific facts within a root are keyed by
/// [`ProviderAccount`](swage_config::ProviderAccount).
#[derive(Default)]
pub struct WorkState {}

/// Clones carry the same live state across tasks.
#[derive(Clone)]
pub struct LiveWork {
    roots: Arc<Mutex<Vec<Arc<WorkState>>>>,
}

tokio::task_local! {
    static CURRENT: LiveWork;
}

impl Default for LiveWork {
    /// A new, independent piece of work.
    fn default() -> Self {
        Self {
            roots: Arc::new(Mutex::new(vec![Arc::default()])),
        }
    }
}

impl LiveWork {
    /// Capture before spawning. Only an entry point that can start
    /// independent work should use `unwrap_or_default()` here.
    pub fn current() -> Option<Self> {
        CURRENT.try_with(Clone::clone).ok()
    }

    pub fn within<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }

    /// A snapshot of the roots this call serves, each once. The lock is
    /// released before the caller reads or updates any of their state.
    /// Carry the live handle across a wait and take a fresh snapshot after.
    pub fn participants(&self) -> Vec<Arc<WorkState>> {
        self.roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Only the scheduler of a shared call can enrol further callers.
/// The call has its own list, so joining it never joins the callers'
/// other requests. Tasks already serving the call see later arrivals.
pub struct SharedCall(LiveWork);

impl SharedCall {
    pub fn new(first: &LiveWork) -> Self {
        Self(LiveWork {
            roots: Arc::new(Mutex::new(first.participants())),
        })
    }

    pub fn include(&self, caller: &LiveWork) {
        let incoming = caller.participants();
        let mut participants = self.0.roots.lock().unwrap_or_else(PoisonError::into_inner);
        for root in incoming {
            if !participants.iter().any(|held| Arc::ptr_eq(held, &root)) {
                participants.push(root);
            }
        }
    }

    pub fn within<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        self.0.clone().within(future)
    }
}
