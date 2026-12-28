//! Ownership of a plugin invocation from admission through its last account write.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use swage_plugin::HostCallFailure;
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct PluginInvocations {
    shutdown: CancellationToken,
    active: TaskTracker,
    /// Each turn an invocation is waiting on, with the plugin waiting.
    awaited_turns: Arc<Mutex<HashMap<Uuid, String>>>,
    /// Each conversation with an invocation running, or being deleted.
    sessions: Arc<Mutex<HashMap<Uuid, Weak<SessionStop>>>>,
}

/// What ends every invocation of one conversation.
struct SessionStop(CancellationToken);

impl PluginInvocations {
    /// End every invocation of a conversation being deleted, one told of a
    /// turn's end included, and refuse it more until the returned guard and
    /// the invocations it ended are gone.
    pub fn close_session(&self, session_id: Uuid) -> ClosedSession {
        let stop = self.session_stop(session_id);
        stop.0.cancel();
        ClosedSession { _stop: stop }
    }

    fn session_stop(&self, session_id: Uuid) -> Arc<SessionStop> {
        let mut sessions = self.sessions.lock().expect("sessions with invocations");
        if let Some(stop) = sessions.get(&session_id).and_then(Weak::upgrade) {
            return stop;
        }
        sessions.retain(|_, stop| stop.strong_count() != 0);
        let stop = Arc::new(SessionStop(self.shutdown.child_token()));
        sessions.insert(session_id, Arc::downgrade(&stop));
        stop
    }

    /// Mark `turn_id` as awaited by an invocation of `plugin` until the
    /// returned guard drops. A plugin runs one invocation at a time, so
    /// nothing of its own may serve that turn meanwhile.
    pub fn awaiting_turn(&self, plugin: &str, turn_id: Uuid) -> AwaitedTurn {
        self.awaited_turns
            .lock()
            .expect("awaited turns")
            .insert(turn_id, plugin.to_owned());
        AwaitedTurn {
            turns: Arc::clone(&self.awaited_turns),
            turn_id,
        }
    }

    /// Whether an invocation of `plugin` is waiting on `turn_id`.
    pub fn turn_awaited_by(&self, turn_id: Uuid, plugin: &str) -> bool {
        self.awaited_turns
            .lock()
            .expect("awaited turns")
            .get(&turn_id)
            .is_some_and(|waiting| waiting == plugin)
    }

    /// Hold the drain at shutdown open until the returned ticket drops: for
    /// a write that accounts for an invocation after its caller has gone.
    pub fn account_ticket(&self) -> TaskTrackerToken {
        self.active.token()
    }

    pub fn begin(
        &self,
        plugin: &str,
        revision: u32,
        session_id: Option<Uuid>,
    ) -> Result<InvocationLifetime, HostCallFailure> {
        self.begin_with_stop(plugin, revision, session_id, None)
    }

    pub fn begin_with_stop(
        &self,
        plugin: &str,
        revision: u32,
        session_id: Option<Uuid>,
        owner_stop: Option<TurnStop>,
    ) -> Result<InvocationLifetime, HostCallFailure> {
        // Register before checking admission. A concurrent drain either sees
        // this ticket or has already closed admission.
        let admission = self.active.token();
        if self.shutdown.is_cancelled() {
            return Err(interrupted("the gateway is shutting down"));
        }
        let session_stop = session_id.map(|session_id| self.session_stop(session_id));
        if session_stop
            .as_ref()
            .is_some_and(|stop| stop.0.is_cancelled())
        {
            return Err(interrupted(CONVERSATION_DELETED));
        }
        Ok(InvocationLifetime {
            work: swage_provider::live_work::LiveWork::current().unwrap_or_default(),
            id: Uuid::new_v4(),
            owner_stop,
            plugin: plugin.to_owned(),
            revision,
            session_id,
            stop: session_stop
                .as_ref()
                .map_or(&self.shutdown, |session| &session.0)
                .child_token(),
            session_stop,
            shutdown: self.shutdown.clone(),
            reason: OnceLock::new(),
            effects: TaskTracker::new(),
            admission,
        })
    }

    pub fn stop(&self) {
        self.shutdown.cancel();
        self.active.close();
    }

    pub async fn drained(&self) {
        self.active.wait().await;
    }
}

const CONVERSATION_DELETED: &str = "the conversation is being deleted";

/// A conversation whose invocations are ended and refused while this is held.
#[must_use = "hold it until the conversation's work has ended"]
pub(crate) struct ClosedSession {
    _stop: Arc<SessionStop>,
}

/// A turn an invocation is waiting on, for as long as it waits.
pub(crate) struct AwaitedTurn {
    turns: Arc<Mutex<HashMap<Uuid, String>>>,
    turn_id: Uuid,
}

impl Drop for AwaitedTurn {
    fn drop(&mut self) {
        self.turns
            .lock()
            .expect("awaited turns")
            .remove(&self.turn_id);
    }
}

/// A turn withdraws provider requests before it cancels execution. Keep
/// both signals with the invocation even when the host runs on another task.
#[derive(Clone)]
pub(crate) struct TurnStop {
    pub execution: CancellationToken,
    pub withdrawal: CancellationToken,
}

impl TurnStop {
    /// Delegated turns run under their own provider withdrawal scope.
    /// Without one, cancellation ends both kinds of work together.
    pub fn current(execution: &CancellationToken) -> Self {
        Self {
            execution: execution.clone(),
            withdrawal: swage_provider::withdrawal::current().unwrap_or_else(|| execution.clone()),
        }
    }
}

pub(crate) struct InvocationLifetime {
    work: swage_provider::live_work::LiveWork,
    pub id: Uuid,
    pub plugin: String,
    pub revision: u32,
    pub session_id: Option<Uuid>,
    stop: CancellationToken,
    owner_stop: Option<TurnStop>,
    session_stop: Option<Arc<SessionStop>>,
    shutdown: CancellationToken,
    reason: OnceLock<String>,
    effects: TaskTracker,
    // The action holds its admission until it has written its own ending.
    admission: TaskTrackerToken,
}

impl Drop for InvocationLifetime {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl InvocationLifetime {
    pub fn interrupt(&self, reason: String) {
        if self.stop.is_cancelled() {
            return;
        }
        self.reason.get_or_init(|| reason);
        self.stop.cancel();
    }

    pub fn interruption(&self) -> Option<&str> {
        self.reason.get().map(String::as_str).or_else(|| {
            if self.shutdown.is_cancelled() {
                Some("the gateway is shutting down")
            } else if self
                .session_stop
                .as_ref()
                .is_some_and(|stop| stop.0.is_cancelled())
            {
                Some(CONVERSATION_DELETED)
            } else {
                None
            }
        })
    }

    /// Run an effect and its accounting on an owned task. Dropping the caller
    /// stops the work. Its settlement can still finish, and `finish` joins it.
    pub async fn effect<E: InvocationEffect>(
        &self,
        effect: E,
    ) -> Result<E::Output, HostCallFailure> {
        self.run_effect(effect, None).await
    }

    pub async fn model_effect<E: InvocationEffect>(
        &self,
        effect: E,
    ) -> Result<E::Output, HostCallFailure> {
        let Some(owner) = &self.owner_stop else {
            return self.effect(effect).await;
        };
        let result = self
            .run_effect(effect, Some(owner.withdrawal.clone()))
            .await;
        // Settle the interrupted request promptly, but do not let the plugin
        // act on a failure while Stop is still recording the turn's questions.
        if owner.withdrawal.is_cancelled() {
            tokio::select! {
                () = self.stop.cancelled() => {}
                () = owner.execution.cancelled() => {}
            }
        }
        result
    }

    async fn run_effect<E: InvocationEffect>(
        &self,
        mut effect: E,
        withdrawal: Option<CancellationToken>,
    ) -> Result<E::Output, HostCallFailure> {
        let pending = self.effects.token();
        if self.effects.is_closed() {
            return Err(interrupted("the invocation has ended"));
        }
        let stop = self.execution_token();
        let _on_drop = stop.clone().drop_guard();
        let owner_stop = self
            .owner_stop
            .as_ref()
            .map(|owner| owner.execution.clone());
        let call = InvocationCall {
            invocation_id: self.id,
            call_id: Uuid::new_v4(),
            plugin: self.plugin.clone(),
            revision: self.revision,
            session_id: self.session_id,
        };
        // Settlement still belongs to the gateway drain if the execution
        // holding the lifetime disappears before it can call finish().
        let admission = self.admission.clone();
        tokio::spawn(self.work.clone().within(async move {
            let _tickets = (pending, admission);
            let result = tokio::select! {
                biased;
                () = stop.cancelled() => Err(EffectError::Interrupted),
                () = cancelled(owner_stop.as_ref()) => Err(EffectError::Interrupted),
                () = cancelled(withdrawal.as_ref()) => Err(EffectError::Interrupted),
                // The transport checks at handoff even if withdrawal and
                // the wrapper's answer arrive in the same poll. Only an
                // owner's withdrawal reaches it. The invocation's own stop
                // ends the effect in the arms above; a transport that heard
                // it too could answer in the poll it arrives in, and the
                // interruption would settle as a provider failure.
                result = swage_provider::withdrawal::within(
                    withdrawal.clone().unwrap_or_default(),
                    effect.run(&call),
                ) => {
                    if withdrawal.as_ref().is_some_and(CancellationToken::is_cancelled) {
                        Err(EffectError::Interrupted)
                    } else {
                        result.map_err(EffectError::Failed)
                    }
                }
            };
            effect.settle(&call, &result).await?;
            result.map_err(|error| match error {
                EffectError::Interrupted => interrupted("the plugin call was interrupted"),
                EffectError::Failed(error) => error,
            })
        }))
        .await
        .map_err(|error| HostCallFailure {
            name: "HostUnavailableError".into(),
            message: format!("the plugin effect stopped: {error}"),
        })?
    }

    /// Hold the invocation open for work that settles off the effect path —
    /// a call the handler awaits directly, whose account may be written
    /// after the handler is gone. `finish` and the gateway drain wait for
    /// every ticket to drop.
    pub fn settlement_ticket(&self) -> SettlementTicket {
        SettlementTicket {
            _effect: self.effects.token(),
            _admission: self.admission.clone(),
        }
    }

    /// Stop a caller-owned invocation if its caller drops the execution future.
    pub fn cancel_on_drop(&self) -> tokio_util::sync::DropGuard {
        self.stop.clone().drop_guard()
    }

    /// A child for an execution engine or wait that accepts a cancellation token.
    pub fn execution_token(&self) -> CancellationToken {
        self.stop.child_token()
    }

    /// Seal admission and join every admitted effect's settlement before
    /// taking the action account or releasing its resources.
    pub async fn finish(&self) -> Option<&str> {
        self.effects.close();
        self.stop.cancel();
        self.effects.wait().await;
        self.interruption()
    }
}

/// Keeps an invocation's settlement open; see
/// [`InvocationLifetime::settlement_ticket`].
pub(crate) struct SettlementTicket {
    _effect: TaskTrackerToken,
    _admission: TaskTrackerToken,
}

pub(crate) struct InvocationCall {
    pub invocation_id: Uuid,
    pub call_id: Uuid,
    pub plugin: String,
    pub revision: u32,
    pub session_id: Option<Uuid>,
}

impl InvocationCall {
    /// Receipt for an isolate's `readSecret` effect. The grant selects the
    /// reference for [`crate::secret::SecretManager::resolve_for_session`].
    /// Commit this receipt while the same grant, serving revision and secret
    /// are active, before releasing the registered value to the isolate.
    pub fn secret_delivery(
        &self,
        declared_name: &str,
        secret_id: Uuid,
    ) -> swage_storage::NewAuditEvent {
        swage_storage::NewAuditEvent {
            id: format!("plugin-secret-delivery-{}", self.call_id),
            session_id: self.session_id,
            entity_kind: "plugin".into(),
            entity_id: self.plugin.clone(),
            event_kind: "secret_delivered".into(),
            summary: "Delivered a declared secret to a plugin".into(),
            metadata: serde_json::json!({
                "revision": self.revision,
                "invocation_id": self.invocation_id,
                "call_id": self.call_id,
                "declared_name": declared_name,
                "secret_id": secret_id,
            }),
        }
    }
}

pub(crate) enum EffectError {
    Interrupted,
    Failed(HostCallFailure),
}

/// `run` may be dropped at any await. Keep child execution handles on the
/// effect so `settle` can reap them and record the outcome before returning.
/// An interruption before the first poll also goes through `settle`.
#[async_trait]
pub(crate) trait InvocationEffect: Send + 'static {
    type Output: Send + Sync;

    async fn run(&mut self, call: &InvocationCall) -> Result<Self::Output, HostCallFailure>;
    async fn settle(
        &mut self,
        call: &InvocationCall,
        result: &Result<Self::Output, EffectError>,
    ) -> Result<(), HostCallFailure>;
}

pub(crate) fn interrupted(message: &str) -> HostCallFailure {
    HostCallFailure {
        name: "InterruptedError".into(),
        message: message.into(),
    }
}

pub(crate) async fn cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}
