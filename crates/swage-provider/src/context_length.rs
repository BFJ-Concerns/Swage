//! A request that needs a shorter conversation cannot be repaired by
//! changing its layout, waiting, or trying another route.

use serde_json::Value;

pub(crate) const FULL_CONTEXT: &str = "Context window exceeded";

/// Whether a provider refused the input because it would not fit the model's
/// context window. Accepts a displayed provider error or a stream's message.
/// A reply cut off at its output limit is a different outcome.
pub fn is_context_length_refusal(message: &str) -> bool {
    json_diagnostic(message).map_or_else(|| length_message(message), |error| refused(&error))
}

/// Whether `error` is a model's refusal of an input too long for it. A
/// plugin that stopped the call may give the same reason in words, and the
/// call it stopped is not one to make again in another size.
pub fn refused_for_length(error: &swage_core::ProviderError) -> bool {
    !error.is_key_failure()
        && !matches!(error, swage_core::ProviderError::CallStopped { .. })
        && is_context_length_refusal(&error.to_string())
}

/// HTTP and stream errors can have a display prefix before the JSON and
/// stream framing after it. Never search the echoed request for a diagnosis.
pub(crate) fn diagnostic(message: &str) -> Value {
    json_diagnostic(message).unwrap_or_else(|| Value::String(message.into()))
}

fn json_diagnostic(message: &str) -> Option<Value> {
    let start = message.find('{')?;
    // A provider may append an object with counts to a plain-text refusal.
    if length_message(&message[..start]) {
        return Some(Value::String(FULL_CONTEXT.into()));
    }
    let mut reply = serde_json::Deserializer::from_str(&message[start..])
        .into_iter::<Value>()
        .next()?
        .ok()?;
    if let Some(error) = reply.pointer_mut("/response/error") {
        return Some(error.take());
    }
    if let Some(error) = reply.get_mut("error") {
        return Some(error.take());
    }
    Some(reply)
}

pub(crate) fn refused(error: &Value) -> bool {
    if let Some(message) = error.as_str() {
        return length_message(message);
    }
    let reports_length = |field: &str| error[field].as_str().is_some_and(length_message);
    has_length_code(error)
        || ["message", "detail", "msg"].into_iter().any(reports_length)
        || error["detail"]
            .as_array()
            .is_some_and(|details| details.iter().any(refused))
}

/// Some adapters pass on just the message, even when only the code
/// distinguishes a full context from another invalid request.
pub(crate) fn with_reason(error: &Value, message: String) -> String {
    if refused(error) && !is_context_length_refusal(&message) {
        format!("{FULL_CONTEXT}: {message}")
    } else {
        message
    }
}

pub(crate) fn has_length_code(error: &Value) -> bool {
    ["code", "type"]
        .into_iter()
        .any(|field| error[field].as_str().is_some_and(length_code))
}

fn length_code(code: &str) -> bool {
    [
        "context_length_exceeded",
        "context_window_exceeded",
        "exceed_context_size_error",
        "context_length_error",
        "prompt_too_long",
        "input_too_long",
    ]
    .iter()
    .any(|name| code.eq_ignore_ascii_case(name))
}

/// Validators sometimes append the rejected input to their own message.
pub(crate) fn without_input(message: &str) -> &str {
    ["'input':", "\"input\":"]
        .into_iter()
        .fold(message, |text, marker| {
            text.split_once(marker).map_or(text, |(before, _)| before)
        })
}

fn length_message(message: &str) -> bool {
    let text = without_input(message).to_ascii_lowercase();
    if text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(length_code)
    {
        return true;
    }
    let mentions = |phrases: &[&str]| phrases.iter().any(|phrase| text.contains(phrase));
    if mentions(&[
        "tokens per minute",
        "tokens per day",
        "rate limit",
        "quota",
        "tpm",
        "tokens per second",
    ]) {
        return false;
    }
    if mentions(&[
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "input too long",
        "too many input tokens",
        "too many tokens in the prompt",
        "too many tokens in the input",
        "too many tokens in your prompt",
        "input exceeds the maximum number of tokens",
        "input exceeds the token limit",
        "maximum context length is",
        "maximum context length of",
        "context length limit reached",
        "context window is full",
        "context window limit reached",
        "longer than the maximum model length",
        "prompt is too large",
        "`inputs` tokens + `max_new_tokens` must be",
    ]) {
        return true;
    }
    let context = mentions(&[
        "context length",
        "context window",
        "context size",
        "context limit",
        "context_length",
        "context_window",
    ]);
    let input = mentions(&[
        "input token count",
        "input length",
        "prompt length",
        "input tokens",
        "prompt tokens",
    ]);
    (context || input)
        && mentions(&[
            "exceed",
            "too long",
            "too large",
            "overflow",
            "longer than",
            "too many tokens",
        ])
}

#[cfg(test)]
mod tests {
    use crate::is_context_length_refusal;

    #[test]
    fn recognises_input_refusals_in_provider_and_stream_diagnostics() {
        for message in [
            r#"HTTP error 400: {"error":{"message":"Invalid request","code":"context_length_exceeded"}}"#,
            r#"network error communicating with provider upstream: HTTP 500: {"error":{"type":"exceed_context_size_error"}}"#,
            r#"data: {"type":"response.failed","response":{"error":{"code":"context_length_exceeded"}}}"#,
            r#"{"detail":[{"msg":"Input is too long for this model"}]}"#,
            "stream error: Your input exceeds the context window of this model.",
            "This model's maximum context length is 8192 tokens. However, you requested 9500 tokens.",
            "prompt is too long: 200321 tokens > 200000 maximum",
            "The input token count (98765) exceeds the maximum number of tokens allowed (8192).",
            "request (9102 tokens) exceeds the available context size (8192 tokens)",
            "CONTEXT WINDOW EXCEEDED",
            r#"stream error: context_length_exceeded: {"input_tokens":42000}"#,
            "The prompt (length 9220) is longer than the maximum model length of 8192.",
            "Input validation error: `inputs` tokens + `max_new_tokens` must be <= 4096.",
            r#"{"error":{"message":"prompt is too long: 212000 tokens > 200000 maximum"}}"#,
        ] {
            assert!(is_context_length_refusal(message), "{message}");
        }
    }

    #[test]
    fn leaves_unrelated_errors_and_echoed_input_alone() {
        for message in [
            r#"HTTP error 422: {"error":{"message":"invalid role","input":"prompt is too long"}}"#,
            r#"{"detail":[{"msg":"Invalid name","input":{"code":"context_length_exceeded"}}]}"#,
            "Request too large for model on tokens per minute (TPM)",
            "Too many tokens requested per day",
            "max_tokens: 128000 > 8192, which is the maximum allowed number of output tokens",
            "Tool name is too long",
            r#"{"error":{"message":"Invalid role, 'input': 'prompt is too long'"}}"#,
            "Unknown parameter: context_length",
            "Could not determine model context window",
            "The maximum number of output tokens was reached",
            "request too large",
            "invalid API key",
        ] {
            assert!(!is_context_length_refusal(message), "{message}");
        }
    }
}
