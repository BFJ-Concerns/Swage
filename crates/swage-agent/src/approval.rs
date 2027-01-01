//! Approval gate types for human-in-the-loop tool execution.
//!
//! When the agent encounters a tool that requires approval (either from config
//! permissions or a PreToolUse hook), it pauses execution and waits for a
//! human decision. These types bridge the agent runtime with the gateway's
//! WebSocket-based approval UI.

use std::sync::Arc;
use uuid::Uuid;

pub use swage_protocol::client::approval::{
    ApprovalDecision, ApprovalDecisionParseError, ApprovalDecisionValue,
};
pub use swage_protocol::client::question::{
    AnswerScope, LocationAccess, QuestionPlace, QuestionSubject,
};

/// Callback type for registering a oneshot channel with the gateway.
///
/// The agent calls this with an `approval_id` and the sender half of a
/// oneshot channel. The gateway stores the sender in its shared map and
/// fires it when a client sends a decision. The agent registers before it
/// stores the question, since a stored question can be answered at once, and
/// keeps the returned registration until its outcome is recorded, including
/// timeout and cancellation.
pub type ApprovalChannelRegistrar = Arc<
    dyn Fn(Uuid, tokio::sync::oneshot::Sender<ApprovalDecision>) -> ApprovalChannelRegistration
        + Send
        + Sync,
>;

/// Removes a gate's registration when its wait and storage settlement end.
#[derive(Default)]
pub struct ApprovalChannelRegistration {
    /// The count when the person answered a login question, set by the
    /// gateway before it delivers the answer. Never supplied by a client.
    pub login_marks: Arc<std::sync::OnceLock<u32>>,
    asked: Option<Box<dyn Fn() + Send + Sync>>,
    unregister: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl ApprovalChannelRegistration {
    pub fn new(unregister: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            login_marks: Arc::default(),
            asked: None,
            unregister: Some(Box::new(unregister)),
        }
    }

    /// Have `asked` called once the question is stored.
    #[must_use]
    pub fn when_asked(mut self, asked: impl Fn() + Send + Sync + 'static) -> Self {
        self.asked = Some(Box::new(asked));
        self
    }

    /// Say that the question is stored and can be read.
    pub fn asked(&self) {
        if let Some(asked) = &self.asked {
            asked();
        }
    }
}

impl Drop for ApprovalChannelRegistration {
    fn drop(&mut self) {
        if let Some(unregister) = self.unregister.take() {
            unregister();
        }
    }
}

/// Internal result from `dispatch_pre_tool_use` — distinguishes between
/// "proceed with execution" and "approval required from hook".
#[derive(Debug)]
pub(crate) enum PreToolUseOutcome {
    /// Hook passed — proceed with tool execution.
    Proceed,
    /// Hook requested human approval before this tool executes.
    RequestApproval {
        prompt: String,
        context: Option<serde_json::Value>,
        timeout: Option<std::time::Duration>,
    },
}

/// The outcome of the approval gate — drives post-gate logic in the
/// tool dispatch loop.
#[derive(Debug)]
pub(crate) enum ApprovalGateOutcome {
    /// Human approved — proceed with tool execution. The scope is carried
    /// so the tool result can tell the model how the call was approved.
    Approved {
        scope: AnswerScope,
        login_marks: Option<u32>,
    },
    /// Approval timed out — deliver the existing timeout feedback with an expired status.
    /// `gone` where what it was about went first, and no time ran out.
    Expired { feedback: String, gone: bool },
    /// Human rejected — deliver this
    /// feedback string as the tool result.
    Rejected { feedback: String },
    /// The turn goes on without the answer. The question is the session's
    /// now, and whoever answers it later starts the work again.
    Waiting { feedback: String },
    /// Nobody could be asked, now or later, so nobody said no.
    NobodyToAsk { feedback: String },
    /// Approval expired before execution and the policy interrupts the turn.
    TimedOut,
    /// The gate was interrupted without a timeout decision.
    Interrupted,
}

/// Why a question was left unanswered when the work that raised it was
/// stopped and nothing recorded who stopped it: an agent cancelling its
/// delegation, the gateway shutting down, or a program the turn runs in
/// giving up on what it had asked.
pub const WORK_STOPPED_REASON: &str = "the work it was about was stopped before it was answered";

/// Why a turn-only question (running without the sandbox, or signing in on
/// the agent's browser) was closed when the person sent another message: the
/// turn goes on without that answer so their new message is not held behind it.
pub const SUPERSEDED_BY_MESSAGE: &str = "the person sent another message before answering";

/// Model-facing tool result for a call the person denied. The decision is
/// stated in fixed words; the UI's reason string describes which control was
/// used, not anything the person said, so it never reaches the model.
pub(crate) fn user_denied_feedback() -> String {
    use swage_tool::person_said_no::{Work, told};
    told(
        &swage_tool::question::QuestionError::Rejected.to_string(),
        Work::NotRun,
    )
}

/// Tool result for a call whose question the turn no longer waits on. A
/// helper reads it too, whose question goes to the conversation that sent it
/// (`conversation_of` in the gateway), so it says where the answer arrives. It
/// asks for a statement because a bare "yes" is given to the agent wherever
/// the agent's own reply ended in a question after Swage put its own.
pub(crate) fn still_waiting_feedback() -> String {
    String::from(
        "This has not run. The user has been asked to allow it and has not answered yet. \
         The question stays open after this turn ends, and you are told their answer in a \
         message, or whoever sent you this work is. Making the call again puts no new \
         question. Until they answer, leave this one action undone, by any other route too, and \
         carry on with everything that does not depend on it. When nothing else is left, \
         finish your reply; there is nothing to watch or wait for in the meantime.\n\n\
         Say once in your reply, in plain words, what is waiting for their yes and what it \
         holds up. Put it as a statement: Swage has already asked them, and if your reply ends \
         by asking them something, a plain \"yes\" is taken as the answer to you and leaves \
         Swage's question open.",
    )
}

/// A dispatch's payload and approval feedback travel separately so only the
/// model-facing content carries the feedback. Storage metadata and hooks use
/// the payload unchanged.
pub(crate) struct ToolDispatchResult {
    pub outputs: Option<Arc<swage_tool::output::PendingOutputs>>,
    pub content: String,
    pub is_error: bool,
    pub status: String,
    pub approval_note: Option<String>,
    /// The payload is material produced elsewhere — a delegated agent's
    /// result — rather than the tool's own account, so the model-facing copy
    /// carries the delivered-material frame. The stored payload stays bare.
    pub delivered: bool,
    pub execution: swage_protocol::client::conversation::ToolExecution,
}

impl From<(String, bool, String)> for ToolDispatchResult {
    fn from((content, is_error, status): (String, bool, String)) -> Self {
        Self {
            content,
            is_error,
            outputs: None,
            status: status.clone(),
            approval_note: None,
            delivered: false,
            execution: if status == "success" {
                swage_protocol::client::conversation::ToolExecution::succeeded()
            } else if matches!(
                status.as_str(),
                "blocked" | "rejected" | "expired" | "waiting" | "refused"
            ) {
                swage_protocol::client::conversation::ToolExecution::refused()
            } else {
                swage_protocol::client::conversation::ToolExecution {
                    outcome: swage_protocol::client::conversation::ToolOutcome::Failed,
                    stage: swage_protocol::client::conversation::ToolExecutionStage::Unknown,
                    completion: swage_protocol::client::conversation::ToolCompletion::Unknown,
                }
            },
        }
    }
}

impl ToolDispatchResult {
    pub fn model_content(&self, content: &str) -> String {
        match &self.approval_note {
            Some(note) => format!("{note}\n{content}"),
            None => content.to_owned(),
        }
    }
}

/// Record how the person approved the call without altering its payload.
/// Execution metadata distinguishes rejection before dispatch from validation
/// after execution; the payload alone cannot establish that distinction.
pub(crate) fn with_user_approval_note(
    mut result: ToolDispatchResult,
    scope: AnswerScope,
) -> ToolDispatchResult {
    let how = match scope {
        AnswerScope::Once => "once",
        AnswerScope::Session => "for this session",
        AnswerScope::Schedule => "for this schedule",
        AnswerScope::Task => "for this task",
        AnswerScope::Agent => "for this agent",
        AnswerScope::Topic | AnswerScope::Everywhere => "permanently",
    };
    if result.status == "rejected" {
        // A later gate on the same call denied it; that denial is the outcome.
        return result;
    }
    let outcome = match result.execution.stage {
        swage_protocol::client::conversation::ToolExecutionStage::NotStarted => "; it did not run",
        swage_protocol::client::conversation::ToolExecutionStage::Started
        | swage_protocol::client::conversation::ToolExecutionStage::Finished => {
            "; it ran after approval"
        }
        swage_protocol::client::conversation::ToolExecutionStage::Unknown => "",
    };
    let note = format!("[The user approved this tool call {how}{outcome}.]");
    result.approval_note = Some(match result.approval_note {
        Some(previous) => format!("{note}\n{previous}"),
        None => note,
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_decision_approved() {
        let d = ApprovalDecision {
            alternative: None,
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Once,
            reason: None,
        };
        assert!(d.is_approved());
    }

    #[test]
    fn approval_decision_rejected() {
        let d = ApprovalDecision {
            alternative: None,
            decision: ApprovalDecisionValue::Rejected,
            scope: AnswerScope::Once,
            reason: Some("too dangerous".to_string()),
        };
        assert!(!d.is_approved());
    }

    #[test]
    fn approval_decision_debug_and_clone() {
        let d = ApprovalDecision {
            alternative: None,
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Once,
            reason: Some("looks good".to_string()),
        };
        let cloned = d.clone();
        let debug = format!("{cloned:?}");
        assert!(debug.contains("Approved"));
        assert!(matches!(d.decision, ApprovalDecisionValue::Approved));
    }

    #[tokio::test]
    async fn approval_decision_traverses_oneshot_channel() {
        let (tx, rx) = tokio::sync::oneshot::channel::<ApprovalDecision>();
        tx.send(ApprovalDecision {
            alternative: None,
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Once,
            reason: None,
        })
        .unwrap();
        let received = rx.await.unwrap();
        assert!(received.is_approved());
    }

    #[test]
    fn pre_tool_use_outcome_proceed() {
        let outcome = PreToolUseOutcome::Proceed;
        assert!(matches!(outcome, PreToolUseOutcome::Proceed));
    }

    #[test]
    fn pre_tool_use_outcome_request_approval() {
        let outcome = PreToolUseOutcome::RequestApproval {
            prompt: "Allow deploy?".to_string(),
            context: Some(serde_json::json!({"env": "prod"})),
            timeout: Some(std::time::Duration::from_secs(300)),
        };
        if let PreToolUseOutcome::RequestApproval {
            prompt,
            context,
            timeout,
        } = outcome
        {
            assert_eq!(prompt, "Allow deploy?");
            assert!(context.is_some());
            assert_eq!(timeout, Some(std::time::Duration::from_secs(300)));
        } else {
            panic!("expected RequestApproval");
        }
    }
}
