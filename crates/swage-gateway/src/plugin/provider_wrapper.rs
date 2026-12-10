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
//! Every wrapper a request reaches leaves exactly one of a stop
//! ([`STOPPED_EVENT`]), a rewrite ([`REWRITTEN_EVENT`], the body as that
//! wrapper passed it on and the headers it set) or an admission
//! ([`ADMITTED_EVENT`]), with the revision that decided; a reply a wrapper
//! rewrote leaves one [`REPLY_REWRITTEN_EVENT`] for that wrapper, each part
//! with the bytes it was handed and the bytes it passed on. A call that
//! ends with no stop and no end of its reply — its caller went away, its
//! request could not be sent, its reply failed — leaves one
//! [`ABANDONED_EVENT`] for each wrapper it reached. A call's records are
//! written in order on a task that holds the gateway's drain at shutdown
//! open ([`CallRecord`]), so neither a Stop nor a dropped caller nor a
//! shutdown cuts them short, and a stop's records are written before the
//! call's error is returned. Every `reply` handler that read part of a
//! call is handed its last part: `end`, or `unfinished` however else the
//! call ended.
//!
//! The completion a stop ended is recorded as any failed completion is,
//! with the same reason as its error. The caller is given
//! `ProviderError::CallStopped`, whose text is the reason: a turn ends on
//! it as it ends on a provider failure, with the reason shown in the
//! conversation; `swage.complete` hands it to the plugin that asked as a
//! `ProviderError`. The reason a wrapper gives for a stop is its own words
//! and names no plugin; a placement that cannot be met says which wrapper
//! and plugin it is and what is wrong, since the person who placed it is
//! the one to mend it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use base64::Engine as _;
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::json;
use swage_config::{PlacedWrapper, ProviderCallPlacement};
use swage_plugin::{PluginError, PluginHost, PluginRuntime, ProgramId};
use swage_protocol::plugin::provider_call::{
    CallBytes, ProviderCallReply, ProviderCallRequest, ReplyDecision, ReplyPart, RequestDecision,
};
use swage_provider::{
    Admitted, CallStopped, CallWrapper, OutgoingCall, RefusedRewrite, ReplyReader,
};
use swage_storage::Storage;
use swage_storage::model::NewAuditEvent;
use tokio::sync::oneshot;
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

/// Where one call's records go, and whether what became of the call is
/// written.
struct CallRecord {
    scope: CallScope,
    storage: Arc<dyn Storage>,
    invocations: PluginInvocations,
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
        self.storage.registered_secret_values().current()
    }

    fn of<'a>(&'a self, placed: &'a PlacedWrapper) -> WrappedCall<'a> {
        WrappedCall {
            scope: &self.scope,
            placed,
        }
    }

    /// Write `events`, in order and after every write begun for the call
    /// before them, on a task of their own that holds the gateway's drain at
    /// shutdown open, so that a caller going away — a Stop, a dropped reply,
    /// a shutdown — cannot cut them short. The task is returned for a caller
    /// that waits for it.
    fn spawn_write(&self, events: Vec<NewAuditEvent>) -> Option<tokio::task::JoinHandle<()>> {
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
            for event in events {
                record(storage.as_ref(), event).await;
            }
        }))
    }

    /// [`Self::spawn_write`], waiting for the write where the caller still
    /// waits.
    async fn write(&self, events: Vec<NewAuditEvent>) {
        if let Some(task) = self.spawn_write(events) {
            let _ = task.await;
        }
    }

    /// Record a stop after `events`, the records it ends, then give the call
    /// its end.
    async fn stop(
        &self,
        mut events: Vec<NewAuditEvent>,
        placed: &PlacedWrapper,
        at: StoppedAt,
        reason: String,
    ) -> CallStopped {
        events.push(self.of(placed).stopped(at, &reason, &self.secret_values()));
        self.settled.store(true, Ordering::SeqCst);
        self.write(events).await;
        CallStopped {
            provider: self.scope.provider.clone(),
            reason,
        }
    }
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
        // The call's state from here: dropped at any point — a stop, a
        // caller gone while a wrapper decides, a reply abandoned — it
        // records what was decided and what became of the call.
        let mut wrapped = WrappedCallState {
            record: Arc::new(CallRecord {
                scope,
                storage: Arc::clone(&serving.storage),
                invocations: serving.invocations.clone(),
                settled: AtomicBool::new(false),
                last_write: Mutex::new(None),
            }),
            decided: Vec::new(),
            deciding: None,
            handed: Vec::new(),
            readers: Vec::new(),
            header_setters: std::collections::BTreeMap::new(),
            body_rewriter: None,
            reply_rewriter: None,
            head_read: false,
            ended: false,
        };
        let record = Arc::clone(&wrapped.record);
        for placed in &self.placement {
            wrapped.deciding = Some(placed.clone());
            let wrapper = match serving.plugins.placed_wrapper(placed) {
                Ok(wrapper) => wrapper,
                Err(reason) => return Err(wrapped.stop_request(placed, reason).await),
            };
            let host = match wrapper_host(&record, &wrapper) {
                Ok(host) => host,
                Err(reason) => return Err(wrapped.stop_request(placed, reason).await),
            };
            let decision = wrapper
                .runtime
                .wrapper_request(&placed.wrapper, &request, Some(host))
                .await;
            let program = match decision {
                Ok((RequestDecision::Continue, program)) => {
                    let event = record.of(placed).admitted(&record.secret_values());
                    wrapped.decided.push(event);
                    program
                }
                Ok((RequestDecision::Veto { reason }, _)) => {
                    return Err(wrapped.stop_request(placed, reason).await);
                }
                Ok((RequestDecision::Rewrite { body, headers }, program)) => {
                    for name in headers.keys() {
                        wrapped
                            .header_setters
                            .insert(name.to_ascii_lowercase(), placed.clone());
                    }
                    let set = headers.clone();
                    let replaces_body = body.is_some();
                    let changes_body = body
                        .as_ref()
                        .is_some_and(|body| bytes_of(body) != bytes_of(&request.body));
                    if let Err(what) = rewrite(&mut request, &mut admitted, body, headers) {
                        return Err(wrapped.stop_request(placed, answered(placed, what)).await);
                    }
                    let event = record.of(placed).rewritten(
                        replaces_body.then_some(&request.body),
                        &set,
                        &record.secret_values(),
                    );
                    wrapped.decided.push(event);
                    if changes_body {
                        wrapped.body_rewriter = Some(placed.clone());
                    }
                    program
                }
                Err(error) => {
                    let (reason, termination) =
                        handler_failed(&record.scope, &wrapper, "decide on the request", error);
                    wrapped.decided.extend(termination);
                    return Err(wrapped.stop_request(placed, reason).await);
                }
            };
            wrapped.deciding = None;
            wrapped.handed.push(placed.clone());
            if wrapper.runtime.wrapper_reads_replies(&placed.wrapper) {
                wrapped.readers.push(PluginReplyReader {
                    wrapper,
                    program,
                    open: true,
                    rewrites: Vec::new(),
                });
            }
        }
        let decided = std::mem::take(&mut wrapped.decided);
        record.write(decided).await;
        // The reply passes the wrappers in reverse: the last placed, nearest
        // the endpoint, reads it first.
        wrapped.readers.reverse();
        admitted.reply = Some(Box::new(wrapped));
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
        storage: Arc::clone(&record.storage),
        lifetime,
    }))
}

/// The reason a call is stopped with when a handler gave no decision, in
/// words for the person with the script's own error kept to the log, and
/// the record of the isolate's termination where it was terminated.
fn handler_failed(
    scope: &CallScope,
    wrapper: &ServingWrapper,
    step: &str,
    error: PluginError,
) -> (String, Option<NewAuditEvent>) {
    let placed = &wrapper.placed;
    let termination = match &error {
        PluginError::Terminated(termination) => Some(super::termination_event(
            scope.session_id,
            &placed.plugin,
            &placed.wrapper,
            termination.reason(),
            json!({ "provider_wrapper": placed.wrapper, "step": step }),
        )),
        _ => None,
    };
    tracing::warn!(
        plugin = %placed.plugin,
        wrapper = %placed.wrapper,
        %error,
        step,
        "provider wrapper failed"
    );
    let reason = match error {
        PluginError::ProgramEnded => format!(
            "the wrapper '{}' of plugin '{}' placed around provider calls started afresh while this call's reply was being read, so what it kept of the call is gone",
            placed.wrapper, placed.plugin
        ),
        _ => format!(
            "the wrapper '{}' of plugin '{}' placed around provider calls could not {step}",
            placed.wrapper, placed.plugin
        ),
    };
    (reason, termination)
}

async fn record(storage: &dyn Storage, event: NewAuditEvent) {
    let kind = event.event_kind.clone();
    if let Err(error) = storage.create_audit_event(event).await {
        tracing::warn!(%error, kind, "a wrapped provider call could not be recorded");
    }
}

/// One placed wrapper's `reply` handler, handed the reply part by part in
/// the program that decided the call's request.
struct PluginReplyReader {
    wrapper: ServingWrapper,
    program: ProgramId,
    /// Whether the wrapper is still to be told the call is over: it has not
    /// been handed the end, stopped the reply itself, or lost its program.
    open: bool,
    /// The parts this wrapper has rewritten and not yet recorded.
    rewrites: Vec<RewrittenPart>,
}

/// One part of a reply a wrapper rewrote.
struct RewrittenPart {
    kind: ReplyPartKind,
    handed: Option<Bytes>,
    passed: Bytes,
}

/// Why a reader gave no bytes for a part: the reason the call is stopped
/// with, and a termination to record with it.
struct ReadFailure {
    reason: String,
    termination: Option<Box<NewAuditEvent>>,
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
        };
        let host = wrapper_host(record, &self.wrapper).map_err(failed)?;
        let reply = ProviderCallReply {
            call_id: record.scope.call_id,
            part,
        };
        let decision = self
            .wrapper
            .runtime
            .wrapper_reply(&placed.wrapper, &reply, self.program, Some(host))
            .await;
        match decision {
            Ok(ReplyDecision::Continue) => {
                if kind == ReplyPartKind::End {
                    self.open = false;
                }
                Ok(handed.unwrap_or_default())
            }
            Ok(ReplyDecision::Rewrite { bytes }) => match bytes_of(&bytes) {
                Some(passed) => {
                    if kind == ReplyPartKind::End {
                        self.open = false;
                    }
                    self.rewrites.push(RewrittenPart {
                        kind,
                        handed,
                        passed: passed.clone(),
                    });
                    Ok(passed)
                }
                None => Err(failed(answered(placed, "a reply that is not valid base64"))),
            },
            Ok(ReplyDecision::Veto { reason }) => {
                self.open = false;
                Err(failed(reason))
            }
            Err(error) => {
                // A handler that failed ended its program, and with it all
                // the wrapper kept of the call.
                self.open = false;
                let (reason, termination) =
                    handler_failed(&record.scope, &self.wrapper, "read the reply", error);
                Err(ReadFailure {
                    reason,
                    termination: termination.map(Box::new),
                })
            }
        }
    }

    /// The record of the parts rewritten since the last one, if any were.
    fn take_rewrites(&mut self, record: &CallRecord) -> Option<NewAuditEvent> {
        if self.rewrites.is_empty() {
            return None;
        }
        Some(
            record
                .of(&self.wrapper.placed)
                .reply_rewritten(std::mem::take(&mut self.rewrites), &record.secret_values()),
        )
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
    /// The wrapper deciding the request now, if one is.
    deciding: Option<PlacedWrapper>,
    /// The wrappers that let the request go, in the order placed.
    handed: Vec<PlacedWrapper>,
    readers: Vec<PluginReplyReader>,
    /// The wrapper whose value of each request header, by lower-case name,
    /// went on to be sent: the last to set it.
    header_setters: std::collections::BTreeMap<String, PlacedWrapper>,
    /// The last wrapper to change the request body.
    body_rewriter: Option<PlacedWrapper>,
    /// The first wrapper to change the bytes of the reply part being read,
    /// nearest the endpoint.
    reply_rewriter: Option<PlacedWrapper>,
    /// Whether any of the reply reached the wrappers.
    head_read: bool,
    /// Whether the reply was read to its end by every wrapper.
    ended: bool,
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
        match self.readers[index].decide(&record, part).await {
            Ok(bytes) => {
                // A rewrite that passes on the bytes it was handed changes
                // nothing, and is not what a refusal of the part answers.
                if handed.is_some_and(|handed| handed != bytes) && self.reply_rewriter.is_none() {
                    self.reply_rewriter = Some(self.readers[index].wrapper.placed.clone());
                }
                Ok(bytes)
            }
            Err(failure) => {
                let mut events: Vec<_> = failure
                    .termination
                    .into_iter()
                    .map(|event| *event)
                    .collect();
                events.extend(self.take_rewrites());
                let placed = self.readers[index].wrapper.placed.clone();
                Err(record
                    .stop(events, &placed, StoppedAt::Reply, failure.reason)
                    .await)
            }
        }
    }

    fn take_rewrites(&mut self) -> Vec<NewAuditEvent> {
        let record = Arc::clone(&self.record);
        self.readers
            .iter_mut()
            .filter_map(|reader| reader.take_rewrites(&record))
            .collect()
    }
}

impl Drop for WrappedCallState {
    fn drop(&mut self) {
        let mut events = std::mem::take(&mut self.decided);
        events.extend(self.take_rewrites());
        let record = Arc::clone(&self.record);
        if !self.ended && !record.settled.swap(true, Ordering::SeqCst) {
            let secrets = record.secret_values();
            if let Some(placed) = self.deciding.take() {
                events.push(record.of(&placed).abandoned(StoppedAt::Request, &secrets));
            }
            let at = if self.head_read {
                StoppedAt::Reply
            } else {
                StoppedAt::Request
            };
            for placed in &self.handed {
                events.push(record.of(placed).abandoned(at, &secrets));
            }
        }
        record.spawn_write(events);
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
            let Ok(host) = wrapper_host(&record, &reader.wrapper) else {
                continue;
            };
            let told = reader
                .wrapper
                .runtime
                .wrapper_reply(
                    &reader.wrapper.placed.wrapper,
                    &ProviderCallReply {
                        call_id: record.scope.call_id,
                        part: ReplyPart::Unfinished,
                    },
                    reader.program,
                    Some(host),
                )
                .await;
            if let Err(error) = told {
                let (_, termination) =
                    handler_failed(&record.scope, &reader.wrapper, "close the call", error);
                if let Some(termination) = termination {
                    record.write(vec![termination]).await;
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
        self.head_read = true;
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
        self.reply_rewriter = None;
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
        let rewrites = self.take_rewrites();
        self.ended = true;
        self.record.settled.store(true, Ordering::SeqCst);
        self.record.write(rewrites).await;
        Ok(carried)
    }

    /// A rewrite the transport refused stops the call: the stop is recorded
    /// against the wrapper that made the refused change — the last to set
    /// the refused header, the last to change the body, the first to
    /// change the bytes of the refused reply part — after the rewrites
    /// themselves.
    async fn refused(&mut self, rewrite: &RefusedRewrite, stopped: &CallStopped) {
        let (at, rewriter) = match rewrite {
            RefusedRewrite::RequestHeader(name) => (
                StoppedAt::Request,
                self.header_setters.get(name.as_str()).cloned(),
            ),
            RefusedRewrite::RequestBody => (StoppedAt::Request, self.body_rewriter.clone()),
            RefusedRewrite::ReplyPart => (StoppedAt::Reply, self.reply_rewriter.clone()),
        };
        let Some(placed) = rewriter else {
            return;
        };
        let events = self.take_rewrites();
        let record = Arc::clone(&self.record);
        record
            .stop(events, &placed, at, stopped.reason.clone())
            .await;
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

/// `parts` as the record keeps them: every value in `values` masked as
/// though the parts were one run of bytes, so a value cut across two parts
/// is masked too. A value is replaced where it begins, and the rest of it is
/// left out of each part it runs on into. `values` are held longest first.
fn masked_run(parts: &[Bytes], values: &[String]) -> Vec<Vec<u8>> {
    let whole = parts.concat();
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

/// Where in a call a wrapper stopped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoppedAt {
    /// Before the request was sent: nothing left the machine.
    Request,
    /// While the reply was being read: the request had been sent.
    Reply,
}

impl StoppedAt {
    fn name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Reply => "reply",
        }
    }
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
            json!({ "stopped_at": at.name(), "reason": reason }),
            secret_values,
        )
    }

    /// The call ended with nothing recorded of how: its caller went away,
    /// the request could not be sent, or its reply failed.
    fn abandoned(&self, at: StoppedAt, secret_values: &[String]) -> NewAuditEvent {
        self.event(
            ABANDONED_EVENT,
            format!(
                "A call to provider {} ended before its reply was read to the end",
                self.scope.provider
            ),
            json!({ "stopped_at": at.name() }),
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
            json!({ "body": body, "headers": headers }),
            secret_values,
        )
    }

    /// The parts of a reply rewritten, each with what was handed and what
    /// was passed on. The bytes handed and the bytes passed on are each
    /// masked as one run, so a value cut across two parts is masked too.
    fn reply_rewritten(
        &self,
        parts: Vec<RewrittenPart>,
        secret_values: &[String],
    ) -> NewAuditEvent {
        let handed: Vec<Bytes> = parts
            .iter()
            .filter_map(|part| part.handed.clone())
            .collect();
        let passed: Vec<Bytes> = parts.iter().map(|part| part.passed.clone()).collect();
        let mut handed = masked_run(&handed, secret_values).into_iter();
        let passed = masked_run(&passed, secret_values);
        let parts: Vec<_> = parts
            .iter()
            .zip(passed)
            .map(|(part, passed)| {
                let mut recorded =
                    json!({ "part": part.kind.name(), "passed": call_bytes(&passed) });
                if part.handed.is_some()
                    && let Some(handed) = handed.next()
                {
                    recorded["handed"] = json!(call_bytes(&handed));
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
