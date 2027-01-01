//! In-memory tracking and concurrency queueing for detached helpers.
//!
//! Tracks live helpers launched by a session or turn so that:
//! - a per-parent concurrency limit queues extra helpers instead of refusing them;
//! - `delegate_wait` and non-interactive turns (schedules, workflow workers,
//!   delegated helpers) can wait for helpers without missed-wakeup races;
//! - `delegate_stop` and the person's Stop cancel the exact helpers owned by
//!   that conversation and prevent stopped helpers from waking a new turn;
//! - open conversation views can show which helpers are currently running.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use swage_agent::AgentError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::session_authority::{AuthorityChange, AuthorityStop};

/// Default maximum number of helpers a single parent session runs concurrently.
/// Additional helpers wait for an open slot and are never refused.
pub(crate) const DEFAULT_MAX_CONCURRENT_HELPERS_PER_SESSION: usize = 8;

/// Maximum number of agent-stopped helper IDs retained for wake suppression.
const MAX_REMEMBERED_AGENT_STOPS: usize = 256;

#[derive(Debug, Clone)]
pub(crate) struct ActiveHelper {
    pub(crate) delegate_message_id: Uuid,
    pub(crate) parent_session_id: Uuid,
    pub(crate) parent_thread_id: Uuid,
    pub(crate) parent_turn_id: Uuid,
    pub(crate) child_session_id: Uuid,
    pub(crate) child_thread_id: Uuid,
    pub(crate) child_turn_id: Uuid,
    pub(crate) target_agent_id: String,
    pub(crate) target_agent_display_name: String,
    pub(crate) child_name: Option<String>,
    /// The whole task, so that what is shown of it can be cut afresh.
    pub(crate) task: Arc<str>,
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) stopped_token: CancellationToken,
    pub(crate) stopped_by_parent_agent: Arc<AtomicBool>,
    /// What stopped the turn that sent it, or its conversation since.
    pub(crate) sender: AuthorityStop,
}

/// Public snapshot of a live helper for UI projections and tool results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveHelperSnapshot {
    pub(crate) delegate_message_id: Uuid,
    pub(crate) parent_session_id: Uuid,
    pub(crate) parent_thread_id: Uuid,
    pub(crate) parent_turn_id: Uuid,
    pub(crate) child_session_id: Uuid,
    pub(crate) child_thread_id: Uuid,
    pub(crate) child_turn_id: Uuid,
    pub(crate) target_agent_id: String,
    pub(crate) target_agent_display_name: String,
    pub(crate) child_name: Option<String>,
    pub(crate) task: Arc<str>,
    pub(crate) started_at: DateTime<Utc>,
}

impl From<&ActiveHelper> for ActiveHelperSnapshot {
    fn from(helper: &ActiveHelper) -> Self {
        Self {
            delegate_message_id: helper.delegate_message_id,
            parent_session_id: helper.parent_session_id,
            parent_thread_id: helper.parent_thread_id,
            parent_turn_id: helper.parent_turn_id,
            child_session_id: helper.child_session_id,
            child_thread_id: helper.child_thread_id,
            child_turn_id: helper.child_turn_id,
            target_agent_id: helper.target_agent_id.clone(),
            target_agent_display_name: helper.target_agent_display_name.clone(),
            child_name: helper.child_name.clone(),
            task: Arc::clone(&helper.task),
            started_at: helper.started_at,
        }
    }
}

impl ActiveHelperSnapshot {
    /// What a view of the conversation is shown of the helper, with no part of
    /// `secrets` in the start of its task.
    fn view(self, secrets: &[String]) -> swage_protocol::client::conversation::ActiveHelperView {
        swage_protocol::client::conversation::ActiveHelperView {
            delegate_message_id: self.delegate_message_id,
            child_session_id: self.child_session_id,
            child_thread_id: self.child_thread_id,
            child_turn_id: self.child_turn_id,
            target_agent_id: self.target_agent_id,
            target_agent_display_name: self.target_agent_display_name,
            child_name: self.child_name,
            task_preview: preview_task(&self.task, secrets),
            started_at: self.started_at,
        }
    }
}

/// The first line of a helper's task, cut short. A secret is masked in the
/// whole task, and each time it is shown: one that is cut is no longer known
/// for one, and one can be saved while the helper works.
fn preview_task(task: &str, secrets: &[String]) -> String {
    let mut masked = task.to_owned();
    swage_core::secret_masking::mask_record_text(&mut masked, secrets);
    let line = masked
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let preview: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

/// Broadcast the current active helpers for `parent_session_id` to any open
/// view of that conversation, alongside `SessionUpdated` for Activity/session
/// lists.
pub(crate) fn announce_active_helpers(state: &crate::state::AppState, parent_session_id: Uuid) {
    let helpers = state.active_helpers.views_for_session(
        parent_session_id,
        &state.storage.registered_secret_values().current(),
    );
    let _ = state.broadcast.send(
        swage_protocol::client::websocket::ServerEvent::ActiveHelpersUpdated {
            session_id: parent_session_id,
            helpers,
        },
    );
    crate::service::announce_session_updated(&state.broadcast, parent_session_id);
}

struct State {
    helpers: HashMap<Uuid, ActiveHelper>,
    /// Per-parent-session concurrency semaphores. Separate per parent session
    /// so nested helpers never deadlock against their parent's permit.
    semaphores: HashMap<Uuid, Arc<Semaphore>>,
    /// `delegate_message_id`s explicitly stopped via `delegate_stop`.
    agent_stopped_helpers: Vec<Uuid>,
    /// Waits in progress, by the thread whose helpers they are for.
    waiting: HashMap<Uuid, usize>,
    max_concurrent_per_session: usize,
}

/// Shared registry of active detached helpers owned by `AppState`.
pub(crate) struct ActiveHelpers {
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

impl Default for ActiveHelpers {
    fn default() -> Self {
        Self::with_limit(DEFAULT_MAX_CONCURRENT_HELPERS_PER_SESSION)
    }
}

impl ActiveHelpers {
    pub(crate) fn with_limit(max_concurrent_per_session: usize) -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            state: Mutex::new(State {
                helpers: HashMap::new(),
                semaphores: HashMap::new(),
                agent_stopped_helpers: Vec::new(),
                waiting: HashMap::new(),
                max_concurrent_per_session: max_concurrent_per_session.max(1),
            }),
            changes,
        }
    }

    /// Change the per-session concurrency cap (used in tests).
    #[cfg(test)]
    pub(crate) fn set_limit(&self, limit: usize) {
        let mut state = self.lock();
        state.max_concurrent_per_session = limit.max(1);
        state.semaphores.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn bump(&self) {
        self.changes.send_modify(|version| {
            *version = version.wrapping_add(1);
        });
    }

    /// Acquire one concurrency slot for a helper launched by `parent_session_id`.
    /// Never refuses a helper when the limit is full; waits until a slot opens
    /// or `cancel` fires.
    pub(crate) async fn acquire_slot(
        &self,
        parent_session_id: Uuid,
        cancel: &CancellationToken,
    ) -> Result<OwnedSemaphorePermit, AgentError> {
        let semaphore = {
            let mut state = self.lock();
            let limit = state.max_concurrent_per_session;
            Arc::clone(
                state
                    .semaphores
                    .entry(parent_session_id)
                    .or_insert_with(|| Arc::new(Semaphore::new(limit))),
            )
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(AgentError::Cancelled),
            permit = semaphore.acquire_owned() => {
                permit.map_err(|_| AgentError::Cancelled)
            }
        }
    }

    /// Register a live helper. The returned guard unregisters it on finish or drop.
    pub(crate) fn register(self: &Arc<Self>, helper: ActiveHelper) -> ActiveHelperGuard {
        let id = helper.delegate_message_id;
        {
            let mut state = self.lock();
            state.helpers.insert(id, helper);
        }
        self.bump();
        ActiveHelperGuard {
            registry: Arc::clone(self),
            delegate_message_id: id,
            released: false,
        }
    }

    fn unregister(&self, delegate_message_id: Uuid) {
        let removed = {
            let mut state = self.lock();
            state.helpers.remove(&delegate_message_id).is_some()
        };
        if removed {
            self.bump();
        }
    }

    /// Hold the results of `thread_id`'s helpers for a call that waits for
    /// them, so a running program is not given them beside its answer.
    pub(crate) fn hold_for_wait(self: &Arc<Self>, thread_id: Uuid) -> HeldForWait {
        *self.lock().waiting.entry(thread_id).or_default() += 1;
        HeldForWait {
            registry: Arc::clone(self),
            thread_id,
        }
    }

    pub(crate) fn is_held_for_wait(&self, thread_id: Uuid) -> bool {
        self.lock().waiting.contains_key(&thread_id)
    }

    /// List currently running helpers belonging to `parent_session_id`, oldest first.
    pub(crate) fn list_for_session(&self, parent_session_id: Uuid) -> Vec<ActiveHelperSnapshot> {
        self.list(|helper| helper.parent_session_id == parent_session_id)
    }

    /// The helpers at work whose results are for `parent_thread_id`, oldest
    /// first. A conversation's branches each have their own.
    pub(crate) fn list_for_thread(&self, parent_thread_id: Uuid) -> Vec<ActiveHelperSnapshot> {
        self.list(|helper| helper.parent_thread_id == parent_thread_id)
    }

    fn list(&self, which: impl Fn(&ActiveHelper) -> bool) -> Vec<ActiveHelperSnapshot> {
        let state = self.lock();
        let mut list: Vec<ActiveHelperSnapshot> = state
            .helpers
            .values()
            .filter(|helper| which(helper))
            .map(ActiveHelperSnapshot::from)
            .collect();
        list.sort_by_key(|helper| (helper.started_at, helper.delegate_message_id));
        list
    }

    /// Wire views of currently running helpers belonging to `parent_session_id`,
    /// with `secrets` masked.
    pub(crate) fn views_for_session(
        &self,
        parent_session_id: Uuid,
        secrets: &[String],
    ) -> Vec<swage_protocol::client::conversation::ActiveHelperView> {
        self.list_for_session(parent_session_id)
            .into_iter()
            .map(|helper| helper.view(secrets))
            .collect()
    }

    /// Whether `parent_turn_id` currently has any live helpers of its own.
    pub(crate) fn has_active_for_turn(&self, parent_turn_id: Uuid) -> bool {
        self.lock()
            .helpers
            .values()
            .any(|helper| helper.parent_turn_id == parent_turn_id)
    }

    /// Stop every helper of `parent_session_id`, as that conversation is
    /// stopped, and return them.
    pub(crate) fn stop_for_session(&self, parent_session_id: Uuid) -> Vec<ActiveHelperSnapshot> {
        self.stop_each(|helper| helper.parent_session_id == parent_session_id)
    }

    /// Stop the helper at work on `child_turn_id` in `child_session_id`, or
    /// waiting to begin it, and say whether there was one.
    pub(crate) fn stop_task(&self, child_session_id: Uuid, child_turn_id: Uuid) -> bool {
        !self
            .stop_each(|helper| {
                helper.child_session_id == child_session_id && helper.child_turn_id == child_turn_id
            })
            .is_empty()
    }

    /// Stop the helpers that the turn `parent_turn_id` sent, as the person
    /// interrupts it, and return them. Those that earlier turns of the
    /// conversation sent work on, and may start it again.
    pub(crate) fn stop_with_turn(&self, parent_turn_id: Uuid) -> Vec<ActiveHelperSnapshot> {
        self.stop_each(|helper| helper.parent_turn_id == parent_turn_id)
    }

    fn stop_each(&self, which: impl Fn(&ActiveHelper) -> bool) -> Vec<ActiveHelperSnapshot> {
        let targets: Vec<ActiveHelper> = self
            .lock()
            .helpers
            .values()
            .filter(|helper| which(helper))
            .cloned()
            .collect();
        for helper in &targets {
            helper.stopped_token.cancel();
            helper.cancel_token.cancel();
        }
        targets.iter().map(ActiveHelperSnapshot::from).collect()
    }

    /// Stop every helper of `parent_session_id` as a change to that session's
    /// authority supersedes its work, and say how many there were.
    pub(crate) fn stop_with_session(
        &self,
        parent_session_id: Uuid,
        change: AuthorityChange,
    ) -> usize {
        let helpers: Vec<ActiveHelper> = self
            .lock()
            .helpers
            .values()
            .filter(|helper| helper.parent_session_id == parent_session_id)
            .cloned()
            .collect();
        for helper in &helpers {
            helper.sender.stopped_by(change);
            helper.stopped_token.cancel();
            helper.cancel_token.cancel();
        }
        helpers.len()
    }

    /// Cancel every active helper launched by `parent_turn_id`, which ended
    /// without waiting for them. That is not a Stop of them by itself; where
    /// the turn was stopped they are marked so already.
    pub(crate) fn cancel_for_turn(&self, parent_turn_id: Uuid) -> usize {
        let tokens: Vec<CancellationToken> = self
            .lock()
            .helpers
            .values()
            .filter(|helper| helper.parent_turn_id == parent_turn_id)
            .map(|helper| helper.cancel_token.clone())
            .collect();
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    /// Stop one helper whose result is for `parent_thread_id`, matched by its
    /// delegation's id, its session's id or the name it was given.
    pub(crate) fn stop_helper(
        &self,
        parent_thread_id: Uuid,
        id_or_name: &str,
    ) -> Option<ActiveHelperSnapshot> {
        let parsed_uuid = Uuid::parse_str(id_or_name).ok();
        let (snapshot, stopped_token, cancel_token) = {
            let mut state = self.lock();
            let found_id = state
                .helpers
                .values()
                .find(|helper| {
                    helper.parent_thread_id == parent_thread_id
                        && (parsed_uuid == Some(helper.delegate_message_id)
                            || parsed_uuid == Some(helper.child_session_id)
                            || helper.child_name.as_deref() == Some(id_or_name))
                })
                .map(|helper| helper.delegate_message_id)?;
            let helper = state.helpers.get(&found_id)?;
            helper
                .stopped_by_parent_agent
                .store(true, Ordering::Release);
            let snapshot = ActiveHelperSnapshot::from(helper);
            let stopped_token = helper.stopped_token.clone();
            let cancel_token = helper.cancel_token.clone();
            if !state.agent_stopped_helpers.contains(&found_id) {
                if state.agent_stopped_helpers.len() >= MAX_REMEMBERED_AGENT_STOPS {
                    state.agent_stopped_helpers.remove(0);
                }
                state.agent_stopped_helpers.push(found_id);
            }
            (snapshot, stopped_token, cancel_token)
        };
        stopped_token.cancel();
        cancel_token.cancel();
        Some(snapshot)
    }

    /// Whether `delegate_message_id` was explicitly stopped by its parent agent
    /// via `delegate_stop`.
    pub(crate) fn is_stopped_by_parent_agent(&self, delegate_message_id: Uuid) -> bool {
        let state = self.lock();
        state
            .helpers
            .get(&delegate_message_id)
            .is_some_and(|helper| helper.stopped_by_parent_agent.load(Ordering::Acquire))
            || state.agent_stopped_helpers.contains(&delegate_message_id)
    }

    /// Wait until `predicate` returns `true` over the active helper map, or
    /// until `timeout` elapses, or until `cancel` fires.
    pub(crate) async fn wait_until<F>(
        &self,
        cancel: &CancellationToken,
        timeout: Option<Duration>,
        mut predicate: F,
    ) -> Result<bool, AgentError>
    where
        F: FnMut(&HashMap<Uuid, ActiveHelper>) -> bool,
    {
        let mut rx = self.changes.subscribe();
        let deadline = timeout.map(|duration| tokio::time::Instant::now() + duration);
        loop {
            // Mark current watch value as seen BEFORE checking the predicate
            // so any change racing after our check wakes `rx.changed()`.
            let _ = *rx.borrow_and_update();
            if predicate(&self.lock().helpers) {
                return Ok(true);
            }
            if cancel.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            match deadline {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(AgentError::Cancelled),
                        () = tokio::time::sleep_until(deadline) => {
                            return Ok(predicate(&self.lock().helpers));
                        }
                        changed = rx.changed() => {
                            if changed.is_err() {
                                return Ok(predicate(&self.lock().helpers));
                            }
                        }
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(AgentError::Cancelled),
                        changed = rx.changed() => {
                            if changed.is_err() {
                                return Ok(predicate(&self.lock().helpers));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Whether something is waiting for a helper to end, having looked at what
    /// there was already.
    #[cfg(test)]
    pub(crate) fn is_waited_for(&self) -> bool {
        self.changes.receiver_count() > 0
    }

    /// Wait until every live helper launched by `parent_turn_id` has finished.
    pub(crate) async fn wait_for_turn_helpers(
        &self,
        parent_turn_id: Uuid,
        cancel: &CancellationToken,
    ) -> Result<bool, AgentError> {
        let had_active = self.has_active_for_turn(parent_turn_id);
        if !had_active {
            return Ok(false);
        }
        self.wait_until(cancel, None, |helpers| {
            !helpers
                .values()
                .any(|helper| helper.parent_turn_id == parent_turn_id)
        })
        .await?;
        Ok(true)
    }
}

/// Holds a thread's results for one wait, until dropped.
pub(crate) struct HeldForWait {
    registry: Arc<ActiveHelpers>,
    thread_id: Uuid,
}

impl Drop for HeldForWait {
    fn drop(&mut self) {
        let mut state = self.registry.lock();
        if let Some(waits) = state.waiting.get_mut(&self.thread_id) {
            *waits -= 1;
            if *waits == 0 {
                state.waiting.remove(&self.thread_id);
            }
        }
    }
}

/// RAII guard that removes a helper from [`ActiveHelpers`] when dropped or
/// explicitly released.
pub(crate) struct ActiveHelperGuard {
    registry: Arc<ActiveHelpers>,
    delegate_message_id: Uuid,
    released: bool,
}

impl ActiveHelperGuard {
    pub(crate) fn finish(mut self) {
        if !self.released {
            self.released = true;
            self.registry.unregister(self.delegate_message_id);
        }
    }
}

impl Drop for ActiveHelperGuard {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            self.registry.unregister(self.delegate_message_id);
        }
    }
}
