//! A tool waits inside its dispatch while the turn services its question.
//! Dropping the dispatch receiver closes the capability and any queued waits.

use std::sync::Arc;

use async_trait::async_trait;
use swage_tool::question::{AskQuestion, QuestionClock, QuestionError, ToolQuestion};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    agent::{Agent, TurnApprovalScope},
    approval::{AnswerScope, ApprovalGateOutcome, QuestionSubject},
    context::TurnExecutionContext,
    error::AgentError,
    event::AgentEvent,
};

pub(crate) struct PendingQuestion {
    question: ToolQuestion,
    answer: oneshot::Sender<Result<(AnswerScope, Option<u32>), QuestionError>>,
}

struct TurnQuestions(mpsc::Sender<PendingQuestion>);

pub(crate) fn channel() -> (Arc<dyn AskQuestion>, mpsc::Receiver<PendingQuestion>) {
    let (tx, rx) = mpsc::channel(1);
    (Arc::new(TurnQuestions(tx)), rx)
}

#[async_trait]
impl AskQuestion for TurnQuestions {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
        self.ask_with_marks(question).await.map(|(scope, _)| scope)
    }

    async fn ask_with_marks(
        &self,
        question: ToolQuestion,
    ) -> Result<(AnswerScope, Option<u32>), QuestionError> {
        let (answer, rx) = oneshot::channel();
        self.0
            .send(PendingQuestion { question, answer })
            .await
            .map_err(|_| QuestionError::Unavailable)?;
        rx.await.map_err(|_| QuestionError::Unavailable)?
    }
}

impl Agent {
    pub(crate) async fn answer_tool_question(
        &self,
        pending: PendingQuestion,
        stop: &swage_tool::call_stop::CallStop,
        execution: &TurnExecutionContext,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &CancellationToken,
        scope: &mut TurnApprovalScope,
    ) -> Result<(), AgentError> {
        let PendingQuestion { question, answer } = pending;
        if answer.is_closed() {
            return Ok(());
        }
        if scope.reply_closed() {
            let _ = answer.send(Err(QuestionError::Gone));
            return Err(AgentError::Cancelled);
        }
        // Session settings and sandbox fallback have their own operator
        // entry points. A tool may ask only about its call or its reach.
        if !matches!(
            question.subject,
            QuestionSubject::ToolCall { .. }
                | QuestionSubject::ToolVersion { .. }
                | QuestionSubject::Skill { .. }
                | QuestionSubject::Location { .. }
                | QuestionSubject::Site { .. }
                | QuestionSubject::SignIn { .. }
                | QuestionSubject::Secret { .. }
                | QuestionSubject::Resource { .. }
        ) {
            let _ = answer.send(Err(QuestionError::UnsupportedSubject));
            return Ok(());
        }
        if !scope.asks_for_a_tool(&question.subject, self.config.approval_prompts_enabled) {
            // A tool can discover a change of limits only once it runs.
            // Give it the same decision as a call known at dispatch, for
            // this call alone. Other requests still need a live question.
            let result = match &question.subject {
                QuestionSubject::Resource { resource } if resource.is_the_limits() => {
                    Ok((AnswerScope::Once, None))
                }
                _ => Err(QuestionError::Unavailable),
            };
            let _ = answer.send(result);
            return Ok(());
        }
        let timer = self.question_timer(
            question.subject.kind(),
            question.timeout_secs.map(std::time::Duration::from_secs),
            question.timeout_policy,
        );
        let outcome = self
            .handle_approval_gate(
                None,
                execution,
                question.subject,
                Some(question.tool_name),
                Some(question.arguments),
                question.hook_name,
                question.prompt,
                question.context,
                QuestionClock::new(timer, question.under_way).until(question.gone),
                event_tx,
                cancel_token,
                scope,
            )
            .await;
        // A waiter such as a held browser navigation can outlive dispatch.
        // Tell it the question was withdrawn, including a wait for another
        // call to finish asking. Never pass a late grant to that waiter.
        if scope.reply_closed() && matches!(outcome, Ok(_) | Err(AgentError::Cancelled)) {
            let _ = answer.send(Err(QuestionError::Gone));
            return Err(AgentError::Cancelled);
        }
        let result = match outcome? {
            ApprovalGateOutcome::Approved { scope, login_marks } => Ok((scope, login_marks)),
            // A turn with no way to ask rejects too, and nobody said no.
            ApprovalGateOutcome::Rejected { .. } if !scope.declined_by_person => {
                Err(QuestionError::Unavailable)
            }
            ApprovalGateOutcome::Rejected { .. } => Err(QuestionError::Rejected),
            ApprovalGateOutcome::Expired { gone: true, .. } => Err(QuestionError::Gone),
            ApprovalGateOutcome::Expired { .. } => Err(QuestionError::Expired),
            ApprovalGateOutcome::Waiting { .. } => Err(QuestionError::Waiting),
            ApprovalGateOutcome::NobodyToAsk { .. } => Err(QuestionError::Unavailable),
            ApprovalGateOutcome::TimedOut => {
                // The turn ends here, but the asker hears that nobody
                // answered rather than finding its question gone: a waiter
                // that outlives the call (the browser's held navigation)
                // records the page's fate from it.
                let _ = answer.send(Err(QuestionError::Expired));
                return Err(AgentError::ToolQuestionTimedOut {
                    account: None,
                    execution: stop.interrupted_execution(),
                });
            }
            ApprovalGateOutcome::Interrupted => return Err(AgentError::Cancelled),
        };
        let _ = answer.send(result);
        Ok(())
    }
}
