//! Page reservations outlive the host's lifecycle lock. A reservation pins one
//! session's slot, including while its first navigation is opening the page.

use std::collections::HashMap;
use std::sync::Arc;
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
                slot.idle = idle;
                let Slot { page, last_used, .. } = &mut *slot;
                let _in_use = RecordRelease(last_used);
                action(page).await
            } => result,
        }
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
