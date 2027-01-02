//! Model completions requested through the plugin host.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use swage_config::{ProviderRoute, ResolvedConfig, resolve_provider_route};
use swage_context::succession::SummaryCapture;
use swage_core::{ChatMessage, CompletionRequest};
use swage_plugin::HostCallFailure;
use swage_protocol::plugin::isolate::{PluginCompletionReply, PluginCompletionRequest};
use swage_provider::{
    LlmProvider,
    attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution},
};
use swage_storage::NewAuditEvent;
use uuid::Uuid;

use super::invocation::{EffectError, InvocationCall, InvocationEffect, InvocationLifetime};
use crate::state::AppState;

#[derive(Default)]
pub(super) struct SummaryAttempt {
    pub exchange: SummaryCapture,
    pub refusal: std::sync::OnceLock<swage_core::ProviderError>,
}

tokio::task_local! {
    /// The succession slot records the provider exchange for each host call.
    pub(super) static SUMMARY_CAPTURE: Arc<SummaryAttempt>;
}

/// The function served by the host, with a backlink to the turn's tool call
/// when it has one. The provider and audit record use the same turn.
#[derive(Clone)]
pub(super) struct CompletionCaller {
    /// Work behind an invocation outside a turn, such as a reply control.
    pub causes: Vec<Uuid>,
    pub kind: &'static str,
    pub name: String,
    pub turn_id: Option<Uuid>,
    pub parent_call_id: Option<String>,
}

pub(super) async fn complete(
    state: &AppState,
    config: Arc<ResolvedConfig>,
    lifetime: &InvocationLifetime,
    caller: &CompletionCaller,
    conversation_provider: Option<Arc<dyn LlmProvider>>,
    request: Value,
) -> Result<Value, HostCallFailure> {
    let reply = lifetime
        .model_effect(ModelCompletion {
            state: state.clone(),
            config,
            caller: caller.clone(),
            conversation_provider,
            route: None,
            request,
            summary_capture: SUMMARY_CAPTURE.try_with(Arc::clone).ok(),
        })
        .await?;
    Ok(serde_json::to_value(reply).expect("typed completion reply serialises"))
}

struct ModelCompletion {
    state: AppState,
    config: Arc<ResolvedConfig>,
    caller: CompletionCaller,
    conversation_provider: Option<Arc<dyn LlmProvider>>,
    route: Option<(String, String)>,
    request: Value,
    summary_capture: Option<Arc<SummaryAttempt>>,
}

#[async_trait::async_trait]
impl InvocationEffect for ModelCompletion {
    type Output = PluginCompletionReply;

    async fn run(&mut self, call: &InvocationCall) -> Result<Self::Output, HostCallFailure> {
        self.record(
            call,
            "plugin_completion_started",
            Uuid::new_v4(),
            "started",
            json!({"requested_model": self.request.get("model")}),
        )
        .await?;
        let input = PluginCompletionRequest::deserialize(&self.request).map_err(|error| {
            HostCallFailure {
                name: "TypeError".into(),
                message: format!("invalid model completion request: {error}"),
            }
        })?;
        let explicit = input.model.is_some();
        let route = match input.model.as_deref() {
            Some(name) => Some(named_route(&self.config, name)?),
            None => resolve_provider_route(&self.config.models, &self.config.providers, None),
        };
        self.route = route.map(|route| (route.model_key.to_owned(), route.provider_id.to_owned()));
        // Provider resolution can itself make calls. Establish the same
        // attribution for those checks as for the completion they serve.
        let purpose = swage_provider::attribution::MadeFor::outside_a_session(
            swage_provider::attribution::ModelCallPurpose::Plugin,
            call.session_id
                .into_iter()
                .chain(self.caller.causes.iter().copied()),
        );
        let future = swage_provider::attribution::made_for(purpose, async {
            let (provider, model) = if let Some(route) = route.filter(|_| explicit) {
                let provider =
                    crate::startup::pinned_completion_provider(&self.state, &self.config, route)
                        .await
                        .map_err(|error| {
                            provider_error(
                                error.for_route(route.provider_id, &route.model.model_id),
                                self.summary_capture.as_deref(),
                            )
                        })?;
                (provider, Some(route.model.model_id.clone()))
            } else {
                let provider = match &self.conversation_provider {
                    Some(provider) => Arc::clone(provider),
                    None => {
                        crate::startup::conversation_completion_provider(&self.state, &self.config)
                            .await
                    }
                };
                let model = self.config.default_model_id();
                (provider, (!model.is_empty()).then(|| model.to_owned()))
            };
            // Two entries can name one model id on two providers, so the
            // entry says which model this is.
            if let Some(capture) = &self.summary_capture
                && (!explicit
                    || route.is_some_and(|route| route.model_key == self.config.models.default))
            {
                let model = model.as_deref().unwrap_or_else(|| provider.model_id());
                capture.exchange.by_conversation_route(model);
            }
            let effort = input.effort.map(|requested| {
                crate::turn::resolve_turn_effort(
                    &self.config,
                    route.map_or(&self.config.models.default, |route| route.model_key),
                    Some(provider.as_ref()),
                    requested,
                )
            });
            request_completion(
                call,
                provider.as_ref(),
                input,
                model,
                effort,
                self.summary_capture.as_deref(),
            )
            .await
        });
        match call.session_id {
            Some(session_id) => {
                COMPLETION_ATTRIBUTION
                    .scope(
                        CompletionAttribution {
                            session_id,
                            turn_id: self.caller.turn_id,
                        },
                        future,
                    )
                    .await
            }
            None => future.await,
        }
    }

    async fn settle(
        &mut self,
        call: &InvocationCall,
        result: &Result<Self::Output, EffectError>,
    ) -> Result<(), HostCallFailure> {
        let (outcome, mut detail) = match result {
            Ok(reply) => (
                "succeeded",
                json!({
                    "model": reply.model,
                    "input_tokens": reply.input_tokens,
                    "output_tokens": reply.output_tokens,
                    "result": reply,
                }),
            ),
            Err(EffectError::Failed(error)) => (
                "failed",
                json!({"error": {"kind": error.name, "message": error.message}}),
            ),
            Err(EffectError::Interrupted) => ("interrupted", json!({})),
        };
        if detail.get("model").is_none() {
            detail["model"] = json!(self.request.get("model").and_then(Value::as_str));
        }
        if let Some((model_key, provider_id)) = &self.route {
            detail["model_key"] = json!(model_key);
            detail["provider_id"] = json!(provider_id);
        }
        detail["request"] = self.request.take();
        self.record(call, "plugin_completion", call.call_id, outcome, detail)
            .await
    }
}

impl ModelCompletion {
    async fn record(
        &self,
        call: &InvocationCall,
        event_kind: &str,
        id: Uuid,
        outcome: &str,
        mut detail: Value,
    ) -> Result<(), HostCallFailure> {
        match crate::turn::registered_secret_values(&self.state.secret_manager).await {
            Ok(values) => {
                swage_core::secret_masking::mask_json_strings(&mut detail, &values);
            }
            Err(error) => {
                tracing::warn!(%error, "plugin completion content omitted because redaction was unavailable");
                detail = json!({"content_omitted": true});
            }
        }
        detail["call_id"] = json!(call.call_id);
        detail["invocation_id"] = json!(call.invocation_id);
        detail["function_kind"] = json!(self.caller.kind);
        detail["function"] = json!(self.caller.name);
        detail["turn_id"] = json!(self.caller.turn_id);
        detail["parent_call_id"] = json!(self.caller.parent_call_id);
        detail["outcome"] = json!(outcome);
        self.state
            .storage
            .create_audit_event(NewAuditEvent {
                id: id.to_string(),
                session_id: call.session_id,
                entity_kind: "plugin".into(),
                entity_id: call.plugin.clone(),
                event_kind: event_kind.into(),
                summary: format!("Plugin {} completion {outcome}", call.plugin),
                metadata: detail,
            })
            .await
            .map_err(|error| HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!("the completion account could not be written ({error})"),
            })?;
        Ok(())
    }
}

fn named_route<'a>(
    config: &'a ResolvedConfig,
    name: &str,
) -> Result<ProviderRoute<'a>, HostCallFailure> {
    let invalid = |message| HostCallFailure {
        name: "ModelSelectionError".into(),
        message,
    };
    let (model_key, model) = config
        .models
        .lookup(name)
        .map_err(|_| {
            invalid(format!(
                "model alias '{name}' matches more than one catalogue entry"
            ))
        })?
        .ok_or_else(|| invalid(format!("model '{name}' is not in the catalogue")))?;
    let (provider_id, endpoint) = config
        .providers
        .entries
        .get_key_value(&model.provider_id)
        .ok_or_else(|| {
            invalid(format!(
                "model '{model_key}' names missing provider '{}'",
                model.provider_id
            ))
        })?;
    Ok(ProviderRoute {
        model_key,
        provider_id,
        endpoint,
        model,
    })
}

fn provider_error(
    error: swage_core::ProviderError,
    capture: Option<&SummaryAttempt>,
) -> HostCallFailure {
    if (error.is_key_failure() || swage_provider::refused_for_length(&error))
        && let Some(capture) = capture
    {
        let _ = capture.refusal.set(error.clone());
    }
    HostCallFailure {
        name: "ProviderError".into(),
        message: error.to_string(),
    }
}

async fn request_completion(
    call: &InvocationCall,
    provider: &dyn LlmProvider,
    input: PluginCompletionRequest,
    model: Option<String>,
    effort: Option<swage_core::ResolvedEffort>,
    summary_capture: Option<&SummaryAttempt>,
) -> Result<PluginCompletionReply, HostCallFailure> {
    let completion = CompletionRequest {
        messages: input
            .messages
            .into_iter()
            .map(|message| ChatMessage::new(message.role.into(), message.content))
            .collect(),
        model: model.clone(),
        effort,
        max_tokens: input.max_tokens,
        temperature: input.temperature,
        stop_sequences: None,
        metadata: None,
        tool_definitions: Vec::new(),
    };
    let response = super::provider::completion_for_plugin(&call.plugin, async {
        if let Some(capture) = summary_capture {
            provider
                .complete_reporting(completion, &|observation| {
                    capture.exchange.observe(observation)
                })
                .await
        } else {
            provider.complete(completion).await
        }
    })
    .await
    .map_err(|error| provider_error(error, summary_capture))?;
    Ok(PluginCompletionReply {
        content: response.content,
        model: response
            .model
            .or(model)
            .unwrap_or_else(|| provider.model_id().to_owned()),
        input_tokens: response.usage.as_ref().and_then(|usage| usage.input_tokens),
        output_tokens: response
            .usage
            .as_ref()
            .and_then(|usage| usage.output_tokens),
        cost: response.cost,
        finish_reason: response.finish_reason,
        provider_stop_reason: response.provider_stop_reason,
    })
}
