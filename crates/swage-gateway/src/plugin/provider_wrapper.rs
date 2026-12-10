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
//! the completion attribution. The handlers are given a host that delivers
//! the package's secrets and nothing else, as a provider adapter's
//! translations are.
//!
//! # Whatever goes wrong, the call is stopped
//!
//! A placement that cannot be met — the plugin is not installed, serves
//! another revision than the one placed, did not load, or declares no such
//! wrapper — stops the call, and so does a handler that throws, is
//! terminated at a limit, or answers something that is not a decision. No
//! failure sends a request unwrapped or hands on a reply unread. The
//! reason then says what was wrong in words for the person, without the
//! script's own error text, which goes to the log.
//!
//! # How a stopped call is recorded and shown
//!
//! A stopped call leaves one [`STOPPED_EVENT`] in the audit record
//! ([`WrappedCall::stopped`]), written before the call's error is returned.
//! The completion it ended is recorded as any failed completion is, with
//! the same reason as its error. The caller is given
//! `ProviderError::CallStopped`, whose text is the reason: a turn ends on
//! it as it ends on a provider failure, with the reason shown in the
//! conversation; `swage.complete` hands it to the plugin that asked as a
//! `ProviderError`. The reason is the wrapper's own words and names no
//! plugin.
//!
//! A request a wrapper rewrote leaves one [`REWRITTEN_EVENT`] under the
//! same fields ([`WrappedCall::rewritten`]), with the body as that wrapper
//! passed it on and the headers it set in place of the reason, so the
//! record of a turn's provider request still says what left the machine:
//! the last such event of a call holds the body sent, and the call's events
//! in order hold every header set on it.
//!
//! A request a wrapper let go unchanged leaves one [`ADMITTED_EVENT`]
//! under the same fields ([`WrappedCall::admitted`]), so every call a
//! placed wrapper stood around is recorded against it, with the revision
//! that decided, whatever it decided: each wrapper leaves exactly one of a
//! stop, a rewrite or an admission for each request it is handed.
//!
//! A reply a wrapper rewrote leaves one [`REPLY_REWRITTEN_EVENT`] for that
//! wrapper ([`WrappedCall::reply_rewritten`]), written when the reply ends,
//! is stopped, or is dropped unread: each part it rewrote, in order, with
//! the bytes it was handed and the bytes it passed on in their place.
//!
//! A placement that cannot be met says which wrapper and plugin it is and
//! what is wrong, since the person who placed it is the one to mend it;
//! the reason a wrapper gives for a stop is its own.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use swage_config::{PlacedWrapper, ProviderCallPlacement};
use swage_plugin::{PluginError, PluginHost, PluginRuntime};
use swage_protocol::plugin::provider_call::{
    CallBytes, ProviderCallReply, ProviderCallRequest, ReplyDecision, ReplyPart, RequestDecision,
};
use swage_provider::{Admitted, CallStopped, CallWrapper, OutgoingCall, ReplyReader};
use swage_storage::Storage;
use swage_storage::model::NewAuditEvent;
use uuid::Uuid;

use super::{Execution, PluginService, invocation::PluginInvocations, secrets::SecretOnlyHost};

/// The audit event kind of a provider call a placed wrapper stopped.
pub(crate) const STOPPED_EVENT: &str = "provider_call_stopped";

/// The audit event kind of a provider request a placed wrapper let go
/// unchanged.
pub(crate) const ADMITTED_EVENT: &str = "provider_call_admitted";

/// The audit event kind of a provider request a placed wrapper rewrote.
pub(crate) const REWRITTEN_EVENT: &str = "provider_call_rewritten";

/// The audit event kind of a provider reply a placed wrapper rewrote.
pub(crate) const REPLY_REWRITTEN_EVENT: &str = "provider_call_reply_rewritten";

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
}

/// What the placed wrappers are served from.
struct WrapperServing {
    plugins: Arc<PluginService>,
    storage: Arc<dyn Storage>,
    invocations: PluginInvocations,
}

impl std::fmt::Debug for InstallCallWrapper {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InstallCallWrapper")
            .field("placement", &self.placement)
            .field("serving", &self.serving.get().is_some())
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
            })
        })
    }

    /// Serve the placed wrappers from the gateway's installed plugins. The
    /// first call settles it; the gateway makes it once, as its state is
    /// assembled.
    pub(crate) fn serve_from(
        &self,
        plugins: Arc<PluginService>,
        storage: Arc<dyn Storage>,
        invocations: PluginInvocations,
    ) {
        let _ = self.serving.set(WrapperServing {
            plugins,
            storage,
            invocations,
        });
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
/// record as any change of configuration is. A record that holds no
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
    record(storage, event).await;
}

/// One placed wrapper as it serves a call.
struct ServingWrapper {
    placed: PlacedWrapper,
    runtime: Arc<PluginRuntime>,
    declares_secrets: bool,
}

impl PluginService {
    /// The placed wrapper's serving isolate, or why the placement cannot be
    /// met, in words for the person who placed it. Enablement does not bear
    /// on it: the placement alone governs what stands around providers.
    fn placed_wrapper(&self, placed: &PlacedWrapper) -> Result<ServingWrapper, String> {
        let installed = self.read();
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
        if active.record.revision != placed.revision {
            return Err(unmet(format!(
                "is placed at revision {}, and the plugin is serving revision {}",
                placed.revision, active.record.revision
            )));
        }
        if !active
            .manifest
            .provides
            .provider_wrappers
            .iter()
            .any(|declared| declared.name == placed.wrapper)
        {
            return Err(unmet(format!(
                "is not one that revision {} declares",
                placed.revision
            )));
        }
        match &active.execution {
            Ok(Execution::Isolate(runtime)) => Ok(ServingWrapper {
                placed: placed.clone(),
                runtime: Arc::clone(runtime),
                declares_secrets: !active.manifest.secrets.is_empty(),
            }),
            Ok(Execution::Process(_)) | Err(_) => Err(unmet("did not load".to_owned())),
        }
    }

    /// Whether `placed` can be met now, and why not where it cannot.
    pub(crate) fn placement_problem(&self, placed: &PlacedWrapper) -> Option<String> {
        self.placed_wrapper(placed).err()
    }
}

/// A call as the record and the handlers know it.
#[derive(Clone)]
struct CallScope {
    call_id: Uuid,
    provider: String,
    url: String,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
}

#[async_trait]
impl CallWrapper for InstallCallWrapper {
    async fn before_send(&self, call: OutgoingCall) -> Result<Admitted, CallStopped> {
        let attribution = swage_provider::attribution::current_attribution();
        let scope = CallScope {
            call_id: Uuid::new_v4(),
            provider: call.provider.clone(),
            url: call.url.to_string(),
            session_id: attribution.map(|scope| scope.session_id),
            turn_id: attribution.and_then(|scope| scope.turn_id),
        };
        let Some(serving) = self.serving.get() else {
            return Err(CallStopped {
                provider: call.provider,
                reason: "the wrappers placed around provider calls are not loaded yet".to_owned(),
            });
        };
        let mut request = ProviderCallRequest {
            call_id: scope.call_id,
            provider: call.provider.clone(),
            method: call.method.as_str().to_owned(),
            url: scope.url.clone(),
            headers: text_headers(&call.headers),
            body: call_bytes(&call.body),
            session_id: scope.session_id,
            turn_id: scope.turn_id,
        };
        let mut admitted = Admitted::default();
        let mut readers = Vec::new();
        for placed in &self.placement {
            let stop = |reason| {
                stop(
                    serving.storage.as_ref(),
                    &scope,
                    placed,
                    StoppedAt::Request,
                    reason,
                )
            };
            let wrapper = match serving.plugins.placed_wrapper(placed) {
                Ok(wrapper) => wrapper,
                Err(reason) => return Err(stop(reason).await),
            };
            let host = match secret_host(
                &serving.storage,
                &serving.invocations,
                &wrapper,
                scope.session_id,
            ) {
                Ok(host) => host,
                Err(reason) => return Err(stop(reason).await),
            };
            let decision = wrapper
                .runtime
                .wrapper_request(&placed.wrapper, &request, host)
                .await;
            match decision {
                Ok(RequestDecision::Continue) => {
                    record(
                        serving.storage.as_ref(),
                        WrappedCall {
                            scope: &scope,
                            placed,
                        }
                        .admitted(&serving.storage.registered_secret_values().current()),
                    )
                    .await;
                }
                Ok(RequestDecision::Veto { reason }) => return Err(stop(reason).await),
                Ok(RequestDecision::Rewrite { body, headers }) => {
                    let set = headers.clone();
                    if let Err(what) = rewrite(&mut request, &mut admitted, body, headers) {
                        return Err(stop(answered(placed, what)).await);
                    }
                    record(
                        serving.storage.as_ref(),
                        WrappedCall {
                            scope: &scope,
                            placed,
                        }
                        .rewritten(
                            &request.body,
                            &set,
                            &serving.storage.registered_secret_values().current(),
                        ),
                    )
                    .await;
                }
                Err(error) => {
                    let reason = handler_failed(
                        serving.storage.as_ref(),
                        &wrapper,
                        &scope,
                        "decide on the request",
                        error,
                    )
                    .await;
                    return Err(stop(reason).await);
                }
            }
            readers.push(PluginReplyReader {
                wrapper,
                scope: scope.clone(),
                storage: Arc::clone(&serving.storage),
                invocations: serving.invocations.clone(),
                rewrites: Vec::new(),
            });
        }
        // The reply passes the wrappers in reverse: the last placed, nearest
        // the endpoint, reads it first.
        readers.reverse();
        admitted.reply = Some(Box::new(ChainedReplies { readers }));
        Ok(admitted)
    }
}

/// Take a `rewrite` answer into the request the next wrapper is handed and
/// into what is sent; or say what in it cannot be sent.
fn rewrite(
    request: &mut ProviderCallRequest,
    admitted: &mut Admitted,
    body: Option<CallBytes>,
    headers: std::collections::BTreeMap<String, String>,
) -> Result<(), &'static str> {
    for (name, value) in &headers {
        let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::from_str(value),
        ) else {
            return Err("a header that cannot be sent");
        };
        admitted.headers.insert(name, value);
    }
    if let Some(body) = body {
        admitted.body = Some(bytes_of(&body).ok_or("a body that is not valid base64")?);
        request.body = body;
    }
    request.headers.extend(
        headers
            .into_iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value)),
    );
    Ok(())
}

fn answered(placed: &PlacedWrapper, what: &str) -> String {
    format!(
        "the wrapper '{}' of plugin '{}' placed around provider calls answered {what}",
        placed.wrapper, placed.plugin
    )
}

/// The host a wrapper's handler is given for one invocation: the package's
/// secrets and nothing else, where it declares any.
fn secret_host(
    storage: &Arc<dyn Storage>,
    invocations: &PluginInvocations,
    wrapper: &ServingWrapper,
    session_id: Option<Uuid>,
) -> Result<Option<Arc<dyn PluginHost>>, String> {
    if !wrapper.declares_secrets {
        return Ok(None);
    }
    let lifetime = invocations
        .begin(&wrapper.placed.plugin, wrapper.placed.revision, session_id)
        .map_err(|failure| failure.message)?;
    Ok(Some(Arc::new(SecretOnlyHost {
        storage: Arc::clone(storage),
        lifetime,
    })))
}

/// The reason a call is stopped with when a handler gave no decision: in
/// words for the person, with the script's own error kept to the log.
async fn handler_failed(
    storage: &dyn Storage,
    wrapper: &ServingWrapper,
    scope: &CallScope,
    step: &str,
    error: PluginError,
) -> String {
    let placed = &wrapper.placed;
    if let PluginError::Terminated(termination) = &error {
        super::record_termination(
            storage,
            scope.session_id,
            &placed.plugin,
            &placed.wrapper,
            termination.reason(),
            json!({ "provider_wrapper": placed.wrapper, "step": step }),
        )
        .await;
    }
    tracing::warn!(
        plugin = %placed.plugin,
        wrapper = %placed.wrapper,
        %error,
        step,
        "provider wrapper failed"
    );
    format!(
        "the wrapper '{}' of plugin '{}' placed around provider calls could not {step}",
        placed.wrapper, placed.plugin
    )
}

async fn record(storage: &dyn Storage, event: NewAuditEvent) {
    let kind = event.event_kind.clone();
    if let Err(error) = storage.create_audit_event(event).await {
        tracing::warn!(%error, kind, "a wrapped provider call could not be recorded");
    }
}

/// Record the stop, then give the call its end.
async fn stop(
    storage: &dyn Storage,
    scope: &CallScope,
    placed: &PlacedWrapper,
    at: StoppedAt,
    reason: String,
) -> CallStopped {
    let event = WrappedCall { scope, placed }.stopped(
        at,
        &reason,
        &storage.registered_secret_values().current(),
    );
    record(storage, event).await;
    CallStopped {
        provider: scope.provider.clone(),
        reason,
    }
}

/// One placed wrapper's `reply` handler, handed the reply part by part.
struct PluginReplyReader {
    wrapper: ServingWrapper,
    scope: CallScope,
    storage: Arc<dyn Storage>,
    invocations: PluginInvocations,
    /// The parts this wrapper has rewritten and not yet recorded.
    rewrites: Vec<serde_json::Value>,
}

impl PluginReplyReader {
    /// Hand the wrapper `part` and return the bytes read in its place: the
    /// part's own where it continues, what it rewrote them to otherwise.
    async fn read(&mut self, part: ReplyPart) -> Result<Bytes, CallStopped> {
        let result = self.decide(part).await;
        let ended = matches!(result, Ok((ReplyPartKind::End, _)) | Err(_));
        if ended && let Some(event) = self.take_rewrites() {
            record(self.storage.as_ref(), event).await;
        }
        match result {
            Ok((_, bytes)) => Ok(bytes),
            Err(reason) => Err(stop(
                self.storage.as_ref(),
                &self.scope,
                &self.wrapper.placed,
                StoppedAt::Reply,
                reason,
            )
            .await),
        }
    }

    /// The bytes passed on for `part`, with the part's kind; or the reason
    /// the reply is stopped.
    async fn decide(&mut self, part: ReplyPart) -> Result<(ReplyPartKind, Bytes), String> {
        let kind = ReplyPartKind::of(&part);
        let own = match &part {
            ReplyPart::Body { bytes } => bytes_of(bytes).unwrap_or_default(),
            ReplyPart::Head { .. } | ReplyPart::End => Bytes::new(),
        };
        let handed = match &part {
            ReplyPart::Body { bytes } => Some(bytes.clone()),
            ReplyPart::Head { .. } | ReplyPart::End => None,
        };
        let placed = &self.wrapper.placed;
        let reply = ProviderCallReply {
            call_id: self.scope.call_id,
            part,
        };
        let decision = match secret_host(
            &self.storage,
            &self.invocations,
            &self.wrapper,
            self.scope.session_id,
        ) {
            Ok(host) => {
                self.wrapper
                    .runtime
                    .wrapper_reply(&placed.wrapper, &reply, host)
                    .await
            }
            Err(reason) => return Err(reason),
        };
        let reason = match decision {
            Ok(ReplyDecision::Continue) => return Ok((kind, own)),
            Ok(ReplyDecision::Rewrite { bytes }) => match bytes_of(&bytes) {
                Some(passed) => {
                    let mut rewritten = json!({ "part": kind.name(), "passed": bytes });
                    if let Some(handed) = handed {
                        rewritten["handed"] = json!(handed);
                    }
                    self.rewrites.push(rewritten);
                    return Ok((kind, passed));
                }
                None => answered(placed, "a reply that is not valid base64"),
            },
            Ok(ReplyDecision::Veto { reason }) => reason,
            Err(error) => {
                handler_failed(
                    self.storage.as_ref(),
                    &self.wrapper,
                    &self.scope,
                    "read the reply",
                    error,
                )
                .await
            }
        };
        Err(reason)
    }

    /// The record of the parts rewritten since the last one, if any were.
    fn take_rewrites(&mut self) -> Option<NewAuditEvent> {
        if self.rewrites.is_empty() {
            return None;
        }
        Some(
            WrappedCall {
                scope: &self.scope,
                placed: &self.wrapper.placed,
            }
            .reply_rewritten(
                std::mem::take(&mut self.rewrites),
                &self.storage.registered_secret_values().current(),
            ),
        )
    }
}

impl Drop for PluginReplyReader {
    /// A reply dropped before its end still leaves the rewrites made to it.
    fn drop(&mut self) {
        if let Some(event) = self.take_rewrites()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let storage = Arc::clone(&self.storage);
            runtime.spawn(async move { record(storage.as_ref(), event).await });
        }
    }
}

/// Which part of a reply a wrapper was handed, as its record names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplyPartKind {
    Head,
    Body,
    End,
}

impl ReplyPartKind {
    fn of(part: &ReplyPart) -> Self {
        match part {
            ReplyPart::Head { .. } => Self::Head,
            ReplyPart::Body { .. } => Self::Body,
            ReplyPart::End => Self::End,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Body => "body",
            Self::End => "end",
        }
    }
}

/// The placed wrappers' `reply` handlers in the order the reply meets them:
/// what one passes on is the next one's part.
struct ChainedReplies {
    readers: Vec<PluginReplyReader>,
}

#[async_trait]
impl ReplyReader for ChainedReplies {
    async fn head(
        &mut self,
        status: reqwest::StatusCode,
        headers: &HeaderMap,
    ) -> Result<Bytes, CallStopped> {
        let mut carried = Bytes::new();
        for reader in &mut self.readers {
            let mut passed = reader
                .read(ReplyPart::Head {
                    status: status.as_u16(),
                    headers: text_headers(headers),
                })
                .await?
                .to_vec();
            if !carried.is_empty() {
                passed.extend_from_slice(&reader.read(body_part(&carried)).await?);
            }
            carried = passed.into();
        }
        Ok(carried)
    }

    async fn body(&mut self, bytes: Bytes) -> Result<Bytes, CallStopped> {
        let mut carried = bytes;
        for reader in &mut self.readers {
            if carried.is_empty() {
                // A wrapper nearer the endpoint is holding what it read.
                break;
            }
            carried = reader.read(body_part(&carried)).await?;
        }
        Ok(carried)
    }

    async fn end(&mut self) -> Result<Bytes, CallStopped> {
        let mut carried = Bytes::new();
        for reader in &mut self.readers {
            let mut passed = if carried.is_empty() {
                Vec::new()
            } else {
                reader.read(body_part(&carried)).await?.to_vec()
            };
            passed.extend_from_slice(&reader.read(ReplyPart::End).await?);
            carried = passed.into();
        }
        Ok(carried)
    }
}

fn body_part(bytes: &Bytes) -> ReplyPart {
    ReplyPart::Body {
        bytes: call_bytes(bytes),
    }
}

/// Bytes as they cross the isolate's door: text where they are UTF-8.
fn call_bytes(bytes: &[u8]) -> CallBytes {
    match std::str::from_utf8(bytes) {
        Ok(text) => CallBytes::Text(text.to_owned()),
        Err(_) => CallBytes::Base64(base64::engine::general_purpose::STANDARD.encode(bytes)),
    }
}

fn bytes_of(bytes: &CallBytes) -> Option<Bytes> {
    match bytes {
        CallBytes::Text(text) => Some(Bytes::copy_from_slice(text.as_bytes())),
        CallBytes::Base64(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()
            .map(Bytes::from),
    }
}

/// Headers by lower-case name, leaving out any whose value is not text.
fn text_headers(headers: &HeaderMap) -> std::collections::BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

/// Where in a call a wrapper stopped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoppedAt {
    /// Before the request was sent: nothing left the machine.
    Request,
    /// While the reply was being read: the request had been sent.
    Reply,
}

/// A provider call one placed wrapper acted on, as the audit record keeps
/// it.
struct WrappedCall<'a> {
    scope: &'a CallScope,
    placed: &'a PlacedWrapper,
}

impl WrappedCall<'_> {
    /// The stop, with every registered secret value in `secret_values`
    /// masked out of it.
    fn stopped(&self, at: StoppedAt, reason: &str, secret_values: &[String]) -> NewAuditEvent {
        self.event(
            STOPPED_EVENT,
            format!("A call to provider {} was stopped", self.scope.provider),
            json!({
                "stopped_at": match at {
                    StoppedAt::Request => "request",
                    StoppedAt::Reply => "reply",
                },
                "reason": reason,
            }),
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
            json!({}),
            secret_values,
        )
    }

    /// The rewrite, with the body as passed on and the headers set.
    fn rewritten(
        &self,
        body: &CallBytes,
        headers: &std::collections::BTreeMap<String, String>,
        secret_values: &[String],
    ) -> NewAuditEvent {
        self.event(
            REWRITTEN_EVENT,
            format!(
                "A request to provider {} was rewritten",
                self.scope.provider
            ),
            json!({ "body": body, "headers": headers }),
            secret_values,
        )
    }

    /// The parts of a reply rewritten, each with what was handed and what
    /// was passed on.
    fn reply_rewritten(
        &self,
        parts: Vec<serde_json::Value>,
        secret_values: &[String],
    ) -> NewAuditEvent {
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

    fn event(
        &self,
        kind: &str,
        summary: String,
        outcome: serde_json::Value,
        secret_values: &[String],
    ) -> NewAuditEvent {
        let mut metadata = json!({
            "call_id": self.scope.call_id,
            "wrapper": self.placed.wrapper,
            "revision": self.placed.revision,
            "provider": self.scope.provider,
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
mod tests;
