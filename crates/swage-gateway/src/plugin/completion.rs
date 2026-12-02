//! Model completions made through a plugin's host.

use serde_json::{Value, json};
use swage_core::{ChatMessage, CompletionRequest, Role};
use swage_plugin::HostCallFailure;
use swage_provider::{
    LlmProvider,
    attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution, current_attribution},
};
use swage_storage::NewAuditEvent;
use uuid::Uuid;

use super::invocation::{EffectError, InvocationCall, InvocationEffect};
use crate::state::AppState;

tokio::task_local! {
    /// The succession slot records the provider exchange for each host call.
    pub(super) static SUMMARY_CAPTURE: std::sync::Arc<swage_context::succession::SummaryCapture>;
}

/// Ask the gateway's active provider for a completion on a plugin's
/// behalf and record it as the plugin's: `request` is
/// `{ messages: [{ role, content }], model?, max_tokens?, temperature? }`.
pub async fn complete_via_provider(
    state: &AppState,
    plugin: &str,
    session_id: Option<Uuid>,
    request: Value,
) -> Result<Value, HostCallFailure> {
    let provider = state.active_provider();
    complete_on_provider(state, plugin, session_id, provider.as_ref(), request).await
}

pub(super) async fn complete_on_provider(
    state: &AppState,
    plugin: &str,
    session_id: Option<Uuid>,
    provider: &dyn LlmProvider,
    request: Value,
) -> Result<Value, HostCallFailure> {
    let reply = request_completion(plugin, session_id, provider, &request).await?;
    let event = completion_event(Uuid::new_v4(), plugin, session_id, &request, Some(&reply));
    if let Err(error) = state.storage.create_audit_event(event).await {
        tracing::warn!(plugin, %error, "plugin completion could not be recorded");
    }
    Ok(reply)
}

/// The action owns provider work and its account until the account is
/// written, even if the isolate abandons the call while the provider waits.
pub(super) struct ModelCompletion {
    pub state: AppState,
    pub request: Value,
}

#[async_trait::async_trait]
impl InvocationEffect for ModelCompletion {
    type Output = Value;

    async fn run(&mut self, call: &InvocationCall) -> Result<Value, HostCallFailure> {
        let provider = self.state.active_provider();
        request_completion(
            &call.plugin,
            call.session_id,
            provider.as_ref(),
            &self.request,
        )
        .await
    }

    async fn settle(
        &mut self,
        call: &InvocationCall,
        result: &Result<Value, EffectError>,
    ) -> Result<(), HostCallFailure> {
        let mut event = completion_event(
            call.call_id,
            &call.plugin,
            call.session_id,
            &self.request,
            result.as_ref().ok(),
        );
        // These are the host request and answer. The provider accounts for
        // its own attempts, including retries and their wire representation.
        event.metadata["request"] = self.request.take();
        let outcome = match result {
            Ok(reply) => {
                event.metadata["result"] = reply.clone();
                "succeeded"
            }
            Err(EffectError::Failed(error)) => {
                event.metadata["error"] = json!({"kind": error.name, "message": error.message});
                "failed"
            }
            Err(EffectError::Interrupted) => "interrupted",
        };
        event.summary = format!("Plugin {} completion {outcome}", call.plugin);
        match crate::turn::registered_secret_values(&self.state.secret_manager).await {
            Ok(values) => {
                swage_core::secret_masking::mask_json_strings(&mut event.metadata, &values);
            }
            Err(error) => {
                tracing::warn!(%error, "plugin completion content omitted because redaction was unavailable");
                event.metadata = json!({"content_omitted": true});
            }
        }
        event.metadata["call_id"] = json!(call.call_id);
        event.metadata["invocation_id"] = json!(call.invocation_id);
        event.metadata["outcome"] = json!(outcome);
        self.state
            .storage
            .create_audit_event(event)
            .await
            .map_err(|error| HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!(
                    "the completion {outcome} but its outcome could not be recorded ({error})"
                ),
            })?;
        Ok(())
    }
}

fn completion_event(
    id: Uuid,
    plugin: &str,
    session_id: Option<Uuid>,
    request: &Value,
    reply: Option<&Value>,
) -> NewAuditEvent {
    NewAuditEvent {
        id: id.to_string(),
        session_id,
        entity_kind: "plugin".to_owned(),
        entity_id: plugin.to_owned(),
        event_kind: "plugin_completion".to_owned(),
        summary: format!("Plugin {plugin} asked the model for a completion"),
        metadata: json!({
            "model": reply
                .and_then(|reply| reply.get("model"))
                .and_then(Value::as_str)
                .or_else(|| request.get("model").and_then(Value::as_str)),
            "turn_id": current_attribution().and_then(|scope| scope.turn_id),
            "input_tokens": reply.and_then(|reply| reply.get("input_tokens")),
            "output_tokens": reply.and_then(|reply| reply.get("output_tokens")),
        }),
    }
}

async fn request_completion(
    plugin: &str,
    session_id: Option<Uuid>,
    provider: &dyn LlmProvider,
    request: &Value,
) -> Result<Value, HostCallFailure> {
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| HostCallFailure {
            name: "TypeError".into(),
            message: "complete takes { messages: [{ role, content }], model?, max_tokens?, temperature? }".into(),
        })?
        .iter()
        .map(|message| {
            let role = match message.get("role").and_then(Value::as_str) {
                Some("system") => Role::System,
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                other => {
                    return Err(HostCallFailure {
                        name: "TypeError".into(),
                        message: format!(
                            "a message's role must be system, user or assistant, not {other:?}"
                        ),
                    });
                }
            };
            let content = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok(ChatMessage::new(role, content))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let model = request
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let max_tokens = request
        .get("max_tokens")
        .and_then(Value::as_u64)
        .and_then(|limit| u32::try_from(limit).ok());
    let temperature = request.get("temperature").and_then(Value::as_f64);
    let completion = CompletionRequest {
        messages,
        model: model.clone(),
        effort: None,
        max_tokens,
        temperature,
        stop_sequences: None,
        metadata: None,
        tool_definitions: Vec::new(),
    };
    // A call made for a session is that session's completion wherever the
    // plugin was invoked from, so the provider serves it as the session's —
    // a plugin adapter under the topic's enablement — and the completion is
    // recorded against it.
    let observe = |observation| {
        let _ = SUMMARY_CAPTURE.try_with(|capture| capture.observe(observation));
    };
    let completion = super::provider::completion_for_plugin(
        plugin,
        provider.complete_reporting(completion, &observe),
    );
    let response = match (current_attribution(), session_id) {
        (None, Some(session_id)) => {
            COMPLETION_ATTRIBUTION
                .scope(
                    CompletionAttribution {
                        session_id,
                        turn_id: None,
                    },
                    completion,
                )
                .await
        }
        _ => completion.await,
    }
    .map_err(|error| HostCallFailure {
        name: "ProviderError".into(),
        message: error.to_string(),
    })?;
    let answered_by = response
        .model
        .clone()
        .or(model)
        .unwrap_or_else(|| provider.model_id().to_owned());
    // Counts the provider did not report stay absent rather than read as
    // a completion that spent nothing.
    let (input_tokens, output_tokens) = if response.usage_reported {
        (Some(response.input_tokens), Some(response.output_tokens))
    } else {
        (None, None)
    };
    let mut reply = json!({
        "content": response.content,
        "model": answered_by,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "cost": response.cost,
        "finish_reason": response.finish_reason,
    });
    if let Some(reason) = response.provider_stop_reason {
        reply["provider_stop_reason"] = json!(reason);
    }
    Ok(reply)
}
