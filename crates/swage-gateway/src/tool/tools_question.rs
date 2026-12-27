//! The question a tool puts as it runs, once what is stored shows that the
//! call would change which tools an agent or a task that exists may use.
//!
//! A call whose arguments alone show it is held before it runs
//! ([`Tool::changes_limits`](swage_tool::tool::Tool::changes_limits)).

use serde_json::Value;
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::{question::QuestionSubject, resource::Resource};
use swage_tool::context::ToolContext;

/// Which tools a definition allows: its own list, or, with none, whatever
/// would be granted without one.
#[derive(Debug, PartialEq)]
pub(crate) struct DefinedTools(pub(crate) Option<Value>);

/// Have the person's yes to `changed`, what `tool` called with `params`
/// would make of the tools. Nothing is asked where they stay as they are, or
/// where the session skips questions. A read-only session lets such a call in
/// only for what it might change of them
/// ([`Tool::may_change_limits`](swage_tool::tool::Tool::may_change_limits)), so
/// one that changes none is refused there.
pub(crate) async fn yes_to(
    changed: Option<&DefinedTools>,
    tool: &str,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let session = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
        .and_then(|context| context.call_policy())
        .map(|policy| policy.session);
    if changed.is_none() {
        return match session {
            Some(session) if !session.preset.allows_changes() => Err(ToolError::PermissionDenied {
                name: tool.into(),
                reason: PermissionDeniedReason::ReadOnlySession,
            }
            .before_execution()),
            _ => Ok(()),
        };
    }
    if session.is_some_and(|session| session.skip_questions) {
        return Ok(());
    }
    ctx.ask(swage_tool::question::ToolQuestion {
        subject: QuestionSubject::for_resource(&Resource::the_limits()),
        tool_name: tool.into(),
        arguments: params.clone(),
        prompt: format!("Approval required to execute tool: {tool}"),
        context: None,
        timeout_secs: None,
        timeout_policy: None,
        hook_name: None,
        under_way: None,
    })
    .await
    .map_err(ToolError::before_execution)?;
    Ok(())
}

/// Refuse a write whose effect on the tools is `now` another one than the
/// person was `asked` about.
pub(crate) fn still_as_asked(
    tool: &str,
    now: Option<&DefinedTools>,
    asked: Option<&DefinedTools>,
) -> Result<(), ToolError> {
    if now.is_some() && now != asked {
        return Err(ToolError::InvalidParameters {
            name: tool.into(),
            message: "another change to this definition was saved meanwhile, so nothing was done"
                .into(),
        });
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod fixture {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use swage_protocol::client::question::{AnswerScope, QuestionSubject};
    use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};

    /// A person who gives every question one answer.
    pub(crate) struct Person {
        allows: bool,
        asked: Mutex<Vec<QuestionSubject>>,
    }

    impl Person {
        pub(crate) fn who(allows: bool) -> Arc<Self> {
            Arc::new(Self {
                allows,
                asked: Mutex::default(),
            })
        }

        /// What they were asked about, in order.
        pub(crate) fn asked(&self) -> Vec<QuestionSubject> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AskQuestion for Person {
        async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            self.asked.lock().unwrap().push(question.subject);
            if self.allows {
                Ok(AnswerScope::Once)
            } else {
                Err(QuestionError::Rejected)
            }
        }
    }
}
