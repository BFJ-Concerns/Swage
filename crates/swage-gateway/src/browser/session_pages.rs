//! Page reservations outlive the host's lifecycle lock. A reservation pins one
//! session's slot, including while its first navigation is opening the page.
//!
//! A page the person is using themselves is out of its slot, which turns
//! every call of the agent's away until the page is back in it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use swage_core::ToolError;
use tokio::sync::{Mutex, watch};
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
    process_closed: CancellationToken,
}

impl SessionPages {
    pub(super) fn reserve(
        &mut self,
        session_id: &str,
        process_closed: &CancellationToken,
    ) -> PageUse {
        self.entries
            .entry(session_id.to_owned())
            .or_insert_with(|| PageUse {
                slot: Arc::new(Mutex::new(Slot {
                    page: None,
                    last_used: Instant::now(),
                    idle: Duration::ZERO,
                })),
                with_person: Arc::default(),
                process_closed: process_closed.clone(),
            })
            .clone()
    }

    pub(super) fn existing(&self, session_id: &str) -> Option<PageUse> {
        self.entries.get(session_id).cloned()
    }

    pub(super) fn take_idle(&mut self, now: Instant) -> Vec<PageSession> {
        let mut expired = Vec::new();
        self.entries.retain(|_, entry| {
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
            expired.extend(slot.page.take());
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
            _ = self.process_closed.cancelled() => Err(ToolError::ExecutionFailed {
                name: "browser".to_owned(),
                message: "the browser closed while this call was using its page".to_owned(),
            }),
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
                let Slot { page, last_used, .. } = &mut *slot;
                let _in_use = RecordRelease(last_used);
                action(page).await
            } => result,
        }
    }

    /// Take the page out for the person, or the slot's place for one where
    /// it has no page. Waits for the call using it to finish.
    pub(super) async fn lend_to_person(&self) -> Option<PageSession> {
        let mut slot = self.slot.lock().await;
        self.with_person.send_replace(true);
        slot.page.take()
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
        self.with_person.send_replace(false);
        slot.page = page;
        slot.idle = slot.idle.max(idle);
        slot.last_used = Instant::now();
    }
}

// Start the idle period when the action releases the page, including on
// cancellation and error.
struct RecordRelease<'a>(&'a mut Instant);

impl Drop for RecordRelease<'_> {
    fn drop(&mut self) {
        *self.0 = Instant::now();
    }
}
