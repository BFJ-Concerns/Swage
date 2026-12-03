//! Model completions requested through the plugin host.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use swage_context::succession::SummaryCapture;
use swage_core::{ChatMessage, CompletionRequest, Role};
use swage_plugin::HostCallFailure;
use swage_protocol::plugin::isolate::{
    CompletionRole, PluginCompletionReply, PluginCompletionRequest,
};
use swage_provider::{
    LlmProvider,
    attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution},
};
use swage_storage::NewAuditEvent;
use uuid::Uuid;

use super::invocation::{EffectError, InvocationCall, InvocationEffect, InvocationLifetime};
use crate::state::AppState;

tokio::task_local! {
    /// The succession slot records the provider exchange for each host call.
    pub(super) static SUMMARY_CAPTURE: Arc<SummaryCapture>;
}

/// The function served by the host, with a backlink to the turn's tool call
/// when it has one. The provider and audit record use the same turn.
#[derive(Clone)]
pub(super) struct CompletionCaller {
    pub kind: &'static str,
    pub name: String,
    pub turn_id: Option<Uuid>,
    pub parent_call_id: Option<String>,
    pub default_model: Option<String>,
}

/// Resolve the provider and the default model from the same serving configuration.
pub(super) async fn complete_for_conversation(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    lifetime: &InvocationLifetime,
    caller: &CompletionCaller,
    request: Value,
) -> Result<Value, HostCallFailure> {
    let mut caller = caller.clone();
    let model = config.default_model_id();
    caller.default_model = (!model.is_empty()).then(|| model.to_owned());
    let provider = crate::startup::conversation_completion_provider(state, config).await;
    complete(state, lifetime, &caller, provider, request).await
}

pub(super) async fn complete(
    state: &AppState,
    lifetime: &InvocationLifetime,
    caller: &CompletionCaller,
    provider: Arc<dyn LlmProvider>,
    request: Value,
) -> Result<Value, HostCallFailure> {
    let reply = lifetime
        .effect(ModelCompletion {
            state: state.clone(),
            caller: caller.clone(),
            provider,
            request,
            summary_capture: SUMMARY_CAPTURE.try_with(Arc::clone).ok(),
        })
        .await?;
    Ok(serde_json::to_value(reply).expect("typed completion reply serialises"))
}

struct ModelCompletion {
    state: AppState,
    caller: CompletionCaller,
    provider: Arc<dyn LlmProvider>,
    request: Value,
    summary_capture: Option<Arc<SummaryCapture>>,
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
        request_completion(
            call,
            &self.caller,
            self.provider.as_ref(),
            &self.request,
            self.summary_capture.as_deref(),
        )
        .await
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

async fn request_completion(
    call: &InvocationCall,
    caller: &CompletionCaller,
    provider: &dyn LlmProvider,
    request: &Value,
    summary_capture: Option<&SummaryCapture>,
) -> Result<PluginCompletionReply, HostCallFailure> {
    let input = PluginCompletionRequest::deserialize(request).map_err(|error| HostCallFailure {
        name: "TypeError".into(),
        message: format!("invalid model completion request: {error}"),
    })?;
    let model = input.model.or_else(|| caller.default_model.clone());
    let completion = CompletionRequest {
        messages: input
            .messages
            .into_iter()
            .map(|message| {
                let role = match message.role {
                    CompletionRole::System => Role::System,
                    CompletionRole::User => Role::User,
                    CompletionRole::Assistant => Role::Assistant,
                };
                ChatMessage::new(role, message.content)
            })
            .collect(),
        model: model.clone(),
        effort: None,
        max_tokens: input.max_tokens,
        temperature: input.temperature,
        stop_sequences: None,
        metadata: None,
        tool_definitions: Vec::new(),
    };
    let future = super::provider::completion_for_plugin(&call.plugin, async {
        if let Some(capture) = summary_capture {
            provider
                .complete_reporting(completion, &|observation| capture.observe(observation))
                .await
        } else {
            provider.complete(completion).await
        }
    });
    let response = match call.session_id {
        Some(session_id) => {
            COMPLETION_ATTRIBUTION
                .scope(
                    CompletionAttribution {
                        session_id,
                        turn_id: caller.turn_id,
                    },
                    future,
                )
                .await
        }
        None => future.await,
    }
    .map_err(|error| HostCallFailure {
        name: "ProviderError".into(),
        message: error.to_string(),
    })?;
    Ok(PluginCompletionReply {
        content: response.content,
        model: response
            .model
            .or(model)
            .unwrap_or_else(|| provider.model_id().to_owned()),
        input_tokens: response.usage_reported.then_some(response.input_tokens),
        output_tokens: response.usage_reported.then_some(response.output_tokens),
        cost: response.cost,
        finish_reason: response.finish_reason,
        provider_stop_reason: response.provider_stop_reason,
    })
}
