//! LLM provider abstraction with streaming support.
//!
//! Provides a unified `LlmProvider` trait with concrete implementations for
//! OpenAI-compatible, Anthropic, and Google APIs, wrapped in composable
//! reliability decorators (retry, circuit breaking, failover), and routed
//! across a catalogue's models by the model each request names.

// Concrete providers
pub mod anthropic;
pub mod attribution;
pub mod call_wrapper;
pub mod credential_transport;
pub mod departure;
pub mod endpoint_reach;
pub mod google;
pub mod http;
pub mod live_work;
pub mod openai;
pub mod own_addresses;
pub mod provider;
pub mod responses;
pub mod translated;
pub mod voice;
pub mod withdrawal;

/// Readable reasoning from a round that kept only the native replay record.
/// Never render a signature, encrypted item or signed piece of answer text.
pub fn recorded_reasoning(kept: &swage_core::NativeReasoning) -> String {
    use swage_core::NativeReasoningFormat;
    let item = &kept.item;
    match kept.format {
        NativeReasoningFormat::ChatCompletions => openai::recorded_reasoning(item),
        NativeReasoningFormat::AnthropicMessages if item["type"] == "thinking" => {
            item["thinking"].as_str().unwrap_or_default().to_owned()
        }
        NativeReasoningFormat::OpenaiResponses => {
            responses::summary_text(std::slice::from_ref(item))
        }
        _ => String::new(),
    }
}

// Reliability decorators
pub mod builder;
pub mod circuit_breaker;
pub mod failover;
pub mod model_router;
pub mod retry;

// Model resolution
pub mod registry;

mod context_length;
mod corrections;
mod inline_thinking;
mod system_prompt_in_user_message;
mod tool_schema;
mod transcript;
mod usage;

#[cfg(test)]
pub(crate) mod test_support;

pub use call_wrapper::{
    Admitted, AttemptEnd, AttemptWatch, CallStopped, CallWrapper, ConnectionError, ConnectionStage,
    EndCause, HeldConnection, LeavingRequest, OutgoingCall, PeerTrust, Published, Reached,
    ReplyReader, RewriteTarget,
};
pub use context_length::{is_context_length_refusal, refused_for_length};
pub use corrections::Corrections;
pub use credential_transport::{PlaintextCredentialVerdict, PlaintextExposure};
pub use provider::{
    CallObservation, CallReport, ChatPromptCache, LlmProvider, ProviderConfig,
    UnsupportedLlmProvider,
};
pub use registry::{Registry, RegistryError, ResolvedModel};
pub use translated::{EndpointRound, EndpointTranslator, TranslatedProvider};
pub use usage::CallUsage;
pub use voice::{
    OpenAiVoiceProvider, SpeechRequest, SpeechResponse, TranscriptionRequest,
    TranscriptionResponse, UnsupportedVoiceProvider, VoiceCapabilities, VoiceModelRoutes,
    VoiceProvider,
};

/// The most output tokens one response may carry that `protocol`'s adapter
/// documents for `model`, as its `LlmProvider::output_limit` gives it
/// before any request: Anthropic's table of documented limits. `None` where
/// the adapter documents none; a request then carries the limit the
/// provider states for the model, where the adapter learns one, or the
/// adapter's own floor.
pub fn documented_output_limit(protocol: &swage_config::Protocol, model: &str) -> Option<u32> {
    match protocol {
        swage_config::Protocol::Anthropic => anthropic::anthropic_output_limit(model),
        _ => None,
    }
}

/// The address that lists the models served at `base_url`, joined to it as
/// the protocol's adapter joins its request paths, so a Base URL lists
/// models from the same place a turn sends its requests. `None` for a
/// protocol whose adapter has no listing of its own.
pub fn model_listing_url(protocol: &swage_config::Protocol, base_url: &str) -> Option<String> {
    use swage_config::Protocol;

    match protocol {
        Protocol::Anthropic => Some(format!("{base_url}/v1/models")),
        Protocol::OpenAi | Protocol::OpenAiResponses | Protocol::OpenRouter => {
            Some(format!("{base_url}/models"))
        }
        Protocol::Google => Some(format!("{base_url}/v1beta/models")),
        Protocol::Codex
        | Protocol::Antigravity
        | Protocol::ClaudeSubscription
        | Protocol::Plugin => None,
    }
}
