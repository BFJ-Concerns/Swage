//! The words a failed turn's record keeps for why it failed.

use crate::event::AgentEvent;

/// Words the explanation a failed turn records, from the event that tells
/// the agent's embedder of the failure, as the embedder shows it to the
/// person. The agent records it before it marks the turn failed, so no
/// reader finds the turn failed without why; a turn keeps the first
/// explanation recorded. `None` keeps the agent's own wording.
pub trait FailureExplanation: Send + Sync {
    fn explain(&self, failure: &AgentEvent) -> Option<String>;
}

/// A failed ending, in the embedder's words for `failure` where it
/// words the failures it tells, or else as `explanation`.
pub(crate) fn failed_ending(
    wording: Option<&dyn FailureExplanation>,
    explanation: &str,
    failure: &AgentEvent,
) -> swage_storage::model::TurnEnding {
    use swage_storage::model::TurnEnding;
    let reason = wording
        .and_then(|wording| wording.explain(failure))
        .unwrap_or_else(|| explanation.to_owned());
    match failure {
        AgentEvent::ProviderFailure(failure) => TurnEnding::ProviderFailed {
            reason,
            failure: failure.clone(),
        },
        _ => TurnEnding::Failed(reason),
    }
}

/// Describe the last validation errors with the paths the schema rejected.
pub fn describe_schema_failure(
    attempts: u32,
    errors: &[crate::event::SchemaValidationError],
) -> String {
    let details = errors
        .iter()
        .map(|error| {
            if error.path.is_empty() {
                error.message.clone()
            } else {
                format!("{}: {}", error.path, error.message)
            }
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("Structured output validation failed after {attempts} attempts: {details}")
}
