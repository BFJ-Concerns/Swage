//! What the turn recorded of its provider exchanges, in round order.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::provider::{ProviderResponseWitness, ResolvedEffort, ResolvedOutputLimit};

/// A snapshot can be read while the turn is still gathering these records.
/// Concrete attempts are identified by the report's provider_attempts.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderVisibleSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_model: Option<EffectiveModel>,
    /// Serving identities reported by a runtime that owns its own calls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub runtime_serving_models: Vec<super::turn::TurnServingModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ResolvedEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<ResolvedOutputLimit>,
    /// Where the turn's model takes no tools: that answer, where it comes
    /// from and why. The turn was offered no tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_withheld: Option<crate::plugin::isolate::ModelAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub requests: Vec<ProviderRequestCapture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub responses: Vec<ProviderResponseCapture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub reasoning: Vec<ProviderReasoningCapture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub capture_errors: Vec<ProviderCaptureError>,
}

/// The model selected for the turn. Each attempt records the route it took.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct EffectiveModel {
    pub catalogue_entry: String,
    pub model_id: String,
    pub provider_id: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderRequestCapture {
    pub round: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    /// Redacted provider-native payload, or null when capture was unavailable.
    #[ts(type = "unknown")]
    pub request: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderResponseCapture {
    pub round: usize,
    pub witness: ProviderResponseWitness,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderReasoningCapture {
    pub round: usize,
    pub content: String,
    /// Replay metadata in the provider's own format.
    #[ts(optional, type = "unknown")]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderCaptureError {
    pub round: usize,
    pub kind: ProviderCaptureErrorKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderCaptureErrorKind {
    SecretRedactionUnavailable,
}

/// One post of a workflow's board in what a translator was handed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct HandedOverPost {
    pub post_id: uuid::Uuid,
    /// The words Swage's own delivery gave for the post, as the steps before
    /// the model left them: part of its text, or others in their place.
    /// Absent where the worker read the post with a tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<String>,
}

/// The request envelope Swage records for a translated endpoint. Only the
/// body is supplied by the translator, and it stays in the endpoint's format.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct TranslatedRequestEnvelope {
    /// Posts in the input handed to the translator. Only the outgoing
    /// body can prove delivery to the model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub board_handover: Vec<HandedOverPost>,
    pub provider: String,
    pub model_id: String,
    pub stream: bool,
    #[ts(type = "unknown")]
    pub body: serde_json::Value,
}
