//! Core types and abstractions for the Swage framework.
//!
//! Provides shared types used across all Swage crates: conversation messages,
//! structured errors with retriability semantics, provider/model configuration,
//! completion request/response models, tool definitions, and utility functions.
//!
//! This crate has no internal dependencies on other Swage crates. It serves
//! as the foundation that all other crates build upon.

pub mod action_argument;
pub mod board_post;
pub mod config;
pub mod delivered_material;
pub mod dispatch;
pub mod effort;
pub mod error;
pub mod journal_hash;
pub mod json;
pub mod message;
pub mod message_rendering;
pub mod messaging;
pub mod model_images;
pub mod output_limit;
pub mod program;
pub mod quoted_text;
pub mod request;
pub mod runtime;
pub mod scope;
pub mod secret;
pub mod secret_masking;
pub mod tags;
pub mod tool;

/// Whether a value is a non-empty lowercase ASCII slug.
pub fn is_lowercase_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Compile a JSON Schema for the validation surfaces that share Swage's
/// contract grammar. Callers retain ownership of their user-facing errors.
pub fn json_schema_validator(schema: &serde_json::Value) -> Result<jsonschema::Validator, String> {
    jsonschema::validator_for(schema).map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Convenience re-exports
// ---------------------------------------------------------------------------

pub use delivered_material::{
    AUTHORED_DELIVERED_MATERIAL_CLOSING, AUTHORED_DELIVERED_MATERIAL_OPENING,
    DeliveredMaterialFrame,
};
pub use dispatch::{DispatchContextComposition, validate_context_assembly_name};
pub use effort::{EffortControl, ResolvedEffort, resolve_effort, served_effort_level};
pub use error::{
    ApprovalTimeoutPolicy, DelegateCompletionMode, DelegationRequest, GatewayError, HookError,
    LocationRequest, PausedCall, PermissionDeniedReason, ProviderError, QuestionTimer,
    RuntimeError, SafetyError, SandboxError, SecretError, StorageError, SwageError, ToolError,
};
pub use journal_hash::{canonical_json_bytes, canonical_json_hash, journal_args_hash};
pub use message::{
    ChatMessage, ContentPart, IncompleteToolRound, NativeReasoning, NativeReasoningFormat, Role,
    ToolReplayPart, ToolResultImage, incomplete_tool_round, step_message, step_message_value,
};
pub use message_rendering::{
    render_message_for_model_context, speaker_label_for_model_context, speaker_opening,
    transcript_for_model_context,
};
pub use messaging::{ContextTransferMode, MessageKind, MessageStatus};
pub use model_images::{
    AUTHORED_RECENT_RESULT_IMAGES, ImageKind, carry_recent_result_images, carry_result_images,
    image_token_estimate, sniff_image,
};
pub use output_limit::{OutputLimitSource, ResolvedOutputLimit, resolve_output_limit};
pub use request::{
    CompletionRequest, CompletionResponse, FinishReason, LlmRequest, LlmResponse,
    ProviderContentBlockWitness, ProviderResponseWitness, ReportedHeldText, RequestDeparture,
    StreamChunk, TokenCount, TokenUsage, ToolCompletionRequest, ToolCompletionResponse,
    UnusableSummary,
};
pub use scope::ScopeLocation;
pub use secret_masking::{HeldSecretValue, REDACTED_SECRET, RegisteredSecretValues};
pub use swage_protocol::client::settings::{
    Effort, EffortCapability, EffortChoices, ReasoningReplay,
};
pub use tool::{
    CompactToolReplay, ReplayRetrieval, ToolCall, ToolDefinition, ToolResult,
    build_tool_round_messages, build_tool_round_messages_with_reasoning,
    compact_delivered_tool_result_for_model, compact_tool_arguments_for_model,
    compact_tool_result_for_model, compact_tool_result_for_model_with_reference,
    extract_tool_result_metadata, parse_tool_result_reference, replay_digest,
    tool_result_reference,
};

pub use swage_protocol::client::context::{
    ProviderAttemptDestination, ProviderAttemptOutcome, ProviderAttemptRecord,
};
