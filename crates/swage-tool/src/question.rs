//! Questions a running tool can put to the person after its policy calls for an answer.

use async_trait::async_trait;
use serde_json::Value;
use swage_protocol::client::question::{AnswerScope, QuestionSubject};

/// The action being reviewed, including a nested call's own name and arguments.
/// Its owner, offered scopes and timer come from the execution hosting the tool.
pub struct ToolQuestion {
    pub subject: QuestionSubject,
    pub tool_name: String,
    pub arguments: Value,
    pub prompt: String,
    pub context: Option<Value>,
    /// How long the question waits, where the configuration that called
    /// for it sets that (a tool's own approval entry); `None` takes the
    /// default for its kind.
    pub timeout_secs: Option<u64>,
    /// What happens when it expires, where that configuration sets it.
    pub timeout_policy: Option<swage_core::ApprovalTimeoutPolicy>,
}

#[derive(Debug, thiserror::Error)]
pub enum QuestionError {
    #[error("A tool may ask about a tool call, a location or a site")]
    UnsupportedSubject,
    #[error("The requested action was refused")]
    Rejected,
    #[error("The question expired before the action was approved")]
    Expired,
    /// The question stays with the person, who has not answered it. The asker
    /// goes on without it. A model reads this inside a tool error, which keeps
    /// 320 characters of it.
    #[error(
        "The person has been asked to allow this and has not answered yet, so it was not done. \
         Calling again puts no new question. Leave it undone, by any other route too, carry on \
         with what does not depend on it, and say in your reply that it waits for their yes. \
         You are told in a message when they answer"
    )]
    Waiting,
    #[error("This execution cannot receive questions")]
    Unavailable,
}

/// Wait for an answer before continuing the action. Only approval returns
/// success. The tool still needs its ordinary grants to carry out the action.
#[async_trait]
pub trait AskQuestion: Send + Sync {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError>;
}
