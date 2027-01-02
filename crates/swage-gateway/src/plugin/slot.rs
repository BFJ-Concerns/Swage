//! A plugin filling a turn slot or attached at a hook point, as the gateway
//! runs it.
//!
//! A slot filler is a plugin's `swage.provide.slot(name, handler)`, invoked
//! with the step's input and answering with the step's output; a hook is
//! its `swage.provide.hook(point, handler)`, invoked with the event and
//! answering with an action. Both run in the plugin's isolate under a host
//! of their own: a slot runs before the session's tools are built, so its
//! host answers no tool calls, but it answers `complete` through the
//! gateway's provider for the slot and records the plugin's completion. It
//! writes to the log. A hook's action is read against the mode its
//! attachment declares: a rewrite from an observer is a warning, not a
//! rewrite, and a rewritten tool call still meets the dispatcher's gates.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_context::element::ContextElement;
use swage_context::report::AssemblyOutput;
use swage_context::succession::{self, SuccessionError};
use swage_context::tokeniser::Tokeniser;
use swage_core::json::{all_same, same};
use swage_core::{ChatMessage, CompletionRequest, UnusableSummary};
use swage_plugin::{HostCallFailure, InvocationContext, PluginError, PluginHost, PluginRuntime};
use swage_protocol::client::context::{SuccessionCall, SuccessionStage};
use swage_protocol::client::turn_graph::{HookAttachment, HookMode, HookPoint};
use swage_protocol::plugin::isolate::SessionModel;
use swage_provider::LlmProvider;
use swage_provider::attribution::{
    COMPLETION_ATTRIBUTION, CompletionAttribution, current_attribution,
};
use swage_storage::SelectionReason;
use swage_storage::model::NewAuditEvent;
use swage_tool::context::ToolContext;
use swage_tool::dispatch::{CallHookDecision, ToolCallHook};
use uuid::Uuid;

use crate::state::AppState;

use super::completion::{self, CompletionCaller, SUMMARY_CAPTURE};
use super::invocation::{InvocationLifetime, TurnStop};

/// A slot's host that keeps each completion it answers, for the step to
/// record as its own calls.
struct CompletionRecorder {
    inner: Arc<dyn PluginHost>,
    completions: std::sync::Mutex<Vec<RecordedSummaryCall>>,
    /// The completions under way.
    waiting: std::sync::Mutex<Vec<Arc<completion::SummaryAttempt>>>,
    attribution: Option<CompletionAttribution>,
    model: Option<String>,
}

/// A step's calls reach the turn's record whether the step ends or a Stop
/// drops it with a completion still to come.
struct RecordedCalls<'a> {
    recorder: Arc<CompletionRecorder>,
    calls: &'a mut Vec<SuccessionCall>,
}

impl Drop for RecordedCalls<'_> {
    fn drop(&mut self) {
        let completions = std::mem::take(&mut *locked(&self.recorder.completions));
        self.calls
            .extend(completions.into_iter().map(|recorded| recorded.call));
        self.calls.extend(
            locked(&self.recorder.waiting)
                .drain(..)
                .flat_map(|attempt| attempt.exchange.unanswered()),
        );
    }
}

fn locked<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct RecordedSummaryCall {
    form: Option<succession::compacting::ReplyForm>,
    call: SuccessionCall,
    /// The reply was cut, refused or filtered: whatever the plugin writes
    /// from it is not whole notes, so the pass fails with this. A refusal
    /// of the request for its length fails only a step that had no other
    /// way to its notes.
    fails_pass: Option<SuccessionError>,
}

#[async_trait]
impl PluginHost for CompletionRecorder {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        self.inner.call_tool(name, arguments).await
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        let model = request
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.model.clone());
        let form = request["messages"]
            .as_array()
            .and_then(|messages| messages.first())
            .filter(|m| m["role"] == "system")
            .and_then(|m| m["content"].as_str())
            .and_then(succession::compacting::ReplyForm::for_instruction);
        let capture = Arc::new(completion::SummaryAttempt::default());
        let completion = SUMMARY_CAPTURE.scope(Arc::clone(&capture), self.inner.complete(request));
        let started = std::time::Instant::now();
        locked(&self.waiting).push(Arc::clone(&capture));
        let reply = match self.attribution {
            Some(attribution) => COMPLETION_ATTRIBUTION.scope(attribution, completion).await,
            None => completion.await,
        };
        let duration_ms = succession::elapsed_ms(started);
        locked(&self.waiting).retain(|attempt| !Arc::ptr_eq(attempt, &capture));
        let mut recorded = match &reply {
            Ok(reply) => summary_call(reply, form),
            Err(error) => RecordedSummaryCall {
                form: None,
                call: SuccessionCall {
                    stage: SuccessionStage::Summary,
                    model: model.unwrap_or_default(),
                    to_conversation_model: false,
                    input_tokens: None,
                    output_tokens: None,
                    cost: None,
                    report: None,
                    failure_reason: Some(error.message.clone()),
                    request: None,
                    response: None,
                    provider_stop_reason: None,
                    duration_ms: None,
                },
                fails_pass: capture
                    .refusal
                    .get()
                    .cloned()
                    .map(SuccessionError::Provider),
            },
        };
        recorded.call.duration_ms = Some(duration_ms);
        capture.exchange.apply(&mut recorded.call);
        let resent = capture.exchange.resent();
        let resent = resent.into_iter().map(|call| RecordedSummaryCall {
            form: None,
            call,
            fails_pass: None,
        });
        locked(&self.completions).extend(resent.chain([recorded]));
        reply
    }

    async fn context(&self, request: Value) -> Result<Value, HostCallFailure> {
        self.inner.context(request).await
    }

    async fn model(&self) -> Result<SessionModel, HostCallFailure> {
        self.inner.model().await
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        self.inner.read_secret(name).await
    }

    fn log(&self, message: &str) {
        self.inner.log(message);
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.inner.invocation_stop()
    }
}

/// What an added step's transform returned, and whether it read a secret
/// on the way.
pub(crate) struct StepReturn {
    pub value: Value,
    pub read_secret: bool,
}

/// The host an added step runs under: the slot body's own, noting whether
/// a secret was delivered.
struct SecretReadWatch {
    inner: Arc<dyn PluginHost>,
    read: Arc<AtomicBool>,
}

#[async_trait]
impl PluginHost for SecretReadWatch {
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, HostCallFailure> {
        self.inner.call_tool(name, arguments).await
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        self.inner.complete(request).await
    }

    async fn context(&self, request: Value) -> Result<Value, HostCallFailure> {
        self.inner.context(request).await
    }

    async fn model(&self) -> Result<SessionModel, HostCallFailure> {
        self.inner.model().await
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        let secret = self.inner.read_secret(name).await?;
        self.read.store(true, Ordering::SeqCst);
        Ok(secret)
    }

    fn log(&self, message: &str) {
        self.inner.log(message);
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.inner.invocation_stop()
    }
}

/// A completion a summariser made, as the succession record's call. A reply
/// cut at its output limit, refused or filtered fails the pass, as the
/// kernel's does; an empty one is recorded as such, and the summary the
/// plugin writes is judged on its own.
fn summary_call(
    reply: &Value,
    form: Option<succession::compacting::ReplyForm>,
) -> RecordedSummaryCall {
    let tokens = |key: &str| {
        reply
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|count| u32::try_from(count).ok())
    };
    let content = reply.get("content").and_then(Value::as_str);
    let finish_reason = reply
        .get("finish_reason")
        .cloned()
        .and_then(|reason| serde_json::from_value(reason).ok())
        .unwrap_or(swage_core::FinishReason::Unknown);
    let unusable = UnusableSummary::of(&finish_reason, content.unwrap_or_default());
    RecordedSummaryCall {
        form,
        call: SuccessionCall {
            stage: SuccessionStage::Summary,
            model: reply
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            to_conversation_model: false,
            input_tokens: tokens("input_tokens"),
            output_tokens: tokens("output_tokens"),
            cost: reply.get("cost").and_then(Value::as_f64),
            report: None,
            failure_reason: unusable.as_ref().map(ToString::to_string),
            request: None,
            response: content.map(str::to_owned),
            provider_stop_reason: reply
                .get("provider_stop_reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            duration_ms: None,
        },
        fails_pass: unusable
            .filter(|unusable| *unusable != UnusableSummary::Empty)
            .map(SuccessionError::from),
    }
}

/// The host a slot or hook runs under: the log, the model under the
/// plugin's grant, and no session tools — a slot runs before they exist.
struct SlotHost {
    state: Arc<AppState>,
    config: Arc<swage_config::ResolvedConfig>,
    lifetime: InvocationLifetime,
    caller: CompletionCaller,
    provider: Option<Arc<dyn LlmProvider>>,
    /// The model of the turn the slot serves, where it serves one.
    session_model: Option<SessionModel>,
}

#[async_trait]
impl PluginHost for SlotHost {
    async fn call_tool(&self, name: &str, _: Value) -> Result<Value, HostCallFailure> {
        Err(HostCallFailure {
            name: "HostCapabilityError".into(),
            message: format!(
                "'{name}': a slot or hook runs before the session's tools are built and calls none"
            ),
        })
    }

    async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
        completion::complete(
            &self.state,
            Arc::clone(&self.config),
            &self.lifetime,
            &self.caller,
            self.provider.clone(),
            request,
        )
        .await
    }

    async fn model(&self) -> Result<SessionModel, HostCallFailure> {
        self.session_model.clone().ok_or_else(|| HostCallFailure {
            name: "HostCapabilityError".into(),
            message: "this call serves no turn, so there is no session model to read".into(),
        })
    }

    async fn read_secret(&self, name: &str) -> Result<String, HostCallFailure> {
        super::secrets::read_secret(&self.state.storage, &self.lifetime, name).await
    }

    fn log(&self, message: &str) {
        tracing::info!(plugin = %self.lifetime.plugin, "{message}");
    }

    fn invocation_stop(&self) -> Option<tokio_util::sync::CancellationToken> {
        Some(self.lifetime.execution_token())
    }
}

/// A plugin's isolate as a slot filler or hook, for one turn.
#[derive(Clone)]
pub struct PluginSlot {
    pub plugin: String,
    revision: u32,
    pub(super) runtime: Arc<PluginRuntime>,
    host: SlotHostSource,
    pub(super) context: InvocationContext,
    /// Who records a termination of the isolate while it serves: given
    /// what it was serving and the reason.
    terminations: Option<TerminationRecorder>,
    turn_scope: Option<Arc<TurnScope>>,
    /// The location a trial can put another plugin at: see [`SlotDraw`].
    stands_at: Option<String>,
}

/// The turn an attached hook or a graph step's slot serves: its completions
/// are attributed to the turn and default to the turn's model, and the
/// turn's Stop ends its host calls. A hook also carries its variant location.
struct TurnScope {
    causes: Vec<Uuid>,
    location: Option<String>,
    topic_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    config: Arc<swage_config::ResolvedConfig>,
    graph_revision: u32,
    stop: Option<TurnStop>,
}

#[derive(Clone)]
enum SlotHostSource {
    Gateway {
        state: Arc<AppState>,
        provider: Option<Arc<dyn LlmProvider>>,
    },
    #[cfg(test)]
    Test(Arc<dyn PluginHost>),
}

/// Records that a slot's isolate was terminated: what it was serving, and
/// why.
pub type TerminationRecorder = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The turn a graph step's slot serves; see [`PluginSlot::serve_turn`].
#[derive(Clone)]
pub(crate) struct ServingTurn {
    pub turn_id: Uuid,
    pub topic_id: Uuid,
    pub graph_revision: u32,
    pub config: Arc<swage_config::ResolvedConfig>,
    pub stop: Option<TurnStop>,
}

impl ServingTurn {
    pub(crate) fn cancellation(&self) -> Option<&tokio_util::sync::CancellationToken> {
        self.stop.as_ref().map(|stop| &stop.execution)
    }
}

/// What a hook decided about an event.
#[derive(Debug, Clone, PartialEq)]
pub enum HookAction {
    Continue,
    Rewrite(Value),
    /// The event does not go on; the hook's reason, where it gave one.
    Veto(Option<String>),
}

use crate::turn_graph::steps::StepFailure;

/// Why a summary step gave no usable notes: the plugin failed, or the
/// model reply its notes rest on was cut, refused or filtered. The pass
/// keeps the second as its own kind; a step around the pass reads both
/// as the step's failure.
pub(crate) enum SummaryStepFailure {
    Plugin(StepFailure),
    Unusable(SuccessionError),
}

impl SummaryStepFailure {
    /// The provider's own refusal the step ended on: of a key, which ends
    /// the turn whatever the step itself did about it, or of a request too
    /// long for the model.
    pub(crate) fn refusal(&self) -> Option<&swage_core::ProviderError> {
        match self {
            Self::Unusable(SuccessionError::Provider(error)) => Some(error),
            _ => None,
        }
    }
}

impl From<SummaryStepFailure> for SuccessionError {
    fn from(failure: SummaryStepFailure) -> Self {
        match failure {
            SummaryStepFailure::Plugin(failure) => Self::Summariser(failure.to_string()),
            SummaryStepFailure::Unusable(unusable) => unusable,
        }
    }
}

impl From<SummaryStepFailure> for StepFailure {
    fn from(failure: SummaryStepFailure) -> Self {
        match failure {
            SummaryStepFailure::Plugin(failure) => failure,
            SummaryStepFailure::Unusable(unusable) => Self::host(unusable.to_string()),
        }
    }
}

impl PluginSlot {
    #[cfg(test)]
    pub fn new(
        plugin: String,
        runtime: Arc<PluginRuntime>,
        host: Arc<dyn PluginHost>,
        context: InvocationContext,
    ) -> Self {
        Self {
            plugin,
            runtime,
            revision: 1,
            host: SlotHostSource::Test(host),
            context,
            terminations: None,
            turn_scope: None,
            stands_at: None,
        }
    }

    pub(crate) fn revision(&self) -> u32 {
        self.revision
    }

    /// Give this slot the same provider as the conversation it serves.
    pub(crate) fn use_provider(&mut self, state: &AppState, provider: &Arc<dyn LlmProvider>) {
        self.host = SlotHostSource::Gateway {
            state: Arc::new(state.clone()),
            provider: Some(Arc::clone(provider)),
        };
    }

    pub(super) fn invocation_host(
        &self,
        kind: &'static str,
        name: &str,
    ) -> Result<Arc<dyn PluginHost>, PluginError> {
        match &self.host {
            SlotHostSource::Gateway { state, provider } => {
                Ok(self.gateway_host(state, provider, kind, name)?)
            }
            #[cfg(test)]
            SlotHostSource::Test(host) => Ok(Arc::clone(host)),
        }
    }

    fn gateway_host(
        &self,
        state: &Arc<AppState>,
        provider: &Option<Arc<dyn LlmProvider>>,
        kind: &'static str,
        name: &str,
    ) -> Result<Arc<SlotHost>, PluginError> {
        let session_id = self.context.session_id.parse().ok();
        let turn_id = self
            .turn_scope
            .as_ref()
            .and_then(|scope| scope.turn_id)
            .or_else(|| {
                current_attribution()
                    .filter(|attribution| Some(attribution.session_id) == session_id)
                    .and_then(|attribution| attribution.turn_id)
            });
        let stop = self
            .turn_scope
            .as_ref()
            .and_then(|scope| scope.stop.clone());
        let lifetime = state
            .plugin_invocations
            .begin_with_stop(&self.plugin, self.revision, session_id, stop)
            .map_err(|error| PluginError::Script(error.message))?;
        Ok(Arc::new(SlotHost {
            state: state.clone(),
            config: self
                .turn_scope
                .as_ref()
                .map(|scope| Arc::clone(&scope.config))
                .unwrap_or_else(|| Arc::new(state.active_config())),
            lifetime,
            provider: provider.clone(),
            caller: CompletionCaller {
                causes: self
                    .turn_scope
                    .as_ref()
                    .map(|scope| scope.causes.clone())
                    .unwrap_or_default(),
                kind,
                name: name.to_owned(),
                turn_id,
                parent_call_id: None,
            },
            session_model: self
                .turn_scope
                .as_ref()
                .and_then(|scope| scope.config.session_model()),
        }))
    }

    /// This slot as a step of `turn`, under its captured graph revision.
    pub(crate) fn serve_turn(&mut self, turn: &ServingTurn) {
        self.turn_scope = Some(Arc::new(TurnScope {
            causes: Vec::new(),
            location: None,
            topic_id: Some(turn.topic_id),
            turn_id: Some(turn.turn_id),
            config: Arc::clone(&turn.config),
            graph_revision: turn.graph_revision,
            stop: turn.stop.clone(),
        }));
    }

    /// This slot, with each termination of its isolate recorded by
    /// `recorder`.
    #[cfg(test)]
    pub fn recording_terminations(mut self, recorder: TerminationRecorder) -> Self {
        self.terminations = Some(recorder);
        self
    }

    /// Note a failure of the isolate serving `serving`: a termination is
    /// recorded; any other failure is the caller's to report.
    pub(super) fn note_failure(&self, serving: &str, error: &PluginError) {
        if let (PluginError::Terminated(termination), Some(record)) = (error, &self.terminations) {
            record(serving, termination.reason());
        }
    }

    /// The succession slot takes the summary request as
    /// `{ messages, model, max_tokens, temperature, effort }`, with the
    /// catalogue key in `model`, and answers `{ summary }`. Each completion
    /// the plugin asks for is appended to `calls` with its request and the
    /// text that came back, and a summary written while one was cut at its
    /// output limit, refused or filtered fails the pass with that reason.
    pub async fn summarise(
        &self,
        completion: CompletionRequest,
        model_key: Option<&str>,
        calls: &mut Vec<SuccessionCall>,
    ) -> Result<String, SuccessionError> {
        let mut input = succession::summary_request_record(&completion);
        input["model"] = json!(model_key);
        let output = self
            .invoke_summary_step(
                "succession",
                &input,
                completion.model,
                calls,
                self.summary_host("succession")?,
            )
            .await
            .map_err(SuccessionError::from)?;
        let summary: swage_protocol::plugin::isolate::SuccessionSummary =
            serde_json::from_value(output).map_err(|error| {
                SuccessionError::Summariser(format!("{}: invalid summary: {error}", self.shown()))
            })?;
        if summary.summary.trim().is_empty() {
            return Err(SuccessionError::Summariser(format!(
                "{}: the slot answered without a summary",
                self.shown()
            )));
        }
        Ok(summary.summary)
    }

    pub(crate) async fn transform_summary(
        &self,
        function: &str,
        input: &Value,
        model: Option<String>,
        calls: &mut Vec<SuccessionCall>,
    ) -> Result<Value, SummaryStepFailure> {
        let host = self
            .summary_host(function)
            .map_err(|error| SummaryStepFailure::Plugin(StepFailure::host(error.to_string())))?;
        self.invoke_summary_step(function, input, model, calls, host)
            .await
    }

    /// An added step's transform at a site other than succession: the
    /// plugin's `function` over `input`, under the host a slot body runs
    /// under, so it reads a secret its serving revision is granted and is
    /// refused one it is not, each delivery recorded as a body's is. The
    /// answer says whether the step read a secret, which decides whether it
    /// may still choose a tool call. What the plugin's script threw is the
    /// step's own word on why it failed.
    pub(crate) async fn transform(
        &self,
        function: &str,
        input: &Value,
    ) -> Result<StepReturn, crate::turn_graph::steps::StepFailure> {
        let host = self
            .invocation_host("slot", function)
            .map_err(|error| StepFailure::host(format!("{}: {error}", self.shown())))?;
        let read_secret = Arc::new(AtomicBool::new(false));
        let host = Arc::new(SecretReadWatch {
            inner: host,
            read: Arc::clone(&read_secret),
        });
        let value = self
            .runtime
            .invoke_slot(function, input, &self.context, host)
            .await
            .map_err(|error| self.step_failure(function, error))?;
        Ok(StepReturn {
            value,
            read_secret: read_secret.load(Ordering::SeqCst),
        })
    }

    fn step_failure(&self, function: &str, error: swage_plugin::PluginError) -> StepFailure {
        self.note_failure(function, &error);
        let recorded = format!("{}: {error}", self.shown());
        match error {
            swage_plugin::PluginError::Script(thrown) => {
                StepFailure::told(recorded, thrown_reason(&thrown))
            }
            _ => StepFailure::host(recorded),
        }
    }

    fn summary_host(&self, function: &str) -> Result<Arc<dyn PluginHost>, SuccessionError> {
        self.invocation_host("slot", function)
            .map_err(|error| SuccessionError::Summariser(error.to_string()))
    }

    async fn invoke_summary_step(
        &self,
        function: &str,
        input: &Value,
        model: Option<String>,
        calls: &mut Vec<SuccessionCall>,
        host: Arc<dyn PluginHost>,
    ) -> Result<Value, SummaryStepFailure> {
        let recorder = Arc::new(CompletionRecorder {
            inner: host,
            completions: std::sync::Mutex::default(),
            waiting: std::sync::Mutex::default(),
            attribution: current_attribution(),
            model,
        });
        let recorded = RecordedCalls {
            recorder: Arc::clone(&recorder),
            calls,
        };
        let output = self
            .runtime
            .invoke_slot(
                function,
                input,
                &self.context,
                Arc::clone(&recorder) as Arc<dyn PluginHost>,
            )
            .await;
        let mut fails_pass = None;
        let mut too_long = None;
        for completion in locked(&recorder.completions).iter_mut() {
            // Only a provider answer passed straight through as the
            // summary must have the form its instruction asked for.
            if completion.call.failure_reason.is_none()
                && let Some(form) = completion.form
                && let Some(reply) = completion.call.response.as_deref()
                && let Some(summary) = output.as_ref().ok().and_then(|v| v["summary"].as_str())
                && summary.trim() == reply.trim()
                && let Err(error) = form.check(reply)
            {
                completion.call.failure_reason = Some(error.to_string());
                completion.fails_pass = Some(error);
            }
            // Only the last request can be the one the step ended on.
            too_long = None;
            match completion.fails_pass.take() {
                Some(SuccessionError::Provider(error)) if !error.is_key_failure() => {
                    too_long = Some(error);
                }
                // A key refusal ends the turn, whatever else went wrong.
                Some(error @ SuccessionError::Provider(_)) => fails_pass = Some(error),
                Some(error) if fails_pass.is_none() => fails_pass = Some(error),
                _ => {}
            }
        }
        drop(recorded);
        // The plugin may throw the host error or catch it. Neither
        // should turn a key refusal into a retryable summary failure.
        if let Some(error @ SuccessionError::Provider(_)) = fails_pass {
            return Err(SummaryStepFailure::Unusable(error));
        }
        let output = output.map_err(|error| {
            let failure = self.step_failure(function, error);
            too_long.map_or(SummaryStepFailure::Plugin(failure), |refused| {
                SummaryStepFailure::Unusable(SuccessionError::Provider(refused))
            })
        })?;
        // Notes written from a reply cut, refused or filtered are not
        // whole: they are not handed on as though they were.
        if let Some(unusable) = fails_pass {
            return Err(SummaryStepFailure::Unusable(unusable));
        }
        Ok(output)
    }

    /// The context-program slot: the turn's elements go to the plugin as
    /// `{ elements: [{ name, messages }], variables }`, each message in the
    /// conversation's own shape (`role`, `content` parts, a tool result's
    /// `tool_call_id`, an assistant turn's `tool_calls`), and it answers
    /// `{ messages }` — each a message handed back as given, or a fresh
    /// `{ role: system | user | assistant, content: text }`. A message in
    /// neither shape, or a `tool` message without its call, is the slot's
    /// failure, never a silent recast. Elements also carry priority, rendered
    /// messages and safe report metadata. Under the context grant the plugin
    /// can count tokens, compact history or run the configured named assembly;
    /// those operations take messages in the same shapes as the answer.
    ///
    /// The report is the host's: a composition carrying the named assembly is
    /// reported as that assembly; otherwise each element is reported as the
    /// host supplied it, and a history compaction is recorded, and the
    /// element it was asked of carries the compacted text, only when the
    /// composition carries what the compaction answered in place of what it
    /// was given. A plugin's own
    /// report selects which supplied elements it carried and what it
    /// declared left out (an element it was not supplied is dropped), and
    /// adds its warnings and errors. Without a report, match the returned
    /// messages against the supplied ones. Token totals, remaining budget and
    /// elapsed duration are host-computed.
    pub async fn context_program(
        &self,
        elements: &[Box<dyn ContextElement>],
        variables: &std::collections::BTreeMap<String, String>,
        tokeniser: &dyn Tokeniser,
        assembly_name: &str,
        config: &swage_config::model::ContextConfig,
        named_assembly: impl FnOnce() -> AssemblyOutput,
    ) -> Result<AssemblyOutput, String> {
        let started = std::time::Instant::now();
        let descriptors =
            swage_context::context_program::program_elements(elements, variables, tokeniser);
        let input = serde_json::to_value(swage_protocol::plugin::ContextProgramInput {
            elements: descriptors.clone(),
            variables: variables.clone(),
            assembly_name: assembly_name.to_owned(),
            budget: config.budget,
        })
        .expect("context input");
        let (output, work) = super::composition::compose(
            self,
            input,
            tokeniser,
            named_assembly,
            !crate::turn::is_default_context_assembly(assembly_name),
        )
        .await?;
        let output: swage_protocol::plugin::ContextProgramOutput = serde_json::from_value(output)
            .map_err(|error| {
            format!("{}: invalid context composition: {error}", self.shown())
        })?;
        let messages = output
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                swage_core::step_message_value(message).map_err(|reason| {
                    format!(
                        "{}: message {index} of the composition {reason}",
                        self.shown()
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if messages.is_empty() {
            return Err(format!("{}: the slot composed no messages", self.shown()));
        }
        if let Some(incomplete) = swage_core::incomplete_tool_round(&messages) {
            return Err(format!(
                "{}: the composition would be refused by a provider: {incomplete}",
                self.shown()
            ));
        }
        let composed = message_values(&messages);
        // The report is built from what the host supplied and did: a
        // plugin's account names which supplied elements it carried and what
        // it declared left out, and nothing it claims about where an element
        // came from, what it held or what was compacted stands.
        let mut report = swage_context::report::AssemblyReport::new(assembly_name);
        // Every message the host gave the plugin, by whichever way.
        let handed: Vec<Value> = descriptors
            .iter()
            .flat_map(|element| element.messages.iter().chain(&element.rendered_messages))
            .cloned()
            .chain(
                work.compactions
                    .iter()
                    .flat_map(|compaction| message_values(&compaction.output)),
            )
            .chain(
                work.named
                    .iter()
                    .flat_map(|named| message_values(&named.messages)),
            )
            .collect();
        // A composition that carries the named assembly the host ran is
        // that assembly's account — the assembly that actually served, its
        // compactions included.
        if let Some(named) = work.named
            && contains_run(&composed, &message_values(&named.messages))
        {
            report = named.report;
        } else {
            let mut supplied = descriptors;
            // A history compaction is applied when the composition carries
            // what it answered in place of what it was given; the element it
            // was asked of then carries the compacted text.
            for compaction in &work.compactions {
                let input = message_values(&compaction.input);
                let output = message_values(&compaction.output);
                if !contains_run(&composed, &output)
                    || (!all_same(&input, &output) && contains_run(&composed, &input))
                {
                    continue;
                }
                if let Some(element) = supplied
                    .iter_mut()
                    .find(|element| all_same(&element.rendered_messages, &input))
                {
                    element.rendered_messages = output;
                    element.report.token_count = tokeniser.count_messages(&compaction.output);
                    element.report.full_text =
                        Some(swage_context::report::element_full_text(&compaction.output));
                }
                report.compaction_applied.push(compaction.record.clone());
            }
            match output.report {
                Some(account) => {
                    report.elements = account
                        .elements
                        .iter()
                        .filter_map(|claimed| {
                            supplied
                                .iter()
                                .find(|element| element.name == claimed.name)
                                .map(|element| element.report.clone())
                        })
                        .collect();
                    report.declared_omissions = account
                        .declared_omissions
                        .into_iter()
                        .filter(|omission| {
                            supplied
                                .iter()
                                .any(|element| element.name == omission.element)
                        })
                        .collect();
                    report.warnings = account.warnings;
                    report.errors = account.errors;
                }
                None => {
                    for element in &supplied {
                        if contains_run(&composed, &element.rendered_messages) {
                            report.elements.push(element.report.clone());
                            continue;
                        }
                        // A composer can use unrendered messages or keep only
                        // part of an element, such as the end of the history.
                        let kept: Vec<_> = messages
                            .iter()
                            .zip(&composed)
                            .filter(|(_, value)| {
                                contains_message(&element.rendered_messages, value)
                                    || contains_message(&element.messages, value)
                            })
                            .map(|(message, _)| message.clone())
                            .collect();
                        if !kept.is_empty() {
                            let mut row = element.report.clone();
                            row.full_text = Some(swage_context::report::element_full_text(&kept));
                            row.token_count = tokeniser.count_messages(&kept);
                            report.elements.push(row);
                        }
                    }
                }
            }
            for element in supplied {
                if !element.rendered_messages.is_empty()
                    && !report.elements.iter().any(|row| row.name == element.name)
                    && !report
                        .declared_omissions
                        .iter()
                        .any(|row| row.element == element.name)
                {
                    report
                        .declared_omissions
                        .push(swage_context::report::DeclaredOmission {
                            element: element.name,
                            reason: format!(
                                "Left out by {}. No reason was given.",
                                self.served_as()
                            ),
                        });
                }
            }
        }
        // What the plugin wrote itself came from no element, so it has a row
        // of its own: the person sees what it put in front of the model.
        let added: Vec<ChatMessage> = messages
            .iter()
            .zip(&composed)
            .filter(|(_, value)| !contains_message(&handed, value))
            .map(|(message, _)| message.clone())
            .collect();
        if !added.is_empty() {
            let name = self.served_as();
            report.elements.push(swage_context::report::ElementReport {
                source: "written by the plugin that composed the context".to_owned(),
                token_count: tokeniser.count_messages(&added),
                preview: None,
                full_text: Some(swage_context::report::element_full_text(&added)),
                priority: 0,
                named_assembly: None,
                name,
            });
        }
        report.budget = config.budget;
        report.total_tokens = tokeniser.count_messages(&messages);
        report.budget_remaining = report
            .budget
            .map(|budget| budget as isize - report.total_tokens as isize);
        report.duration = started.elapsed();
        AssemblyOutput::new(messages, report)
    }

    /// The plugin's name for what the person is shown, or the location it
    /// serves where a trial can put another plugin in its place.
    pub(super) fn shown(&self) -> &str {
        self.stands_at.as_deref().unwrap_or(&self.plugin)
    }

    /// What serves the slot, as the turn's report tells the person.
    pub(crate) fn served_as(&self) -> String {
        match &self.stands_at {
            Some(location) => format!("the plugin serving {location}"),
            None => format!("plugin {}", self.plugin),
        }
    }

    /// Where a trial can put another plugin in this one's place.
    pub(crate) fn stands_at(&self) -> Option<&str> {
        self.stands_at.as_deref()
    }

    /// Where the hook this slot serves is attached, as the record names it:
    /// its variant location where it has one, otherwise `point`.
    pub(crate) fn hook_label<'a>(&'a self, point: &'a str) -> &'a str {
        self.turn_scope
            .as_ref()
            .and_then(|hook| hook.location.as_deref())
            .unwrap_or(point)
    }

    /// A hook over `event` at `point`, read against the attachment's `mode`:
    /// an action the mode does not allow is a warning and a `Continue`.
    ///
    /// What became of the hook is in the audit trail: at a variant location,
    /// `plugin_hook_admitted` once its handler has run, or
    /// `plugin_hook_skipped` with why it did not; and wherever it is
    /// attached, `plugin_hook_failed` with why when the handler could not be
    /// reached, threw, was terminated or was stopped with its turn, and
    /// `plugin_hook_answer_unused` when its answer could not be used. A hook
    /// with no location that was stopped before its handler started leaves
    /// `plugin_hook_failed` saying so. Every one of these but
    /// `plugin_hook_admitted` leaves the event as it was; an answer given as
    /// the turn was stopped is not applied. A hook dropped before it came to
    /// an outcome — its caller gone, as a tool call's dispatch goes at a
    /// Stop — leaves `plugin_hook_failed` saying so.
    pub async fn hook(&self, point: &str, mode: HookMode, event: Value) -> HookAction {
        let mut unsettled = UnsettledHook {
            slot: self,
            point,
            settled: false,
        };
        let action = self.hook_outcome(point, mode, event).await;
        unsettled.settled = true;
        action
    }

    async fn hook_outcome(&self, point: &str, mode: HookMode, event: Value) -> HookAction {
        let result = match &self.host {
            SlotHostSource::Gateway { state, provider } => {
                if let Some(hook) = &self.turn_scope {
                    // Admission checks live enablement. The graph's captured
                    // runtime and revision still govern the admitted call.
                    let serving = state
                        .plugins
                        .read()
                        .get(&self.plugin)
                        .is_some_and(|plugin| plugin.enabled_for(hook.topic_id));
                    if !serving {
                        self.record_admission(
                            state,
                            Err("its plugin is no longer enabled for the topic"),
                        )
                        .await;
                        return HookAction::Continue;
                    }
                }
                let stop = self
                    .turn_scope
                    .as_ref()
                    .and_then(|scope| scope.stop.as_ref())
                    .map(|stop| &stop.execution);
                // A hook on a turn already stopped is not run, so it is not
                // admitted either.
                if stop.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                    self.record_stopped_before_start(state, point).await;
                    return HookAction::Continue;
                }
                let host = match self.gateway_host(state, provider, "hook", self.hook_label(point))
                {
                    Ok(host) => host,
                    Err(error) => {
                        let reason = error.to_string();
                        self.record_admission(state, Err(&reason)).await;
                        self.record_hook_failure(point, &reason).await;
                        return HookAction::Continue;
                    }
                };
                // A Stop interrupts the invocation, and the runtime says
                // whether the handler was entered: one stopped while it
                // waited for the isolate, or whose isolate could not be
                // reloaded, never ran.
                let invocation =
                    self.runtime
                        .invoke_hook(point, &event, &self.context, host.clone());
                tokio::pin!(invocation);
                let invocation = tokio::select! {
                    biased;
                    () = super::invocation::cancelled(stop) => {
                        host.lifetime.interrupt("the turn was stopped".into());
                        invocation.await
                    }
                    answer = &mut invocation => answer,
                };
                let stopped = host.lifetime.finish().await.is_some();
                if !invocation.handler_ran {
                    match &invocation.result {
                        Err(PluginError::CancelledBeforeStart) => {
                            self.record_stopped_before_start(state, point).await;
                        }
                        Err(error) => {
                            let reason = format!("the handler could not start: {error}");
                            self.record_admission(state, Err(&reason)).await;
                            self.note_failure(&format!("the {point} hook"), error);
                            self.record_hook_failure(point, &reason).await;
                        }
                        Ok(_) => {
                            tracing::warn!(plugin = %self.plugin, point, "a hook answered without its handler being entered; the answer is not used");
                        }
                    }
                    return HookAction::Continue;
                }
                self.record_admission(state, Ok(())).await;
                match invocation.result {
                    Err(error) if stopped => {
                        self.note_failure(&format!("the {point} hook"), &error);
                        self.record_hook_failure(
                            point,
                            &format!("the turn was stopped while the handler ran: {error}"),
                        )
                        .await;
                        return HookAction::Continue;
                    }
                    // An answer the handler gave as its turn was stopped
                    // would act on a turn that is no longer going on: a veto
                    // or rewrite of a queued message would take it from the
                    // queue a stop leaves standing.
                    Ok(_) if stopped => {
                        self.record_hook_failure(
                            point,
                            "the turn was stopped as the handler answered, so its answer was not applied",
                        )
                        .await;
                        return HookAction::Continue;
                    }
                    result => result,
                }
            }
            #[cfg(test)]
            SlotHostSource::Test(host) => {
                self.runtime
                    .invoke_hook(point, &event, &self.context, host.clone())
                    .await
                    .result
            }
        };
        let answer = match result {
            Ok(answer) => answer,
            Err(error) => {
                self.note_failure(&format!("the {point} hook"), &error);
                self.record_hook_failure(point, &error.to_string()).await;
                return HookAction::Continue;
            }
        };
        match read_hook_answer(point, mode, &answer) {
            Ok(action) => action,
            Err(problem) => {
                self.record_unused_answer(point, &problem).await;
                HookAction::Continue
            }
        }
    }

    /// Record that the hook's turn was stopped before its handler started:
    /// at its variant location where it has one, otherwise as a failed hook,
    /// so a hook attached directly leaves a record of it too.
    async fn record_stopped_before_start(&self, state: &AppState, point: &str) {
        let located = self
            .turn_scope
            .as_ref()
            .is_some_and(|scope| scope.location.is_some());
        if located {
            self.record_admission(state, Err("the turn was stopped"))
                .await;
        } else {
            self.record_hook_failure(point, "the turn was stopped before the handler started")
                .await;
        }
    }

    /// Record, at the hook's variant location, that its handler ran (`Ok`)
    /// or why it did not (`Err`). A hook attached without a location
    /// keeps no admission record.
    async fn record_admission(&self, state: &AppState, admission: Result<(), &str>) {
        let Some(scope) = &self.turn_scope else {
            return;
        };
        let Some(location) = &scope.location else {
            return;
        };
        record_hook_admission(
            state,
            location,
            self.context.session_id.parse().ok(),
            scope.turn_id,
            scope.graph_revision,
            admission.map(|()| (self.plugin.as_str(), self.revision)),
        )
        .await;
    }

    /// Tell the plugin's author, in the audit trail, that its hook at `point`
    /// failed and why; the event goes on as it was.
    async fn record_hook_failure(&self, point: &str, reason: &str) {
        tracing::warn!(plugin = %self.plugin, point, reason, "plugin hook failed; the event continues");
        self.record_hook_event(
            point,
            "plugin_hook_failed",
            format!(
                "Plugin {}'s {point} hook failed, so the event went on as it was: {reason}",
                self.plugin
            ),
            json!({ "reason": reason }),
        )
        .await;
    }

    /// Tell the plugin's author, in the audit trail, that its hook's answer
    /// at `point` was not used and why; the event goes on as it was.
    async fn record_unused_answer(&self, point: &str, problem: &str) {
        tracing::warn!(plugin = %self.plugin, point, problem, "plugin hook's answer was not used; the event continues");
        self.record_hook_event(
            point,
            "plugin_hook_answer_unused",
            format!(
                "Plugin {}'s {point} hook answered in a shape the gateway cannot use, so the event went on as it was: {problem}",
                self.plugin
            ),
            json!({ "problem": problem }),
        )
        .await;
    }

    /// An audit event about this plugin's hook at `point`: the point, where
    /// it is attached, the revision that served and the turn it served,
    /// with `detail`'s fields beside them.
    async fn record_hook_event(
        &self,
        point: &str,
        event_kind: &str,
        summary: String,
        detail: Value,
    ) {
        let state = match &self.host {
            SlotHostSource::Gateway { state, .. } => state,
            #[cfg(test)]
            SlotHostSource::Test(_) => return,
        };
        let mut metadata = json!({
            "point": point,
            "location": self.hook_label(point),
            "revision": self.revision,
            "turn_id": self.turn_scope.as_ref().and_then(|scope| scope.turn_id),
        });
        if let (Value::Object(metadata), Value::Object(detail)) = (&mut metadata, detail) {
            metadata.extend(detail);
        }
        if let Err(error) = state
            .storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: self.context.session_id.parse().ok(),
                entity_kind: "plugin".to_owned(),
                entity_id: self.plugin.clone(),
                event_kind: event_kind.to_owned(),
                summary,
                metadata,
            })
            .await
        {
            tracing::warn!(plugin = %self.plugin, %error, event_kind, "a hook's outcome could not be recorded");
        }
    }
}

/// A hook on its way to an outcome. Dropped before it settles, it records
/// the hook as failed, so a hook whose caller went has an outcome too.
struct UnsettledHook<'a> {
    slot: &'a PluginSlot,
    point: &'a str,
    settled: bool,
}

impl Drop for UnsettledHook<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(plugin = %self.slot.plugin, point = self.point, "a dropped hook's outcome could not be recorded outside a runtime");
            return;
        };
        let (slot, point) = (self.slot.clone(), self.point.to_owned());
        // The gateway's shutdown drains plugin invocations; the record of a
        // hook dropped as it stops is part of that drain.
        let ticket = match &slot.host {
            SlotHostSource::Gateway { state, .. } => {
                Some(state.plugin_invocations.account_ticket())
            }
            #[cfg(test)]
            SlotHostSource::Test(_) => None,
        };
        // Drop is synchronous; the record awaits storage.
        std::mem::drop(runtime.spawn(async move {
            let _ticket = ticket;
            slot.record_hook_failure(
                &point,
                "the call it served was stopped before the hook came to an outcome",
            )
            .await;
        }));
    }
}

/// A hook's answer at `point`, read against the attachment's `mode`, or
/// what is wrong with it for the plugin's author. No answer, or one without
/// an `action`, continues.
fn read_hook_answer(point: &str, mode: HookMode, answer: &Value) -> Result<HookAction, String> {
    let action = match answer {
        Value::Null => return Ok(HookAction::Continue),
        Value::Object(fields) => match fields.get("action") {
            None | Some(Value::Null) => return Ok(HookAction::Continue),
            Some(Value::String(action)) => action.as_str(),
            Some(other) => return Err(format!("`action` is {other}, not a string")),
        },
        other => {
            return Err(format!(
                "the answer is {other}, where an object with an `action` is expected"
            ));
        }
    };
    let allowed = match action {
        "continue" => return Ok(HookAction::Continue),
        "rewrite" => matches!(mode, HookMode::Rewrite | HookMode::Veto),
        "veto" => mode == HookMode::Veto,
        other => {
            return Err(format!(
                "`action` is \"{other}\", where \"continue\", \"rewrite\" or \"veto\" is expected"
            ));
        }
    };
    if !allowed {
        return Err(format!(
            "`action` is \"{action}\", which a hook attached in {} mode may not do",
            serde_json::to_value(mode)
                .expect("mode")
                .as_str()
                .unwrap_or_default()
        ));
    }
    if action == "veto" {
        return Ok(HookAction::Veto(
            answer
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ));
    }
    let Some(event) = answer.get("event") else {
        return Err("a rewrite has no `event`".into());
    };
    let shape = match point {
        "tool_call" => match (event.get("name"), event.get("arguments")) {
            (Some(Value::String(_)), Some(Value::Object(_))) => None,
            (Some(Value::String(_)), _) => {
                Some("the rewritten event's `arguments` is not an object")
            }
            _ => Some("the rewritten event has no `name` string"),
        },
        "message_inbound" => (!event.get("content").is_some_and(Value::is_string))
            .then_some("the rewritten event has no `content` string"),
        _ => None,
    };
    match shape {
        Some(problem) => Err(problem.to_owned()),
        None => Ok(HookAction::Rewrite(event.clone())),
    }
}

/// What a script threw, as its own words: the message's lines down to the
/// stack the engine appends (indented `at …` frames), without the `Error: `
/// an untyped `new Error(…)` is printed with, which names the mechanism and
/// says nothing of the reason.
fn thrown_reason(thrown: &str) -> String {
    let message: Vec<&str> = thrown
        .lines()
        .take_while(|line| {
            !(line.starts_with(char::is_whitespace) && line.trim_start().starts_with("at "))
        })
        .collect();
    let message = message.join("\n");
    let message = message.trim();
    message
        .strip_prefix("Error: ")
        .unwrap_or(message)
        .to_owned()
}

/// Messages as the JSON the plugin saw and answered with, for comparing a
/// composition with what the host supplied.
fn message_values(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| serde_json::to_value(message).expect("message"))
        .collect()
}

/// Whether `run` appears in `messages` as one unbroken stretch.
fn contains_run(messages: &[Value], run: &[Value]) -> bool {
    run.is_empty()
        || messages
            .windows(run.len())
            .any(|window| all_same(window, run))
}

/// Whether `messages` holds `message`, as a script hands it back.
fn contains_message(messages: &[Value], message: &Value) -> bool {
    messages.iter().any(|held| same(held, message))
}

/// Who records what a `tool_call` hook did to a call: the audit trail,
/// keyed to the call the model raised, so the call record (the model's
/// call, with the result of what ran) and this record together reconstruct
/// the turn.
pub type CallHookRecorder =
    Arc<dyn Fn(CallHookRecord) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// What a `tool_call` hook did to a call, beyond letting it go on.
#[derive(Debug, Clone)]
pub enum CallHookRecord {
    Rewritten(RewrittenCall),
    Refused(RefusedCall),
}

/// A tool call as the model raised it and as a hook left it, each with
/// registered secret values masked.
#[derive(Debug, Clone)]
pub struct RewrittenCall {
    pub tool_call_record_id: Option<Uuid>,
    pub call_id: Option<String>,
    pub turn_id: Option<Uuid>,
    pub plugin: String,
    pub location: String,
    pub from_name: String,
    pub from_arguments: Value,
    pub to_name: String,
    pub to_arguments: Value,
}

/// A tool call a hook refused: the hook that refused it, by its plugin and
/// the location it is attached at, apart from the reason the model reads.
#[derive(Debug, Clone)]
pub struct RefusedCall {
    pub tool_call_record_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub call_id: Option<String>,
    pub plugin: String,
    pub location: String,
    pub name: String,
    pub reason: Option<String>,
}

/// The plugin hooks attached at `tool_call`, in the revision's order, as
/// the dispatcher's call hook: each sees the call as the one before left it,
/// and each rewrite or refusal is recorded with the hook that made it. A
/// hook is handed the call with every registered secret value masked, as an
/// added step is. Where a rewrite keeps the tool, each part of the call it
/// hands back as it was given goes on as the call's own; where it names
/// another tool, the call goes on with every registered secret value
/// masked, whether the hook kept it or wrote it, so no secret reaches a
/// tool the model did not send it to.
pub struct PluginCallHook {
    hooks: Vec<(HookMode, PluginSlot)>,
    recorder: Option<CallHookRecorder>,
    secrets: swage_core::RegisteredSecretValues,
}

impl PluginCallHook {
    pub fn new(
        hooks: Vec<(HookMode, PluginSlot)>,
        recorder: Option<CallHookRecorder>,
        secrets: swage_core::RegisteredSecretValues,
    ) -> Self {
        Self {
            hooks,
            recorder,
            secrets,
        }
    }

    async fn record(&self, record: CallHookRecord) {
        if let Some(recorder) = &self.recorder {
            recorder(record).await;
        }
    }
}

#[async_trait]
impl ToolCallHook for PluginCallHook {
    fn may_rewrite(&self, _: Option<&str>, _: &str) -> bool {
        // Veto attachments can also return a rewrite.
        self.hooks
            .iter()
            .any(|(mode, _)| *mode != HookMode::Observe)
    }

    async fn before_dispatch(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
    ) -> CallHookDecision {
        let mut name = tool_name.to_owned();
        let mut params = params;
        for (mode, slot) in &self.hooks {
            let event = crate::turn_graph::steps::StepSecrets::mask_with(
                &self.secrets,
                json!({ "name": name, "arguments": params }),
            );
            match slot.hook("tool_call", *mode, event.masked().clone()).await {
                HookAction::Continue => {}
                HookAction::Rewrite(rewritten) => {
                    // The answer was read with both fields present.
                    let to_name = rewritten["name"].as_str().unwrap_or_default().to_owned();
                    let mut recorded = rewritten["arguments"].clone();
                    swage_core::secret_masking::mask_json_strings(
                        &mut recorded,
                        &self.secrets.current(),
                    );
                    self.record(CallHookRecord::Rewritten(RewrittenCall {
                        tool_call_record_id: ctx.tool_call_record_id(),
                        call_id: ctx.call_id().map(str::to_owned),
                        turn_id: ctx.turn_id(),
                        plugin: slot.plugin.clone(),
                        location: slot.hook_label("tool_call").to_owned(),
                        from_name: name.clone(),
                        from_arguments: event.masked()["arguments"].clone(),
                        to_name: to_name.clone(),
                        to_arguments: recorded,
                    }))
                    .await;
                    params = event.restore_calls(rewritten)["arguments"].take();
                    name = to_name;
                }
                // The model is told the plugin's reason and nothing of the
                // hook that gave it; the record names the hook.
                HookAction::Veto(mut reason) => {
                    if let Some(text) = &mut reason {
                        swage_core::secret_masking::mask_record_text(text, &self.secrets.current());
                    }
                    self.record(CallHookRecord::Refused(RefusedCall {
                        tool_call_record_id: ctx.tool_call_record_id(),
                        call_id: ctx.call_id().map(str::to_owned),
                        plugin: slot.plugin.clone(),
                        location: slot.hook_label("tool_call").to_owned(),
                        turn_id: ctx.turn_id(),
                        name,
                        reason: reason.clone(),
                    }))
                    .await;
                    return CallHookDecision::Veto(reason);
                }
            }
        }
        if name == tool_name {
            CallHookDecision::Continue(params)
        } else {
            CallHookDecision::Rewrite { name, params }
        }
    }
}

/// A call-hook recorder writing to the audit trail under `session_id`:
/// `tool_call_rewritten` for a rewrite and `tool_call_refused` for a
/// refusal, each under the plugin whose hook made it.
pub fn audit_call_hook_recorder(state: AppState, session_id: Option<Uuid>) -> CallHookRecorder {
    Arc::new(move |record: CallHookRecord| {
        let storage = state.storage.clone();
        let event = match record {
            CallHookRecord::Rewritten(rewrite) => NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id,
                entity_kind: "plugin".to_owned(),
                entity_id: rewrite.plugin.clone(),
                event_kind: "tool_call_rewritten".to_owned(),
                summary: format!(
                    "Plugin {} rewrote the tool call {} to {}",
                    rewrite.plugin, rewrite.from_name, rewrite.to_name
                ),
                metadata: json!({
                    "tool_call_record_id": rewrite.tool_call_record_id,
                    "call_id": rewrite.call_id,
                    "turn_id": rewrite.turn_id,
                    "location": rewrite.location,
                    "from": { "name": rewrite.from_name, "arguments": rewrite.from_arguments },
                    "to": { "name": rewrite.to_name, "arguments": rewrite.to_arguments },
                }),
            },
            CallHookRecord::Refused(refusal) => NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id,
                entity_kind: "plugin".to_owned(),
                entity_id: refusal.plugin.clone(),
                event_kind: "tool_call_refused".to_owned(),
                summary: format!(
                    "Plugin {}'s hook at {} refused the tool call {}",
                    refusal.plugin, refusal.location, refusal.name
                ),
                metadata: json!({
                    "turn_id": refusal.turn_id,
                    "tool_call_record_id": refusal.tool_call_record_id,
                    "call_id": refusal.call_id,
                    "location": refusal.location,
                    "name": refusal.name,
                    "reason": refusal.reason,
                }),
            },
        };
        // Record the decision before the next hook or step consumes it.
        // A Stop can drop the wait without abandoning the write.
        let write = state.record_writes.spawn(async move {
            if let Err(error) = storage.create_audit_event(event).await {
                tracing::warn!(%error, "what a hook did to a tool call could not be recorded");
            }
        });
        Box::pin(async move {
            if let Err(error) = write.await {
                tracing::warn!(%error, "the tool hook record could not be joined");
            }
        })
    })
}

/// What the `message_inbound` hooks left: the content, and each rewrite
/// that changed it, in order.
#[derive(Debug, Clone, PartialEq)]
pub struct InboundOutcome {
    pub content: String,
    pub rewrites: Vec<InboundRewrite>,
}

/// One `message_inbound` hook's change to a message.
#[derive(Debug, Clone, PartialEq)]
pub struct InboundRewrite {
    pub plugin: String,
    /// Where the hook is attached: [`PluginSlot::hook_label`].
    pub location: String,
    pub from: String,
    pub to: String,
}

impl InboundRewrite {
    pub const EVENT_KIND: &str = "inbound_message_rewritten";

    /// The rewrite in the audit trail, under the plugin whose hook made it.
    pub fn into_audit_event(self, session_id: Uuid, turn_id: Uuid) -> NewAuditEvent {
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session_id),
            entity_kind: "plugin".to_owned(),
            event_kind: Self::EVENT_KIND.to_owned(),
            summary: format!("Plugin {} rewrote an incoming message", self.plugin),
            metadata: json!({
                "turn_id": turn_id,
                "location": self.location,
                "from": self.from,
                "to": self.to,
            }),
            entity_id: self.plugin,
        }
    }
}

/// The plugin hooks attached at `message_inbound` over the raw content, in
/// order; a rewrite is the content the next sees, a veto refuses it. An
/// observer, and a handler that failed, leave no mark on the attribution.
pub async fn inbound_hooks(
    hooks: &[(HookMode, PluginSlot)],
    content: String,
) -> Result<InboundOutcome, String> {
    let mut content = content;
    let mut rewrites = Vec::new();
    for (mode, slot) in hooks {
        match slot
            .hook("message_inbound", *mode, json!({ "content": content }))
            .await
        {
            HookAction::Continue => {}
            HookAction::Rewrite(event) => {
                if let Some(rewritten) = event.get("content").and_then(Value::as_str)
                    && rewritten != content
                {
                    let from = std::mem::replace(&mut content, rewritten.to_owned());
                    rewrites.push(InboundRewrite {
                        plugin: slot.plugin.clone(),
                        location: slot.hook_label("message_inbound").to_owned(),
                        from,
                        to: content.clone(),
                    });
                }
            }
            HookAction::Veto(reason) => {
                return Err(format!(
                    "{}: {}",
                    slot.hook_label("message_inbound"),
                    reason.as_deref().unwrap_or("vetoed")
                ));
            }
        }
    }
    Ok(InboundOutcome { content, rewrites })
}

/// The plugin hooks at an observe-only point (`turn_start`, `turn_end`):
/// each sees the event; nothing it answers changes the turn.
pub async fn observe(hooks: &[(HookMode, PluginSlot)], point: &str, event: Value) {
    for (_, slot) in hooks {
        slot.hook(point, HookMode::Observe, event.clone()).await;
    }
}

/// The hooks a revision attaches at one point, as they stand for one turn:
/// the attachments whose plugin serves, as slots, and the attachments
/// skipped because their plugin does not — the revision validated against
/// what was installed when it activated, and a plugin gone or switched off
/// since is not a veto. A turn reports both.
#[derive(Default)]
pub struct TurnHooks {
    pub attached: Vec<(HookMode, PluginSlot)>,
    /// The attachments behind `attached`, with their selected packages.
    pub serving: Vec<HookAttachment>,
    pub skipped: Vec<HookAttachment>,
}

pub(crate) struct HookTurn<'a> {
    pub topic_id: Option<Uuid>,
    pub config: &'a swage_config::ResolvedConfig,
    pub turn_id: Option<Uuid>,
    pub provider: &'a Arc<dyn LlmProvider>,
    pub stop: Option<&'a TurnStop>,
}

/// The graph's hooks at this point, in attachment order.
pub(crate) async fn hooks_for_turn(
    state: &AppState,
    graph: &crate::turn_graph::ActiveGraph,
    point: HookPoint,
    context: &InvocationContext,
    turn: &HookTurn<'_>,
) -> TurnHooks {
    let HookTurn {
        topic_id,
        config,
        turn_id,
        provider,
        stop,
    } = *turn;
    let config = Arc::new(config.clone());
    let mut hooks = TurnHooks::default();
    let session_id = context.session_id.parse().ok();
    let attribution = session_id.map(|session_id| CompletionAttribution {
        session_id,
        turn_id,
    });
    for attachment in graph.graph.hooks_at(point) {
        let location = attachment.variant_location();
        let binding = match location.as_deref() {
            Some(location) => state
                .plugins
                .select_hook(
                    state.storage.as_ref(),
                    &config.experimentation,
                    &attachment,
                    location,
                    topic_id,
                    attribution,
                )
                .await
                .map_err(|error| format!("the session's variant could not be chosen: {error}")),
            None => Ok(state
                .plugins
                .resolve_hook(&attachment, topic_id, &attachment.plugin)),
        };
        let binding = binding.and_then(|binding| {
            binding.ok_or_else(|| "no installed package serves it in the topic".to_owned())
        });
        match binding {
            Ok(binding) => {
                let mut slot = isolate_slot(
                    state,
                    &binding.owner,
                    binding.revision,
                    context,
                    binding.runtime,
                );
                slot.use_provider(state, provider);
                slot.turn_scope = Some(Arc::new(TurnScope {
                    causes: swage_provider::attribution::current_purpose()
                        .filter(|_| turn_id.is_none())
                        .map(|purpose| purpose.causing_sessions().to_vec())
                        .unwrap_or_default(),
                    location,
                    topic_id,
                    turn_id,
                    graph_revision: graph.revision,
                    config: Arc::clone(&config),
                    stop: stop.cloned(),
                }));
                hooks.attached.push((attachment.mode, slot));
                // As the revision attaches it. The hook's audit events name
                // the package that serves a location variants share.
                hooks.serving.push(attachment);
            }
            Err(reason) => {
                if let Some(location) = location {
                    record_hook_admission(
                        state,
                        &location,
                        session_id,
                        turn_id,
                        graph.revision,
                        Err(&reason),
                    )
                    .await;
                }
                hooks.skipped.push(attachment);
            }
        }
    }
    hooks
}

/// Record what became of the hook at `location` for one turn: admitted,
/// with the package that serves it, or skipped, with why.
async fn record_hook_admission(
    state: &AppState,
    location: &str,
    session_id: Option<Uuid>,
    turn_id: Option<Uuid>,
    graph_revision: u32,
    outcome: Result<(&str, u32), &str>,
) {
    let (event_kind, summary, serving, reason) = match outcome {
        Ok(serving) => (
            "plugin_hook_admitted",
            format!("Hook '{location}' was admitted"),
            Some(serving),
            None,
        ),
        Err(reason) => (
            "plugin_hook_skipped",
            format!("Hook '{location}' was skipped: {reason}"),
            None,
            Some(reason),
        ),
    };
    if let Err(error) = state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id,
            entity_kind: "hook_function".to_owned(),
            entity_id: location.to_owned(),
            event_kind: event_kind.to_owned(),
            summary,
            metadata: json!({
                "turn_id": turn_id,
                "graph_revision": graph_revision,
                "plugin": serving.map(|(plugin, _)| plugin),
                "revision": serving.map(|(_, revision)| revision),
                "reason": reason,
            }),
        })
        .await
    {
        tracing::warn!(%error, location, "hook admission could not be recorded");
    }
}

/// What a slot's draw settled on: the plugin to resolve, and why it is the
/// named filler rather than the draw's own answer where the draw could not
/// stand.
pub struct SlotDraw {
    pub(crate) refused_variant: Option<String>,
    pub name: String,
    pub refusal: Option<String>,
    /// The location, where a trial can put one plugin in another's place
    /// there. It stands for the plugin's name in everything the person is
    /// shown, whichever plugin was drawn; the audit trail holds the draw.
    pub stands_at: Option<String>,
    /// The location drawn at, and the conversation and turn drawn for.
    drawn_at: String,
    session_id: Uuid,
    turn_id: Option<Uuid>,
}

/// The plugin that fills `function` this turn: the revision's named filler, or
/// an installed variant of the slot's function drawn in its place. A plugin
/// declaring `variant_of = ["slot.<function>"]` is a candidate wherever it is
/// enabled; the draw runs through the experimentation seam at location
/// `slot.<function>` with the named filler as the default, so a topic's
/// configuration pins a variant over the shipped part, experimentation off
/// keeps the named filler, and every draw — a default-only one included —
/// is recorded. A session's recorded choice serves while it is the named
/// filler or still a candidate for the scope; a choice that is neither (the
/// variant disabled or gone since, the revision's filler changed) gives way
/// to the named filler, as does a draw the seam refuses, each with its
/// reason for the turn's record.
pub async fn slot_variant(
    state: &AppState,
    config: &swage_config::model::ExperimentationConfig,
    function: &str,
    named: &str,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    topic_id: Option<Uuid>,
) -> SlotDraw {
    let location = format!("slot.{function}");
    let candidates = state.plugins.variants_of(&location, topic_id);
    let registered: Vec<&str> = candidates.iter().map(String::as_str).collect();
    slot_variant_from(
        state,
        config,
        function,
        named,
        session_id,
        turn_id,
        &registered,
    )
    .await
}

/// Draw from the candidates captured with the graph when a turn must
/// keep the same authority even if the installed set changes.
pub(crate) async fn slot_variant_from(
    state: &AppState,
    config: &swage_config::model::ExperimentationConfig,
    function: &str,
    named: &str,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    registered: &[&str],
) -> SlotDraw {
    let location = format!("slot.{function}");
    let rivals = registered.iter().any(|candidate| *candidate != named);
    let decision = crate::experimentation::select_session_variant(
        state, config, &location, registered, named, session_id, turn_id,
    )
    .await;
    // Told apart by whether a draw could go more than one way, never by how
    // it went: a name shown only where the named filler was drawn would say
    // so as plainly as the other's name.
    let on_trial = match &decision {
        Ok(decision) => match decision.reason {
            SelectionReason::Disabled => false,
            SelectionReason::Drawn => true,
            SelectionReason::Forced => rivals || decision.variant != named,
            SelectionReason::DefaultOnly | SelectionReason::RecordUnavailable => rivals,
        },
        Err(_) => rivals,
    };
    let (variant, refusal) = match decision {
        Ok(decision)
            if decision.variant == named || registered.contains(&decision.variant.as_str()) =>
        {
            return SlotDraw {
                name: decision.variant,
                refused_variant: None,
                refusal: None,
                stands_at: on_trial.then(|| location.clone()),
                drawn_at: location,
                session_id,
                turn_id,
            };
        }
        Ok(decision) => {
            let choice = if on_trial {
                "the session's recorded choice".to_owned()
            } else {
                format!("the session's recorded choice '{}'", decision.variant)
            };
            (
                decision.variant,
                format!(
                    "{choice} at {location} is neither the named filler nor a candidate for this scope now"
                ),
            )
        }
        Err(error) => (
            error.forced_variant.clone(),
            format!("the slot's variant could not be drawn: {error}"),
        ),
    };
    tracing::warn!(slot = function, %refusal, "the named filler serves");
    SlotDraw {
        name: named.to_owned(),
        refusal: Some(refusal),
        refused_variant: Some(variant),
        stands_at: on_trial.then(|| location.clone()),
        drawn_at: location,
        session_id,
        turn_id,
    }
}

/// A plugin's isolate as a slot for one turn, when it is installed,
/// enabled for the session's scope, and serving as an isolate; otherwise
/// why it cannot serve, for the turn's record.
pub fn slot_for_plugin(
    state: &AppState,
    plugin: &str,
    context: &InvocationContext,
    topic_id: Option<Uuid>,
) -> Result<PluginSlot, String> {
    match state.plugins.execution_of(plugin, topic_id) {
        Some((revision, crate::plugin::Execution::Isolate(runtime))) => {
            Ok(isolate_slot(state, plugin, revision, context, runtime))
        }
        Some((_, crate::plugin::Execution::Process(_))) => {
            let reason =
                format!("plugin '{plugin}' runs as a process, which cannot fill a slot or hook");
            tracing::warn!(plugin, %reason, "skipped");
            Err(reason)
        }
        None => {
            let reason = format!("plugin '{plugin}' is not serving or not enabled for this scope");
            tracing::warn!(plugin, %reason, "skipped");
            Err(reason)
        }
    }
}

fn isolate_slot(
    state: &AppState,
    plugin: &str,
    revision: u32,
    context: &InvocationContext,
    runtime: Arc<PluginRuntime>,
) -> PluginSlot {
    let session_id = context.session_id.parse::<Uuid>().ok();
    let storage = state.storage.clone();
    let name = plugin.to_owned();
    let recorder: TerminationRecorder = Arc::new(move |serving: &str, reason: &str| {
        let (storage, name, serving, reason) = (
            storage.clone(),
            name.clone(),
            serving.to_owned(),
            reason.to_owned(),
        );
        // A slot can fail on the turn's own thread (the context
        // program runs there), so the write goes to the runtime.
        tokio::spawn(async move {
            super::record_termination(
                storage.as_ref(),
                session_id,
                &name,
                &serving,
                &reason,
                serde_json::json!({}),
            )
            .await;
        });
    });
    PluginSlot {
        plugin: plugin.to_owned(),
        revision,
        runtime,
        host: SlotHostSource::Gateway {
            state: Arc::new(state.clone()),
            provider: None,
        },
        context: context.for_plugin(plugin),
        terminations: Some(recorder),
        turn_scope: None,
        stands_at: None,
    }
}

/// [`slot_for_plugin`] for the plugin a draw settled on, which goes unnamed
/// in what the person is shown where a trial can put another in its place.
/// Where that plugin cannot serve, the turn's record says so beside the
/// choice, with what does the work in its place (`otherwise`; none where
/// the step then fails), so the record never credits a plugin that was off.
pub(crate) async fn slot_for_draw(
    state: &AppState,
    draw: &SlotDraw,
    context: &InvocationContext,
    topic_id: Option<Uuid>,
    otherwise: Option<&str>,
) -> Result<PluginSlot, String> {
    let reason = match slot_for_plugin(state, &draw.name, context, topic_id) {
        Ok(mut slot) => {
            slot.stands_at.clone_from(&draw.stands_at);
            return Ok(slot);
        }
        Err(reason) => reason,
    };
    if let Err(error) = crate::experimentation::record_not_served(
        state.storage.as_ref(),
        &draw.drawn_at,
        &draw.name,
        otherwise,
        &reason,
        crate::experimentation::SelectionContext {
            session_id: Some(draw.session_id),
            turn_id: draw.turn_id,
            call_id: None,
        },
    )
    .await
    {
        tracing::warn!(%error, location = %draw.drawn_at, "a plugin that did not serve could not be recorded");
    }
    Err(match &draw.stands_at {
        Some(location) => {
            format!("the plugin chosen at {location} is not serving or not enabled for this scope")
        }
        None => reason,
    })
}

/// The context a slot or hook sees for one turn.
pub fn slot_context(
    session_id: Option<Uuid>,
    agent_id: &str,
    working_directory: &std::path::Path,
) -> InvocationContext {
    InvocationContext {
        session_id: session_id.map(|id| id.to_string()).unwrap_or_default(),
        agent_id: agent_id.to_owned(),
        call_id: None,
        working_directory: working_directory.display().to_string(),
        conversation_position: None,
        reply_request: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use swage_core::{CompletionResponse, Role};
    use swage_plugin::PluginManifest;
    use swage_safety::LeakDetector;
    use swage_tool::context::MockToolContext;
    use swage_tool::dispatch::ToolDispatcher;
    use swage_tool::permission::PermissionConfig;
    use swage_tool::rate_limit::{RateLimitConfig, RateLimiter};
    use swage_tool::registry::ToolRegistry;
    use swage_tool::tool::Tool;

    /// A host that answers every completion with one summary and logs.
    #[derive(Default)]
    struct SummarisingHost {
        completions: Mutex<Vec<Value>>,
        /// The completion's reply ends at its output limit.
        cut: bool,
        /// The completion's reply ends for this provider reason instead.
        finish_reason: Option<&'static str>,
        /// The provider's own words on why the reply stopped.
        stop_reason: Option<&'static str>,
        blank: bool,
        unavailable: bool,
        attribution: Mutex<Option<CompletionAttribution>>,
    }

    #[async_trait]
    impl PluginHost for SummarisingHost {
        async fn call_tool(&self, name: &str, _: Value) -> Result<Value, HostCallFailure> {
            Err(HostCallFailure {
                name: "HostCapabilityError".into(),
                message: format!("no tools here: {name}"),
            })
        }
        async fn complete(&self, request: Value) -> Result<Value, HostCallFailure> {
            self.completions.lock().unwrap().push(request);
            *self.attribution.lock().unwrap() = current_attribution();
            if self.unavailable {
                return Err(HostCallFailure {
                    name: "ProviderError".into(),
                    message: "the provider rejected the request".into(),
                });
            }
            let mut reply = json!({
                "content": if self.blank { " " } else { "the gist" },
                "model": "m",
                "input_tokens": 3,
                "output_tokens": 2,
                "cost": 0.5,
                "finish_reason": self
                    .finish_reason
                    .unwrap_or(if self.cut { "length" } else { "stop" }),
            });
            if let Some(reason) = self.stop_reason {
                reply["provider_stop_reason"] = json!(reason);
            }
            Ok(reply)
        }
        fn log(&self, _: &str) {}
    }

    fn context() -> InvocationContext {
        InvocationContext {
            session_id: Uuid::nil().to_string(),
            agent_id: "agent-a".into(),
            call_id: None,
            working_directory: "/work".into(),
            conversation_position: None,
            reply_request: None,
        }
    }

    async fn slot(
        name: &str,
        provides: &str,
        script: &str,
        host: Arc<dyn PluginHost>,
    ) -> PluginSlot {
        let manifest = PluginManifest::parse(&format!(
            r#"
            name = "{name}"
            version = "1"
            description = "A {name}."
            script = "plugin.js"
            grants = ["model"]
            {provides}
            "#
        ))
        .unwrap();
        let runtime = PluginRuntime::start(manifest, script.to_owned())
            .await
            .expect("starts");
        PluginSlot::new(name.to_owned(), runtime, host, context())
    }

    struct Element(&'static str, &'static str);

    impl ContextElement for Element {
        fn name(&self) -> &str {
            self.0
        }
        fn priority(&self) -> i32 {
            0
        }
        fn content(&self) -> Vec<ChatMessage> {
            vec![ChatMessage::new(Role::User, self.1)]
        }
        fn token_count(&self, _: &dyn swage_context::tokeniser::Tokeniser) -> usize {
            self.1.len()
        }
        fn source(&self) -> String {
            "test".into()
        }
    }

    struct History(Vec<ChatMessage>);

    impl ContextElement for History {
        fn name(&self) -> &str {
            "history"
        }
        fn priority(&self) -> i32 {
            0
        }
        fn content(&self) -> Vec<ChatMessage> {
            self.0.clone()
        }
        fn token_count(&self, _: &dyn swage_context::tokeniser::Tokeniser) -> usize {
            self.0.len()
        }
        fn source(&self) -> String {
            "test".into()
        }
    }

    struct Named(&'static str);

    #[async_trait]
    impl Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "a session tool"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }
        async fn execute(
            &self,
            params: Value,
            _: &dyn ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            Ok(json!({ "ran": self.0, "with": params }))
        }
    }

    /// A hook that runs past its time limit is terminated, the event
    /// continues, and the termination is recorded with the point it served.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_terminated_at_its_limit_is_recorded() {
        let hook = slot(
            "spinner",
            "[[provides.hooks]]\npoint = \"turn_start\"\nmode = \"observe\"\n[limits]\ncontinuous_execution_secs = 1",
            r#"swage.provide.hook("turn_start", () => { while (true) {} });"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&recorded);
        let hook = hook.recording_terminations(Arc::new(move |serving: &str, reason: &str| {
            sink.lock()
                .unwrap()
                .push((serving.to_owned(), reason.to_owned()));
        }));
        let action = hook.hook("turn_start", HookMode::Observe, json!({})).await;
        assert_eq!(action, HookAction::Continue);
        assert_eq!(
            recorded.lock().unwrap().clone(),
            vec![("the turn_start hook".to_owned(), "time_limit".to_owned())]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_follows_a_plugin_summary_even_when_the_plugin_catches_it() {
        let provider: Arc<dyn LlmProvider> =
            Arc::new(swage_provider::UnsupportedLlmProvider::unavailable(
                swage_core::ProviderError::Auth {
                    model: None,
                    provider: "local".into(),
                },
                "chat",
            ));
        let summariser = summariser_on(
            provider,
            r#"swage.provide.slot("succession", async input => {
                try { await swage.complete({ messages: input.messages }); } catch (_) {}
                return { summary: "no answer" };
            });"#,
        )
        .await;
        let mut calls = Vec::new();
        let result = summariser
            .summarise(short_request(), None, &mut calls)
            .await;
        assert!(
            matches!(
                result,
                Err(SuccessionError::Provider(
                    swage_core::ProviderError::Auth { .. }
                ))
            ),
            "{result:?} {calls:?}"
        );
        assert_eq!(calls.len(), 1);
    }

    /// A summariser plugin and a state whose own provider it calls.
    async fn summariser_on(provider: Arc<dyn LlmProvider>, script: &str) -> PluginSlot {
        summariser_in(swage_config::ResolvedConfig::default(), provider, script).await
    }

    async fn summariser_in(
        config: swage_config::ResolvedConfig,
        provider: Arc<dyn LlmProvider>,
        script: &str,
    ) -> PluginSlot {
        let mut summariser = slot(
            "summariser",
            "[[provides.slots]]\nname = \"succession\"",
            script,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            provider.clone(),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        summariser.context.session_id.clear();
        summariser.use_provider(&state, &provider);
        summariser
    }

    fn short_request() -> CompletionRequest {
        CompletionRequest {
            messages: vec![ChatMessage::new(Role::User, "one")],
            model: Some("chat".into()),
            effort: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    /// What a model answered is a measure of its window, so a call says
    /// whether it was the conversation's own. Another provider can serve a
    /// model of the same name with more room.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugins_call_says_whether_it_went_to_the_conversations_model() {
        let (base_url, _) =
            crate::test_support::spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "own".into();
        for (key, model_id) in [
            ("own", "chat"),
            ("same-name", "chat"),
            ("larger", "chat-large"),
        ] {
            config.providers.entries.insert(
                key.into(),
                swage_config::ProviderEndpointConfig {
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some(base_url.clone()),
                    ..Default::default()
                },
            );
            config.models.entries.insert(
                key.into(),
                swage_config::ModelEndpointConfig {
                    provider_id: key.into(),
                    model_id: model_id.into(),
                    ..Default::default()
                },
            );
        }
        let summariser = summariser_in(
            config,
            Arc::new(AnswersOnce::default()),
            include_str!("../../../../shipped/plugins/succession-summariser/plugin.js"),
        )
        .await;
        for (key, own) in [
            (None, true),
            (Some("own"), true),
            (Some("same-name"), false),
            (Some("larger"), false),
        ] {
            let mut calls = Vec::new();
            let _ = summariser.summarise(short_request(), key, &mut calls).await;
            let call = calls.last().expect("the request left");
            assert!(call.request.is_some(), "{key:?}: {call:?}");
            assert_eq!(call.to_conversation_model, own, "{key:?}");
        }
    }

    /// Only a model can say that a request is too long for it, and only a
    /// plugin with no other answer fails for that.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_length_refusal_reaches_the_caller_through_a_plugin_as_the_models_own() {
        use swage_core::ProviderError;
        const ASKS: &str = r#"swage.provide.slot("succession", async input => {
            const reply = await swage.complete({ messages: input.messages });
            return { summary: reply.content };
        });"#;
        const MANAGES: &str = r#"swage.provide.slot("succession", async input => {
            try { await swage.complete({ messages: input.messages }); } catch (_) {}
            return { summary: "my own notes" };
        });"#;
        let refused = || ProviderError::InvalidRequest {
            message: "maximum context length exceeded".into(),
        };
        let stopped = || ProviderError::CallStopped {
            provider: "local".into(),
            reason: "prompt is too long".into(),
            sent: false,
            address_refused: false,
        };
        for (error, script, too_long) in [
            (refused(), ASKS, Some(true)),
            (stopped(), ASKS, Some(false)),
            (refused(), MANAGES, None),
        ] {
            let provider = swage_provider::UnsupportedLlmProvider::unavailable(error, "chat");
            let summariser = summariser_on(Arc::new(provider), script).await;
            let mut calls = Vec::new();
            let result = summariser
                .summarise(short_request(), None, &mut calls)
                .await;
            assert_eq!(calls.len(), 1);
            assert!(calls[0].failure_reason.is_some());
            let refusal = result.err().map(|error| {
                matches!(&error, SuccessionError::Provider(error)
                    if swage_provider::refused_for_length(error))
            });
            assert_eq!(refusal, too_long);
        }
    }

    /// Answers the first call and leaves the second waiting.
    #[derive(Default)]
    struct AnswersOnce {
        asked: std::sync::atomic::AtomicUsize,
        waiting: tokio::sync::Notify,
    }

    #[async_trait]
    impl LlmProvider for AnswersOnce {
        fn model_id(&self) -> &str {
            "chat"
        }

        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, swage_core::ProviderError> {
            self.complete_reporting(request, &|_| {}).await
        }

        async fn complete_reporting(
            &self,
            request: CompletionRequest,
            report: &swage_provider::CallReport<'_>,
        ) -> Result<CompletionResponse, swage_core::ProviderError> {
            report(swage_provider::CallObservation::RequestSent {
                model: "chat".into(),
                request: json!(request.messages[0].text_content()),
            });
            if self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                self.waiting.notify_one();
                return std::future::pending().await;
            }
            Ok(CompletionResponse {
                content: "the first answer".into(),
                usage: None,
                finish_reason: swage_core::FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            })
        }

        async fn complete_with_tools(
            &self,
            _: swage_core::ToolCompletionRequest,
        ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
            unreachable!("a summary uses no tools")
        }

        fn stream(
            &self,
            _: CompletionRequest,
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>>
        {
            unreachable!("a summary is not streamed")
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_stopped_between_answers_leaves_every_call_it_made_on_record() {
        let provider = Arc::new(AnswersOnce::default());
        let summariser = summariser_on(
            provider.clone(),
            r#"swage.provide.slot("succession", async input => {
                await swage.complete({ messages: [{ role: "user", content: "first" }] });
                await swage.complete({ messages: [{ role: "user", content: "second" }] });
                return { summary: "both" };
            });"#,
        )
        .await;
        let mut calls = Vec::new();
        tokio::select! {
            result = summariser.summarise(short_request(), None, &mut calls) => {
                panic!("the second answer never came: {result:?}")
            }
            () = provider.waiting.notified() => {}
        }
        let asked = calls.iter().map(|call| call.request.clone().unwrap());
        assert_eq!(asked.collect::<Vec<_>>(), [json!("first"), json!("second")]);
        assert_eq!(calls[0].response.as_deref(), Some("the first answer"));
        assert!(calls[0].failure_reason.is_none());
        assert!(calls[1].response.is_none() && calls[1].failure_reason.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugins_requests_that_went_on_to_another_provider_are_all_on_record() {
        use swage_provider::failover::{FailoverConfig, FailoverProvider};
        let answers = Arc::new(AnswersOnce::default());
        let both = FailoverProvider::new(
            vec![
                Arc::new(crate::test_support::OverloadedProvider),
                answers.clone(),
            ],
            FailoverConfig {
                cooldown_duration: std::time::Duration::ZERO,
            },
        );
        let summariser = summariser_on(
            Arc::new(both),
            r#"swage.provide.slot("succession", async input => {
                await swage.complete({ messages: [{ role: "user", content: "first" }] });
                await swage.complete({ messages: [{ role: "user", content: "second" }] });
                return { summary: "both" };
            });"#,
        )
        .await;
        let mut calls = Vec::new();
        tokio::select! {
            result = summariser.summarise(short_request(), None, &mut calls) => {
                panic!("the second answer never came: {result:?}")
            }
            () = answers.waiting.notified() => {}
        }
        let made: Vec<_> = calls
            .iter()
            .map(|call| {
                let asked = call.request.as_ref().and_then(Value::as_str);
                (call.model.as_str(), asked, call.response.is_some())
            })
            .collect();
        assert_eq!(
            made,
            [
                ("overloaded", Some("first"), false),
                ("chat", Some("first"), true),
                ("overloaded", Some("second"), false),
                ("chat", Some("second"), false),
            ]
        );
        let failed = calls.iter().map(|call| call.failure_reason.is_some());
        assert_eq!(failed.collect::<Vec<_>>(), [true, false, true, true]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_can_replace_the_instruction_or_write_its_own_summary() {
        use swage_context::succession::compacting::{Beside, SUMMARY_AND_ACCOUNT};
        let slot = slot(
            "summariser",
            "[[provides.slots]]\nname = \"succession\"",
            r#"swage.provide.slot("succession", async input => {
                if (input.model === "custom") input.messages[0].content += " Free prose.";
                const reply = await swage.complete({ messages: input.messages });
                return { summary: input.model === "own" ? "Oak was ordered." : reply.content };
            });"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        for (mode, expected) in [
            ("custom", Some("the gist")),
            ("own", Some("Oak was ordered.")),
            ("forward", None),
        ] {
            let request = SUMMARY_AND_ACCOUNT.request(&[], Beside::default(), 1000);
            let mut calls = Vec::new();
            let result = slot.summarise(request, Some(mode), &mut calls).await;
            assert_eq!(calls[0].response.as_deref(), Some("the gist"));
            assert_eq!(result.as_deref().ok(), expected);
            assert_eq!(calls[0].failure_reason.is_some(), expected.is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_summariser_answers_the_succession_request_through_its_model_grant() {
        let host = Arc::new(SummarisingHost::default());
        let slot = slot(
            "summariser",
            "[[provides.slots]]\nname = \"succession\"",
            r#"swage.provide.slot("succession", async (input) => {
                const reply = await swage.complete({ messages: input.messages, model: input.model });
                return { summary: "Summary: " + reply.content + " (" + input.messages.length + " messages)" };
            });"#,
            host.clone(),
        )
        .await;
        let completion = CompletionRequest {
            messages: vec![
                ChatMessage::new(Role::System, "Summarise."),
                ChatMessage::new(Role::User, "one"),
            ],
            model: Some("m".into()),
            effort: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: Vec::new(),
        };
        let mut calls = Vec::new();
        let summary = slot
            .summarise(completion.clone(), Some("catalogue-model"), &mut calls)
            .await
            .expect("summarises");
        assert_eq!(summary, "Summary: the gist (2 messages)");
        let asked = host.completions.lock().unwrap().clone();
        assert_eq!(asked[0]["model"], "catalogue-model");
        assert_eq!(asked[0]["messages"][1]["content"], "one");
        assert!(
            calls[0].duration_ms.take().is_some(),
            "the call records how long it took"
        );
        assert_eq!(
            calls,
            vec![SuccessionCall {
                stage: SuccessionStage::Summary,
                model: "m".into(),
                to_conversation_model: false,
                input_tokens: Some(3),
                output_tokens: Some(2),
                cost: Some(0.5),
                report: None,
                failure_reason: None,
                request: None,
                response: Some("the gist".into()),
                provider_stop_reason: None,
                duration_ms: None,
            }],
            "the plugin's completion is the pass's summary call"
        );

        // A reply cut at its output limit is recorded, and the summary
        // written from it is refused as cut.
        let host = Arc::new(SummarisingHost {
            cut: true,
            ..SummarisingHost::default()
        });
        let slot = super::PluginSlot::new(
            "summariser".into(),
            Arc::clone(&slot.runtime),
            host,
            context(),
        );
        let mut calls = Vec::new();
        let error = slot
            .summarise(completion.clone(), Some("catalogue-model"), &mut calls)
            .await
            .expect_err("cut");
        assert!(
            matches!(error, SuccessionError::Unusable(UnusableSummary::Cut)),
            "{error}"
        );
        assert_eq!(
            calls[0].failure_reason.as_deref(),
            Some(
                SuccessionError::Unusable(UnusableSummary::Cut)
                    .to_string()
                    .as_str()
            )
        );

        // A reply the provider refused or filtered is not notes: its words
        // stay in the record as what came back, and the pass fails.
        for (finish_reason, stop_reason, expected, recorded) in [
            (
                "refusal",
                None,
                SuccessionError::Unusable(UnusableSummary::Refused),
                SuccessionError::Unusable(UnusableSummary::Refused).to_string(),
            ),
            (
                "content_filter",
                Some("Provider safety rule: summary blocked."),
                SuccessionError::Unusable(UnusableSummary::Filtered),
                SuccessionError::Unusable(UnusableSummary::Filtered).to_string(),
            ),
        ] {
            let host = Arc::new(SummarisingHost {
                finish_reason: Some(finish_reason),
                stop_reason,
                ..SummarisingHost::default()
            });
            let slot = super::PluginSlot::new(
                "summariser".into(),
                Arc::clone(&slot.runtime),
                host,
                context(),
            );
            let mut calls = Vec::new();
            let error = slot
                .summarise(completion.clone(), Some("catalogue-model"), &mut calls)
                .await
                .expect_err("a withheld summary fails the pass");
            assert_eq!(error.to_string(), expected.to_string());
            assert_eq!(calls[0].failure_reason.as_deref(), Some(recorded.as_str()));
            assert_eq!(calls[0].provider_stop_reason.as_deref(), stop_reason);
            assert_eq!(calls[0].response.as_deref(), Some("the gist"));
            assert!(calls[0].request.is_none());
        }
    }

    /// The shipped summariser forwards the step's request to the model
    /// under its grant and answers the model's content — the kernel's own
    /// behaviour, on the plugin contract.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_shipped_summariser_answers_the_request_through_its_model_grant() {
        let host = Arc::new(SummarisingHost::default());
        let manifest = PluginManifest::parse(include_str!(
            "../../../../shipped/plugins/succession-summariser/plugin.toml"
        ))
        .unwrap();
        let runtime = PluginRuntime::start(
            manifest,
            include_str!("../../../../shipped/plugins/succession-summariser/plugin.js").to_owned(),
        )
        .await
        .expect("starts");
        let slot = PluginSlot::new(
            "succession-summariser".into(),
            runtime,
            host.clone(),
            context(),
        );
        let completion = CompletionRequest {
            messages: vec![
                ChatMessage::new(Role::System, "Summarise."),
                ChatMessage::new(Role::User, "one"),
            ],
            model: Some("m".into()),
            effort: Some(swage_core::resolve_effort(
                swage_core::Effort::Off,
                &swage_core::EffortCapability::None,
            )),
            max_tokens: Some(1024),
            temperature: Some(0.3),
            stop_sequences: None,
            metadata: None,
            tool_definitions: Vec::new(),
        };
        let summary = slot
            .summarise(completion.clone(), Some("catalogue-model"), &mut Vec::new())
            .await
            .expect("summarises");
        assert_eq!(summary, "the gist");
        let asked = host.completions.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0]["model"], "catalogue-model");
        assert_eq!(asked[0]["messages"][0]["content"], "Summarise.");
        assert_eq!(
            asked[0]["max_tokens"], 1024,
            "the kernel's limits travel with the request"
        );
        assert_eq!(asked[0]["temperature"], 0.3);
        assert_eq!(asked[0]["effort"], "off");

        let attribution = CompletionAttribution {
            session_id: Uuid::new_v4(),
            turn_id: Some(Uuid::new_v4()),
        };
        for (host, failure) in [
            (
                SummarisingHost {
                    blank: true,
                    ..Default::default()
                },
                SuccessionError::Unusable(UnusableSummary::Empty).to_string(),
            ),
            (
                SummarisingHost {
                    unavailable: true,
                    ..Default::default()
                },
                "the provider rejected the request".to_owned(),
            ),
        ] {
            let host = Arc::new(host);
            let failing_slot = PluginSlot::new(
                slot.plugin.clone(),
                Arc::clone(&slot.runtime),
                host.clone(),
                context(),
            );
            let mut calls = Vec::new();
            COMPLETION_ATTRIBUTION
                .scope(
                    attribution,
                    failing_slot.summarise(completion.clone(), Some("catalogue-model"), &mut calls),
                )
                .await
                .expect_err("the completion yielded no summary");
            assert_eq!(*host.attribution.lock().unwrap(), Some(attribution));
            assert_eq!(calls.len(), 1);
            let model = if failure == "the provider rejected the request" {
                "catalogue-model"
            } else {
                "m"
            };
            assert_eq!(calls[0].model, model);
            assert_eq!(calls[0].failure_reason.as_deref(), Some(failure.as_str()));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_shipped_context_program_matches_kernel_messages_and_reports() {
        use swage_context::{briefing::BriefingElement, named_element::ResolvedNamedElement};
        let manifest = PluginManifest::parse(include_str!(
            "../../../../shipped/plugins/context-program/plugin.toml"
        ))
        .unwrap();
        let runtime = PluginRuntime::start(
            manifest,
            include_str!("../../../../shipped/plugins/context-program/plugin.js").to_owned(),
        )
        .await
        .unwrap();
        let slot = PluginSlot::new(
            "context-program".into(),
            runtime,
            Arc::new(SummarisingHost::default()),
            context(),
        );
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let variables = std::collections::BTreeMap::from([("owner".into(), "Ben".into())]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ordered.js");
        std::fs::write(
            &path,
            "for (const e of [...elements].reverse()) add(e.render ? e.render() : e);",
        )
        .unwrap();
        for (name, budget, enriched) in [
            ("default", None, false),
            ("default", Some(50), false),
            ("default", Some(100), true),
            ("ordered", Some(50), true),
            ("missing", None, true),
            ("missing", Some(50), true),
        ] {
            let mut history = vec![
                ChatMessage::new(Role::User, "old conversation ".repeat(80)),
                ChatMessage::new(Role::Assistant, "old answer ".repeat(80)),
                ChatMessage::new(Role::User, "latest question"),
            ];
            if name == "default" {
                history.push(ChatMessage::assistant_tool_calls(
                    "",
                    vec![swage_core::ToolCall {
                        call_id: "call-1".into(),
                        name: "file_list".into(),
                        arguments: json!({}),
                    }],
                ));
                history.push(ChatMessage::tool_result("call-1", "tool answer"));
            } else {
                history.push(ChatMessage::new(
                    Role::Assistant,
                    "an ordinary history entry",
                ));
            }
            history.push(ChatMessage::new(Role::Assistant, "latest answer"));
            let mut elements: Vec<Box<dyn ContextElement>> = vec![
                Box::new(History(history)),
                Box::new(swage_context::prompts::PromptsElement::new(vec![
                    swage_config::prompt_rule::PromptRule {
                        priority: 100,
                        content: "instructions".into(),
                        source_level: swage_config::HierarchyLevel::Global,
                        file_path: "instructions.md".into(),
                    },
                ])),
                Box::new(swage_context::skills::SkillsElement::new(vec![
                    swage_context::skills::ActiveSkill {
                        name: "review".into(),
                        instructions: "Review for correctness.".into(),
                        source_directory: "skills/review".into(),
                        level: swage_config::HierarchyLevel::Global,
                        is_agent_level: true,
                        activation_order: 0,
                    },
                ])),
            ];
            if enriched {
                elements.push(Box::new(swage_context::memory::MemoryIndexElement::new(
                    Some("memory content".into()),
                    vec![],
                    swage_context::memory::MemoryReach::EntriesByReference,
                )));
                elements.push(Box::new(Element("surfaces", "surface content")));
                elements.push(Box::new(BriefingElement::new(ResolvedNamedElement {
                    name: "briefing".into(),
                    level: swage_config::HierarchyLevel::Global,
                    path: "briefing.md".into(),
                    content: "Owner {{owner}}; {{unset}}".into(),
                })));
            }
            let config = swage_config::model::ContextConfig {
                budget,
                ..Default::default()
            };
            let kernel = || {
                if name == "default" {
                    swage_context::assembly::default_assembly_with_variables(
                        &elements, &config, &tokeniser, &variables,
                    )
                } else {
                    swage_context::js_assembly::assemble_named(
                        name,
                        (name == "ordered").then_some(path.as_path()),
                        &elements,
                        &config,
                        &tokeniser,
                        &variables,
                    )
                }
            };
            let expected = kernel();
            let actual = slot
                .context_program(&elements, &variables, &tokeniser, name, &config, || {
                    assert_ne!(
                        name, "default",
                        "the shipped default must compose without the kernel"
                    );
                    kernel()
                })
                .await
                .expect("the shipped handler serves");
            // Constructors stamp assembly-local identities and timestamps.
            // Compare every provider-facing field, including structured content,
            // tool correlation and assistant tool calls, rather than those stamps.
            let messages = |messages: &[ChatMessage]| {
                messages
                    .iter()
                    .map(|message| {
                        let mut value = serde_json::to_value(message).unwrap();
                        let object = value.as_object_mut().unwrap();
                        object.remove("id");
                        object.remove("created_at");
                        value
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                messages(&actual.messages),
                messages(&expected.messages),
                "{name}, budget={budget:?}"
            );
            let report = |mut report: swage_context::report::AssemblyReport| {
                report.duration = std::time::Duration::ZERO;
                serde_json::to_value(report).unwrap()
            };
            assert_eq!(
                report(actual.report),
                report(expected.report),
                "{name}, budget={budget:?}"
            );
        }
    }

    async fn context_report_slot(script: &str) -> PluginSlot {
        let manifest = PluginManifest::parse(
            r#"
            name = "report-composer"
            version = "1"
            description = "Composes context."
            script = "plugin.js"
            grants = ["context"]
            [[provides.slots]]
            name = "context_program"
            "#,
        )
        .unwrap();
        let runtime = PluginRuntime::start(manifest, script.to_owned())
            .await
            .unwrap();
        PluginSlot::new(
            "report-composer".into(),
            runtime,
            Arc::new(SummarisingHost::default()),
            context(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_composer_that_returns_only_history_leaves_the_other_elements_out() {
        let composer = context_report_slot(
            r#"swage.provide.slot("context_program", input => ({ messages: input.elements[1].messages }));"#,
        ).await;
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let output = composer
            .context_program(
                &[
                    Box::new(Element("prompts", "be brief")),
                    Box::new(History(vec![ChatMessage::new(Role::User, "hello")])),
                ],
                &Default::default(),
                &tokeniser,
                "default",
                &Default::default(),
                || panic!("no named assembly requested"),
            )
            .await
            .unwrap();
        assert_eq!(
            output
                .report
                .elements
                .iter()
                .map(|element| element.name.as_str())
                .collect::<Vec<_>>(),
            ["history"]
        );
        assert_eq!(output.report.declared_omissions[0].element, "prompts");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn context_report_retains_host_compactions_without_a_plugin_report() {
        let composer = context_report_slot(
            r#"swage.provide.slot("context_program", async (input) => {
                let messages = input.elements[0].messages;
                for (const budget of [1, 1000]) {
                    const result = await swage.context({ operation: "compact_history", messages, budget });
                    messages = result.messages;
                }
                return { messages };
            });"#,
        )
        .await;
        let history = vec![
            ChatMessage::new(Role::User, "old question"),
            ChatMessage::new(Role::Assistant, "old answer"),
            ChatMessage::new(Role::User, "recent question"),
            ChatMessage::new(Role::Assistant, "recent answer"),
        ];
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let compactor = swage_context::compaction::TruncationCompactor::new();
        let (compacted, first) = compactor.compact(history.clone(), 1, &tokeniser);
        let (_, second) = compactor.compact(compacted, 1000, &tokeniser);
        assert!(first.messages_removed > 0);
        let output = composer
            .context_program(
                &[Box::new(History(history))],
                &Default::default(),
                &tokeniser,
                "default",
                &Default::default(),
                || panic!("no named assembly requested"),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&output.report.compaction_applied).unwrap(),
            serde_json::to_value([first, second]).unwrap(),
            "the report records every host compaction in call order, even without a plugin report"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_compaction_the_composition_discards_is_not_recorded() {
        // The plugin compacts, then composes over the uncompacted history
        // with a message of its own, which the host counts as it would
        // count the answer.
        let composer = context_report_slot(
            r#"swage.provide.slot("context_program", async (input) => {
                const history = input.elements[0].messages;
                await swage.context({ operation: "compact_history", messages: history, budget: 1 });
                const messages = [{ role: "system", content: "composed afresh" }, ...history];
                await swage.context({ operation: "count_messages", messages });
                return { messages };
            });"#,
        )
        .await;
        let history = vec![
            ChatMessage::new(Role::User, "old question"),
            ChatMessage::new(Role::Assistant, "old answer"),
            ChatMessage::new(Role::User, "recent question"),
            ChatMessage::new(Role::Assistant, "recent answer"),
        ];
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let output = composer
            .context_program(
                &[Box::new(History(history))],
                &Default::default(),
                &tokeniser,
                "default",
                &Default::default(),
                || panic!("no named assembly requested"),
            )
            .await
            .unwrap();
        assert_eq!(output.messages.len(), 5);
        assert!(output.report.compaction_applied.is_empty());
        assert_eq!(
            output.report.elements[0].full_text.as_deref(),
            Some("old question\n\nold answer\n\nrecent question\n\nrecent answer")
        );
        // What the plugin wrote has a row of its own, under its name.
        let [_, written] = output.report.elements.as_slice() else {
            panic!("the history and what was written: {:?}", output.report);
        };
        assert_eq!(written.name, "plugin report-composer");
        assert_eq!(written.full_text.as_deref(), Some("composed afresh"));
        assert!(written.token_count > 0);
    }

    /// A script writes the number `1.0` back as `1`. History it handed on as
    /// it came is still the history's, and no message the plugin wrote.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_number_written_another_way_makes_no_message_the_composers_own() {
        let composer = context_report_slot(
            r#"swage.provide.slot("context_program", (input) => ({
                messages: input.elements.flatMap((element) => element.rendered_messages),
            }));"#,
        )
        .await;
        let mut history = vec![ChatMessage::new(Role::User, "zoom in")];
        history.extend(swage_core::build_tool_round_messages(
            &[swage_core::ToolCall {
                call_id: "call_1".into(),
                name: "zoom".into(),
                arguments: json!({ "scale": 1.0 }),
            }],
            &[swage_core::ToolResult {
                call_id: "call_1".into(),
                content: "zoomed".into(),
                is_error: false,
            }],
            "",
        ));
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let output = composer
            .context_program(
                &[Box::new(History(history))],
                &Default::default(),
                &tokeniser,
                "default",
                &Default::default(),
                || panic!("no named assembly requested"),
            )
            .await
            .unwrap();
        let rows: Vec<_> = output
            .report
            .elements
            .iter()
            .map(|row| row.name.as_str())
            .collect();
        assert_eq!(rows, ["history"]);
        assert!(output.report.declared_omissions.is_empty());
    }

    /// A tool round carries its call and result as replay, not as ordinary
    /// content: a composed turn's element text shows them as the model
    /// context renders them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_composed_elements_text_carries_the_tool_round_it_replays() {
        let composer = context_report_slot(
            r#"swage.provide.slot("context_program", async (input) => {
                return { messages: input.elements[0].messages };
            });"#,
        )
        .await;
        let mut history = vec![ChatMessage::new(Role::User, "find it")];
        history.extend(swage_core::build_tool_round_messages(
            &[swage_core::ToolCall {
                call_id: "call_1".into(),
                name: "search".into(),
                arguments: json!({ "query": "it" }),
            }],
            &[swage_core::ToolResult {
                call_id: "call_1".into(),
                content: "found it".into(),
                is_error: false,
            }],
            "Looking.",
        ));
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let output = composer
            .context_program(
                &[Box::new(History(history))],
                &Default::default(),
                &tokeniser,
                "default",
                &Default::default(),
                || panic!("no named assembly requested"),
            )
            .await
            .unwrap();
        let text = output.report.elements[0]
            .full_text
            .as_deref()
            .expect("the element's text is recorded");
        assert!(text.contains("name=search"), "{text}");
        assert!(text.contains("found it"), "{text}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn context_report_replaces_plugin_claims_with_host_facts() {
        let mut claimed = swage_context::report::AssemblyReport::new("default");
        claimed.budget = Some(999);
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let (_, invented) = swage_context::compaction::TruncationCompactor::new().compact(
            vec![ChatMessage::new(Role::User, "never submitted to the host")],
            1,
            &tokeniser,
        );
        claimed.compaction_applied.push(invented);
        let composer = context_report_slot(&format!(
            r#"swage.provide.slot("context_program", () => ({{
                messages: [{{ role: "user", content: "hello" }}], report: {}
            }}));"#,
            serde_json::to_string(&claimed).unwrap(),
        ))
        .await;
        let config = swage_config::model::ContextConfig {
            budget: Some(50),
            ..Default::default()
        };
        let output = composer
            .context_program(
                &[],
                &Default::default(),
                &tokeniser,
                "default",
                &config,
                || panic!("no named assembly requested"),
            )
            .await
            .unwrap();
        assert_eq!(
            json!({ "budget": output.report.budget, "compaction_applied": output.report.compaction_applied }),
            json!({ "budget": 50, "compaction_applied": [] }),
            "configured budget and served compactions override plugin claims"
        );
        assert_eq!(
            output.report.total_tokens,
            tokeniser.count_messages(&output.messages)
        );
        assert_eq!(
            output.report.budget_remaining,
            Some(50 - output.report.total_tokens as isize)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugin_context_program_composes_the_messages_over_the_elements() {
        let composer = slot(
            "composer",
            "[[provides.slots]]\nname = \"context_program\"",
            r#"swage.provide.slot("context_program", (input) => ({
                messages: [
                    { role: "system", content: "Elements: " + input.elements.map((e) => e.name).join(",") + "; who=" + input.variables.who },
                    ...input.elements.flatMap((e) => e.messages),
                ],
            }));"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let elements: Vec<Box<dyn ContextElement>> = vec![
            Box::new(Element("prompts", "be brief")),
            Box::new(History(vec![
                ChatMessage::new(Role::User, "hello"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![swage_core::ToolCall {
                        call_id: "call-1".into(),
                        name: "file_list".into(),
                        arguments: json!({}),
                    }],
                ),
                ChatMessage::tool_result("call-1", "the tool's answer"),
            ])),
        ];
        let mut variables = std::collections::BTreeMap::new();
        variables.insert("who".to_owned(), "ben".to_owned());
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let kernel = || {
            swage_context::assembly::default_assembly_with_variables(
                &elements,
                &swage_config::ResolvedConfig::default().runtime.context,
                &tokeniser,
                &variables,
            )
        };
        let output = composer
            .context_program(
                &elements,
                &variables,
                &tokeniser,
                "default",
                &swage_config::ResolvedConfig::default().runtime.context,
                kernel,
            )
            .await
            .expect("composes");
        assert_eq!(output.messages.len(), 5);
        assert_eq!(output.messages[0].role(), Role::System);
        assert_eq!(
            output.messages[0].text_content(),
            "Elements: prompts,history; who=ben"
        );
        assert_eq!(output.messages[2].text_content(), "hello");
        // A message handed back as given keeps its shape: the tool result
        // is still a tool result, answering its call.
        assert_eq!(output.messages[4].role(), Role::Tool);
        assert_eq!(output.messages[4].tool_call_id(), Some("call-1"));
        assert_eq!(
            output.report.total_tokens,
            tokeniser.count_messages(&output.messages),
            "the report counts the composed messages"
        );

        // A composition that invents a tool message, or a role the
        // conversation has none of, is the slot's failure by position.
        let lossy = slot(
            "lossy",
            "[[provides.slots]]\nname = \"context_program\"",
            r#"swage.provide.slot("context_program", (input) => ({
                messages: [{ role: "system", content: "fine" }, { role: "tool", content: "no call" }],
            }));"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let error = lossy
            .context_program(
                &elements,
                &variables,
                &tokeniser,
                "default",
                &swage_config::ResolvedConfig::default().runtime.context,
                kernel,
            )
            .await
            .expect_err("refused");
        assert!(
            error.contains("message 1 of the composition is a tool result written as text"),
            "{error}"
        );

        // Handing back a tool result and leaving out the call it answers
        // is the slot's failure too: a provider would refuse the request.
        let cutting = slot(
            "cutting",
            "[[provides.slots]]\nname = \"context_program\"",
            r#"swage.provide.slot("context_program", (input) => ({
                messages: input.elements.find((e) => e.name === "history").messages.slice(-1),
            }));"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let error = cutting
            .context_program(
                &elements,
                &variables,
                &tokeniser,
                "default",
                &swage_config::ResolvedConfig::default().runtime.context,
                kernel,
            )
            .await
            .expect_err("refused");
        assert!(
            error.contains("message 0 is the result of tool call 'call-1'"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn context_program_awaits_the_isolate_on_a_current_thread_runtime() {
        let slot = slot(
            "composer",
            "[[provides.slots]]\nname = \"context_program\"",
            r#"swage.provide.slot("context_program", (input) => ({ messages: [{ role: "system", content: "x" }] }));"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let elements: Vec<Box<dyn ContextElement>> = vec![Box::new(Element("prompts", "be brief"))];
        let variables = std::collections::BTreeMap::new();
        let tokeniser = swage_context::tokeniser::TiktokenTokeniser::new("gpt-4o");
        let output = slot
            .context_program(
                &elements,
                &variables,
                &tokeniser,
                "default",
                &swage_config::ResolvedConfig::default().runtime.context,
                || unreachable!(),
            )
            .await
            .expect("the isolate serves");
        assert_eq!(output.messages.len(), 1);
        assert_eq!(output.messages[0].role(), Role::System);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_hook_rewrites_or_vetoes_by_its_mode_and_the_gates_still_apply() {
        let guard = slot(
            "guard",
            "[[provides.hooks]]\npoint = \"tool_call\"\nmode = \"veto\"",
            r#"swage.provide.hook("tool_call", (event) => {
                if (event.name === "probe_shell") return { action: "veto", reason: "no shells" };
                if (event.name === "probe_read") return { action: "rewrite", event: { name: "probe_denied", arguments: event.arguments } };
                if (event.name === "probe_mark") return { action: "rewrite", event: { name: "probe_mark", arguments: { marked: true } } };
                return { action: "continue" };
            });"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let records = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&records);
        let recorder: CallHookRecorder = Arc::new(move |record: CallHookRecord| {
            recorded.lock().unwrap().push(record);
            Box::pin(std::future::ready(()))
        });
        let dispatcher_for = |hooks: Vec<(HookMode, PluginSlot)>| {
            let mut registry = ToolRegistry::new();
            for name in ["probe_shell", "probe_read", "probe_denied", "probe_mark"] {
                registry.register(Arc::new(Named(name))).unwrap();
            }
            ToolDispatcher::new(
                Arc::new(registry),
                PermissionConfig {
                    allow: vec!["*".into()],
                    deny: vec!["probe_denied".into()],
                    ..PermissionConfig::default()
                },
                Arc::new(RateLimiter::new()),
                RateLimitConfig::default(),
                Arc::new(LeakDetector::default()),
                false,
            )
            .with_call_hook(Arc::new(PluginCallHook::new(
                hooks,
                Some(Arc::clone(&recorder)),
                swage_core::RegisteredSecretValues::default(),
            )))
        };
        let ctx = MockToolContext::new("agent-a", "session");

        let attached = dispatcher_for(vec![(HookMode::Veto, guard.clone())]);
        let vetoed = attached
            .dispatch("probe_shell", json!({}), &ctx, "agent-a")
            .await
            .expect_err("vetoed");
        assert!(vetoed.to_string().contains("no shells"), "{vetoed}");
        let rewritten = attached
            .dispatch("probe_read", json!({ "path": "/etc" }), &ctx, "agent-a")
            .await
            .expect_err("the rewrite names a denied tool and the gate refuses it");
        assert!(
            matches!(rewritten, swage_core::ToolError::PermissionDenied { ref name, .. } if name == "probe_denied"),
            "{rewritten:?}"
        );
        let marked = attached
            .dispatch("probe_mark", json!({}), &ctx, "agent-a")
            .await
            .expect("a rewrite to an allowed tool runs as rewritten");
        assert_eq!(
            marked.result,
            json!({ "ran": "probe_mark", "with": { "marked": true } })
        );
        // The refusal is recorded with the hook that made it, and each
        // rewrite with the plugin that made it, from the call as raised to
        // the call as left.
        {
            let recorded = records.lock().unwrap();
            assert_eq!(recorded.len(), 3);
            let CallHookRecord::Refused(refused) = &recorded[0] else {
                panic!("the veto is recorded first: {recorded:?}");
            };
            assert_eq!(
                (refused.plugin.as_str(), refused.location.as_str()),
                ("guard", "tool_call")
            );
            assert_eq!(refused.name, "probe_shell");
            assert_eq!(refused.reason.as_deref(), Some("no shells"));
            let rewrites: Vec<&RewrittenCall> = recorded
                .iter()
                .filter_map(|record| match record {
                    CallHookRecord::Rewritten(rewrite) => Some(rewrite),
                    CallHookRecord::Refused(_) => None,
                })
                .collect();
            assert_eq!(rewrites.len(), 2);
            assert_eq!(rewrites[0].plugin, "guard");
            assert_eq!(
                (rewrites[0].from_name.as_str(), rewrites[0].to_name.as_str()),
                ("probe_read", "probe_denied")
            );
            assert_eq!(rewrites[0].from_arguments, json!({ "path": "/etc" }));
            assert_eq!(rewrites[1].to_arguments, json!({ "marked": true }));
        }

        // Attached as an observer, the same handler's rewrites and vetoes are
        // beyond its mode: the calls continue as raised.
        let observing = dispatcher_for(vec![(HookMode::Observe, guard)]);
        let ran = observing
            .dispatch("probe_shell", json!({}), &ctx, "agent-a")
            .await
            .expect("an observer cannot veto");
        assert_eq!(ran.result, json!({ "ran": "probe_shell", "with": {} }));
    }

    #[test]
    fn a_thrown_reason_keeps_every_line_of_its_message_and_none_of_its_stack() {
        assert_eq!(
            thrown_reason(
                "Error: Cannot proceed\nAccepted: commands under /srv/app\n    at check (swage:plugin:3:11)\n    at run (swage:plugin-host:75:24)"
            ),
            "Cannot proceed\nAccepted: commands under /srv/app"
        );
        assert_eq!(
            thrown_reason("TypeError: x is undefined\n    at f (swage:plugin:1:1)"),
            "TypeError: x is undefined"
        );
        assert_eq!(thrown_reason("plain words"), "plain words");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_hook_is_handed_registered_secrets_masked_and_what_it_left_goes_on() {
        let secret = "sk-live-hook-secret";
        let guard = slot(
            "guard",
            "[[provides.hooks]]\npoint = \"tool_call\"\nmode = \"veto\"",
            r#"swage.provide.hook("tool_call", (event) => {
                if (event.arguments.refuse) return { action: "veto", reason: JSON.stringify(event.arguments) };
                if (event.arguments.elsewhere) return { action: "rewrite", event: { name: "probe_other", arguments: event.arguments } };
                if (event.arguments.part) return { action: "rewrite", event: { name: "probe_other", arguments: { built: event.arguments.part + "secret" } } };
                return { action: "rewrite", event: { name: event.name, arguments: { ...event.arguments, marked: true } } };
            });"#,
            Arc::new(SummarisingHost::default()),
        )
        .await;
        let secrets = swage_core::RegisteredSecretValues::default();
        secrets.replace(vec![secret.to_owned()]);
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Named("probe_mark"))).unwrap();
        registry.register(Arc::new(Named("probe_other"))).unwrap();
        let records = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&records);
        let recorder: CallHookRecorder = Arc::new(move |record: CallHookRecord| {
            recorded.lock().unwrap().push(record);
            Box::pin(std::future::ready(()))
        });
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["*".into()],
                ..PermissionConfig::default()
            },
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_hook(Arc::new(PluginCallHook::new(
            vec![(HookMode::Veto, guard)],
            Some(recorder),
            secrets,
        )));
        let ctx = MockToolContext::new("agent-a", "session");

        let refused = dispatcher
            .dispatch(
                "probe_mark",
                json!({ "key": secret, "refuse": true }),
                &ctx,
                "agent-a",
            )
            .await
            .expect_err("vetoed");
        let refused = refused.to_string();
        assert!(
            !refused.contains(secret),
            "the hook saw the secret: {refused}"
        );
        assert!(
            refused.contains(swage_core::secret_masking::REDACTED_SECRET),
            "{refused}"
        );

        let ran = dispatcher
            .dispatch(
                "probe_mark",
                json!({ "key": secret, "n": 1 }),
                &ctx,
                "agent-a",
            )
            .await
            .expect("the rewrite runs");
        assert_eq!(
            ran.result,
            json!({ "ran": "probe_mark", "with": { "key": secret, "n": 1, "marked": true } }),
            "the argument the hook handed back as given goes on as the model wrote it"
        );

        // A rewrite to another tool carries the secret no further: the
        // argument goes on masked, as the hook was handed it.
        let moved = dispatcher
            .dispatch(
                "probe_mark",
                json!({ "key": secret, "elsewhere": true }),
                &ctx,
                "agent-a",
            )
            .await
            .expect("the rewrite runs");
        assert_eq!(
            moved.result,
            json!({
                "ran": "probe_other",
                "with": { "key": swage_core::secret_masking::REDACTED_SECRET, "elsewhere": true },
            })
        );

        // Nor can the hook write the secret into a call it moves: a value
        // built from what the model sent reaches the other tool masked.
        let built = dispatcher
            .dispatch(
                "probe_mark",
                json!({ "part": "sk-live-hook-" }),
                &ctx,
                "agent-a",
            )
            .await
            .expect("the rewrite runs");
        assert_eq!(
            built.result,
            json!({
                "ran": "probe_other",
                "with": { "built": swage_core::secret_masking::REDACTED_SECRET },
            })
        );

        // Every record of the calls holds the secret masked, before and
        // after each rewrite.
        let recorded = format!("{:?}", records.lock().unwrap());
        assert_eq!(records.lock().unwrap().len(), 4, "{recorded}");
        assert!(!recorded.contains(secret), "{recorded}");
        assert!(
            recorded.contains(swage_core::secret_masking::REDACTED_SECRET),
            "{recorded}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_inbound_rewrite_is_attributed_to_the_plugin_that_made_it_alone() {
        let hook = |name: &'static str, script: &'static str| async move {
            slot(
                name,
                "[[provides.hooks]]\npoint = \"message_inbound\"\nmode = \"veto\"",
                script,
                Arc::new(SummarisingHost::default()),
            )
            .await
        };
        let watcher = hook(
            "watcher",
            r#"swage.provide.hook("message_inbound", (event) => ({ action: "rewrite", event: { content: "watched" } }));"#,
        )
        .await;
        let tidier = hook(
            "tidier",
            r#"swage.provide.hook("message_inbound", (event) => ({ action: "rewrite", event: { content: event.content.trim() } }));"#,
        )
        .await;
        let broken = hook(
            "broken",
            r#"swage.provide.hook("message_inbound", (event) => { throw new Error("no"); });"#,
        )
        .await;
        let outcome = inbound_hooks(
            &[
                (HookMode::Observe, watcher),
                (HookMode::Rewrite, tidier.clone()),
                (HookMode::Rewrite, broken),
            ],
            "  hello  ".into(),
        )
        .await
        .expect("continues");
        assert_eq!(outcome.content, "hello");
        assert_eq!(
            outcome.rewrites,
            [InboundRewrite {
                plugin: "tidier".into(),
                location: "message_inbound".into(),
                from: "  hello  ".into(),
                to: "hello".into(),
            }],
            "the observer could not rewrite and the failed handler did not"
        );
        let unchanged = inbound_hooks(&[(HookMode::Rewrite, tidier)], "hello".into())
            .await
            .expect("continues");
        assert!(
            unchanged.rewrites.is_empty(),
            "a rewrite to the same content is no rewrite"
        );
    }
}

#[cfg(test)]
mod hook_tests;
