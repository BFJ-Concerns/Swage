//! Page reservations outlive the host's lifecycle lock. A reservation pins one
//! session's slot, including while its first navigation is opening the page.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use swage_core::ToolError;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::PageSession;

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
    process_closed: CancellationToken,
    /// Whether a call of the session's has said that the browser closed.
    said_closed: Arc<AtomicBool>,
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
                process_closed: process_closed.clone(),
                said_closed: Arc::default(),
            })
            .clone()
    }

    /// The session's page, or none where it has none open. Where its browser
    /// has closed, the page is let go of, and the session is told once.
    pub(super) fn existing(&mut self, session_id: &str) -> Result<Option<PageUse>, ToolError> {
        let Some(entry) = self.entries.get(session_id) else {
            return Ok(None);
        };
        if !entry.process_closed.is_cancelled() {
            return Ok(Some(entry.clone()));
        }
        let said = entry.said_closed.load(Ordering::Relaxed);
        self.entries.remove(session_id);
        if said {
            return Ok(None);
        }
        Err(browser_closed().before_execution())
    }

    pub(super) fn take_idle(&mut self, now: Instant) -> Vec<PageSession> {
        let mut expired = Vec::new();
        self.entries.retain(|_, entry| {
            let closed = entry.process_closed.is_cancelled();
            // A caller queued on the page owns a reservation too.
            let Some(slot) = Arc::get_mut(&mut entry.slot) else {
                return true;
            };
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
                slot.idle = idle;
                let Slot { page, last_used, .. } = &mut *slot;
                let _in_use = RecordRelease(last_used);
                action(page).await
            } => result,
        }
    }
}

fn browser_closed() -> ToolError {
    ToolError::ExecutionFailed {
        name: "browser".to_owned(),
        message: "the browser has stopped, and the page that was open in it is gone; browser_navigate opens a page in a new one"
            .to_owned(),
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
