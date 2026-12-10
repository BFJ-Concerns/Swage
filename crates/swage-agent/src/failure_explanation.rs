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
