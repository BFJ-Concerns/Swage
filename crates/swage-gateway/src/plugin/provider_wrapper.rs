//! The provider wrappers the install has placed, as its provider calls
//! meet them.
//!
//! `provider-calls.toml` in the data root
//! ([`swage_config::ProviderCallPlacement`]) lists the wrappers, read once
//! as the gateway starts. The gateway speaks for all of them as one
//! [`InstallCallWrapper`], set on the `ProviderConfig` of every adapter it
//! builds (`startup::recorded_completion_adapter`, beneath
//! `RecordingProvider`, retry and failover, and the voice adapter) and
//! handed to every model listing it reads, so each attempt of a turn's
//! round, of a completion a plugin asks for, of a listing and of any other
//! caller of those adapters passes through it. A request passes the placed
//! wrappers in the order listed, and its reply passes them in reverse.
//!
//! For each wrapper the request is handed to the plugin's `request`
//! handler as a `ProviderCallRequest` and the reply to its `reply` handler
//! part by part (`PluginRuntime::wrapper_request`, `wrapper_reply`), under
//! one `call_id` and with the session and turn the call serves, read from
//! the completion attribution. Each reply part runs in the program that
//! decided the request; where the isolate has since started afresh, the
//! call is stopped. A wrapper whose script gave no `reply` reads no reply.
//! Every handler is given a host that delivers the package's secrets and
//! nothing else, and carries the stop of an invocation the gateway owns, so
//! a caller going away or a shutdown ends a running handler.
//!
//! # The connection and the provider's evidence
//!
//! The transport opens the connection a request will leave on before the
//! wrappers are asked (`swage_provider::call_wrapper::connection`), and
//! every handler is handed who its peer is in the request's `connection`.
//! A wrapper whose package declares paths the provider publishes evidence
//! at is handed their answers in the request's `evidence`, read by the
//! gateway outside any handler and recorded ([`evidence`]). A request the
//! wrappers let go leaves on that connection and no other.
//!
//! # Whatever goes wrong, the call is stopped
//!
//! A placement that cannot be met — the plugin is not installed, serves
//! another revision than the one placed, did not load, or declares no such
//! wrapper — stops the call, and so does a handler that throws, is
//! terminated at a limit, answers something that is not a decision, or
//! has lost the program that decided the request. No failure sends a
//! request unwrapped or hands on a reply unread. The reason then says what
//! was wrong in words for the person, without the script's own error text,
//! which goes to the log.
//!
//! # How a call is recorded and shown
//!
//! A wrapper's request decision is committed before the next wrapper runs.
//! The transport watch commits validated rewrites and the attempt's request
//! capture before dispatch. On replies the transport commits each accepted
//! rewrite before handing it to the adapter. A call that fails or is
//! released is recorded with the stage it reached.
//!
//! The watch holds the call's drain ticket even when there is no reply
//! reader. Audit tasks keep their own tickets through cancellation. Live
//! reply handlers receive `end` or `unfinished`, including when another
//! wrapper or the transport stops the call.
//!
//! The completion a stop ended is recorded as any failed completion is,
//! with the same reason as its error. The caller is given
//! `ProviderError::CallStopped`, whose text is the reason: a turn ends on
//! it as it ends on a provider failure, with the reason shown in the
//! conversation; `swage.complete` hands it to the plugin that asked as a
//! `ProviderError`. The reason a wrapper gives for a stop is recorded in its
//! own words, and the caller is told them after which wrapper and plugin gave
//! it ([`described`]). A placement that cannot be met says the same and what
//! is wrong, since the person who placed it is the one to mend it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

use async_trait::async_trait;
use base64::Engine as _;
use bytes::{Buf, Bytes, BytesMut};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use swage_config::{PlacedWrapper, ProviderCallPlacement, ResolvedConfig};
use swage_plugin::{PluginError, PluginHost, PluginRuntime};
use swage_protocol::plugin::provider_call::{
    CallBytes, PeerConnection, ProviderCallPurpose, ProviderCallReply, ProviderCallRequest,
    ReplyDecision, ReplyPart, RequestDecision,
};
use swage_provider::{
    Admitted, AttemptEnd, AttemptWatch, CallStopped, CallWrapper, EndCause, LeavingRequest,
    OutgoingCall, Reached, ReplyReader, RewriteTarget,
};
use swage_storage::Storage;
use swage_storage::model::NewAuditEvent;
use tokio::sync::oneshot;
use tokio_util::task::task_tracker::TaskTrackerToken;
use uuid::Uuid;

use super::{Execution, PluginService, invocation::PluginInvocations, secrets::SecretOnlyHost};

pub(crate) mod evidence;

/// The audit event kind of a provider call a placed wrapper stopped.
pub(crate) const STOPPED_EVENT: &str = "provider_call_stopped";

/// The audit event kind of a provider request a placed wrapper let go
/// unchanged.
pub(crate) const ADMITTED_EVENT: &str = "provider_call_admitted";

/// The audit event kind of a provider request a placed wrapper rewrote.
pub(crate) const REWRITTEN_EVENT: &str = "provider_call_rewritten";

const PROPOSED_EVENT: &str = "provider_call_rewrite_proposed";
const LEAVING_EVENT: &str = "provider_call_leaving";

/// The audit event kind of a provider reply a placed wrapper rewrote.
pub(crate) const REPLY_REWRITTEN_EVENT: &str = "provider_call_reply_rewritten";

/// One completed or interrupted reply, in the order its wrappers read it.
pub(crate) const REPLY_COMPARED_EVENT: &str = "provider_call_reply_compared";

/// The audit event kind of a reply rewrite that never reached the adapter:
/// a wrapper further on, or the transport, stopped the call first.
pub(crate) const REPLY_PROPOSED_EVENT: &str = "provider_call_reply_rewrite_proposed";

/// The audit event kind of a call a placed wrapper stood around that ended
/// with nothing else recording how: its caller went away, its request
/// could not be sent, or its reply failed.
pub(crate) const ABANDONED_EVENT: &str = "provider_call_abandoned";

/// The install's placed wrappers, standing as one [`CallWrapper`] around
/// every provider call the gateway makes.
///
/// It is made from the placement before anything that sends to a provider
/// is built, and served from the installed plugins once the gateway's state
/// holds them ([`Self::serve_from`]). A call made before then is stopped,
/// as every call under a placement that cannot be met is.
pub(crate) struct InstallCallWrapper {
    placement: Vec<PlacedWrapper>,
    serving: OnceLock<WrapperServing>,
    /// The clock the ages of the evidence handed to wrappers are told by.
    evidence_clock: swage_plugin::EvidenceClock,
}

/// What the placed wrappers are served from.
struct WrapperServing {
    plugins: Arc<PluginService>,
    storage: Arc<dyn Storage>,
    invocations: PluginInvocations,
    config: Arc<RwLock<ResolvedConfig>>,
    root: PathBuf,
    topics: Arc<dyn swage_storage::TopicStore>,
    evidence: evidence::KeptEvidence,
}

impl std::fmt::Debug for InstallCallWrapper {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InstallCallWrapper")
            .field("placement", &self.placement)
            .field("serving", &self.serving.get().is_some())
            .field("evidence_clock", &self.evidence_clock)
            .finish()
    }
}

impl InstallCallWrapper {
    /// The wrapper for `placement`, or none where it places nothing: an
    /// install with no wrapper placed sends its provider calls as built.
    pub(crate) fn for_placement(placement: ProviderCallPlacement) -> Option<Arc<Self>> {
        (!placement.wrappers.is_empty()).then(|| {
            Arc::new(Self {
                placement: placement.wrappers,
                serving: OnceLock::new(),
                evidence_clock: swage_plugin::EvidenceClock::default(),
            })
        })
    }

    /// Serve the placed wrappers from the gateway's installed plugins. The
    /// first call settles it; the gateway makes it once, as its state is
    /// assembled.
    pub(crate) fn serve_from(&self, state: &crate::state::AppState) {
        let _ = self.serving.set(WrapperServing {
            plugins: Arc::clone(&state.plugins),
            storage: Arc::clone(&state.storage),
            invocations: state.plugin_invocations.clone(),
            config: Arc::clone(&state.runtime_config),
            root: state.config_root.clone(),
            topics: Arc::clone(&state.topic_store),
            evidence: evidence::KeptEvidence::told_by(self.evidence_clock.clone()),
        });
    }

    /// This wrapper, not yet served, with evidence ages told by `clock`.
    #[cfg(test)]
    pub(crate) fn telling_ages_by(
        self: Arc<Self>,
        clock: swage_plugin::EvidenceClock,
    ) -> Arc<Self> {
        let mut unserved = Arc::into_inner(self).expect("a wrapper nothing else holds yet");
        assert!(unserved.serving.get().is_none(), "a wrapper not yet served");
        unserved.evidence_clock = clock;
        Arc::new(unserved)
    }

    /// The wrappers placed, in the order a request passes them.
    pub(crate) fn placement(&self) -> &[PlacedWrapper] {
        &self.placement
    }
}

/// The entity kind under which the record keeps what the install placed
/// around provider calls.
pub(crate) const PLACEMENT_ENTITY: &str = "provider_call_placement";

/// Record the placement a start read where it is not the one the record
/// last holds: one `configuration_change` with the prior placement and the
/// new, so a change made by editing the file between two starts is in the
/// record as any change of configuration is; one saved in Settings was
/// recorded by that save ([`super::provider_wrapper_settings`]). A record that holds no
/// placement stands for one that places nothing, so a root that has never
/// placed a wrapper records nothing.
///
/// A start the record cannot be read or written at goes on, with the
/// failure in the log: the file, not the record, says what is placed.
pub(crate) async fn record_placement_read_at_start(
    storage: &dyn Storage,
    placement: &ProviderCallPlacement,
) {
    let new = serde_json::to_value(placement).expect("a placement serialises");
    let last = storage
        .list_audit_events_filtered(swage_storage::model::AuditEventFilter {
            entity_kind: Some(PLACEMENT_ENTITY.to_owned()),
            event_kind: Some("configuration_change".to_owned()),
            limit: 1,
            ..Default::default()
        })
        .await;
    let prior = match last {
        Ok(events) => events
            .into_iter()
            .next()
            .map(|event| event.metadata["new_state"].clone())
            .unwrap_or_else(|| {
                serde_json::to_value(ProviderCallPlacement::default())
                    .expect("a placement serialises")
            }),
        Err(error) => {
            tracing::warn!(%error, "the last recorded provider call placement could not be read");
            return;
        }
    };
    if prior == new {
        return;
    }
    let event = crate::config_change::config_change_event(crate::config_change::ConfigChange {
        entity_kind: PLACEMENT_ENTITY,
        entity_id: swage_config::PROVIDER_CALLS_FILE,
        action: "read_at_start",
        source: "gateway_start",
        session_id: None,
        summary: "What stands around provider calls changed between starts",
        prior_state: Some(prior),
        new_state: Some(new),
    });
    record_batch(storage, vec![event]).await;
}

/// One placed wrapper as it serves a call.
#[derive(Clone)]
struct ServingWrapper {
    placed: PlacedWrapper,
    runtime: Arc<PluginRuntime>,
    function: Option<String>,
    /// What the wrapper's declaration asks to be handed of each provider.
    evidence: Vec<swage_plugin::EvidenceDeclaration>,
}

/// What the serving revision must declare, both when previewing a
/// replacement and when resolving a placement for a call.
pub(super) fn wrapper_declaration<'a>(
    placed: &PlacedWrapper,
    revision: u32,
    manifest: &'a swage_plugin::PluginManifest,
) -> Result<&'a swage_plugin::ProviderWrapperDeclaration, String> {
    if revision != placed.revision {
        return Err(format!(
            "is placed at revision {}, and the plugin is serving revision {revision}",
            placed.revision
        ));
    }
    manifest
        .provides
        .provider_wrappers
        .iter()
        .find(|declared| declared.name == placed.wrapper)
        .ok_or_else(|| format!("is not one that revision {revision} declares"))
}

impl PluginService {
    /// The placed wrapper's serving isolate, or why the placement cannot be
    /// met, in words for the person who placed it. Enablement does not bear
    /// on it: the placement alone governs what stands around providers.
    fn placed_wrapper(
        installed: &std::collections::BTreeMap<String, super::InstalledPlugin>,
        placed: &PlacedWrapper,
    ) -> Result<ServingWrapper, String> {
        let unmet = |what: String| {
            format!(
                "the wrapper '{}' of plugin '{}' placed around provider calls in {} {what}",
                placed.wrapper,
                placed.plugin,
                swage_config::PROVIDER_CALLS_FILE
            )
        };
        let active = installed
            .get(&placed.plugin)
            .and_then(|plugin| plugin.active.as_ref())
            .ok_or_else(|| unmet("is not installed".to_owned()))?;
        let declared =
            wrapper_declaration(placed, active.record.revision, &active.manifest).map_err(unmet)?;
        match &active.execution {
            Ok(Execution::Isolate(runtime)) => Ok(ServingWrapper {
                placed: placed.clone(),
                evidence: declared.evidence.clone(),
                runtime: Arc::clone(runtime),
                function: {
                    let location =
                        format!("{}{}", super::function::WRAPPER_LOCATION, placed.wrapper);
                    active
                        .manifest
                        .shares_location(&location)
                        .then_some(location)
                },
            }),
            Ok(Execution::Process(_)) | Err(_) => Err(unmet("did not load".to_owned())),
        }
    }

    /// Whether `placed` can be met now, and why not where it cannot.
    pub(crate) fn placement_problem(&self, placed: &PlacedWrapper) -> Option<String> {
        Self::placed_wrapper(&self.read(), placed).err()
    }

    /// Every wrapper an installed plugin is serving now, named as a
    /// placement names it.
    pub(crate) fn offered_wrappers(&self) -> Vec<PlacedWrapper> {
        let installed = self.read();
        installed
            .iter()
            .filter_map(|(plugin, held)| Some((plugin, held.active.as_ref()?)))
            .flat_map(|(plugin, active)| {
                active
                    .manifest
                    .provides
                    .provider_wrappers
                    .iter()
                    .map(|declared| PlacedWrapper {
                        plugin: plugin.clone(),
                        wrapper: declared.name.clone(),
                        revision: active.record.revision,
                    })
            })
            .filter(|offered| Self::placed_wrapper(&installed, offered).is_ok())
            .collect()
    }

    /// What `placed` declares it is to be handed of each provider's
    /// endpoint; nothing where the placement cannot be met.
    pub(crate) fn placed_evidence(
        &self,
        placed: &PlacedWrapper,
    ) -> Vec<swage_plugin::EvidenceDeclaration> {
        Self::placed_wrapper(&self.read(), placed)
            .map(|wrapper| wrapper.evidence)
            .unwrap_or_default()
    }
}

impl WrapperServing {
    fn placed_groups<'a>(
        &self,
        placement: &'a [PlacedWrapper],
    ) -> Result<Vec<Vec<ServingWrapper>>, (&'a PlacedWrapper, String)> {
        let installed = self.plugins.read();
        let mut positions = std::collections::BTreeMap::new();
        let mut groups: Vec<Vec<ServingWrapper>> = Vec::new();
        for placed in placement {
            let wrapper = PluginService::placed_wrapper(&installed, placed)
                .map_err(|reason| (placed, reason))?;
            if let Some(location) = &wrapper.function {
                let position = *positions.entry(location.clone()).or_insert(groups.len());
                if let Some(group) = groups.get_mut(position) {
                    group.push(wrapper);
                    continue;
                }
            }
            groups.push(vec![wrapper]);
        }
        Ok(groups)
    }

    async fn select(
        &self,
        group: Vec<ServingWrapper>,
        scope: &CallScope,
    ) -> Result<ServingWrapper, String> {
        use crate::experimentation::{
            SelectionContext, record_selection_in, select_stored_session_variant, select_variant,
        };

        let Some(location) = group[0].function.clone() else {
            return Ok(group
                .into_iter()
                .next()
                .expect("a placed group has a member"));
        };
        let session_id = scope.session_id;
        let install = self
            .config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let config = if let Some(session_id) = session_id {
            let unavailable = || {
                "the conversation's wrapper experimentation settings could not be read".to_owned()
            };
            let session = self
                .storage
                .get_session(session_id)
                .await
                .map_err(|_| unavailable())?;
            if let Some(session) = session {
                let topic = self
                    .topics
                    .get(session.topic_id)
                    .await
                    .map_err(|_| unavailable())?
                    .ok_or_else(unavailable)?;
                crate::turn::load_session_config_from_root(
                    &self.root,
                    install,
                    &topic.location(),
                    &session.agent_id,
                )
                .map_err(|_| unavailable())?
                .experimentation
            } else {
                install.experimentation
            }
        } else {
            install.experimentation
        };
        let candidates: Vec<_> = group
            .iter()
            .map(|wrapper| wrapper.placed.plugin.as_str())
            .collect();
        let default = candidates[0];
        // The caller is told the selection failed, never which variants it
        // was choosing between; the log keeps that.
        let unavailable = |error: &dyn std::fmt::Display| {
            tracing::warn!(%error, %location, "provider wrapper selection refused");
            format!(
                "the selection for the wrapper placed around provider calls at '{location}' is unavailable"
            )
        };
        let decision = if let Some(session_id) = session_id {
            let _selection = self.plugins.function_selection.lock().await;
            let stored = select_stored_session_variant(
                self.storage.as_ref(),
                &config,
                &location,
                &candidates,
                default,
                session_id,
                scope.turn_id,
            )
            .await
            .map_err(|error| unavailable(&error))?;
            // A special case of the stored choice, which elsewhere outlives
            // a change of candidates: a wrapper whose placement entry was
            // removed has nothing left to serve the conversation with, so
            // its choice is drawn again from what is placed, as a first use
            // is, and the new draw is what the conversation keeps.
            if candidates.contains(&stored.variant.as_str()) {
                stored
            } else {
                let drawn = select_variant(&config, &location, &candidates, default, session_id)
                    .map_err(|error| unavailable(&error))?;
                let context = SelectionContext {
                    session_id: Some(session_id),
                    turn_id: scope.turn_id,
                    call_id: None,
                };
                match record_selection_in(self.storage.as_ref(), &location, &drawn, context).await {
                    Ok(()) => drawn,
                    Err(error) => {
                        tracing::error!(%error, %location, "provider wrapper redraw could not be recorded; serving the default");
                        return Ok(group
                            .into_iter()
                            .next()
                            .expect("a placed group has a member"));
                    }
                }
            }
        } else {
            let decision = select_variant(&config, &location, &candidates, default, scope.call_id)
                .map_err(|error| unavailable(&error))?;
            let recorded = record_selection_in(
                self.storage.as_ref(),
                &location,
                &decision,
                SelectionContext {
                    call_id: Some(scope.call_id),
                    ..SelectionContext::default()
                },
            )
            .await;
            if let Err(error) = recorded {
                tracing::error!(%error, %location, call_id = %scope.call_id, "provider wrapper draw could not be recorded; serving the default");
                return Ok(group
                    .into_iter()
                    .next()
                    .expect("a placed group has a member"));
            }
            decision
        };
        group
            .into_iter()
            .find(|wrapper| wrapper.placed.plugin == decision.variant)
            .ok_or_else(|| unavailable(&"the variant drawn is not placed"))
    }
}

/// A call as the record and the handlers know it.
#[derive(Clone)]
struct CallScope {
    purpose: ProviderCallPurpose,
    call_id: Uuid,
    attempt_id: Option<String>,
    provider: String,
    url: String,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    /// The connection the request leaves on, as each wrapper is told of
    /// it, kept on every record of what was decided before it is sent.
    connection: PeerConnection,
}

/// Where one call's records go, and whether what became of the call is
/// written.
struct CallRecord {
    scope: CallScope,
    storage: Arc<dyn Storage>,
    invocations: PluginInvocations,
    _ticket: TaskTrackerToken,
    admitted_secrets: Arc<Vec<String>>,
    delivered_secrets: Arc<Mutex<Vec<String>>>,
    /// Whether the call goes to an address an agent set, where no wrapper
    /// is handed a secret the person granted, for the request, its reply
    /// or its end.
    granted_secrets_withheld: bool,
    reply_actor: Mutex<Option<PlacedWrapper>>,
    /// For each wrapper handed evidence, the read each answer came from,
    /// which every record of its decision names.
    evidence_origins: Mutex<Vec<(PlacedWrapper, serde_json::Map<String, serde_json::Value>)>>,
    /// Set once a record of the call's end — a stop or an abandonment —
    /// is written, or the reply was read to its end.
    settled: AtomicBool,
    /// Closes when the latest write begun for the call has finished; the
    /// next write waits for it, so the call's records keep the order they
    /// were made in even when a caller that went away leaves one write
    /// running beside another.
    last_write: Mutex<Option<oneshot::Receiver<()>>>,
}

impl CallRecord {
    fn secret_values(&self) -> Arc<Vec<String>> {
        let current = self.storage.registered_secret_values().current();
        let mut values = (*self.admitted_secrets).clone();
        values.extend(current.iter().cloned());
        values.extend(
            self.delivered_secrets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        let escaped = values
            .iter()
            .filter_map(|secret| {
                let encoded = serde_json::to_string(secret).ok()?;
                let escaped = &encoded[1..encoded.len() - 1];
                (escaped != secret).then(|| escaped.to_owned())
            })
            .collect::<Vec<_>>();
        values.extend(escaped);
        values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Arc::new(values)
    }

    fn of<'a>(&'a self, placed: &'a PlacedWrapper) -> WrappedCall<'a> {
        let evidence = self
            .evidence_origins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(handed, _)| handed == placed)
            .map(|(_, origins)| origins.clone());
        WrappedCall {
            scope: &self.scope,
            placed,
            evidence,
        }
    }

    /// Write `events`, in order and after every write begun for the call
    /// before them, on a task of their own that holds the gateway's drain at
    /// shutdown open, so that a caller going away — a Stop, a dropped reply,
    /// a shutdown — cannot cut them short. The task is returned for a caller
    /// that waits for it.
    fn spawn_write(&self, events: Vec<NewAuditEvent>) -> Option<tokio::task::JoinHandle<bool>> {
        if events.is_empty() {
            return None;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                call_id = %self.scope.call_id,
                "a wrapped provider call ended outside a runtime and could not be recorded"
            );
            return None;
        };
        let ticket = self.invocations.account_ticket();
        let storage = Arc::clone(&self.storage);
        let (written, next) = oneshot::channel::<()>();
        let earlier = self
            .last_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(next);
        Some(runtime.spawn(async move {
            let _ticket = ticket;
            // Dropped when this write ends, however it ends, freeing the next.
            let _written = written;
            if let Some(earlier) = earlier {
                let _ = earlier.await;
            }
            record_batch(storage.as_ref(), events).await
        }))
    }

    /// [`Self::spawn_write`], waiting for the write where the caller still
    /// waits.
    async fn write(&self, events: Vec<NewAuditEvent>) -> bool {
        if events.is_empty() {
            return true;
        }
        match self.spawn_write(events) {
            Some(task) => task.await.unwrap_or(false),
            None => false,
        }
    }

    /// Write `events` in order after earlier writes without detaching them: if
    /// the caller is cancelled before the write runs, nothing is committed.
    async fn write_cancellable(&self, events: Vec<NewAuditEvent>) -> bool {
        if events.is_empty() {
            return true;
        }
        let (written, next) = oneshot::channel::<()>();
        let earlier = self
            .last_write
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(next);
        let _written = written;
        if let Some(earlier) = earlier {
            let _ = earlier.await;
        }
        record_batch(self.storage.as_ref(), events).await
    }

    /// Record a stop after `events`, the records it ends, then give the call
    /// its end.
    async fn stop(
        &self,
        mut events: Vec<NewAuditEvent>,
        placed: &PlacedWrapper,
        at: StoppedAt,
        mut reason: String,
    ) -> CallStopped {
        let secrets = self.secret_values();
        swage_core::secret_masking::mask_record_text(&mut reason, &secrets);
        events.push(self.of(placed).stopped(at, &reason, &secrets));
        self.settled.store(true, Ordering::SeqCst);
        self.write(events).await;
        CallStopped {
            provider: self.scope.provider.clone(),
            reason,
            address_refused: false,
        }
    }
}

#[async_trait]
impl CallWrapper for InstallCallWrapper {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        let attribution = swage_provider::attribution::current_attribution();
        let scope = CallScope {
            purpose: call.purpose,
            call_id: Uuid::new_v4(),
            attempt_id: call.attempt.map(|id| id.0),
            provider: call.provider.clone(),
            url: call.url.to_string(),
            session_id: attribution.map(|scope| scope.session_id),
            turn_id: attribution.and_then(|scope| scope.turn_id),
            connection: call.connection.peer().clone(),
        };
        let Some(serving) = self.serving.get() else {
            return Err(CallStopped {
                provider: call.provider,
                reason: "the wrappers placed around provider calls are not loaded yet".to_owned(),
                address_refused: false,
            });
        };
        let mut request = ProviderCallRequest {
            purpose: scope.purpose,
            call_id: scope.call_id,
            provider: call.provider.clone(),
            method: call.method.as_str().to_owned(),
            url: scope.url.clone(),
            headers: text_headers(&call.headers),
            body: call_bytes(&call.body),
            session_id: scope.session_id,
            turn_id: scope.turn_id,
            connection: scope.connection.clone(),
            evidence: std::collections::BTreeMap::new(),
        };
        let mut admitted = Admitted::default();
        // The call's state from here: dropped at any point — a stop, a
        // caller gone while a wrapper decides, a reply abandoned — it
        // records what was decided and what became of the call.
        let mut wrapped = WrappedCallState {
            record: Arc::new(CallRecord {
                scope,
                storage: Arc::clone(&serving.storage),
                invocations: serving.invocations.clone(),
                _ticket: serving.invocations.account_ticket(),
                admitted_secrets: serving.storage.registered_secret_values().current(),
                delivered_secrets: Arc::default(),
                granted_secrets_withheld: call.granted_secrets_withheld,
                reply_actor: Mutex::new(None),
                evidence_origins: Mutex::new(Vec::new()),
                settled: AtomicBool::new(false),
                last_write: Mutex::new(None),
            }),
            decided: Vec::new(),
            deciding: None,
            reading: None,
            watched: false,
            handed: Vec::new(),
            readers: Vec::new(),
        };
        let record = Arc::clone(&wrapped.record);
        let mut rewrites = Vec::new();
        let groups = match serving.placed_groups(&self.placement) {
            Ok(groups) => groups,
            Err((placed, reason)) => return Err(wrapped.stop_request(placed, reason).await),
        };
        for group in groups {
            let fallback = group[0].placed.clone();
            let wrapper = match serving.select(group, &record.scope).await {
                Ok(wrapper) => wrapper,
                Err(reason) => return Err(wrapped.stop_request(&fallback, reason).await),
            };
            let placed = &wrapper.placed;
            // The wrapper is reached once its evidence is read: a call
            // dropped from here leaves it an abandonment, and no
            // termination until its handler is entered.
            let entered = Arc::new(AtomicU64::new(0));
            wrapped.deciding = Some((placed.clone(), Arc::clone(&entered)));
            // Each wrapper is handed what it declared and no other's.
            let gathered = match serving
                .evidence
                .for_call(&wrapper, &call.connection, &record)
                .await
            {
                Ok(gathered) => gathered,
                Err(reason) => return Err(wrapped.stop_request(placed, reason).await),
            };
            request.evidence = gathered.evidence;
            if !gathered.origins.is_empty() {
                record
                    .evidence_origins
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((placed.clone(), gathered.origins));
            }
            let host = match wrapper_host(&record, &wrapper) {
                Ok(host) => host,
                Err(reason) => return Err(wrapped.stop_request(placed, reason).await),
            };
            if wrapper.runtime.wrapper_reads_replies(&placed.wrapper) {
                wrapped.readers.push(PluginReplyReader {
                    wrapper: wrapper.clone(),
                    entered: Arc::clone(&entered),
                    open: true,
                    pending: Vec::new(),
                    stream: ReplyBytes::default(),
                });
            }
            let decision = wrapper
                .runtime
                .wrapper_request_entering(
                    &placed.wrapper,
                    &swage_plugin::HandedRequest {
                        request: &request,
                        evidence_read: gathered.read,
                        clock: gathered.clock,
                    },
                    Some(host),
                    entered,
                )
                .await;
            match decision {
                Ok((RequestDecision::Continue, _)) => {
                    let event = record.of(placed).admitted(&record.secret_values());
                    wrapped.decided.push(event);
                }
                Ok((RequestDecision::Veto { reason }, _)) => {
                    let stopped = wrapped.stop_request(placed, reason).await;
                    return Err(said_by(&wrapper, stopped));
                }
                Ok((RequestDecision::Rewrite { body, headers }, _)) => {
                    let replaces_body = body.is_some();
                    let given = request.body.clone();
                    // A replacement identical to the body it was given
                    // changes nothing, and is not what a refusal answers.
                    let changes_body = body
                        .as_ref()
                        .is_some_and(|body| bytes_of(body) != bytes_of(&request.body));
                    let set = match rewrite(&mut request, &mut admitted, body, &headers) {
                        Ok(set) => set,
                        Err(what) => {
                            return Err(wrapped
                                .stop_request(placed, answered(&wrapper, what))
                                .await);
                        }
                    };
                    let mut event = record.of(placed).rewritten(
                        replaces_body.then_some(&request.body),
                        &headers,
                        &record.secret_values(),
                    );
                    event.metadata["location"] = json!(wrapper.function);
                    let proposed = event.clone();
                    if set.len() != headers.len()
                        && let Some(sent) = event.metadata["headers"].as_object_mut()
                    {
                        let names: std::collections::HashSet<_> =
                            set.iter().map(|header| header.name).collect();
                        sent.retain(|name, _| names.contains(name.as_str()));
                    }
                    let secrets = record.secret_values();
                    if let Some((before, after)) =
                        request_change(&given, &request.body, &set, &secrets)
                    {
                        event.metadata["change"] = json!({ "before": before, "after": after });
                    }
                    rewrites.push(RequestRewrite {
                        placed: placed.clone(),
                        event: event.clone(),
                        headers: set
                            .iter()
                            .map(|header| header.name.to_ascii_lowercase())
                            .collect(),
                        changes_body,
                    });
                    // The proposal says what the wrapper answered; what it
                    // changed is kept once, with the request that left.
                    let mut event = proposed;
                    event.id = Uuid::new_v4().to_string();
                    event.event_kind = PROPOSED_EVENT.to_owned();
                    event.summary = format!(
                        "A wrapper proposed a rewrite to provider {}",
                        record.scope.provider
                    );
                    wrapped.decided.push(event);
                }
                Err(error) => {
                    let (reason, termination) =
                        handler_failed(&record, &wrapper, "decide on the request", error);
                    wrapped.decided.extend(termination);
                    return Err(wrapped.stop_request(placed, reason).await);
                }
            }
            wrapped.deciding = None;
            wrapped.handed.push(placed.clone());
            let decided = std::mem::take(&mut wrapped.decided);
            if !record.write(decided).await {
                return Err(wrapped.stop_request(placed, audit_failure()).await);
            }
            // Only the transport sees the full outgoing header values.
            let secrets = record.secret_values();
            for value in request.headers.values_mut() {
                swage_core::secret_masking::mask_record_text(value, &secrets);
            }
        }
        // A secret delivered to a handler may be in the request now; an
        // endpoint that echoes it shows it to no wrapper reading the reply,
        // whatever that wrapper's grants.
        admitted.credentials = record
            .delivered_secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|secret| Bytes::copy_from_slice(secret.as_bytes()))
            .collect();
        admitted.watch = Some(Box::new(CallWatch {
            record,
            handed: std::mem::take(&mut wrapped.handed),
            rewrites,
        }));
        wrapped.readers.reverse();
        wrapped.watched = true;
        if !wrapped.readers.is_empty() {
            admitted.reply = Some(Box::new(wrapped));
        }
        Ok(admitted)
    }
}

/// One effective header assignment, with the spelling the wrapper used.
struct HeaderEdit<'a> {
    name: &'a str,
    before: Option<String>,
    after: &'a str,
}

/// Take a `rewrite` answer into the request the next wrapper is handed and
/// into what is sent; or say what in it cannot be sent.
fn rewrite<'a>(
    request: &mut ProviderCallRequest,
    admitted: &mut Admitted,
    body: Option<CallBytes>,
    headers: &'a std::collections::BTreeMap<String, String>,
) -> Result<Vec<HeaderEdit<'a>>, &'static str> {
    // Validate every entry. HTTP header names ignore case, so only the
    // last assignment in the answer's map order reaches the next wrapper,
    // the transport and the comparison. The proposal keeps every spelling.
    let mut effective = HeaderMap::default();
    for (name, value) in headers {
        let (Ok(key), Ok(parsed)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::from_str(value),
        ) else {
            return Err("a header that cannot be sent");
        };
        effective.insert(key, (name, value, parsed));
    }
    if let Some(body) = body {
        let bytes = bytes_of(&body).ok_or("a body that is not valid base64")?;
        request.body = call_bytes(&bytes);
        admitted.body = Some(bytes);
    }
    let mut edits = Vec::with_capacity(effective.len());
    for (key, (name, value, parsed)) in &effective {
        let visible = request
            .headers
            .insert(key.as_str().to_owned(), (*value).clone());
        // An earlier wrapper's full value can be masked in the copy
        // handed to this one. Compare before masking the record.
        let before = admitted
            .headers
            .insert(key.clone(), parsed.clone())
            .and_then(|previous| previous.to_str().ok().map(str::to_owned))
            .or(visible);
        edits.push(HeaderEdit {
            name,
            before,
            after: value,
        });
    }
    Ok(edits)
}

fn answered(wrapper: &ServingWrapper, what: &str) -> String {
    format!("{} answered {what}", described(wrapper))
}

/// `wrapper` as a reason the call's caller is given names it. A wrapper
/// that serves a location variants can stand at is named by that location
/// alone, so that a conversation is never told which variant serves it;
/// the record of the call names the plugin.
fn described(wrapper: &ServingWrapper) -> String {
    match &wrapper.function {
        Some(location) => format!("the wrapper placed around provider calls at '{location}'"),
        None => format!(
            "the wrapper '{}' of plugin '{}' placed around provider calls",
            wrapper.placed.wrapper, wrapper.placed.plugin
        ),
    }
}

/// `stopped`, for the caller of a call `wrapper` chose to stop: its reason,
/// after who gave it.
fn said_by(wrapper: &ServingWrapper, stopped: CallStopped) -> CallStopped {
    CallStopped {
        reason: format!("{} said: {}", described(wrapper), stopped.reason),
        ..stopped
    }
}

/// The host a wrapper's handler is given for one invocation: the package's
/// secrets where it declares any, and nothing else. Every wrapper's
/// invocation has one, so each carries the stop that ends its handler when
/// the call's caller goes away or the gateway shuts down.
fn wrapper_host(
    record: &CallRecord,
    wrapper: &ServingWrapper,
) -> Result<Arc<dyn PluginHost>, String> {
    let lifetime = record
        .invocations
        .begin(
            &wrapper.placed.plugin,
            wrapper.placed.revision,
            record.scope.session_id,
        )
        .map_err(|failure| failure.message)?;
    Ok(Arc::new(SecretOnlyHost {
        delivered_values: Some(Arc::clone(&record.delivered_secrets)),
        storage: Arc::clone(&record.storage),
        lifetime,
        granted_secrets_withheld: record.granted_secrets_withheld,
    }))
}

/// The reason a call is stopped with when a handler gave no decision, in
/// words for the person with the script's own error kept to the log, and
/// the record of the isolate's termination where it was terminated.
fn handler_failed(
    record: &CallRecord,
    wrapper: &ServingWrapper,
    step: &str,
    error: PluginError,
) -> (String, Option<NewAuditEvent>) {
    let placed = &wrapper.placed;
    let scope = &record.scope;
    let mut detail = error.to_string();
    swage_core::secret_masking::mask_record_text(&mut detail, &record.secret_values());
    let termination = match &error {
        PluginError::Terminated(termination) => Some(super::termination_event(
            scope.session_id,
            &placed.plugin,
            &placed.wrapper,
            termination.reason(),
            json!({ "provider_wrapper": placed.wrapper, "step": step, "call_id": scope.call_id, "turn_id": scope.turn_id }),
        )),
        _ => None,
    };
    tracing::warn!(
        plugin = %placed.plugin,
        wrapper = %placed.wrapper,
        error = %detail,
        step,
        "provider wrapper failed"
    );
    let reason = match error {
        PluginError::ProgramEnded => format!(
            "{} started afresh while this call's reply was being read, so what it kept of the call is gone",
            described(wrapper)
        ),
        _ => format!("{} could not {step}", described(wrapper)),
    };
    (reason, termination)
}

async fn record_batch(storage: &dyn Storage, events: Vec<NewAuditEvent>) -> bool {
    if events.is_empty() {
        return true;
    }
    let kinds: Vec<String> = events
        .iter()
        .map(|event| event.event_kind.clone())
        .collect();
    match storage.create_audit_events(events).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, ?kinds, "a wrapped provider call could not be recorded");
            false
        }
    }
}

fn audit_failure() -> String {
    "the provider wrapper decision could not be recorded".to_owned()
}

struct RequestRewrite {
    placed: PlacedWrapper,
    event: NewAuditEvent,
    headers: Vec<String>,
    /// Whether the rewrite changed the body it was given.
    changes_body: bool,
}

struct CallWatch {
    record: Arc<CallRecord>,
    handed: Vec<PlacedWrapper>,
    rewrites: Vec<RequestRewrite>,
}

#[async_trait]
impl AttemptWatch for CallWatch {
    async fn leaving(&mut self, request: &LeavingRequest) -> Result<(), CallStopped> {
        let mut events: Vec<_> = self
            .rewrites
            .iter()
            .map(|rewrite| rewrite.event.clone())
            .collect();
        if let Some(attempt) = &self.record.scope.attempt_id {
            let secrets = self.record.secret_values();
            let raw_body = masked_run(std::slice::from_ref(&request.body), &secrets).concat();
            let body_bytes = call_bytes(&raw_body);
            let body = serde_json::from_slice::<serde_json::Value>(&raw_body)
                .unwrap_or_else(|_| json!(&body_bytes));
            let mut metadata = json!({
                "call_id": self.record.scope.call_id,
                "body": body,
                "body_bytes": body_bytes,
                "headers": text_headers(&request.headers),
            });
            swage_core::secret_masking::mask_json_strings(&mut metadata, &secrets);
            events.push(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: self.record.scope.session_id,
                entity_kind: "provider_attempt".to_owned(),
                entity_id: attempt.clone(),
                event_kind: LEAVING_EVENT.to_owned(),
                summary: "A wrapped provider request was ready for dispatch".to_owned(),
                metadata,
            });
        }
        if self.record.write_cancellable(events).await {
            Ok(())
        } else {
            Err(CallStopped {
                provider: self.record.scope.provider.clone(),
                reason: audit_failure(),
                address_refused: false,
            })
        }
    }

    async fn over(self: Box<Self>, end: AttemptEnd) {
        let at = match end.reached {
            Reached::Admission => StoppedAt::Request,
            Reached::Dispatch => StoppedAt::Dispatch,
            Reached::Reply => StoppedAt::Reply,
        };
        if !self.record.settled.swap(true, Ordering::SeqCst) {
            let secrets = self.record.secret_values();
            let events = match end.cause {
                EndCause::ReplyEnded => Vec::new(),
                EndCause::Refused { reason, target } => {
                    let reply_actor = self
                        .record
                        .reply_actor
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    let request_actor = self
                        .rewrites
                        .iter()
                        .rev()
                        .find(|rewrite| match &target {
                            RewriteTarget::RequestHeader(name) => {
                                rewrite.headers.iter().any(|key| key == name.as_str())
                            }
                            RewriteTarget::RequestBody => rewrite.changes_body,
                            RewriteTarget::ReplyBody => false,
                        })
                        .map(|rewrite| &rewrite.placed);
                    request_actor
                        .or(reply_actor.as_ref())
                        .or_else(|| self.handed.last())
                        .map(|placed| self.record.of(placed).stopped(at, &reason, &secrets))
                        .into_iter()
                        .collect()
                }
                EndCause::Stopped(reason) => self
                    .handed
                    .last()
                    .map(|placed| self.record.of(placed).stopped(at, &reason, &secrets))
                    .into_iter()
                    .collect(),
                EndCause::Failed(_) | EndCause::Released => {
                    let cause = if matches!(end.cause, EndCause::Released) {
                        "released"
                    } else {
                        "transport_failure"
                    };
                    self.handed
                        .iter()
                        .map(|placed| {
                            self.record
                                .of(placed)
                                .abandoned_because(at, cause, &secrets)
                        })
                        .collect()
                }
            };
            self.record.write(events).await;
        }
    }
}

pub(crate) async fn leaving_request(
    storage: &dyn Storage,
    attempt: &str,
) -> Result<Option<serde_json::Value>, swage_core::StorageError> {
    storage
        .list_audit_events_filtered(swage_storage::model::AuditEventFilter {
            entity_kind: Some("provider_attempt".to_owned()),
            entity_id: Some(attempt.to_owned()),
            event_kind: Some(LEAVING_EVENT.to_owned()),
            limit: 1,
            ..Default::default()
        })
        .await
        .map(|events| events.into_iter().next().map(|event| event.metadata))
}

/// One placed wrapper's `reply` handler, handed the reply part by part in
/// the program that decided the call's request.
struct PluginReplyReader {
    wrapper: ServingWrapper,
    entered: Arc<AtomicU64>,
    /// Whether the wrapper is still to be told the call is over: it has not
    /// been handed the end, stopped the reply itself, or lost its program.
    open: bool,
    /// A later wrapper or the transport can still refuse these parts.
    pending: Vec<ReadPart>,
    stream: ReplyBytes,
}

struct ReadPart {
    kind: ReplyPartKind,
    handed: Option<Bytes>,
    passed: Bytes,
}

impl ReadPart {
    fn changed(&self) -> bool {
        self.handed.as_deref().unwrap_or_default() != self.passed
    }
}

/// The two byte streams from their first difference, independent of how
/// either side divided them into parts. Keep just enough shared context
/// to recognise a character or secret spanning the first difference.
#[derive(Default)]
struct ReplyBytes {
    context: Vec<u8>,
    handed: BytesMut,
    passed: BytesMut,
    rewritten: bool,
}

impl ReplyBytes {
    fn accept(&mut self, part: &ReadPart, longest_secret: usize) {
        let remember = |context: &mut Vec<u8>, common: &[u8]| {
            // A UTF-8 character can share up to three leading bytes.
            let limit = longest_secret.saturating_sub(1).max(3);
            let keep = limit.saturating_sub(common.len());
            context.drain(..context.len().saturating_sub(keep));
            context.extend_from_slice(&common[common.len().saturating_sub(limit)..]);
        };
        if self.handed.is_empty() && self.passed.is_empty() && !part.changed() {
            remember(&mut self.context, &part.passed);
            return;
        }
        self.rewritten = true;
        self.handed
            .extend_from_slice(part.handed.as_deref().unwrap_or_default());
        self.passed.extend_from_slice(&part.passed);
        let common = self
            .handed
            .iter()
            .zip(&self.passed)
            .take_while(|(a, b)| a == b)
            .count();
        if common != 0 {
            remember(&mut self.context, &self.handed[..common]);
        }
        for side in [&mut self.handed, &mut self.passed] {
            if common == side.len() {
                *side = BytesMut::new();
            } else {
                side.advance(common);
            }
        }
    }

    /// At Stop a strict prefix may just mean the wrapper was waiting for
    /// more. Otherwise compare before masking, even for two secret values
    /// that will look identical in the record.
    fn change(self, stopped: bool, secrets: &[String]) -> Option<serde_json::Value> {
        if self.passed.is_empty() && (stopped || self.handed.is_empty()) {
            return None;
        }
        let suffix = self
            .handed
            .iter()
            .rev()
            .zip(self.passed.iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let shown = |bytes: BytesMut| {
            let whole = [self.context.as_slice(), bytes.as_ref()].concat();
            let mut start = self.context.len();
            let mut end = whole.len() - suffix;
            // The retained context itself can start in the middle of a
            // character. Only inspect the two cuts, not the whole buffer.
            while start > 0 && matches!(whole.get(start), Some(0x80..=0xbf)) {
                start -= 1;
            }
            while matches!(whole.get(end), Some(0x80..=0xbf)) {
                end += 1;
            }
            let masked = mask_reply_span(&whole, start..end, secrets);
            match call_bytes(&masked) {
                CallBytes::Text(text) | CallBytes::Base64(text) => text,
            }
        };
        Some(json!({"before": shown(self.handed), "after": shown(self.passed)}))
    }
}

/// Why a reader gave no bytes for a part: the reason the call is stopped
/// with, and a termination to record with it.
struct ReadFailure {
    reason: String,
    termination: Option<Box<NewAuditEvent>>,
    /// Whether the reason is the wrapper's own, for a call it chose to stop.
    chosen: bool,
}

impl PluginReplyReader {
    /// The bytes passed on for `part`; or why the reply is stopped.
    async fn decide(&mut self, record: &CallRecord, part: ReplyPart) -> Result<Bytes, ReadFailure> {
        let kind = ReplyPartKind::of(&part);
        let handed = match &part {
            ReplyPart::Body { bytes } => Some(bytes_of(bytes).unwrap_or_default()),
            ReplyPart::Head { .. } | ReplyPart::End | ReplyPart::Unfinished => None,
        };
        let placed = &self.wrapper.placed;
        let failed = |reason| ReadFailure {
            reason,
            termination: None,
            chosen: false,
        };
        let host = wrapper_host(record, &self.wrapper).map_err(failed)?;
        let reply = ProviderCallReply {
            call_id: record.scope.call_id,
            part,
        };
        // Once `end` is handed to the wrapper it has received its terminal
        // part and must never also receive `unfinished` if the caller drops
        // while the handler is still running.
        if kind == ReplyPartKind::End {
            self.open = false;
        }
        let decision = self
            .wrapper
            .runtime
            .wrapper_reply(
                &placed.wrapper,
                &reply,
                PluginRuntime::entered_wrapper_program(&self.entered)
                    .expect("a reply follows an answered request"),
                Some(host),
            )
            .await;
        let passed = match decision {
            Ok(ReplyDecision::Continue) => handed.clone().unwrap_or_default(),
            Ok(ReplyDecision::Rewrite { bytes }) => bytes_of(&bytes).ok_or_else(|| {
                failed(answered(&self.wrapper, "a reply that is not valid base64"))
            })?,
            Ok(ReplyDecision::Veto { reason }) => {
                self.open = kind != ReplyPartKind::End;
                return Err(ReadFailure {
                    chosen: true,
                    ..failed(reason)
                });
            }
            Err(error) => {
                // A handler that failed ended its program, and with it all
                // the wrapper kept of the call.
                self.open =
                    matches!(error, PluginError::UnreadableResult(_)) && kind != ReplyPartKind::End;
                let (reason, termination) =
                    handler_failed(record, &self.wrapper, "read the reply", error);
                return Err(ReadFailure {
                    reason,
                    termination: termination.map(Box::new),
                    chosen: false,
                });
            }
        };
        self.pending.push(ReadPart {
            kind,
            handed,
            passed: passed.clone(),
        });
        Ok(passed)
    }

    fn take_rewrites(
        &mut self,
        record: &CallRecord,
        secrets: &[String],
        accepted: bool,
        order: usize,
    ) -> Option<NewAuditEvent> {
        let mut parts = std::mem::take(&mut self.pending);
        if accepted {
            for part in &parts {
                self.stream
                    .accept(part, secrets.first().map_or(0, String::len));
            }
        }
        parts.retain(ReadPart::changed);
        if parts.is_empty() {
            return None;
        }
        let mut event = record
            .of(&self.wrapper.placed)
            .reply_rewritten(parts, secrets);
        event.metadata["location"] = json!(self.wrapper.function);
        event.metadata["reply_order"] = json!(order);
        Some(event)
    }
}

/// Which part of a reply a wrapper was handed, as its record names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyPartKind {
    Head,
    Body,
    End,
    Unfinished,
}

impl ReplyPartKind {
    fn of(part: &ReplyPart) -> Self {
        match part {
            ReplyPart::Head { .. } => Self::Head,
            ReplyPart::Body { .. } => Self::Body,
            ReplyPart::End => Self::End,
            ReplyPart::Unfinished => Self::Unfinished,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Body => "body",
            Self::End => "end",
            Self::Unfinished => "unfinished",
        }
    }
}

/// One wrapped call from the first wrapper's decision to the end of its
/// reply: what the wrappers decided, and the `reply` handlers in the order
/// the reply meets them, what one passes on being the next one's part.
///
/// However the call ends, the state is dropped, and what it holds of the
/// call is recorded then: a call whose end is not yet recorded — its caller
/// went away while a wrapper decided or while the reply was read, the
/// request could not be sent, the reply failed — leaves an abandonment for
/// each wrapper it reached, and every `reply` handler still to be told the
/// call is over is handed `unfinished`.
struct WrappedCallState {
    record: Arc<CallRecord>,
    /// What the wrappers decided of the request and is not yet written.
    decided: Vec<NewAuditEvent>,
    /// The wrapper deciding the request now, if one is, and its entered program id.
    deciding: Option<(PlacedWrapper, Arc<AtomicU64>)>,
    /// The wrapper reading a reply part now, if one is, and its entered program id.
    reading: Option<(PlacedWrapper, Arc<AtomicU64>)>,
    /// The transport owns final accounting once it has the watch.
    watched: bool,
    /// The wrappers that let the request go, in the order placed.
    handed: Vec<PlacedWrapper>,
    readers: Vec<PluginReplyReader>,
}

impl WrappedCallState {
    /// Stop the call before it is sent, recording what was decided before
    /// the stop.
    async fn stop_request(&mut self, placed: &PlacedWrapper, reason: String) -> CallStopped {
        self.deciding = None;
        let decided = std::mem::take(&mut self.decided);
        let record = Arc::clone(&self.record);
        record
            .stop(decided, placed, StoppedAt::Request, reason)
            .await
    }

    /// Hand the reader at `index` `part`, stopping the reply where it
    /// gives no bytes for it.
    async fn read(&mut self, index: usize, part: ReplyPart) -> Result<Bytes, CallStopped> {
        let record = Arc::clone(&self.record);
        let handed = match &part {
            ReplyPart::Body { bytes } => bytes_of(bytes),
            _ => None,
        };
        self.reading = Some((
            self.readers[index].wrapper.placed.clone(),
            Arc::clone(&self.readers[index].entered),
        ));
        let outcome = self.readers[index].decide(&record, part).await;
        self.reading = None;
        match outcome {
            Ok(bytes) => {
                // The first reader nearest the endpoint whose answer differs
                // from the bytes it was handed changed this part; one that
                // passes them on changes nothing.
                if handed.is_some_and(|handed| handed != bytes) {
                    record
                        .reply_actor
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert_with(|| self.readers[index].wrapper.placed.clone());
                }
                Ok(bytes)
            }
            Err(failure) => {
                // What wrappers nearer the endpoint changed was handed on
                // and never accepted: it is recorded as proposed, before
                // the stop.
                let mut events = self.take_proposed_rewrites();
                events.extend(failure.termination.into_iter().map(|event| *event));
                let placed = self.readers[index].wrapper.placed.clone();
                let stopped = record
                    .stop(events, &placed, StoppedAt::Reply, failure.reason)
                    .await;
                Err(if failure.chosen {
                    said_by(&self.readers[index].wrapper, stopped)
                } else {
                    stopped
                })
            }
        }
    }

    fn take_rewrites(&mut self, accepted: bool) -> Vec<NewAuditEvent> {
        let secrets = self.record.secret_values();
        self.readers
            .iter_mut()
            .enumerate()
            .filter_map(|(order, reader)| {
                reader.take_rewrites(&self.record, &secrets, accepted, order)
            })
            .collect()
    }

    /// One entry per reader, including a null for unchanged replies.
    /// Taking the streams here leaves nothing for Drop to report twice.
    fn finish_reply(&mut self, stopped: bool) -> Option<NewAuditEvent> {
        if !self.readers.iter().any(|reader| reader.stream.rewritten) {
            return None;
        }
        let secrets = self.record.secret_values();
        let changes: Vec<_> = self
            .readers
            .iter_mut()
            .map(|reader| std::mem::take(&mut reader.stream).change(stopped, &secrets))
            .collect();
        let scope = &self.record.scope;
        let mut metadata = json!({
            "turn_id": scope.turn_id,
            "call_id": scope.call_id,
            "attempt_id": scope.attempt_id,
            "stopped": stopped,
            "changes": changes,
        });
        swage_core::secret_masking::mask_json_strings(&mut metadata, &secrets);
        Some(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: scope.session_id,
            entity_kind: "provider_call".to_owned(),
            entity_id: scope.call_id.to_string(),
            event_kind: REPLY_COMPARED_EVENT.to_owned(),
            summary: "Compared the reply each wrapper received with what it passed on".to_owned(),
            metadata,
        })
    }

    /// The rewrites handed on that no acceptance followed, as proposals.
    fn take_proposed_rewrites(&mut self) -> Vec<NewAuditEvent> {
        let mut events = self.take_rewrites(false);
        for event in &mut events {
            event.event_kind = REPLY_PROPOSED_EVENT.to_owned();
            event.summary = format!(
                "A wrapper proposed a reply rewrite from provider {} that was not passed on",
                self.record.scope.provider
            );
        }
        events
    }
}

impl Drop for WrappedCallState {
    fn drop(&mut self) {
        let mut events = std::mem::take(&mut self.decided);
        // A rewrite a caller went away before accepting was never passed on.
        events.extend(self.take_proposed_rewrites());
        events.extend(self.finish_reply(true));
        let record = Arc::clone(&self.record);
        let deciding = self.deciding.take();
        if let Some((ref placed, ref entered)) = deciding
            && entered.load(Ordering::SeqCst) != 0
        {
            events.push(super::termination_event(
                record.scope.session_id,
                &placed.plugin,
                &placed.wrapper,
                swage_plugin::Termination::Cancelled.reason(),
                json!({
                    "provider_wrapper": placed.wrapper,
                    "step": "decide on the request",
                    "call_id": record.scope.call_id,
                    "turn_id": record.scope.turn_id,
                }),
            ));
        }
        if let Some((placed, entered)) = self.reading.take()
            && entered.load(Ordering::SeqCst) != 0
        {
            events.push(super::termination_event(
                record.scope.session_id,
                &placed.plugin,
                &placed.wrapper,
                swage_plugin::Termination::Cancelled.reason(),
                json!({
                    "provider_wrapper": placed.wrapper,
                    "step": "read the reply",
                    "call_id": record.scope.call_id,
                    "turn_id": record.scope.turn_id,
                }),
            ));
        }
        if !self.watched && !record.settled.swap(true, Ordering::SeqCst) {
            let secrets = record.secret_values();
            if let Some((placed, _)) = deciding {
                events.push(record.of(&placed).abandoned(StoppedAt::Request, &secrets));
            }
            for placed in &self.handed {
                events.push(record.of(placed).abandoned(StoppedAt::Request, &secrets));
            }
        }
        record.spawn_write(events);
        if !self.watched {
            self.readers.reverse();
        }
        let open: Vec<_> = std::mem::take(&mut self.readers)
            .into_iter()
            .filter(|reader| reader.open)
            .collect();
        if !open.is_empty() {
            tell_unfinished(record, open);
        }
    }
}

/// Hand each of `readers` the call's `unfinished` part, on a task that
/// holds the gateway's drain at shutdown open. What a handler answers is
/// not read; a handler that cannot be reached — its program has ended, the
/// gateway is shutting down — is not told.
fn tell_unfinished(record: Arc<CallRecord>, readers: Vec<PluginReplyReader>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let ticket = record.invocations.account_ticket();
    runtime.spawn(async move {
        let _ticket = ticket;
        for reader in readers {
            let Some(program) = PluginRuntime::entered_wrapper_program(&reader.entered) else {
                continue;
            };
            let Ok(host) = wrapper_host(&record, &reader.wrapper) else {
                continue;
            };
            let told = reader
                .wrapper
                .runtime
                .wrapper_unfinished(
                    &reader.wrapper.placed.wrapper,
                    &ProviderCallReply {
                        call_id: record.scope.call_id,
                        part: ReplyPart::Unfinished,
                    },
                    program,
                    Some(host),
                )
                .await;
            if let Err(error) = told {
                let (_, termination) =
                    handler_failed(&record, &reader.wrapper, "close the call", error);
                if let Some(termination) = termination {
                    record.spawn_write(vec![termination]);
                }
            }
        }
    });
}

#[async_trait]
impl ReplyReader for WrappedCallState {
    async fn head(
        &mut self,
        status: reqwest::StatusCode,
        headers: &HeaderMap,
    ) -> Result<Bytes, CallStopped> {
        let mut carried = Bytes::new();
        for index in 0..self.readers.len() {
            let mut passed = self
                .read(
                    index,
                    ReplyPart::Head {
                        status: status.as_u16(),
                        headers: text_headers(headers),
                    },
                )
                .await?
                .to_vec();
            if !carried.is_empty() {
                passed.extend_from_slice(&self.read(index, body_part(&carried)).await?);
            }
            carried = passed.into();
        }
        Ok(carried)
    }

    async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
        *self
            .record
            .reply_actor
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let mut carried = bytes;
        for index in 0..self.readers.len() {
            if carried.is_empty() {
                // A wrapper nearer the endpoint is holding what it read.
                break;
            }
            carried = self.read(index, body_part(&carried)).await?;
        }
        Ok(carried)
    }

    async fn end(&mut self) -> Result<Bytes, CallStopped> {
        let mut carried = Bytes::new();
        for index in 0..self.readers.len() {
            let mut passed = if carried.is_empty() {
                Vec::new()
            } else {
                self.read(index, body_part(&carried)).await?.to_vec()
            };
            passed.extend_from_slice(&self.read(index, ReplyPart::End).await?);
            carried = passed.into();
        }
        Ok(carried)
    }

    async fn part_accepted(&mut self) -> Result<(), CallStopped> {
        let mut rewrites = self.take_rewrites(true);
        if self.readers.iter().all(|reader| !reader.open) {
            rewrites.extend(self.finish_reply(false));
        }
        if self.record.write(rewrites).await {
            Ok(())
        } else {
            Err(CallStopped {
                provider: self.record.scope.provider.clone(),
                reason: audit_failure(),
                address_refused: false,
            })
        }
    }

    async fn part_refused(&mut self) {
        let proposed = self.take_proposed_rewrites();
        self.record.write(proposed).await;
    }
}

fn body_part(bytes: &Bytes) -> ReplyPart {
    ReplyPart::Body {
        bytes: call_bytes(bytes),
    }
}

/// Bytes as they cross the isolate's door: text where they are UTF-8.
pub(crate) fn call_bytes(bytes: &[u8]) -> CallBytes {
    match std::str::from_utf8(bytes) {
        Ok(text) => CallBytes::Text(text.to_owned()),
        Err(_) => CallBytes::Base64(base64::engine::general_purpose::STANDARD.encode(bytes)),
    }
}

pub(crate) fn bytes_of(bytes: &CallBytes) -> Option<Bytes> {
    match bytes {
        CallBytes::Text(text) => Some(Bytes::copy_from_slice(text.as_bytes())),
        CallBytes::Base64(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .map(Bytes::from),
    }
}

/// The parts of a request a wrapper's rewrite changed, as it was handed them
/// and as it passed them on, masked: the body's differing parts where both
/// bodies are JSON, otherwise the bodies whole, and each header it gave
/// another value. `None` where it set everything to what it already was.
fn request_change(
    given: &CallBytes,
    passed: &CallBytes,
    headers: &[HeaderEdit<'_>],
    secrets: &[String],
) -> Option<(serde_json::Value, serde_json::Value)> {
    let json =
        |body: &[u8]| serde_json::from_slice(body).unwrap_or_else(|_| json!(call_bytes(body)));
    let (given, passed) = (
        bytes_of(given).unwrap_or_default(),
        bytes_of(passed).unwrap_or_default(),
    );
    let (mut before, mut after) = (json!({}), json!({}));
    if crate::turn::changes::what_changed(&json(&given), &json(&passed)).is_some() {
        let masked = |body: Bytes| json(&masked_run(&[body], secrets).concat());
        // Bodies that differ only in what is masked differ all the same.
        let hidden = || {
            let hidden = json!(swage_core::secret_masking::REDACTED_SECRET);
            (hidden.clone(), hidden)
        };
        (before["body"], after["body"]) =
            crate::turn::changes::what_changed(&masked(given), &masked(passed))
                .unwrap_or_else(hidden);
    }
    for header in headers {
        if header.before.as_deref() == Some(header.after) {
            continue;
        }
        if let Some(replaced) = &header.before {
            before["headers"][header.name] = json!(replaced);
        }
        after["headers"][header.name] = json!(header.after);
    }
    if after == json!({}) {
        return None;
    }
    swage_core::secret_masking::mask_json_strings(&mut before, secrets);
    swage_core::secret_masking::mask_json_strings(&mut after, secrets);
    Some((before, after))
}

/// Headers by lower-case name, a name that appears more than once given
/// once with its values joined by `, ` in the order they appear, as HTTP
/// reads a repeated field. A value that is not text is left out.
fn text_headers(headers: &HeaderMap) -> std::collections::BTreeMap<String, String> {
    headers
        .keys()
        .filter_map(|name| {
            let values: Vec<&str> = headers
                .get_all(name)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .collect();
            (!values.is_empty()).then(|| (name.as_str().to_owned(), values.join(", ")))
        })
        .collect()
}

fn secret_ranges(whole: &[u8], values: &[String]) -> Vec<std::ops::Range<usize>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < whole.len() {
        match values
            .iter()
            .map(String::as_bytes)
            .find(|value| !value.is_empty() && whole[at..].starts_with(value))
        {
            Some(value) => {
                found.push(at..at + value.len());
                at += value.len();
            }
            None => at += 1,
        }
    }
    found
}

/// `parts` as the record keeps them: every value in `values` masked as
/// though the parts were one run of bytes, so a value cut across two parts
/// is masked too. A value is replaced where it begins, and the rest of it is
/// left out of each part it runs on into. `values` are held longest first.
fn masked_run(parts: &[Bytes], values: &[String]) -> Vec<Vec<u8>> {
    let whole = parts.concat();
    let found = secret_ranges(&whole, values);
    let mut masked = Vec::with_capacity(parts.len());
    let mut found = found.into_iter().peekable();
    let mut start = 0;
    for part in parts {
        let end = start + part.len();
        let mut kept = Vec::with_capacity(part.len());
        let mut at = start;
        while at < end {
            match found.peek() {
                Some(value) if value.start <= at => {
                    if value.start == at {
                        kept.extend_from_slice(
                            swage_core::secret_masking::REDACTED_SECRET.as_bytes(),
                        );
                    }
                    at = value.end.min(end);
                    if value.end <= end {
                        found.next();
                    }
                }
                Some(value) => {
                    let until = value.start.min(end);
                    kept.extend_from_slice(&whole[at..until]);
                    at = until;
                }
                None => {
                    kept.extend_from_slice(&whole[at..end]);
                    at = end;
                }
            }
        }
        masked.push(kept);
        start = end;
    }
    masked
}

fn mask_reply_part(part: &Bytes, values: &[String]) -> Vec<u8> {
    mask_reply_span(part, 0..part.len(), values)
}

/// A reply may start or finish partway through a secret, even on normal
/// completion if a wrapper shortened it. Check the available bytes before
/// cropping so the edges of the displayed edit are not mistaken for cuts
/// in the stream.
fn mask_reply_span(part: &[u8], shown: std::ops::Range<usize>, values: &[String]) -> Vec<u8> {
    if shown.is_empty() {
        return Vec::new();
    }
    let mut prefix = 0;
    let mut suffix = 0;
    for value in values.iter().map(String::as_bytes) {
        if value.windows(part.len()).any(|window| window == part) {
            return swage_core::secret_masking::REDACTED_SECRET
                .as_bytes()
                .to_vec();
        }
        let limit = value.len().saturating_sub(1).min(part.len());
        if let Some(length) = (prefix + 1..=limit)
            .rev()
            .find(|&length| part.starts_with(&value[value.len() - length..]))
        {
            prefix = length;
        }
        if let Some(length) = (suffix + 1..=limit)
            .rev()
            .find(|&length| part.ends_with(&value[..length]))
        {
            suffix = length;
        }
    }
    // A boundary fragment can overlap a complete secret. Include both
    // matches so neither can leave the other partly visible.
    let mut ranges = secret_ranges(part, values);
    if prefix != 0 {
        ranges.push(0..prefix);
    }
    if suffix != 0 {
        ranges.push(part.len() - suffix..part.len());
    }
    if prefix != 0 || suffix != 0 {
        ranges.sort_unstable_by_key(|range| range.start);
    }

    let mut output = Vec::new();
    let mut at = shown.start;
    for secret in ranges {
        if secret.start >= shown.end || at == shown.end {
            break;
        }
        if secret.end > at {
            output.extend_from_slice(&part[at..secret.start.max(at)]);
            output.extend_from_slice(swage_core::secret_masking::REDACTED_SECRET.as_bytes());
            at = secret.end.min(shown.end);
        }
    }
    output.extend_from_slice(&part[at..shown.end]);
    output
}

/// Where in a call a wrapper stopped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoppedAt {
    /// Before the request was sent: nothing left the machine.
    Request,
    /// The transport began dispatch but did not receive a reply head.
    Dispatch,
    /// While the reply was being read: the request had been sent.
    Reply,
}

impl StoppedAt {
    fn name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Dispatch => "dispatch",
            Self::Reply => "reply",
        }
    }
}

/// A provider call one placed wrapper acted on, as the audit record keeps
/// it.
struct WrappedCall<'a> {
    scope: &'a CallScope,
    placed: &'a PlacedWrapper,
    /// The read each answer this wrapper was handed came from, where it
    /// declares evidence.
    evidence: Option<serde_json::Map<String, serde_json::Value>>,
}

impl WrappedCall<'_> {
    /// The stop, with every registered secret value in `secret_values`
    /// masked out of it.
    fn stopped(&self, at: StoppedAt, reason: &str, secret_values: &[String]) -> NewAuditEvent {
        self.event(
            STOPPED_EVENT,
            format!("A call to provider {} was stopped", self.scope.provider),
            self.with_connection(at, json!({ "stopped_at": at.name(), "reason": reason })),
            secret_values,
        )
    }

    /// The call ended with nothing recorded of how: its caller went away,
    /// the request could not be sent, or its reply failed.
    fn abandoned(&self, at: StoppedAt, secret_values: &[String]) -> NewAuditEvent {
        self.abandoned_because(at, "released", secret_values)
    }

    fn abandoned_because(
        &self,
        at: StoppedAt,
        cause: &str,
        secret_values: &[String],
    ) -> NewAuditEvent {
        self.event(
            ABANDONED_EVENT,
            format!(
                "A call to provider {} ended before its reply was read to the end",
                self.scope.provider
            ),
            self.with_connection(at, json!({ "stopped_at": at.name(), "cause": cause })),
            secret_values,
        )
    }

    /// The request let go as it was.
    fn admitted(&self, secret_values: &[String]) -> NewAuditEvent {
        self.event(
            ADMITTED_EVENT,
            format!(
                "A request to provider {} was let go unchanged",
                self.scope.provider
            ),
            self.with_connection(StoppedAt::Request, json!({})),
            secret_values,
        )
    }

    /// The rewrite, with the body as passed on and the headers set.
    /// A request rewritten: the body passed on where the rewrite replaced
    /// it, and the headers it set.
    fn rewritten(
        &self,
        body: Option<&CallBytes>,
        headers: &std::collections::BTreeMap<String, String>,
        secret_values: &[String],
    ) -> NewAuditEvent {
        let body = body.map(|body| match bytes_of(body) {
            Some(bytes) => call_bytes(&masked_run(&[bytes], secret_values).concat()),
            None => body.clone(),
        });
        self.event(
            REWRITTEN_EVENT,
            format!(
                "A request to provider {} was rewritten",
                self.scope.provider
            ),
            self.with_connection(
                StoppedAt::Request,
                json!({ "body": body, "headers": headers }),
            ),
            secret_values,
        )
    }

    /// One transport part's rewrites, with credential fragments masked
    /// independently at each boundary before the part can be passed on.
    fn reply_rewritten(&self, parts: Vec<ReadPart>, secret_values: &[String]) -> NewAuditEvent {
        let masked = |bytes: &Bytes| call_bytes(&mask_reply_part(bytes, secret_values));
        let parts: Vec<_> = parts
            .iter()
            .map(|part| {
                let mut recorded = json!({
                    "part": part.kind.name(),
                    "passed": masked(&part.passed),
                });
                if let Some(handed) = &part.handed {
                    recorded["handed"] = json!(masked(handed));
                }
                recorded
            })
            .collect();
        self.event(
            REPLY_REWRITTEN_EVENT,
            format!(
                "A reply from provider {} was rewritten",
                self.scope.provider
            ),
            json!({ "parts": parts }),
            secret_values,
        )
    }

    /// `outcome`, where it is recorded before the request is sent, with
    /// what the wrapper was told when it decided: the connection the
    /// request leaves on, and for each answer it was handed, the read that
    /// fetched it (`evidence`). A record made later concerns a call whose
    /// earlier records already hold both.
    fn with_connection(&self, at: StoppedAt, mut outcome: serde_json::Value) -> serde_json::Value {
        if matches!(at, StoppedAt::Request)
            && let Some(outcome) = outcome.as_object_mut()
        {
            outcome.insert("connection".to_owned(), json!(self.scope.connection));
            if let Some(evidence) = &self.evidence {
                outcome.insert("evidence".to_owned(), json!(evidence));
            }
        }
        outcome
    }

    fn event(
        &self,
        kind: &str,
        summary: String,
        outcome: serde_json::Value,
        secret_values: &[String],
    ) -> NewAuditEvent {
        let mut metadata = json!({
            "call_id": self.scope.call_id,
            "attempt_id": self.scope.attempt_id,
            "wrapper": self.placed.wrapper,
            "revision": self.placed.revision,
            "provider": self.scope.provider,
            "purpose": self.scope.purpose,
            "url": self.scope.url,
            "turn_id": self.scope.turn_id,
        });
        if let (Some(metadata), serde_json::Value::Object(outcome)) =
            (metadata.as_object_mut(), outcome)
        {
            metadata.extend(outcome);
        }
        swage_core::secret_masking::mask_json_strings(&mut metadata, secret_values);
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: self.scope.session_id,
            entity_kind: "plugin".to_owned(),
            entity_id: self.placed.plugin.clone(),
            event_kind: kind.to_owned(),
            summary,
            metadata,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
