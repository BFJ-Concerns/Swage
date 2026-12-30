//! Page reservations outlive the host's lifecycle lock. A reservation pins one
//! session's slot, including while its first navigation is opening the page.
//!
//! A page the person is using themselves is out of its slot, which turns
//! every call of the agent's away until the page is back in it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use swage_core::ToolError;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};
use tokio_util::sync::CancellationToken;

use super::PageSession;
use crate::tool::browser::hand_over_definition;

#[derive(Default)]
pub(super) struct SessionPages {
    entries: HashMap<String, PageUse>,
}

struct Slot {
    page: Option<PageSession>,
    last_used: Instant,
    idle: Duration,
}

#[derive(Clone)]
pub(super) struct PageUse {
    slot: Arc<Mutex<Slot>>,
    /// Whether the person has the page: no agent's call reaches it or opens
    /// another in its place. Changed only by whoever holds the slot, while
    /// its browser runs.
    with_person: Arc<watch::Sender<bool>>,
    /// The page the slot is for: the one in it, or the one the person took
    /// out of it. Changed only by whoever holds the slot.
    page_id: Arc<watch::Sender<Option<uuid::Uuid>>>,
    /// Held while the person's leaving of the page is told to whoever asked
    /// them to use it.
    leaving: Arc<Mutex<()>>,
    /// Serialise requests to take this page through publication in PersonPages.
    opening: Arc<Mutex<()>>,
    process_closed: CancellationToken,
    /// Whether a call of the session's has said that the browser closed.
    said_closed: Arc<AtomicBool>,
}

impl SessionPages {
    /// The session's slot in the browser `process_closed` tells of, made
    /// where it has none: one that went with an earlier browser is replaced.
    pub(super) fn reserve(
        &mut self,
        session_id: &str,
        process_closed: &CancellationToken,
    ) -> PageUse {
        if self.running(session_id).is_none() {
            self.entries.remove(session_id);
        }
        self.entries
            .entry(session_id.to_owned())
            .or_insert_with(|| PageUse {
                slot: Arc::new(Mutex::new(Slot {
                    page: None,
                    last_used: Instant::now(),
                    idle: Duration::ZERO,
                })),
                with_person: Arc::default(),
                page_id: Arc::default(),
                leaving: Arc::default(),
                opening: Arc::default(),
                process_closed: process_closed.clone(),
                said_closed: Arc::default(),
            })
            .clone()
    }

    /// The session's page, where the browser it is in still runs.
    pub(super) fn running(&self, session_id: &str) -> Option<PageUse> {
        self.entries
            .get(session_id)
            .filter(|entry| !entry.process_closed.is_cancelled())
            .cloned()
    }

    /// The session's page, or none where it has none open. Where its browser
    /// has closed, the page is let go of, and the session is told once.
    pub(super) fn existing(&mut self, session_id: &str) -> Result<Option<PageUse>, ToolError> {
        if let Some(page) = self.running(session_id) {
            return Ok(Some(page));
        }
        match self.entries.remove(session_id) {
            Some(gone) if !gone.said_closed.load(Ordering::Relaxed) => {
                Err(browser_closed().before_execution())
            }
            _ => Ok(None),
        }
    }

    pub(super) fn take_idle(&mut self, now: Instant) -> Vec<PageSession> {
        let mut expired = Vec::new();
        self.entries.retain(|_, entry| {
            let closed = entry.process_closed.is_cancelled();
            // A caller queued on the page owns a reservation too.
            let Some(slot) = Arc::get_mut(&mut entry.slot) else {
                return true;
            };
            if *entry.with_person.borrow() {
                return true;
            }
            let slot = slot.get_mut();
            if slot.page.is_some() && now.saturating_duration_since(slot.last_used) < slot.idle {
                return true;
            }
            // A page that went with its browser has nothing left to close.
            expired.extend(slot.page.take().filter(|_| !closed));
            false
        });
        expired
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl PageUse {
    pub(super) async fn run<R>(
        self,
        idle: Duration,
        action: impl AsyncFnOnce(&mut Option<PageSession>) -> Result<R, ToolError>,
    ) -> Result<R, ToolError> {
        tokio::select! {
            biased;
            _ = self.process_closed.cancelled() => {
                self.said_closed.store(true, Ordering::Relaxed);
                Err(browser_closed())
            }
            result = async {
                let mut slot = self.slot.lock().await;
                if *self.with_person.borrow() {
                    return Err(ToolError::ExecutionFailed {
                        name: "browser".to_owned(),
                        message: hand_over_definition::PAGE_WITH_PERSON.to_owned(),
                    }
                    .before_execution());
                }
                slot.idle = idle;
                let in_use = InUse { slot: &mut slot, page_id: &self.page_id };
                action(&mut in_use.slot.page).await
            } => result,
        }
    }

    pub(super) async fn opening(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.opening).lock_owned().await
    }

    /// Take the page out for the person, or the slot's place for one where
    /// it has no page. [`NotFree`] while a call is using it, or while the
    /// person has it or is still handing it back ([`Self::free`]).
    pub(super) fn try_lend_to_person(&self) -> Result<Option<PageSession>, NotFree> {
        let mut slot = self.slot.try_lock().map_err(|_| NotFree)?;
        if self.with_person.send_replace(true) {
            return Err(NotFree);
        }
        Ok(slot.page.take())
    }

    /// Wait until no call is using the page and the person does not have it.
    pub(super) async fn free(&self) {
        // The sender is this slot's own.
        let _ = self.with_person().wait_for(|has_it| !has_it).await;
        drop(self.slot.lock().await);
    }

    /// Hold back [`Self::gone`] until the guard is dropped.
    pub(super) async fn leave(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.leaving).lock_owned().await
    }

    /// Ends once the page `id` can no longer be handed back, with the reason.
    /// Where the person is just leaving it, what they left it for is told
    /// first.
    pub(super) async fn gone(self, id: uuid::Uuid) -> &'static str {
        let mut page_id = self.page_id.subscribe();
        let why = tokio::select! {
            biased;
            () = self.process_closed.cancelled() => {
                self.said_closed.store(true, Ordering::Relaxed);
                "the browser stopped before the page was handed back"
            }
            _ = page_id.wait_for(|now| *now != Some(id)) => {
                "the page closed before it was handed back"
            }
        };
        drop(self.leaving.lock().await);
        why
    }

    /// Whether the person has the page, as it changes.
    pub(super) fn with_person(&self) -> watch::Receiver<bool> {
        self.with_person.subscribe()
    }

    /// End the person's use of the slot with the browser, where that goes
    /// before they are `done`.
    pub(super) fn free_with_browser(&self, done: CancellationToken) {
        let closed = self.process_closed.clone();
        let with_person = Arc::clone(&self.with_person);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = done.cancelled() => {}
                () = closed.cancelled() => {
                    with_person.send_replace(false);
                }
            }
        });
    }

    /// End the person's use of the slot, with the page to leave in it. A page
    /// left there stays open for at least `idle`; the next call on it sets
    /// its own.
    pub(super) async fn return_from_person(&self, page: Option<PageSession>, idle: Duration) {
        let mut slot = self.slot.lock().await;
        self.page_id.send_replace(page.as_ref().map(|page| page.id));
        self.with_person.send_replace(false);
        slot.page = page;
        slot.idle = slot.idle.max(idle);
        slot.last_used = Instant::now();
    }
}

/// A call or the person has the page.
pub(super) struct NotFree;

fn browser_closed() -> ToolError {
    ToolError::ExecutionFailed {
        name: "browser".to_owned(),
        message: "the browser has stopped, and the page that was open in it is gone; browser_navigate opens a page in a new one"
            .to_owned(),
    }
}

/// The slot while an action has it. The idle period starts, and the page it
/// leaves there is told of, as the action releases it, on cancellation and
/// error too.
struct InUse<'a> {
    slot: &'a mut Slot,
    page_id: &'a watch::Sender<Option<uuid::Uuid>>,
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        self.slot.last_used = Instant::now();
        let left = self.slot.page.as_ref().map(|page| page.id);
        self.page_id
            .send_if_modified(|now| std::mem::replace(now, left) != left);
    }
}
