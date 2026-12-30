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

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use swage_config::ProviderAccount;
use swage_core::ProviderError;

/// One root's state. Give each concern its own synchronised field here.
/// Account-specific facts within a root are keyed by
/// [`ProviderAccount`](swage_config::ProviderAccount).
#[derive(Default)]
pub struct WorkState {
    refused: Arc<Mutex<HashMap<ProviderAccount, RefusedRequest>>>,
    // A resumed run can set aside a particular refusal. The original
    // turn keeps it, and a subsequent refusal applies to both.
    recovered: HashMap<ProviderAccount, Instant>,
}

/// The request on which a server refused an account's key.
struct RefusedRequest {
    at: Instant,
    provider: String,
    model: Option<String>,
}

/// Clones carry the same live state across tasks.
#[derive(Clone)]
pub struct LiveWork {
    roots: Arc<Mutex<Vec<Arc<WorkState>>>>,
    // Only the adapter knows which account it will actually use. Carry
    // that choice to the last check after a wrapper has prepared the call.
    account: Option<Arc<ProviderAccount>>,
}

tokio::task_local! {
    static CURRENT: LiveWork;
}

impl Default for LiveWork {
    /// A new, independent piece of work.
    fn default() -> Self {
        Self {
            account: None,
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

    pub fn for_account(mut self, account: ProviderAccount) -> Self {
        self.account = Some(Arc::new(account));
        self
    }

    /// Reconsider refusals once, when work that was waiting resumes.
    /// Only the resumed callers see the recovery. They still share new
    /// refusals with everyone who was doing the same work.
    pub fn resumed(&self, recovered: impl Fn(&ProviderAccount, Instant) -> bool) -> Self {
        let roots = self
            .participants()
            .into_iter()
            .map(|root| {
                let mut released = root.recovered.clone();
                for (account, refusal) in root
                    .refused
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                {
                    if recovered(account, refusal.at) {
                        released.insert(account.clone(), refusal.at);
                    }
                }
                Arc::new(WorkState {
                    refused: Arc::clone(&root.refused),
                    recovered: released,
                })
            })
            .collect();
        Self {
            roots: Arc::new(Mutex::new(roots)),
            account: None,
        }
    }

    /// Why a request to this account is held back: its key was refused
    /// earlier in the same work. The failure is this machine's own, so it
    /// is never the server's refusal over again.
    pub fn refusal(&self) -> Option<ProviderError> {
        let account = self.account.as_ref()?;
        self.participants().iter().find_map(|root| {
            root.refused
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(account.as_ref())
                .filter(|refusal| root.recovered.get(account.as_ref()) != Some(&refusal.at))
                .map(|refused| ProviderError::KeyRefusedBefore {
                    provider: refused.provider.clone(),
                    model: refused.model.clone(),
                })
        })
    }

    /// Only a refusal from the server belongs to every caller. A local
    /// refusal to resend must never spread to another participant.
    /// Return whether the server refused this account, so that only
    /// that event can stop other pending requests on the account.
    pub fn refused(&self, error: &ProviderError) -> bool {
        if let Some(account) = &self.account
            && let ProviderError::Auth { provider, model } = error
        {
            let at = Instant::now();
            for root in self.participants() {
                root.refused
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(
                        account.as_ref().clone(),
                        RefusedRequest {
                            at,
                            provider: provider.clone(),
                            model: model.clone(),
                        },
                    );
            }
            true
        } else {
            false
        }
    }

    pub fn opening<T>(&self, make: impl FnOnce() -> T) -> T {
        CURRENT.sync_scope(self.clone(), make)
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

/// `future`, for a task of its own: it goes on in the work that makes it,
/// where there is any.
pub fn carried<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let work = LiveWork::current();
    async move {
        match work {
            Some(work) => work.within(future).await,
            None => future.await,
        }
    }
}

/// Only the scheduler of a shared call can enrol further callers.
/// The call has its own list, so joining it never joins the callers'
/// other requests. Tasks already serving the call see later arrivals.
pub struct SharedCall(LiveWork);

impl SharedCall {
    pub fn new(first: &LiveWork) -> Self {
        Self(LiveWork {
            account: None,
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

    /// The work of every caller, those still to join included, for a
    /// further call made on their behalf.
    pub fn callers(&self) -> LiveWork {
        self.0.clone()
    }

    pub fn within<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        self.0.clone().within(future)
    }
}
