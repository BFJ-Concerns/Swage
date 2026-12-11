//! The three translations an isolate supplies for a JSON model endpoint.
//!
//! Rust reads the catalogue with GET and posts the body returned by
//! `request` to the completion route. Both routes are relative to the
//! configured endpoint. Transport, credentials, cancellation and the record
//! of the body actually sent belong to the host. Each successful HTTP
//! response is one JSON document.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::client::settings::DiscoveredModel;
use crate::provider::{
    EffortControl, FinishReason, TokenUsage, ToolCall, message::ProviderMessage,
};

/// The input to `request`. Messages retain their content parts, reasoning,
/// tool calls and correlated results in Swage's lossless conversation shape.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderInput {
    /// The selected, provider-local model id.
    pub model: String,
    #[schemars(with = "Vec<AdapterMessage>")]
    pub messages: Vec<ProviderMessage>,
    #[ts(type = "unknown[]")]
    pub tool_definitions: Vec<Value>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub stop_sequences: Option<Vec<String>>,
    pub effort: Option<EffortControl>,
    /// The generation preset's free-form `metadata`, for the adapter to put
    /// where its endpoint takes it; absent when the preset sets none.
    #[ts(optional, type = "unknown")]
    pub metadata: Option<Value>,
}

/// A message as an adapter is handed it: [`ProviderMessage`] without its
/// `delivered` mark, which says how a conversation is cut down and is never
/// handed to an adapter. Its schema stands in for the messages of
/// [`ProviderInput`]; the messages themselves are `ProviderMessage`s with
/// the mark cleared.
struct AdapterMessage;

impl JsonSchema for AdapterMessage {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "AdapterMessage".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = ProviderMessage::json_schema(generator);
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            properties.remove("delivered");
        }
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|field| field != "delivered");
        }
        schema.insert(
            "description".into(),
            "A message in Swage's lossless conversation shape, as an adapter is handed it.".into(),
        );
        schema
    }
}

/// Ordered model output. Tool calls pass to the turn's normal dispatcher.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderOutput {
    Text {
        content: String,
    },
    Reasoning {
        content: String,
        #[ts(optional, type = "unknown")]
        details: Option<Value>,
    },
    ToolCall(ToolCall),
}

/// What `reply` reads from one successful completion. Usage is absent
/// when the endpoint gave no counts. The host supplies attempt evidence.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderReply {
    pub output: Vec<ProviderOutput>,
    pub finish_reason: FinishReason,
    pub provider_stop_reason: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PluginProviderSurface {
    models: Vec<DiscoveredModel>,
    request_input: ProviderInput,
    reply: ProviderReply,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The messages an adapter is handed carry no mark of delivered
    /// material, and their schema names none.
    #[test]
    fn the_adapter_contract_names_no_delivered_mark() {
        let schema = serde_json::to_string(&schemars::schema_for!(ProviderInput)).unwrap();
        assert!(schema.contains("AdapterMessage"), "{schema}");
        assert!(!schema.contains("\"delivered\""), "{schema}");
    }
}
