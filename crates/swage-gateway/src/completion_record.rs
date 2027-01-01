//! Every completion the gateway asks a provider for, as an event of the
//! local audit record.
//!
//! The gateway builds every completion provider in one place
//! (`startup::create_provider`), and wraps each model's adapter in
//! [`RecordingProvider`] beneath its retry, so every attempt sent is
//! recorded under the model that served it. Each call through it,
//! streamed or not, becomes one `completion` event once it ends: the model,
//! the output limit asked for, why generation stopped (a response cut off at
//! its length limit included), the tokens and cost reported, and what came
//! back — text, reasoning and the tool calls asked for — or the error that
//! ended it, with the request it sent: the one its adapter built, or the
//! one an adapter that prepares its body as it sends, or a wrapper that
//! replaced the body, stated. A call whose request never left records
//! none, and says so: one whose endpoint was not reached, or that its
//! caller gave up while it was held or its connection opened. A request the
//! endpoint refused and the adapter corrected and sent again is two calls,
//! each with its own request, usage and ending. Recorded text is masked of
//! every registered secret value before it is written. A completion that does not
//! stream comes back naming the model that served it, so a caller behind a
//! chain of several providers can tell which one answered.
//!
//! A completion made inside a turn names the turn's session and the turn, read
//! from the attribution set by the gateway during context preparation and
//! by the agent during execution (`swage_provider::attribution`). A call
//! outside a session is filed under its first causing session, if any.
//! Each other cause points directly to that completion, even when the
//! call leads to no further work. Each record says what its call was for,
//! as whoever asked for it named it
//! (`swage_provider::attribution::made_for`), and says nothing of it where
//! nobody did. Beside each event, in the same write, goes what a list of
//! model calls shows of its call (`swage_storage::NewModelCall`), so that
//! a session's calls and those of the work it set going are read back
//! together without what each was sent ([`crate::model_calls`]). The
//! record is reconstructive: a failed write is logged and never fails the
//! completion.
//!
//! Each call's record also says how much of its input the provider's prompt
//! cache served and wrote, and how the call fared with the cache it could
//! expect from the earlier requests of its conversation
//! ([`crate::prompt_cache`]); the same account is kept beside the event, in
//! the same write, in the record of prompt-cache use by provider and model.
//!
//! A request carrying reasoning a step supplied, sent to a model that does
//! not accept supplied reasoning, also leaves a `supplied_reasoning_left_out`
//! event beside its completion: whatever put the reasoning there — a step
//! around the model call or the context program, or the program itself —
//! the adapter left it out, and the event says which messages carried it
//! and why the model serving the request does not take it.

#[cfg(test)]
mod corrected_request_tests;
#[cfg(test)]
mod departure_tests;
pub(crate) mod turn_cost;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use async_trait::async_trait;
use futures::Stream;
use serde_json::{Value, json};
use uuid::Uuid;

use chrono::{DateTime, Utc};
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, EffortCapability, FinishReason,
    ProviderAttemptDestination, ProviderError, StreamChunk, TokenUsage, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_provider::attribution::{
    CompletionAttribution, MadeFor, current_attribution, current_purpose,
};
use swage_provider::live_work::LiveWork;
use swage_provider::{CallObservation, CallReport, LlmProvider};
use swage_storage::model::NewAuditEvent;
use swage_storage::store::Storage;
use swage_storage::{NewModelCall, PromptCacheObservation};

use crate::prompt_cache::{CacheScope, CallToJudge, Judgement, RequestOpening};
use crate::provider_standing::ProviderStanding;
use crate::secret::SecretManager;
use crate::settings::model_check::PendingChecks;

/// Wraps a provider so that every completion made through it is recorded.
pub struct RecordingProvider {
    provider_id: Option<String>,
    feedback: Feedback,
    inner: Arc<dyn LlmProvider>,
    recorder: CompletionRecorder,
    refused_reasoning: Option<RefusedReasoning>,
}

/// One adapter's view of the account it sends with. Give the caller,
/// the other participants and Settings the same judgement of a reply.
#[derive(Clone, Default)]
struct Feedback {
    checks: Option<PendingChecks>,
    standing: Option<ProviderStanding>,
}

impl Feedback {
    fn failed(
        &self,
        work: &LiveWork,
        error: &mut ProviderError,
        request: Option<&CompletionAccount>,
    ) {
        if let Some(standing) = &self.standing {
            standing.failed(error, request.is_some());
        }
        if let Some(request) = request {
            request.identify_refusal(error);
        }
        if let Some(checks) = &self.checks {
            checks.failed(work, error);
        } else {
            work.refused(error);
        }
    }

    fn answered(&self, started: Instant) {
        if let Some(standing) = &self.standing {
            standing.answered(started);
        }
    }
}

/// The model behind a provider that does not accept supplied reasoning, by
/// its catalogue name, and why it does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedReasoning {
    pub model: String,
    pub why: String,
}

/// The messages of one request whose supplied reasoning was left out.
#[derive(Clone)]
struct LeftOutReasoning {
    refused: RefusedReasoning,
    messages: Vec<usize>,
}

impl RecordingProvider {
    fn work(&self) -> Result<LiveWork, ProviderError> {
        let work = self
            .feedback
            .checks
            .as_ref()
            .map(PendingChecks::work)
            .unwrap_or_else(|| LiveWork::current().unwrap_or_default());
        match work.refusal() {
            Some(error) => Err(error),
            None => Ok(work),
        }
    }

    pub fn new(
        inner: Arc<dyn LlmProvider>,
        storage: Arc<dyn Storage>,
        secret_manager: SecretManager,
    ) -> Self {
        Self {
            provider_id: None,
            feedback: Feedback::default(),
            inner,
            recorder: CompletionRecorder {
                storage,
                secret_manager,
            },
            refused_reasoning: None,
        }
    }

    #[must_use]
    pub(crate) fn with_pending_checks(mut self, checks: PendingChecks) -> Self {
        self.feedback.checks = Some(checks);
        self
    }

    /// Tell `standing` whether the provider answers.
    #[must_use]
    pub(crate) fn with_standing(mut self, standing: ProviderStanding) -> Self {
        self.feedback.standing = Some(standing);
        self
    }

    #[must_use]
    pub fn with_provider_id(mut self, provider_id: &str) -> Self {
        self.provider_id = Some(provider_id.to_owned());
        self
    }

    /// Record, beside each completion, the reasoning steps supplied that
    /// the wrapped model's adapter leaves out, where `refused` says the
    /// model does not accept it.
    #[must_use]
    pub fn refusing_supplied_reasoning(mut self, refused: Option<RefusedReasoning>) -> Self {
        self.refused_reasoning = refused;
        self
    }
}

impl RecordingProvider {
    fn pending(
        &self,
        mut account: CompletionAccount,
        messages: &[ChatMessage],
    ) -> PendingCompletion {
        account.charge = turn_cost::started(&account);
        account.provider_id = self.configured_provider_id().map(str::to_owned);
        account.left_out_reasoning = self.refused_reasoning.as_ref().and_then(|refused| {
            let messages: Vec<usize> = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.supplied_reasoning().is_some())
                .map(|(position, _)| position)
                .collect();
            (!messages.is_empty()).then(|| LeftOutReasoning {
                refused: refused.clone(),
                messages,
            })
        });
        PendingCompletion {
            account: Some(account),
            recorder: self.recorder.clone(),
        }
    }
}

#[derive(Clone)]
struct CompletionRecorder {
    storage: Arc<dyn Storage>,
    secret_manager: SecretManager,
}

/// What one completion was asked for and what it returned, gathered as it
/// runs.
struct CompletionAccount {
    charge: Option<turn_cost::Call>,
    attribution: Option<CompletionAttribution>,
    /// What the call is for, where whoever asked for it said.
    made_for: Option<MadeFor>,
    model: String,
    streamed: bool,
    max_tokens: Option<u32>,
    started: Instant,
    content: String,
    /// Reply text the stream is holding back, which a completion cut short
    /// keeps as the end of its content.
    held_text: swage_core::ReportedHeldText,
    reasoning: String,
    tool_calls: std::collections::BTreeMap<u64, Value>,
    /// Where the calls stand in the reply, where that is not their indexes.
    tool_places: std::collections::BTreeMap<u64, u64>,
    pending_tool_positions: std::collections::BTreeSet<u64>,
    next_tool_call_index: u64,
    finish_reason: Option<FinishReason>,
    /// The provider's own words on why it stopped, when it gave any.
    provider_stop_reason: Option<String>,
    usage: swage_provider::CallUsage,
    cost: Option<f64>,
    error: Option<String>,
    interrupted: bool,
    /// The caller's withdrawal token, captured when the call began so a
    /// `CallStopped` caused by withdrawal records as `interrupted`.
    withdrawn: Option<tokio_util::sync::CancellationToken>,
    /// The provider's own account of the response: its raw stop reason,
    /// usage and the size of each kind of content block.
    provider_witness: Option<swage_core::ProviderResponseWitness>,
    /// The request the call sent: the one its adapter built for a stream,
    /// or the one an adapter or a wrapper stated it sent.
    sent_request: Option<Value>,
    /// Whether the call's request may have left: settled by its transport
    /// for a stream, and marked here once anything shows that it did.
    departure: swage_core::RequestDeparture,
    /// Whether the provider sends anything for the call at all.
    sends: bool,
    /// Supplied reasoning the request carried that the model does not take.
    left_out_reasoning: Option<LeftOutReasoning>,
    /// The provider the call went to, where it is a configured one.
    provider_id: Option<String>,
    /// The model the call asked for, which names its prompt cache.
    requested_model: String,
    sent_at: DateTime<Utc>,
    /// The opening of the body sent, to judge its prompt cache by.
    opening: Option<RequestOpening>,
}

impl CompletionAccount {
    fn new(
        provider: &dyn LlmProvider,
        model: Option<&str>,
        max_tokens: Option<u32>,
        streamed: bool,
    ) -> Self {
        let model = model.unwrap_or_else(|| provider.model_id()).to_owned();
        Self {
            charge: None,
            attribution: current_attribution(),
            made_for: current_purpose(),
            requested_model: model.clone(),
            model,
            streamed,
            max_tokens,
            started: Instant::now(),
            content: String::new(),
            held_text: swage_core::ReportedHeldText::default(),
            reasoning: String::new(),
            tool_calls: std::collections::BTreeMap::new(),
            tool_places: std::collections::BTreeMap::new(),
            pending_tool_positions: std::collections::BTreeSet::new(),
            next_tool_call_index: 0,
            finish_reason: None,
            provider_stop_reason: None,
            usage: swage_provider::CallUsage::default(),
            cost: None,
            error: None,
            interrupted: false,
            withdrawn: swage_provider::withdrawal::current(),
            provider_witness: None,
            sent_request: None,
            departure: swage_core::RequestDeparture::default(),
            sends: true,
            left_out_reasoning: None,
            provider_id: None,
            sent_at: Utc::now(),
            opening: None,
        }
    }

    /// The account of the request that corrects this one, which the endpoint
    /// refused, whose own `departure` says whether it has left. It serves the
    /// same purpose and shares nothing else.
    fn replacement(&self, departure: swage_core::RequestDeparture) -> Self {
        Self {
            charge: None,
            attribution: self.attribution,
            made_for: self.made_for.clone(),
            model: self.requested_model.clone(),
            streamed: self.streamed,
            max_tokens: self.max_tokens,
            started: Instant::now(),
            content: String::new(),
            held_text: swage_core::ReportedHeldText::default(),
            reasoning: String::new(),
            tool_calls: std::collections::BTreeMap::new(),
            tool_places: std::collections::BTreeMap::new(),
            pending_tool_positions: std::collections::BTreeSet::new(),
            next_tool_call_index: 0,
            finish_reason: None,
            provider_stop_reason: None,
            usage: swage_provider::CallUsage::default(),
            cost: None,
            error: None,
            interrupted: false,
            withdrawn: self.withdrawn.clone(),
            provider_witness: None,
            sent_request: None,
            departure,
            sends: self.sends,
            left_out_reasoning: self.left_out_reasoning.clone(),
            provider_id: self.provider_id.clone(),
            requested_model: self.requested_model.clone(),
            sent_at: Utc::now(),
            opening: None,
        }
    }

    /// Whether the call's request may have reached its endpoint, and so may
    /// be charged for.
    fn may_have_been_sent(&self) -> bool {
        self.sends && self.departure.may_have_left()
    }

    /// The call is known to have sent nothing.
    fn never_left(&mut self) {
        self.sent_request = None;
        self.departure = swage_core::RequestDeparture::default();
    }

    /// A key held back or never read sent nothing, unless an earlier
    /// attempt of the same call had already left.
    fn take_unsent(&mut self, error: &ProviderError) {
        if matches!(
            error,
            ProviderError::KeyRefusedBefore { .. } | ProviderError::KeyUnavailable { .. }
        ) && !self.departure.may_have_left()
        {
            self.never_left();
        }
    }

    fn is_withdrawn(&self) -> bool {
        self.withdrawn
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    }

    // Carry the request with the failure through preparation and any
    // subsequent refusal to resend. A response can name a different model.
    // A key that could not be read is this route's, whoever asked for it.
    fn identify_refusal(&self, error: &mut ProviderError) {
        let model = match error {
            ProviderError::Auth { model, .. } => model,
            ProviderError::KeyUnavailable {
                provider, model, ..
            } => {
                if provider.is_none() {
                    provider.clone_from(&self.provider_id);
                }
                model
            }
            _ => return,
        };
        model.get_or_insert_with(|| {
            self.sent_request
                .as_ref()
                .and_then(Self::sent_model)
                .unwrap_or(&self.requested_model)
                .to_owned()
        });
    }

    fn sent_model(request: &Value) -> Option<&str> {
        request["body"]["model"]
            .as_str()
            .or_else(|| request["model_id"].as_str())
            .filter(|model| !model.is_empty())
    }

    /// Judge the call against the cache it could expect, whether or not its
    /// provider reported its usage; `None` for a call that failed having
    /// reported nothing, which no provider can be said to have read.
    fn judge_prompt_cache(&mut self) -> Option<PromptCacheAccount> {
        let usage = self.usage.totals();
        if (self.error.is_some() || self.interrupted) && usage.is_none() {
            return None;
        }
        let usage = usage.unwrap_or_default();
        let input_tokens = usage.input_tokens;
        let provider_id = self.provider_id.clone().unwrap_or_default();
        let judgement = crate::prompt_cache::LEDGER.judge(CallToJudge {
            scope: self.attribution.map(|attribution| CacheScope {
                provider_id: provider_id.clone(),
                model: self.requested_model.clone(),
                session_id: attribution.session_id,
            }),
            sent_at: self.sent_at,
            opening: self.opening.take(),
            input_tokens,
            usage: usage.clone(),
        });
        Some(PromptCacheAccount {
            provider_id,
            input_tokens,
            usage,
            judgement,
        })
    }

    /// A turn belongs to its own session alone. Outside a turn the first
    /// cause owns the record and any others point to that same completion.
    fn sessions(&self) -> &[Uuid] {
        if let Some(attribution) = &self.attribution {
            // A control retains the host as its cache and audit owner,
            // while the invoking sessions share just this completion.
            if attribution.turn_id.is_none()
                && let Some(purpose) = &self.made_for
                && purpose.causing_sessions().first() == Some(&attribution.session_id)
            {
                return purpose.causing_sessions();
            }
            return std::slice::from_ref(&attribution.session_id);
        }
        self.made_for
            .as_ref()
            .map_or(&[], MadeFor::causing_sessions)
    }

    fn session_id(&self) -> Option<Uuid> {
        self.sessions().first().copied()
    }

    /// The record of the supplied reasoning this request left out, beside
    /// the completion recorded as `completion`.
    fn left_out_event(&self, completion: Uuid) -> Option<NewAuditEvent> {
        let left_out = self.left_out_reasoning.as_ref()?;
        let turn_id = self.attribution.and_then(|attribution| attribution.turn_id);
        Some(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: self.session_id(),
            entity_kind: "completion".into(),
            entity_id: completion.to_string(),
            event_kind: "supplied_reasoning_left_out".into(),
            summary: format!(
                "Reasoning supplied for the model was left out: {} does not accept it",
                left_out.refused.model
            ),
            metadata: json!({
                "turn_id": turn_id,
                "completion_id": completion,
                "model": left_out.refused.model,
                "messages": left_out.messages,
                "why": left_out.refused.why,
            }),
        })
    }

    fn tool_calls_in_order(&self) -> Vec<&Value> {
        let mut calls: Vec<_> = self.tool_calls.iter().collect();
        calls.sort_by_key(|(index, _)| self.tool_places.get(index).unwrap_or(index));
        calls.into_iter().map(|(_, call)| call).collect()
    }

    fn outcome(&self) -> &'static str {
        if self.error.is_some() {
            return "failed";
        }
        if self.interrupted {
            return "interrupted";
        }
        match self.finish_reason {
            Some(FinishReason::Length) => "cut off at its length limit",
            Some(FinishReason::ToolUse) => "asked for tools",
            Some(FinishReason::Refusal) => "refused",
            Some(FinishReason::ContentFilter) => "filtered",
            Some(FinishReason::Stop) => "finished",
            Some(FinishReason::Unknown) | None => "ended",
        }
    }

    fn take_chunk(&mut self, chunk: &StreamChunk) {
        self.held_text.follow(chunk);
        self.take_facts(chunk);
        match chunk {
            StreamChunk::Delta { content } => self.content.push_str(content),
            // Followed above, and counted only if the stream is cut short.
            StreamChunk::ToolCallsClosed
            | StreamChunk::HeldReplyText { .. }
            | StreamChunk::ToolPreparing { .. } => {}
            StreamChunk::Reasoning { content, .. } => self.reasoning.push_str(content),
            StreamChunk::Done { finish_reason } => {
                self.finish_reason = Some(finish_reason.clone().unwrap_or(FinishReason::Unknown));
            }
            StreamChunk::ProviderCallStopped { message, .. } => {
                if self.is_withdrawn() {
                    self.interrupted = true;
                } else {
                    self.error = Some(message.clone());
                }
            }
            StreamChunk::ProviderFailure(error) => self.error = Some(error.to_string()),
            StreamChunk::Error { message }
            | StreamChunk::ProviderClientUnavailable { message }
            | StreamChunk::ProviderRedirected { message } => {
                self.error = Some(message.clone());
            }
            StreamChunk::ProviderAnomaly { message } => {
                self.error = Some(format!("provider response anomaly: {message}"));
            }
            StreamChunk::ToolOrder { calls } => {
                self.tool_places = calls.iter().map(|call| (call.index, call.place)).collect();
            }
            StreamChunk::ToolUseAt {
                index,
                earlier,
                call,
            } => {
                for (earlier_index, _) in earlier {
                    self.next_tool_call_index = self
                        .next_tool_call_index
                        .max(earlier_index.saturating_add(1));
                    if !self.tool_calls.contains_key(earlier_index) {
                        self.pending_tool_positions.insert(*earlier_index);
                    }
                }
                self.pending_tool_positions.remove(index);
                self.next_tool_call_index = self.next_tool_call_index.max(index.saturating_add(1));
                self.tool_calls.entry(*index).or_insert_with(|| json!(call));
            }
            StreamChunk::ToolUse {
                call_id,
                name,
                arguments,
            } => {
                let index = if let Some(pending) = self.pending_tool_positions.pop_first() {
                    pending
                } else {
                    let index = self.next_tool_call_index;
                    self.next_tool_call_index = self.next_tool_call_index.saturating_add(1);
                    index
                };
                self.tool_calls.insert(
                    index,
                    json!({ "call_id": call_id, "name": name, "arguments": arguments }),
                );
            }
            // Taken above.
            StreamChunk::Usage(_)
            | StreamChunk::ProviderRequestRefused { .. }
            | StreamChunk::ProviderResponseWitness(_)
            | StreamChunk::ProviderRequestSent { .. }
            | StreamChunk::ProviderRequestNotSent
            | StreamChunk::ProviderRequestHeld(_) => {}
            // A one-off completion has no later request to send it back on.
            StreamChunk::NativeReasoning(_)
            | StreamChunk::Upstream(_)
            | StreamChunk::ProviderAttempt(_)
            | StreamChunk::ProviderRetryStarted { .. }
            | StreamChunk::ProviderRetrySettled { .. } => {}
        }
    }

    /// Take what `chunk` says of the request itself and of its use, which
    /// stands whether or not the stream's reader got as far as reading it.
    fn take_facts(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::Usage(usage) => self.usage.add_increment(usage),
            StreamChunk::ProviderCallStopped { sent: false, .. }
            | StreamChunk::ProviderClientUnavailable { .. } => self.never_left(),
            StreamChunk::ProviderFailure(error) => self.take_unsent(error),
            // Its own refusal, ahead of the one the stream ends on.
            StreamChunk::ProviderRequestRefused { message, .. } => {
                self.error = Some(message.clone());
            }
            StreamChunk::ProviderResponseWitness(witness) => {
                if let Some(model) = witness.model.as_deref().filter(|model| !model.is_empty()) {
                    self.model = model.to_owned();
                }
                if let Some(usage) = &witness.usage {
                    self.usage.report_totals(usage);
                }
                self.provider_witness = Some(witness.clone());
            }
            StreamChunk::ProviderRequestSent { request, .. } => {
                if let Some(model) = Self::sent_model(request) {
                    self.model = model.to_owned();
                }
                self.opening = RequestOpening::of(&request["body"]);
                self.sent_request = Some(request.clone());
            }
            // The failure that follows it is what the record keeps.
            StreamChunk::ProviderRequestNotSent => self.never_left(),
            StreamChunk::ProviderRequestHeld(departure) => {
                self.departure = departure.clone();
            }
            _ => {}
        }
        if shows_a_reply(chunk) {
            self.departure.mark();
        }
    }

    fn observe_call(&mut self, observation: &CallObservation) {
        match observation {
            CallObservation::RequestSent { model, request } => {
                self.model = Self::sent_model(request)
                    .unwrap_or(model.as_str())
                    .to_owned();
                self.opening = RequestOpening::of(&request["body"]);
                self.sent_request = Some(request.clone());
            }
            CallObservation::Refused { message, .. } => self.error = Some(message.clone()),
            CallObservation::ResponseModel(model) => self.model.clone_from(model),
            CallObservation::Usage(usage) => self.usage.report_totals(usage),
            CallObservation::Reasoning(reasoning) => self.reasoning.push_str(reasoning),
        }
        // A refusal is also how a call tells why the request correcting it
        // failed, which can be that it could not be sent.
        if !matches!(observation, CallObservation::Refused { .. }) {
            self.departure.mark();
        }
    }

    fn take_response(&mut self, response: &CompletionResponse) {
        self.departure.mark();
        if let Some(model) = &response.model {
            self.model.clone_from(model);
        }
        self.content = response.content.clone();
        self.finish_reason = Some(response.finish_reason.clone());
        self.provider_stop_reason = response.provider_stop_reason.clone();
        if let Some(usage) = &response.usage {
            self.usage.report_totals(usage);
        }
        self.cost = response.cost;
    }

    fn take_tool_response(&mut self, response: &ToolCompletionResponse) {
        self.departure.mark();
        if let Some(model) = &response.model {
            self.model.clone_from(model);
        }
        self.content = response.content.clone();
        self.finish_reason = Some(response.finish_reason.clone());
        if let Some(usage) = &response.usage {
            self.usage.report_totals(usage);
        }
        self.cost = response.cost;
        self.tool_calls = response
            .tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                (
                    index as u64,
                    json!({
                        "call_id": call.call_id,
                        "name": call.name,
                        "arguments": call.arguments,
                    }),
                )
            })
            .collect();
        self.next_tool_call_index = response.tool_calls.len() as u64;
    }

    /// The completion's event, recorded as `id`, and what a list of model
    /// calls shows of the call, kept beside it.
    fn event(
        mut self,
        id: Uuid,
        secret_values: Option<&[String]>,
        duration_ms: u64,
        prompt_cache: Option<&PromptCacheAccount>,
    ) -> (NewAuditEvent, NewModelCall) {
        let outcome = self.outcome();
        let sent = self.may_have_been_sent();
        let TokenUsage {
            input_tokens,
            output_tokens,
            ..
        } = self.usage.totals().unwrap_or_default();
        // A wrapper or provider may have supplied the name, including
        // on a failed call. All copies must use the same safe value.
        if let Some(values) = secret_values {
            swage_core::secret_masking::mask_record_text(&mut self.model, values);
        } else {
            self.model = swage_core::secret_masking::REDACTED_SECRET.into();
        }
        let call = NewModelCall {
            turn_id: self.attribution.and_then(|attribution| attribution.turn_id),
            purpose: self
                .made_for
                .as_ref()
                .map(|made_for| made_for.purpose.as_str().to_owned()),
            model: self.model.clone(),
            outcome: outcome.to_owned(),
            input_tokens: input_tokens.map(u64::from),
            output_tokens: output_tokens.map(u64::from),
            cache_read_tokens: prompt_cache
                .and_then(|account| account.usage.cache_read_input_tokens)
                .map(u64::from),
            cache_write_tokens: prompt_cache
                .and_then(|account| account.usage.cache_write_input_tokens)
                .map(u64::from),
            cache_write_long_tokens: prompt_cache
                .and_then(|account| account.usage.cache_write_long_input_tokens)
                .map(u64::from),
            cache_verdict: prompt_cache.map(|account| account.judgement.verdict),
            cost_usd: self.cost,
            duration_ms: Some(duration_ms),
            sent,
        };
        // A stream stopped before its request left sent none.
        let request = self.sent_request.as_ref().filter(|_| sent);
        let mut returned = json!({
            "request": request,
            "provider_stop_reason": self.provider_stop_reason,
            "provider_witness": self.provider_witness,
            "content": self.content,
            "reasoning": self.reasoning,
            "tool_calls": self.tool_calls_in_order(),
            "error": self.error,
        });
        let content_omitted = match secret_values {
            Some(values) => {
                swage_core::secret_masking::mask_json_strings(&mut returned, values);
                false
            }
            None => {
                returned = json!({});
                true
            }
        };
        let purpose = self.made_for.as_ref().map(|made_for| made_for.purpose);
        let mut metadata = json!({
            "model": self.model,
            "purpose": purpose.map(swage_protocol::hosting::ModelCallPurpose::as_str),
            "turn_id": self.attribution.and_then(|attribution| attribution.turn_id),
            "streamed": self.streamed,
            "max_tokens": self.max_tokens,
            "finish_reason": self.finish_reason,
            "outcome": outcome,
            "sent": sent,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cost_usd": self.cost,
            "duration_ms": duration_ms,
            "prompt_cache": prompt_cache
                .map(|account| account.judgement.as_record(&account.usage)),
        });
        if input_tokens.is_none() && output_tokens.is_none() {
            metadata["usage_unavailable_reason"] =
                json!("The provider did not report token usage.");
        }
        if content_omitted {
            metadata["content_omitted"] = json!(
                "what the completion returned is not recorded: secret redaction was unavailable"
            );
        } else if let (Value::Object(metadata), Value::Object(returned)) = (&mut metadata, returned)
        {
            metadata.extend(returned);
        }
        let summary = match purpose {
            Some(purpose) => format!(
                "completion {} {outcome}, for {}",
                self.model,
                purpose.in_words()
            ),
            None => format!("completion {} {outcome}", self.model),
        };
        let event = NewAuditEvent {
            id: id.to_string(),
            session_id: self.session_id(),
            entity_kind: "completion".into(),
            entity_id: id.to_string(),
            event_kind: "completion".into(),
            summary,
            metadata,
        };
        (event, call)
    }
}

/// A call's use of its prompt cache: the provider it went to, its usage
/// with the cache counts reconciled, and how it fared.
struct PromptCacheAccount {
    provider_id: String,
    input_tokens: Option<u32>,
    usage: TokenUsage,
    judgement: Judgement,
}

impl PromptCacheAccount {
    fn observation(
        &self,
        completion_id: Uuid,
        account: &CompletionAccount,
    ) -> PromptCacheObservation {
        PromptCacheObservation {
            call_id: completion_id,
            observed_at: account.sent_at,
            provider_id: self.provider_id.clone(),
            model: account.requested_model.clone(),
            session_id: account
                .attribution
                .map(|attribution| attribution.session_id),
            turn_id: account
                .attribution
                .and_then(|attribution| attribution.turn_id),
            input_tokens: self.input_tokens,
            cache_read_tokens: self.usage.cache_read_input_tokens,
            cache_write_tokens: self.usage.cache_write_input_tokens,
            cache_write_long_tokens: self.usage.cache_write_long_input_tokens,
            output_tokens: self.usage.output_tokens,
            verdict: self.judgement.verdict,
            changed_at: self.judgement.changed_at.clone(),
            wait_ms: self.judgement.wait_ms,
            expected_tokens: self.judgement.expected_tokens,
            stated_lifetime_seconds: self.judgement.stated_lifetime_seconds,
        }
    }
}

impl CompletionRecorder {
    async fn record(
        &self,
        mut account: CompletionAccount,
        duration_ms: u64,
        prompt_cache: Option<PromptCacheAccount>,
    ) {
        // Held until the call is on record, so that no turn's cost settles
        // ahead of the calls it is the sum of.
        let _charge = account.charge.take();
        let secret_values = crate::turn::registered_secret_values(&self.secret_manager)
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "completion recorded without its content: secret redaction unavailable");
            })
            .ok();
        let id = Uuid::new_v4();
        let beside = account
            .left_out_event(id)
            .into_iter()
            .chain(
                account
                    .sessions()
                    .iter()
                    .skip(1)
                    .map(|&session| NewAuditEvent::model_call_cause(id, session)),
            )
            .collect();
        let observation = prompt_cache
            .as_ref()
            .map(|prompt_cache| prompt_cache.observation(id, &account));
        let (completion, call) = account.event(
            id,
            secret_values.as_deref(),
            duration_ms,
            prompt_cache.as_ref(),
        );
        if let Err(error) = self
            .storage
            .record_model_call(completion, call, observation, beside)
            .await
        {
            tracing::warn!(%error, "failed to record a completion in the audit record");
        }
    }

    /// Record on a task of its own, so that neither a caller that stops
    /// waiting nor a stream dropped mid-read loses the record; the
    /// gateway's stop waits for it ([`completion_records_written`]).
    /// The call is judged against its prompt cache here, as it ends, so
    /// that a conversation's calls are judged in the order they ended.
    fn record_detached(&self, mut account: CompletionAccount) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let duration_ms =
                    u64::try_from(account.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let prompt_cache = account.judge_prompt_cache();
                let recorder = self.clone();
                RECORDS_BEING_WRITTEN.spawn_on(
                    async move { recorder.record(account, duration_ms, prompt_cache).await },
                    &handle,
                );
            }
            Err(_) => tracing::warn!("completion dropped outside a runtime was not recorded"),
        }
    }
}

/// The completion records being written on tasks of their own. The
/// adapters that write them are built before the gateway's state exists,
/// and one gateway runs in a process, so the set is the process's.
static RECORDS_BEING_WRITTEN: std::sync::LazyLock<tokio_util::task::TaskTracker> =
    std::sync::LazyLock::new(tokio_util::task::TaskTracker::new);

/// Wait, for at most `within`, until every completion record already being
/// written has been written, so a gateway that stops just after a
/// completion ends keeps its record.
pub(crate) async fn completion_records_written(within: std::time::Duration) {
    let written = async {
        while !RECORDS_BEING_WRITTEN.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    if tokio::time::timeout(within, written).await.is_err() {
        tracing::warn!(
            pending = RECORDS_BEING_WRITTEN.len(),
            "the gateway stopped before every completion record was written"
        );
    }
}

/// A completion in flight. It is recorded once, when it is finished or,
/// failing that, when it is dropped: a caller that stops waiting, or a
/// reader that stops reading a stream before its end, leaves a completion
/// recorded as interrupted with whatever had arrived.
struct PendingCompletion {
    account: Option<CompletionAccount>,
    recorder: CompletionRecorder,
}

impl PendingCompletion {
    fn account(&mut self) -> Option<&mut CompletionAccount> {
        self.account.as_mut()
    }

    fn observe(&mut self, observation: &CallObservation) {
        if let Some(account) = self.account() {
            account.observe_call(observation);
        }
        if let CallObservation::Refused {
            resending: true, ..
        } = observation
        {
            self.go_on_to_replacement(swage_core::RequestDeparture::default());
        }
    }

    /// The endpoint refused the request last sent and the call goes on to
    /// send another in its place: each is a call of its own on the record.
    fn go_on_to_replacement(&mut self, departure: swage_core::RequestDeparture) {
        let Some(account) = &self.account else {
            return;
        };
        let mut next = account.replacement(departure);
        self.finish();
        next.charge = turn_cost::started(&next);
        self.account = Some(next);
    }

    fn finish(&mut self) {
        if let Some(account) = self.account.take() {
            turn_cost::ended(&account);
            self.recorder.record_detached(account);
        }
    }
}

impl Drop for PendingCompletion {
    fn drop(&mut self) {
        if let Some(account) = self.account.as_mut() {
            // A stream its reader stops reading after `Done` has still ended;
            // one dropped before then was cut short.
            account.interrupted = account.finish_reason.is_none() && account.error.is_none();
            if account.interrupted {
                // What the stream still held is the reply's as far as
                // anything said before its reader stopped.
                account.content.push_str(account.held_text.text());
            }
        }
        self.finish();
    }
}

/// Whether an endpoint has been heard from, so that the request it answers
/// had left.
fn shows_a_reply(chunk: &StreamChunk) -> bool {
    matches!(
        chunk,
        StreamChunk::Delta { .. }
            | StreamChunk::ToolCallsClosed
            | StreamChunk::HeldReplyText { .. }
            | StreamChunk::Reasoning { .. }
            | StreamChunk::NativeReasoning(_)
            | StreamChunk::ToolPreparing { .. }
            | StreamChunk::ToolOrder { .. }
            | StreamChunk::ToolUseAt { .. }
            | StreamChunk::ToolUse { .. }
            | StreamChunk::Usage(_)
            | StreamChunk::Upstream(_)
            | StreamChunk::ProviderResponseWitness(_)
            | StreamChunk::Done { .. }
    )
}

/// A provider stream that records its completion when it ends.
struct RecordingStream {
    work: LiveWork,
    feedback: Feedback,
    answered: bool,
    inner: Pin<Box<dyn Stream<Item = StreamChunk> + Send>>,
    /// Withdraws what the stream has yet to send.
    withdrawal: tokio_util::sync::CancellationToken,
    /// The stream has been read, and so may have begun.
    read: bool,
    pending: PendingCompletion,
}

/// How many of the chunks its reader left unread a stream's record takes.
/// What is told of its requests comes ahead of any reply.
const UNREAD_TAKEN: usize = 256;

impl RecordingStream {
    /// A reply already waiting when the reader stops says as much about
    /// the key as one the reader took.
    fn observe(&mut self, chunk: &mut StreamChunk) {
        match chunk {
            StreamChunk::ProviderFailure(error) => {
                self.feedback
                    .failed(&self.work, error, self.pending.account().as_deref());
            }
            StreamChunk::Delta { .. }
            | StreamChunk::Reasoning { .. }
            | StreamChunk::ToolUseAt { .. }
            | StreamChunk::ToolUse { .. }
            | StreamChunk::Done { .. }
                if !self.answered
                    && let Some(account) = self.pending.account() =>
            {
                self.feedback.answered(account.started);
                self.answered = true;
            }
            _ => {}
        }
    }

    /// Settle what a stream given up part way did. Nothing it has yet to
    /// send leaves from here on, and what it had already told, though its
    /// reader stopped first, says what left and what that used.
    fn give_up(&mut self) {
        self.withdrawal.cancel();
        for _ in 0..UNREAD_TAKEN {
            if !self.read {
                break;
            }
            use futures::{FutureExt, StreamExt};
            let unread = tokio::task::unconstrained(self.inner.next()).now_or_never();
            let Some(Some(mut chunk)) = unread else {
                break;
            };
            self.observe(&mut chunk);
            let Some(account) = self.pending.account() else {
                break;
            };
            account.take_facts(&chunk);
            if let StreamChunk::ProviderRequestRefused {
                resending: Some(departure),
                ..
            } = chunk
            {
                self.pending.go_on_to_replacement(departure);
            }
        }
        if let Some(account) = self.pending.account() {
            account.departure.stop();
        }
    }
}

impl Drop for RecordingStream {
    fn drop(&mut self) {
        if self.pending.account().is_some() && !std::thread::panicking() {
            self.give_up();
        }
    }
}

impl Stream for RecordingStream {
    type Item = StreamChunk;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<StreamChunk>> {
        let this = &mut *self;
        this.read = true;
        let mut polled = this.inner.as_mut().poll_next(cx);
        match &mut polled {
            Poll::Ready(Some(chunk)) => {
                this.observe(chunk);
                if let Some(account) = this.pending.account() {
                    account.take_chunk(chunk);
                    match chunk {
                        StreamChunk::ProviderRequestRefused {
                            resending: Some(departure),
                            ..
                        } => this.pending.go_on_to_replacement(departure.clone()),
                        _ if account.error.is_some() || account.interrupted => {
                            this.pending.finish();
                        }
                        _ => {}
                    }
                }
            }
            Poll::Ready(None) => this.pending.finish(),
            Poll::Pending => {}
        }
        polled
    }
}

#[async_trait]
impl LlmProvider for RecordingProvider {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn configured_provider_id(&self) -> Option<&str> {
        self.provider_id
            .as_deref()
            .or_else(|| self.inner.configured_provider_id())
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        self.inner.effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        self.inner.output_limit(model)
    }

    fn provider_request_snapshot(&self, request: &CompletionRequest, stream: bool) -> Value {
        self.inner.provider_request_snapshot(request, stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        self.inner.provider_request_destination(request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        self.inner.sends_requests(request)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        let work = self.work()?;
        let mut result = work.clone().within(self.inner.count_tokens(request)).await;
        if let Err(error) = &mut result {
            if let ProviderError::Auth { model, .. } = error {
                model.get_or_insert_with(|| {
                    request
                        .model
                        .clone()
                        .unwrap_or_else(|| self.model_id().to_owned())
                });
            }
            self.feedback.failed(&work, error, None);
        }
        result
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete_reporting(request, &|_| {}).await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        observe: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let work = self.work()?;
        // What the call reports lands in the record as it arrives, so a
        // caller that stops waiting still leaves the record what was sent.
        let mut account = CompletionAccount::new(
            self.inner.as_ref(),
            request.model.as_deref(),
            request.max_tokens,
            false,
        );
        account.sends = self.inner.sends_requests(&request);
        let pending = std::sync::Mutex::new(self.pending(account, &request.messages));
        let report = |observation| {
            pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe(&observation);
            observe(observation);
        };
        let mut result = work
            .clone()
            .within(self.inner.complete_reporting(request, &report))
            .await;
        let mut pending = pending.into_inner().unwrap_or_else(|e| e.into_inner());
        if let Some(account) = pending.account() {
            match &mut result {
                Ok(response) => {
                    self.feedback.answered(account.started);
                    account.take_response(response);
                    response.model.get_or_insert_with(|| account.model.clone());
                }
                Err(error) => {
                    self.feedback.failed(&work, error, Some(account));
                    account.take_unsent(error);
                    if matches!(
                        error,
                        ProviderError::CallStopped { sent: false, .. }
                            | ProviderError::ClientUnavailable { .. }
                    ) {
                        account.never_left();
                    }
                    if matches!(error, ProviderError::CallStopped { .. }) && account.is_withdrawn()
                    {
                        account.interrupted = true;
                    } else {
                        // The request sent last may have been refused for a
                        // reason of its own, already on its record.
                        account.error.get_or_insert_with(|| error.to_string());
                    }
                }
            }
        }
        pending.finish();
        result
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.complete_with_tools_reporting(request, &|_| {}).await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        observe: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        let work = self.work()?;
        // What the call reports lands in the record as it arrives, so a
        // caller that stops waiting still leaves the record what was sent.
        let account = CompletionAccount::new(
            self.inner.as_ref(),
            request.model.as_deref(),
            request.max_tokens,
            false,
        );
        let pending = std::sync::Mutex::new(self.pending(account, &request.messages));
        let report = |observation| {
            pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe(&observation);
            observe(observation);
        };
        let mut result = work
            .clone()
            .within(self.inner.complete_with_tools_reporting(request, &report))
            .await;
        let mut pending = pending.into_inner().unwrap_or_else(|e| e.into_inner());
        if let Some(account) = pending.account() {
            match &mut result {
                Ok(response) => {
                    self.feedback.answered(account.started);
                    account.take_tool_response(response);
                    response.model.get_or_insert_with(|| account.model.clone());
                }
                Err(error) => {
                    self.feedback.failed(&work, error, Some(account));
                    account.take_unsent(error);
                    if matches!(
                        error,
                        ProviderError::CallStopped { sent: false, .. }
                            | ProviderError::ClientUnavailable { .. }
                    ) {
                        account.never_left();
                    }
                    if matches!(error, ProviderError::CallStopped { .. }) && account.is_withdrawn()
                    {
                        account.interrupted = true;
                    } else {
                        // The request sent last may have been refused for a
                        // reason of its own, already on its record.
                        account.error.get_or_insert_with(|| error.to_string());
                    }
                }
            }
        }
        pending.finish();
        result
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let work = match self.work() {
            Ok(work) => work,
            Err(error) => {
                return Box::pin(futures::stream::iter([
                    StreamChunk::ProviderRequestNotSent,
                    StreamChunk::ProviderFailure(error),
                ]));
            }
        };
        let mut account = CompletionAccount::new(
            self.inner.as_ref(),
            request.model.as_deref(),
            request.max_tokens,
            true,
        );
        account.sends = self.inner.sends_requests(&request);
        // A stream states the request it sent only where a wrapper replaced
        // the body or its adapter prepares it as it sends. Otherwise the one
        // its adapter builds is the one sent: the call's record keeps it, and
        // a conversation's call is judged by it.
        let built = self.inner.provider_request_snapshot(&request, true);
        if let Some(model) = CompletionAccount::sent_model(&built) {
            account.model = model.to_owned();
        }
        if account.attribution.is_some() {
            account.opening = RequestOpening::of(&built["body"]);
        }
        account.sent_request = (!built["body"].is_null()).then_some(built);
        let departure = account.departure.clone();
        let pending = self.pending(account, &request.messages);
        let withdrawal = swage_provider::withdrawal::child_of_current();
        let inner = swage_provider::withdrawal::withdrawn_with(&withdrawal, || {
            swage_provider::departure::departing_through(&departure, || {
                work.opening(|| self.inner.stream(request))
            })
        });
        Box::pin(RecordingStream {
            work,
            feedback: self.feedback.clone(),
            answered: false,
            inner,
            withdrawal,
            read: false,
            pending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use swage_provider::attribution::COMPLETION_ATTRIBUTION;
    use swage_storage::{
        AuditEventFilter, AuditStore, NewTopic, SessionStore, SqliteStorage, TopicStore,
    };

    /// A provider whose every answer is a reply cut off at its length limit,
    /// the non-streamed one after `delay`.
    struct CutOffProvider {
        content: String,
        delay: std::time::Duration,
    }

    impl Default for CutOffProvider {
        fn default() -> Self {
            Self {
                content: "a summary that stops mid-".into(),
                delay: std::time::Duration::ZERO,
            }
        }
    }

    #[async_trait]
    impl LlmProvider for CutOffProvider {
        fn model_id(&self) -> &str {
            "fixture-model"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            tokio::time::sleep(self.delay).await;
            Ok(CompletionResponse {
                content: self.content.clone(),
                usage: Some(swage_core::TokenUsage::new(40, 8)),
                finish_reason: FinishReason::Length,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            })
        }

        async fn complete_with_tools(
            &self,
            request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            self.complete_with_tools_reporting(request, &|_| {}).await
        }

        async fn complete_reporting(
            &self,
            request: CompletionRequest,
            report: &CallReport<'_>,
        ) -> Result<CompletionResponse, ProviderError> {
            report(CallObservation::RequestSent {
                model: self.model_id().to_owned(),
                request: json!({ "body": { "marker": "already-sent" } }),
            });
            self.complete(request).await
        }

        async fn complete_with_tools_reporting(
            &self,
            _request: ToolCompletionRequest,
            report: &CallReport<'_>,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            report(CallObservation::RequestSent {
                model: self.model_id().to_owned(),
                request: json!({ "body": { "marker": "already-sent" } }),
            });
            tokio::time::sleep(self.delay).await;
            Ok(ToolCompletionResponse {
                content: self.content.clone(),
                usage: Some(swage_core::TokenUsage::new(40, 8)),
                finish_reason: FinishReason::Length,
                cost: None,
                tool_calls: Vec::new(),
                model: None,
                upstream: None,
            })
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            Box::pin(futures::stream::iter([
                StreamChunk::Reasoning {
                    content: "thinking".into(),
                    details: None,
                },
                StreamChunk::Delta {
                    content: "half an ".into(),
                },
                StreamChunk::Delta {
                    content: "answer".into(),
                },
                StreamChunk::Usage(swage_core::TokenUsage::new(12, 4)),
                StreamChunk::ProviderResponseWitness(swage_core::ProviderResponseWitness {
                    stop_reason: Some("max_tokens".into()),
                    ..Default::default()
                }),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Length),
                },
            ]))
        }
    }

    fn request(max_tokens: Option<u32>) -> CompletionRequest {
        CompletionRequest {
            messages: vec![],
            model: None,
            effort: None,
            max_tokens,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    fn recording(storage: &Arc<SqliteStorage>) -> RecordingProvider {
        recording_with(storage, CutOffProvider::default())
    }

    fn recording_with(storage: &Arc<SqliteStorage>, provider: CutOffProvider) -> RecordingProvider {
        let storage = Arc::clone(storage) as Arc<dyn Storage>;
        RecordingProvider::new(
            Arc::new(provider),
            Arc::clone(&storage),
            SecretManager::new(storage),
        )
    }

    /// A completion that ends just before the gateway stops is recorded:
    /// the stop waits for the records still being written.
    #[test]
    fn a_completion_ended_just_before_the_gateway_stops_is_recorded() {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        std::thread::scope(|scope| {
            runtime.block_on(async {
                let backend = Arc::clone(&storage) as Arc<dyn Storage>;
                let provider = RecordingProvider::new(
                    Arc::new(swage_provider::UnsupportedLlmProvider::for_model(
                        "refused",
                        "fixture-model",
                    )),
                    Arc::clone(&backend),
                    SecretManager::new(backend),
                );
                // The store is busy as the completion ends, and frees only
                // once the gateway has begun to stop, so its record is still
                // being written then.
                let busy = storage.db.lock().await;
                let _ = provider.complete(request(None)).await;
                scope.spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    drop(busy);
                });
                completion_records_written(std::time::Duration::from_secs(10)).await;
            });
            runtime.shutdown_background();
        });

        let reader = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let recorded = reader.block_on(async {
            storage
                .list_audit_events()
                .await
                .unwrap()
                .into_iter()
                .filter(|event| event.event_kind == "completion")
                .count()
        });
        assert_eq!(recorded, 1);
    }

    /// A request the provider chain refuses for naming a model no provider
    /// serves leaves a `completion` event, as any refused call does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_chain_refusing_an_unserved_model_records_the_refusal() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let backend = Arc::clone(&storage) as Arc<dyn Storage>;
        let chain = crate::startup::build_provider_chain(
            vec![Box::new(recording(&storage))],
            swage_provider::retry::RetryConfig::default(),
            &backend,
            &SecretManager::new(Arc::clone(&backend)),
        );
        let unserved = CompletionRequest {
            model: Some("elsewhere".into()),
            ..request(None)
        };
        assert!(chain.complete(unserved).await.is_err());

        let events = completions(&storage, 1).await;
        assert_eq!(events[0].metadata["outcome"], "failed");
        assert!(
            events[0].metadata["error"]
                .as_str()
                .unwrap()
                .contains("no provider is configured for model 'elsewhere'"),
            "{:?}",
            events[0].metadata
        );
    }

    async fn stored_session(storage: &SqliteStorage) -> Uuid {
        let topic = TopicStore::create(
            storage,
            NewTopic {
                name: "calls".into(),
                slug: "calls".into(),
            },
        )
        .await
        .unwrap();
        storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id
    }

    /// A call says what it was for in its record and in the record's
    /// summary, and one nobody named says nothing of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_completion_is_recorded_with_what_it_was_made_for() {
        use swage_protocol::hosting::ModelCallPurpose;
        use swage_provider::attribution::made_for;

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let provider = recording(&storage);
        provider.complete(request(Some(8))).await.unwrap();
        let unnamed = completions(&storage, 1).await;
        assert_eq!(unnamed[0].metadata["purpose"], Value::Null);

        made_for(
            MadeFor::purpose(ModelCallPurpose::ConversationSummary),
            provider.complete(request(Some(8))),
        )
        .await
        .unwrap();
        let events = completions(&storage, 2).await;
        let named = events
            .iter()
            .find(|event| event.id != unnamed[0].id)
            .expect("the second completion is recorded");
        assert_eq!(named.metadata["purpose"], "conversation_summary");
        assert_eq!(
            named.summary,
            "completion fixture-model cut off at its length limit, \
             for a summary of earlier conversation"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn turn_cost_includes_non_reply_calls_before_their_audit_writes_finish() {
        use swage_provider::attribution::{ModelCallPurpose, made_for};
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let provider = recording(&storage);
        let session_id = stored_session(&storage).await;
        let turn = Uuid::new_v4();
        let mut prices = swage_config::PricingConfig::default();
        prices.models.insert(
            "fixture-model".into(),
            swage_config::ModelPricing {
                input_price_per_mtok: 1_000_000,
                output_price_per_mtok: 1_000_000,
                ..Default::default()
            },
        );
        let _costs = turn_cost::TurnCosts::open(storage.clone(), prices.clone(), turn);
        COMPLETION_ATTRIBUTION
            .scope(
                CompletionAttribution {
                    session_id,
                    turn_id: Some(turn),
                },
                async {
                    for purpose in [
                        ModelCallPurpose::ConversationSummary,
                        ModelCallPurpose::StallDiagnosis,
                        ModelCallPurpose::DelegationBrief,
                        ModelCallPurpose::Plugin,
                    ] {
                        made_for(MadeFor::purpose(purpose), provider.complete(request(None)))
                            .await
                            .unwrap();
                    }
                    let mut stream = made_for(MadeFor::purpose(ModelCallPurpose::Reply), async {
                        provider.stream(request(None))
                    })
                    .await;
                    assert_eq!(
                        turn_cost::completed(turn, &prices, None, Some(12)).await,
                        None
                    );
                    while stream.next().await.is_some() {}
                },
            )
            .await;
        // Four 40 + 8 calls. The streamed reply is counted once, whether
        // its price came from attempts or from the completion itself.
        assert_eq!(
            turn_cost::completed(turn, &prices, Some(16), None).await,
            Some(208)
        );
        assert_eq!(
            turn_cost::completed(turn, &prices, None, None).await,
            Some(208)
        );
        assert_eq!(
            turn_cost::completed(Uuid::new_v4(), &prices, Some(16), None).await,
            Some(16)
        );
        assert_eq!(
            turn_cost::completed(turn, &Default::default(), Some(16), None).await,
            None
        );
        completions(&storage, 5).await;
    }

    /// Once a turn's total is told, the calls it is the sum of can be read:
    /// the figure never runs ahead of the record it is checked against.
    #[tokio::test]
    async fn a_turns_total_is_told_only_once_its_calls_are_on_record() {
        // On one thread, the call's record is written only as this test
        // waits for something.
        let storage: Arc<dyn Storage> = Arc::new(crate::test_support::MockStorage::new());
        let provider = RecordingProvider::new(
            Arc::new(CutOffProvider::default()),
            Arc::clone(&storage),
            SecretManager::new(Arc::clone(&storage)),
        );
        let turn = Uuid::new_v4();
        let mut prices = swage_config::PricingConfig::default();
        prices.models.insert(
            "fixture-model".into(),
            swage_config::ModelPricing {
                input_price_per_mtok: 1_000_000,
                output_price_per_mtok: 1_000_000,
                ..Default::default()
            },
        );
        let _costs = turn_cost::TurnCosts::open(storage.clone(), prices.clone(), turn);
        let attribution = CompletionAttribution {
            session_id: Uuid::new_v4(),
            turn_id: Some(turn),
        };
        COMPLETION_ATTRIBUTION
            .scope(attribution, provider.complete(request(None)))
            .await
            .unwrap();

        let total = turn_cost::completed(turn, &prices, Some(16), None).await;
        let on_record = storage
            .list_audit_events_filtered(AuditEventFilter {
                event_kind: Some("completion".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(total, Some(40 + 8 + 16));
        assert_eq!(on_record.len(), 1);
    }

    /// A streamed call names the purpose set around the code that asked
    /// for the stream, though the stream is read after that code returned.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_streamed_completion_is_recorded_with_what_it_was_made_for() {
        use swage_protocol::hosting::ModelCallPurpose;
        use swage_provider::attribution::made_for;

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let provider = recording(&storage);
        let _chunks: Vec<StreamChunk> =
            made_for(MadeFor::purpose(ModelCallPurpose::Reply), async {
                provider.stream(request(None)).collect().await
            })
            .await;

        let events = completions(&storage, 1).await;
        assert_eq!(events[0].metadata["purpose"], "reply");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedule_check_is_listed_for_both_sessions_without_a_following_turn() {
        use swage_provider::attribution::{ModelCallPurpose, made_for};
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let runner = stored_session(&storage).await;
        let creator = storage
            .create_session(swage_storage::fixtures::new_session(
                storage.general_scope().await.unwrap().id,
            ))
            .await
            .unwrap()
            .id;
        let check =
            MadeFor::outside_a_session(ModelCallPurpose::ScheduleCheck, [runner, creator, runner]);
        made_for(check, recording(&storage).complete(request(None)))
            .await
            .unwrap();
        let events = completions(&storage, 1).await;
        for sessions in [vec![runner], vec![creator], vec![creator, runner]] {
            let listed = storage
                .list_model_calls(swage_storage::ModelCallFilter {
                    sessions: Some(sessions),
                    before: None,
                    limit: 10,
                })
                .await
                .unwrap();
            assert_eq!(listed.totals.calls, 1);
            assert_eq!(listed.totals.input_tokens, Some(40));
            assert_eq!(listed.calls[0].id, events[0].id);
        }
    }

    #[test]
    fn a_late_partial_cache_report_withdraws_input_from_the_call_and_its_price() {
        let mut prices = swage_config::PricingConfig::default();
        prices.models.insert(
            "served".into(),
            swage_config::ModelPricing {
                input_price_per_mtok: 1_000_000,
                output_price_per_mtok: 1_000_000,
                ..Default::default()
            },
        );
        for (read, write) in [(Some(3), None), (None, Some(3))] {
            let mut account =
                CompletionAccount::new(&CutOffProvider::default(), Some("served"), None, true);
            let start = TokenUsage::reported(Some(10), None);
            account.take_chunk(&StreamChunk::ProviderResponseWitness(
                swage_core::ProviderResponseWitness {
                    usage: Some(start.clone()),
                    ..Default::default()
                },
            ));
            account.take_chunk(&StreamChunk::Usage(start));
            let mut partial = TokenUsage::reported(None, Some(5)).with_cache(read, write, None);
            partial.retract(swage_core::TokenCount::Input);
            account.take_chunk(&StreamChunk::Usage(partial));
            // No closing witness if the person stops the stream here.
            account.interrupted = true;
            let cache = account.judge_prompt_cache().unwrap();
            let (event, call) = account.event(Uuid::new_v4(), Some(&[]), 0, Some(&cache));
            assert!(event.metadata["input_tokens"].is_null());
            assert_eq!(call.input_tokens, None);
            assert_eq!(call.output_tokens, Some(5));
            assert_eq!(call.cache_read_tokens, read.map(u64::from));
            assert_eq!(call.cache_write_tokens, write.map(u64::from));
            assert_eq!(
                crate::model_calls::price(&prices, &call.model, &cache.usage, call.cost_usd),
                None
            );
        }
    }

    #[test]
    fn a_partial_count_is_not_a_free_call_or_a_missing_report() {
        for usage in [
            TokenUsage::reported(None, Some(0)),
            TokenUsage::reported(Some(7), None),
        ] {
            let mut account = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
            account.take_chunk(&StreamChunk::Usage(usage.clone()));
            account.take_chunk(&StreamChunk::ProviderResponseWitness(
                swage_core::ProviderResponseWitness {
                    usage: Some(usage.clone()),
                    ..Default::default()
                },
            ));
            let (event, call) = account.event(Uuid::new_v4(), Some(&[]), 0, None);
            assert_eq!(call.input_tokens, usage.input_tokens.map(u64::from));
            assert_eq!(call.output_tokens, usage.output_tokens.map(u64::from));
            assert!(event.metadata.get("usage_unavailable_reason").is_none());
        }
    }

    /// A call made outside any session, for work a session set going, is
    /// recorded under that session with no turn of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_outside_a_session_is_recorded_under_the_session_that_caused_it() {
        use swage_protocol::hosting::ModelCallPurpose;
        use swage_provider::attribution::made_for;

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let session = stored_session(&storage).await;
        let provider = recording(&storage);
        made_for(
            MadeFor::outside_a_session(ModelCallPurpose::WorkflowWakeCheck, Some(session)),
            provider.complete(request(Some(8))),
        )
        .await
        .unwrap();

        let events = completions(&storage, 1).await;
        assert_eq!(events[0].session_id, Some(session));
        assert_eq!(events[0].metadata["turn_id"], Value::Null);
        assert_eq!(events[0].metadata["purpose"], "workflow_wake_check");

        // What a list of the session's calls shows is kept beside the
        // event, and says what the event says.
        let listed = storage
            .list_model_calls(swage_storage::ModelCallFilter {
                sessions: Some(vec![session]),
                before: None,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(listed.calls.len(), 1);
        let call = &listed.calls[0];
        assert_eq!(call.id, events[0].id);
        assert_eq!(call.session_id, Some(session));
        assert_eq!(call.call.turn_id, None);
        assert_eq!(call.call.purpose.as_deref(), Some("workflow_wake_check"));
        assert_eq!(events[0].metadata["model"], call.call.model.as_str());
        assert_eq!(events[0].metadata["outcome"], call.call.outcome.as_str());
        assert_eq!(
            events[0].metadata["output_tokens"].as_u64(),
            call.call.output_tokens
        );
        assert_eq!(
            events[0].metadata["duration_ms"].as_u64(),
            call.call.duration_ms
        );
    }

    /// Detached records land on a spawned task; wait until `count` exist.
    async fn completions(storage: &SqliteStorage, count: usize) -> Vec<swage_storage::AuditEvent> {
        for _ in 0..200 {
            let events = storage
                .list_audit_events_filtered(AuditEventFilter {
                    event_kind: Some("completion".into()),
                    ..Default::default()
                })
                .await
                .unwrap();
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{count} completion events were never recorded");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_completion_cut_off_at_its_length_limit_is_recorded_with_what_it_returned() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let response = recording(&storage)
            .complete(request(Some(8)))
            .await
            .unwrap();
        assert_eq!(response.finish_reason, FinishReason::Length);

        let events = completions(&storage, 1).await;
        let event = &events[0];
        assert_eq!(event.session_id, None, "made outside any turn");
        assert_eq!(
            event.summary,
            "completion fixture-model cut off at its length limit"
        );
        assert_eq!(event.metadata["finish_reason"], "length");
        assert_eq!(event.metadata["max_tokens"], 8);
        assert_eq!(event.metadata["content"], "a summary that stops mid-");
        assert_eq!(event.metadata["output_tokens"], 8);
        assert_eq!(event.metadata["streamed"], false);
    }

    /// A candidate whose endpoint cannot be reached, so failover moves on.
    struct UnreachableProvider;

    #[async_trait]
    impl LlmProvider for UnreachableProvider {
        fn model_id(&self) -> &str {
            "primary-model"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            Err(ProviderError::Network {
                provider: "primary".into(),
                message: "connection refused".into(),
            })
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("not asked for in these tests")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            unreachable!("not asked for in these tests")
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_completion_behind_failover_names_the_candidate_that_served_it() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let primary = {
            let storage = Arc::clone(&storage) as Arc<dyn Storage>;
            RecordingProvider::new(
                Arc::new(UnreachableProvider),
                Arc::clone(&storage),
                SecretManager::new(storage),
            )
        };
        let chain = swage_provider::failover::FailoverProvider::new(
            vec![Arc::new(primary), Arc::new(recording(&storage))],
            swage_provider::failover::FailoverConfig::default(),
        );
        assert_eq!(chain.model_id(), "primary-model");

        let response = chain.complete(request(None)).await.unwrap();

        assert_eq!(response.model.as_deref(), Some("fixture-model"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_streamed_completion_in_a_turn_is_recorded_against_its_session_and_turn() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "t".into(),
                slug: "t".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let turn_id = Uuid::new_v4();
        let provider = recording(&storage);
        let chunks: Vec<StreamChunk> = COMPLETION_ATTRIBUTION
            .scope(
                CompletionAttribution {
                    session_id: session.id,
                    turn_id: Some(turn_id),
                },
                async { provider.stream(request(None)).collect().await },
            )
            .await;
        assert_eq!(chunks.len(), 6, "the stream reaches its reader unchanged");

        let events = completions(&storage, 1).await;
        let event = &events[0];
        assert_eq!(event.session_id, Some(session.id));
        assert_eq!(event.metadata["turn_id"], turn_id.to_string());
        assert_eq!(event.metadata["content"], "half an answer");
        assert_eq!(event.metadata["reasoning"], "thinking");
        assert_eq!(event.metadata["outcome"], "cut off at its length limit");
        assert_eq!(event.metadata["input_tokens"], 12);
        assert_eq!(event.metadata["streamed"], true);
        assert_eq!(
            event.metadata["provider_witness"]["stop_reason"],
            "max_tokens"
        );
    }

    /// A provider whose streams each report the next of `usages`.
    struct CachingProvider {
        /// What each call reports of its usage, in turn; `None` for a call
        /// that reports none.
        usages: std::sync::Mutex<std::collections::VecDeque<Option<swage_core::TokenUsage>>>,
    }

    #[async_trait]
    impl LlmProvider for CachingProvider {
        fn model_id(&self) -> &str {
            "caching-model"
        }

        fn provider_request_snapshot(&self, request: &CompletionRequest, stream: bool) -> Value {
            let messages: Vec<Value> = request
                .messages
                .iter()
                .map(|message| json!({ "role": message.role(), "content": message.text_content() }))
                .collect();
            json!({ "stream": stream, "body": { "messages": messages } })
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unimplemented!("only streamed here")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!("only streamed here")
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            let usage = self.usages.lock().unwrap().pop_front().unwrap();
            let chunks: Vec<StreamChunk> = [
                Some(StreamChunk::Delta {
                    content: "answer".into(),
                }),
                usage.map(StreamChunk::Usage),
                Some(StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                }),
            ]
            .into_iter()
            .flatten()
            .collect();
            Box::pin(futures::stream::iter(chunks))
        }
    }

    /// Each streamed call of a conversation records how much of its input
    /// the cache served and wrote and how it fared with the cache it could
    /// expect, in its event and in the record kept by provider and model;
    /// a call that reports no usage is recorded as saying nothing of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conversations_calls_record_what_the_cache_served() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "t".into(),
                slug: "t".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let provider = RecordingProvider::new(
            Arc::new(CachingProvider {
                usages: std::sync::Mutex::new(
                    [
                        Some(
                            swage_core::TokenUsage::new(3000, 5)
                                .with_cache(Some(0), Some(3000), Some(3000))
                                .with_lifetimes(300, 3600),
                        ),
                        Some(
                            swage_core::TokenUsage::new(3100, 5)
                                .with_cache(Some(3000), Some(100), Some(100))
                                .with_lifetimes(300, 3600),
                        ),
                        None,
                    ]
                    .into(),
                ),
            }),
            Arc::clone(&storage) as Arc<dyn Storage>,
            SecretManager::new(Arc::clone(&storage) as Arc<dyn Storage>),
        )
        .with_provider_id("house");
        let conversation = |texts: &[&str]| CompletionRequest {
            messages: texts
                .iter()
                .map(|text| ChatMessage::new(swage_core::Role::User, *text))
                .collect(),
            ..request(None)
        };
        for texts in [
            &["hello"][..],
            &["hello", "answer", "again"][..],
            &["hello", "answer", "again", "answer", "more"][..],
        ] {
            let _: Vec<StreamChunk> = COMPLETION_ATTRIBUTION
                .scope(
                    CompletionAttribution {
                        session_id: session.id,
                        turn_id: Some(Uuid::new_v4()),
                    },
                    async { provider.stream(conversation(texts)).collect().await },
                )
                .await;
            // Each call is judged as it ends, the first before the second.
            completion_records_written(std::time::Duration::from_secs(5)).await;
        }

        let events = completions(&storage, 3).await;
        let verdicts: Vec<&Value> = events
            .iter()
            .rev()
            .map(|event| &event.metadata["prompt_cache"]["verdict"])
            .collect();
        assert_eq!(
            verdicts,
            [
                &json!("nothing_to_read"),
                &json!("served"),
                &json!("unreported")
            ]
        );
        assert_eq!(events[1].metadata["prompt_cache"]["read_tokens"], 3000);
        assert_eq!(events[1].metadata["prompt_cache"]["expected_tokens"], 3000);

        let observations = storage
            .list_prompt_cache_observations(chrono::Utc::now() - chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(observations.len(), 3);
        assert_eq!(
            observations
                .iter()
                .filter(|observation| observation.input_tokens.is_none())
                .count(),
            1
        );
        assert!(observations.iter().all(|observation| {
            observation.provider_id == "house"
                && observation.model == "caching-model"
                && observation.session_id == Some(session.id)
        }));
        let record = crate::prompt_cache::summarize(&observations);
        assert_eq!(record[0].cache_read_tokens, 3000);
        assert_eq!(record[0].cache_write_tokens, 3100);
        assert_eq!(record[0].stated_lifetime_seconds, Some(3600));
    }

    /// A streamed call's record holds the request its adapter built, which
    /// is the one sent where nothing replaced it. One whose request never
    /// left, or whose stream was stopped before its transport was handed
    /// the request, holds none.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_streamed_completion_is_recorded_with_the_request_it_sent() {
        let streaming = |storage: &Arc<SqliteStorage>, chunks: Vec<StreamChunk>| {
            let storage = Arc::clone(storage) as Arc<dyn Storage>;
            RecordingProvider::new(
                Arc::new(crate::test_support::MockProvider::new(chunks)),
                Arc::clone(&storage),
                SecretManager::new(storage),
            )
        };
        let asked = || CompletionRequest {
            messages: vec![ChatMessage::new(swage_core::Role::User, "What was sent")],
            ..request(None)
        };
        let done = || StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        };
        let recorded = |chunks: Vec<StreamChunk>| async move {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let _: Vec<StreamChunk> = streaming(&storage, chunks).stream(asked()).collect().await;
            completions(&storage, 1).await.remove(0).metadata
        };

        let sent = recorded(vec![done()]).await;
        assert_eq!(sent["streamed"], true);
        assert_eq!(
            sent["request"]["body"]["messages"][0]["content"][0]["text"],
            "What was sent"
        );

        let left = swage_core::RequestDeparture::default();
        left.mark();
        let sent = recorded(vec![StreamChunk::ProviderRequestHeld(left), done()]).await;
        assert!(sent["request"]["body"].is_object());

        // A wrapper replaced the body: the record keeps the one that left.
        let replaced = recorded(vec![
            StreamChunk::ProviderRequestSent {
                request: json!({ "body": { "marker": "as-it-left" } }),
                destination: None,
            },
            done(),
        ])
        .await;
        assert_eq!(replaced["request"]["body"]["marker"], "as-it-left");

        let never_left = recorded(vec![
            StreamChunk::ProviderRequestNotSent,
            StreamChunk::Error {
                message: "no connection".into(),
            },
        ])
        .await;
        assert_eq!(never_left["request"], Value::Null);

        let held = recorded(vec![
            StreamChunk::ProviderRequestHeld(swage_core::RequestDeparture::default()),
            StreamChunk::Error {
                message: "stopped".into(),
            },
        ])
        .await;
        assert_eq!(held["request"], Value::Null);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_dropped_before_it_ends_is_recorded_as_interrupted() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let mut stream = recording(&storage).stream(request(None));
        stream.next().await;
        stream.next().await;
        drop(stream);

        let events = completions(&storage, 1).await;
        assert_eq!(events[0].metadata["outcome"], "interrupted");
        assert_eq!(events[0].metadata["content"], "half an ");
    }

    #[tokio::test]
    async fn a_refusal_already_in_a_stopped_stream_prevents_another_request() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap()) as Arc<dyn Storage>;
        let provider = RecordingProvider::new(
            Arc::new(crate::test_support::MockProvider::new(vec![
                StreamChunk::ProviderRequestSent {
                    destination: None,
                    request: json!({"body":{"model":"sent"}}),
                },
                StreamChunk::ProviderFailure(ProviderError::Auth {
                    provider: "local".into(),
                    model: None,
                }),
            ])),
            Arc::clone(&storage),
            SecretManager::new(storage),
        )
        .with_pending_checks(PendingChecks::new(
            &Arc::default(),
            swage_config::ProviderAccount::of(&Default::default(), None),
        ));
        LiveWork::default().within(async {
            let mut stream = provider.stream(request(None));
            stream.next().await.unwrap();
            drop(stream);
            assert!(matches!(provider.complete(request(None)).await,
                Err(ProviderError::KeyRefusedBefore { model: Some(model), .. }) if model == "sent"
            ));
        }).await;
        provider.complete(request(None)).await.unwrap();
    }

    /// Reply text a stream is holding back when its reader stops is the
    /// end of what the completion returned. A stream read to its end has
    /// settled what it held, so its record takes only the text it sent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_dropped_while_it_holds_reply_text_keeps_that_text() {
        let holding = |storage: &Arc<SqliteStorage>| {
            let storage = Arc::clone(storage) as Arc<dyn Storage>;
            RecordingProvider::new(
                Arc::new(crate::test_support::MockProvider::new(vec![
                    StreamChunk::Delta {
                        content: "It is ".into(),
                    },
                    StreamChunk::HeldReplyText {
                        content: "<thi".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    },
                ])),
                Arc::clone(&storage),
                SecretManager::new(storage),
            )
        };

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let mut stream = holding(&storage).stream(request(None));
        stream.next().await;
        stream.next().await;
        drop(stream);
        let events = completions(&storage, 1).await;
        assert_eq!(events[0].metadata["outcome"], "interrupted");
        assert_eq!(events[0].metadata["content"], "It is <thi");

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let _: Vec<StreamChunk> = holding(&storage).stream(request(None)).collect().await;
        let events = completions(&storage, 1).await;
        assert_eq!(events[0].metadata["outcome"], "finished");
        assert_eq!(events[0].metadata["content"], "It is ");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_registered_value_returned_inside_json_text_is_masked() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let secret = r#"audit"secret-123"#;
        unsafe { std::env::set_var("SWAGE_COMPLETION_RECORD_SECRET_TEST", secret) };
        SecretManager::new(Arc::clone(&storage) as Arc<dyn Storage>)
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Completion record key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_COMPLETION_RECORD_SECRET_TEST".into()),
                details: Default::default(),
            })
            .await
            .unwrap();
        let content = json!({ "token": secret }).to_string();
        assert!(!content.contains(secret), "the reply carries it escaped");
        recording_with(
            &storage,
            CutOffProvider {
                content,
                ..Default::default()
            },
        )
        .complete(request(None))
        .await
        .unwrap();

        let recorded = completions(&storage, 1).await[0].metadata["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            recorded,
            json!({ "token": "[REDACTED_SECRET]" }).to_string()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_completion_its_caller_stops_waiting_for_is_recorded_as_interrupted() {
        for tools in [false, true] {
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let provider = recording_with(
                &storage,
                CutOffProvider {
                    delay: std::time::Duration::from_secs(30),
                    ..Default::default()
                },
            );
            let limit = std::time::Duration::from_millis(50);
            let stopped = if tools {
                let request = ToolCompletionRequest {
                    messages: vec![],
                    model: None,
                    max_tokens: Some(8),
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: vec![],
                };
                tokio::time::timeout(limit, provider.complete_with_tools(request))
                    .await
                    .is_err()
            } else {
                tokio::time::timeout(limit, provider.complete(request(Some(8))))
                    .await
                    .is_err()
            };
            assert!(stopped, "tools={tools}: the caller stopped waiting");

            let events = completions(&storage, 1).await;
            assert_eq!(
                events[0].metadata["outcome"], "interrupted",
                "tools={tools}"
            );
            assert_eq!(events[0].metadata["max_tokens"], 8, "tools={tools}");
            assert_eq!(
                events[0].metadata["request"]["body"]["marker"], "already-sent",
                "tools={tools}: the record keeps the request already sent"
            );
        }
    }

    #[test]
    fn a_registered_value_is_masked_in_object_keys_as_well_as_values() {
        let secret = r#"audit"secret-123"#.to_owned();
        let mut returned = json!({
            "tool_calls": [{ "arguments": { "command": "printf probe", secret.clone(): secret.clone() } }],
        });
        swage_core::secret_masking::mask_json_strings(&mut returned, std::slice::from_ref(&secret));
        assert_eq!(
            returned,
            json!({
                "tool_calls": [{ "arguments": {
                    "command": "printf probe",
                    "[REDACTED_SECRET]": "[REDACTED_SECRET]",
                } }],
            })
        );
    }

    /// The production chain puts retry above each recorder, streaming
    /// through a spawned forwarder, and routes between the recorders by
    /// model; a turn's streamed completion still names its session and turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_streamed_completion_beneath_retry_and_routing_keeps_its_turn() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "t".into(),
                slug: "t".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let recorded =
            |storage: &Arc<SqliteStorage>| -> Box<dyn LlmProvider> { Box::new(recording(storage)) };
        let chain = crate::startup::build_provider_chain(
            vec![recorded(&storage), recorded(&storage)],
            swage_provider::retry::RetryConfig::default(),
            &(Arc::clone(&storage) as Arc<dyn swage_storage::Storage>),
            &crate::secret::SecretManager::new(
                Arc::clone(&storage) as Arc<dyn swage_storage::Storage>
            ),
        );
        let turn_id = Uuid::new_v4();
        let _: Vec<StreamChunk> = COMPLETION_ATTRIBUTION
            .scope(
                CompletionAttribution {
                    session_id: session.id,
                    turn_id: Some(turn_id),
                },
                async { chain.stream(request(None)).collect().await },
            )
            .await;

        let events = completions(&storage, 1).await;
        assert_eq!(events[0].session_id, Some(session.id));
        assert_eq!(events[0].metadata["turn_id"], turn_id.to_string());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_failure_is_recorded_during_backoff_with_usage_unavailable() {
        use std::time::Duration;
        use swage_provider::retry::{RetryConfig, RetryProvider};

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let backend = Arc::clone(&storage) as Arc<dyn Storage>;
        let provider = RecordingProvider::new(
            Arc::new(crate::test_support::MockProvider::new(vec![
                StreamChunk::ProviderResponseWitness(swage_core::ProviderResponseWitness {
                    http_status: 200,
                    terminal_event: Some("error".into()),
                    ..Default::default()
                }),
                StreamChunk::Error {
                    message: "upstream disconnected".into(),
                },
            ])),
            Arc::clone(&backend),
            SecretManager::new(backend),
        );
        let backoff = Duration::from_secs(30);
        let retry = RetryProvider::new(
            provider,
            RetryConfig {
                max_retries: 1,
                initial_backoff: backoff,
                max_backoff: backoff,
            },
        );
        let mut stream = retry.stream(request(None));
        let wait_ms = loop {
            if let StreamChunk::ProviderRetryStarted { wait_ms, .. } =
                stream.next().await.expect("a retry was scheduled")
            {
                break wait_ms;
            }
        };

        let events = completions(&storage, 1).await;
        assert_eq!(events.len(), 1);
        let metadata = &events[0].metadata;
        assert_eq!(metadata["outcome"], "failed");
        assert_eq!(metadata["error"], "upstream disconnected");
        assert_eq!(metadata["input_tokens"], Value::Null);
        assert_eq!(metadata["output_tokens"], Value::Null);
        assert!(metadata["usage_unavailable_reason"].is_string());
        assert!(metadata["duration_ms"].as_u64().unwrap() < wait_ms);
        drop(stream);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn chat_streams_that_end_early_record_usage_and_distinguish_partial_output() {
        use swage_provider::{ProviderConfig, openai::OpenAiProvider};

        for (content, expected_error) in [
            ("Visible text", "the reply was cut off"),
            ("", "returned no Chat Completions model output"),
        ] {
            let body = format!(
                "data: {}\n\ndata: {}\n\ndata: {}\n\n",
                json!({"choices": [{"delta": {"content": content}}]}),
                json!({"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 2}}),
                json!({"choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 4}}),
            );
            let router = axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(move || async move {
                    ([("content-type", "text/event-stream")], body)
                }),
            );
            let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = socket.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });

            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let backend = Arc::clone(&storage) as Arc<dyn Storage>;
            let provider = RecordingProvider::new(
                Arc::new(OpenAiProvider::from_config(ProviderConfig::keyless(
                    "fixture-model",
                    format!("http://{address}/v1"),
                ))),
                Arc::clone(&backend),
                SecretManager::new(backend),
            );
            let chunks: Vec<_> = provider.stream(request(None)).collect().await;
            server.abort();

            let events = completions(&storage, 1).await;
            let metadata = &events[0].metadata;
            assert_eq!(metadata["outcome"], "failed");
            assert_eq!(metadata["content"], content);
            assert!(
                metadata["error"].as_str().unwrap().contains(expected_error),
                "{chunks:?}"
            );
            assert_eq!(metadata["input_tokens"], 12);
            assert_eq!(metadata["output_tokens"], 4);
            assert!(metadata.get("usage_unavailable_reason").is_none());
        }
    }

    #[test]
    fn completion_audit_reconciles_usage_in_either_chunk_order() {
        let usage = StreamChunk::Usage(swage_core::TokenUsage::new(12, 4));
        let witness = StreamChunk::ProviderResponseWitness(swage_core::ProviderResponseWitness {
            usage: Some(swage_core::TokenUsage::new(12, 4)),
            ..Default::default()
        });
        for chunks in [[&witness, &usage], [&usage, &witness]] {
            let mut account = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
            for chunk in chunks {
                account.take_chunk(chunk);
            }
            let (event, _) = account.event(Uuid::new_v4(), Some(&[]), 0, None);
            assert_eq!(event.metadata["input_tokens"], 12);
            assert_eq!(event.metadata["output_tokens"], 4);
        }
    }

    #[test]
    fn completion_audit_masks_or_omits_the_provider_witness() {
        let secret = "registered-witness-token".to_owned();
        for secrets in [Some(std::slice::from_ref(&secret)), None] {
            let mut account = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
            account.take_chunk(&StreamChunk::ProviderResponseWitness(
                swage_core::ProviderResponseWitness {
                    model: Some(format!("served-{secret}")),
                    stop_reason: Some(format!("Blocked because of {secret}")),
                    ..Default::default()
                },
            ));
            let (event, call) = account.event(Uuid::new_v4(), secrets, 0, None);
            assert!(!event.metadata.to_string().contains(&secret));
            assert!(!event.summary.contains(&secret));
            assert_eq!(
                call.model,
                if secrets.is_some() {
                    "served-[REDACTED_SECRET]"
                } else {
                    "[REDACTED_SECRET]"
                }
            );
            assert_eq!(event.metadata["model"], call.model);
            if secrets.is_some() {
                assert_eq!(
                    event.metadata["provider_witness"]["stop_reason"],
                    "Blocked because of [REDACTED_SECRET]"
                );
            } else {
                assert!(event.metadata["provider_witness"].is_null());
            }
        }
    }

    #[test]
    fn a_streams_token_counts_take_the_witness_where_its_usage_chunks_fall_short() {
        let mut account = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
        account.take_chunk(&StreamChunk::Usage(swage_core::TokenUsage::new(0, 5)));
        account.take_chunk(&StreamChunk::ProviderResponseWitness(
            swage_core::ProviderResponseWitness {
                usage: Some(swage_core::TokenUsage::new(40, 5)),
                ..Default::default()
            },
        ));
        let (event, _) = account.event(Uuid::new_v4(), Some(&[]), 0, None);
        assert_eq!(event.metadata["input_tokens"], 40);
        assert_eq!(event.metadata["output_tokens"], 5);
    }

    /// A completion's record and the account of the reasoning its request
    /// left out are written together: a write that cannot keep the one
    /// keeps neither, so no completion stands recorded without it.
    #[tokio::test]
    async fn a_completion_is_never_recorded_without_the_reasoning_it_left_out() {
        for refused in [false, true] {
            let storage = Arc::new(crate::test_support::MockStorage::new());
            if refused {
                storage.fail_audit_writes_of("supplied_reasoning_left_out");
            }
            let shared = Arc::clone(&storage) as Arc<dyn Storage>;
            let recorder = CompletionRecorder {
                storage: Arc::clone(&shared),
                secret_manager: SecretManager::new(shared),
            };
            let mut account = CompletionAccount::new(&CutOffProvider::default(), None, None, false);
            account.left_out_reasoning = Some(LeftOutReasoning {
                refused: RefusedReasoning {
                    model: "fixture-model".into(),
                    why: "it takes no supplied reasoning".into(),
                },
                messages: vec![1],
            });
            recorder.record(account, 1, None).await;
            let kinds: Vec<String> = storage
                .list_audit_events()
                .await
                .unwrap()
                .into_iter()
                .map(|event| event.event_kind)
                .collect();
            let expected: &[&str] = if refused {
                &[]
            } else {
                &["completion", "supplied_reasoning_left_out"]
            };
            assert_eq!(kinds, expected, "refused: {refused}");
        }
    }

    #[test]
    fn a_withdrawn_call_is_recorded_as_interrupted_not_failed() {
        let token = tokio_util::sync::CancellationToken::new();
        let mut account = swage_provider::withdrawal::withdrawn_with(&token, || {
            CompletionAccount::new(&CutOffProvider::default(), None, None, true)
        });
        token.cancel();
        account.take_chunk(&StreamChunk::ProviderCallStopped {
            message: "the call was withdrawn".into(),
            sent: false,
        });
        let (event, call) = account.event(Uuid::new_v4(), Some(&[]), 0, None);
        assert_eq!(call.outcome, "interrupted");
        assert_eq!(event.metadata["outcome"], "interrupted");
        assert!(event.metadata["error"].is_null());

        // A wrapper stop when the caller did not withdraw still records as failed.
        let mut stopped = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
        stopped.take_chunk(&StreamChunk::ProviderCallStopped {
            message: "blocked by wrapper".into(),
            sent: false,
        });
        let (event, call) = stopped.event(Uuid::new_v4(), Some(&[]), 0, None);
        assert_eq!(call.outcome, "failed");
        assert_eq!(event.metadata["error"], "blocked by wrapper");
    }

    #[test]
    fn a_call_records_the_model_sent_by_a_wrapper_or_named_in_the_response() {
        // Streaming: wrapper rewrites request body model, then response witness names served model.
        let mut streamed = CompletionAccount::new(
            &CutOffProvider::default(),
            Some("requested-model"),
            None,
            true,
        );
        streamed.take_chunk(&StreamChunk::ProviderRequestSent {
            request: json!({ "body": { "model": "wrapper-model" } }),
            destination: None,
        });
        assert_eq!(streamed.model, "wrapper-model");
        streamed.take_chunk(&StreamChunk::ProviderResponseWitness(
            swage_core::ProviderResponseWitness {
                model: Some("served-model".into()),
                ..Default::default()
            },
        ));
        let (_, call) = streamed.event(Uuid::new_v4(), Some(&[]), 0, None);
        assert_eq!(call.model, "served-model");

        // Non-streaming: wrapper rewrites body model while adapter still reports its original model.
        let mut non_streamed = CompletionAccount::new(
            &CutOffProvider::default(),
            Some("requested-model"),
            None,
            false,
        );
        non_streamed.observe_call(&CallObservation::RequestSent {
            model: "requested-model".into(),
            request: json!({ "body": { "model": "wrapper-model" } }),
        });
        let (_, call) = non_streamed.event(Uuid::new_v4(), Some(&[]), 0, None);
        assert_eq!(call.model, "wrapper-model");
    }

    #[test]
    fn out_of_order_calls_at_distinct_provider_indices_do_not_overwrite_each_other() {
        let mut account = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
        let chunk = |index: u64, earlier: Vec<(u64, String)>, id: &str| StreamChunk::ToolUseAt {
            index,
            earlier,
            call: swage_core::ToolCall {
                call_id: id.into(),
                name: "search".into(),
                arguments: json!({ "index": index }),
            },
        };
        account.take_chunk(&chunk(2, vec![(0, "search".into())], "at-2"));
        account.take_chunk(&chunk(1, vec![(0, "search".into())], "at-1"));
        account.take_chunk(&chunk(0, vec![], "at-0"));
        let ids: Vec<_> = account
            .tool_calls_in_order()
            .iter()
            .map(|c| c["call_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["at-0", "at-1", "at-2"]);

        // The provider can say later that the calls stand otherwise.
        account.take_chunk(&StreamChunk::ToolOrder {
            calls: [(1, 0), (0, 3), (2, 4)]
                .map(|(index, place)| swage_core::OrderedCall {
                    index,
                    place,
                    name: "search".into(),
                })
                .into(),
        });
        let moved: Vec<_> = account
            .tool_calls_in_order()
            .iter()
            .map(|c| c["call_id"].as_str().unwrap())
            .collect();
        assert_eq!(moved, ["at-1", "at-0", "at-2"]);

        // Chat Completions emits ToolUseAt for call 1 while call 0 is still open,
        // then unindexed ToolUse when call 0 finishes; the audit record must keep
        // call 0 before call 1.
        let mut mixed = CompletionAccount::new(&CutOffProvider::default(), None, None, true);
        mixed.take_chunk(&chunk(1, vec![(0, "search".into())], "call-1"));
        mixed.take_chunk(&StreamChunk::ToolUse {
            call_id: "call-0".into(),
            name: "search".into(),
            arguments: json!({ "index": 0 }),
        });
        let mixed_ids: Vec<_> = mixed
            .tool_calls_in_order()
            .iter()
            .map(|c| c["call_id"].as_str().unwrap())
            .collect();
        assert_eq!(mixed_ids, ["call-0", "call-1"]);
    }
}
