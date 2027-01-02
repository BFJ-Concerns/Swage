//! A completed reply can lead to one more request. The agent owns the
//! conversation for a provider. A hosted program already has the reply in
//! its conversation and needs only the next prompt.

use async_trait::async_trait;
use swage_core::{ChatMessage, NativeReasoning, ReasoningReplay, Role};

use crate::{Agent, AgentConfig, AgentError, closing_account, context::TurnExecutionContext};

pub struct CompletedReply<'a> {
    pub execution: &'a TurnExecutionContext,
    pub round: usize,
    /// This round, after any steps that can change it.
    pub text: &'a str,
    /// The turn's reply so far, including this round.
    pub accumulated: &'a str,
    pub closing_account_due: bool,
    pub closing_account_requested: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyText {
    #[default]
    Stream,
    /// The turn's ending stands. Text that follows is shown only once the
    /// agent has taken the work up again, by calling a tool other than
    /// `besides` or because a message arrived for it to answer.
    OnlyWithWork { besides: &'static str },
}

impl ReplyText {
    /// What holds after a round that called `tools`.
    pub fn after<'a>(self, mut tools: impl Iterator<Item = &'a str>) -> Self {
        if tools.all(|tool| self.stands_after(tool)) {
            self
        } else {
            Self::Stream
        }
    }

    /// Whether the turn's ending stands though `tool` was called.
    pub fn stands_after(self, tool: &str) -> bool {
        matches!(self, Self::OnlyWithWork { besides } if tool == besides)
    }
}

pub struct Continuation {
    pub prompt: String,
    pub text: ReplyText,
}

impl Continuation {
    pub(crate) fn append_to(
        self,
        messages: &mut Vec<ChatMessage>,
        reply: String,
        reasoning: Vec<NativeReasoning>,
        replay: ReasoningReplay,
    ) {
        if !reply.trim().is_empty() {
            let mut previous = ChatMessage::new(Role::Assistant, reply);
            if replay != ReasoningReplay::Off {
                previous = previous.with_reasoning(reasoning);
            }
            messages.push(previous);
        }
        messages.push(ChatMessage::new(Role::User, self.prompt).with_delivered(true));
    }
}

#[async_trait]
pub trait ContinueTurn: Send + Sync {
    /// Called before schema validation, never on its retries. Returning
    /// None leaves the ordinary closing decision in place. A Stop can
    /// drop this future. Supplying a request does not prove it was sent.
    async fn after_reply(
        &self,
        reply: CompletedReply<'_>,
    ) -> Result<Option<Continuation>, AgentError>;

    /// Called before every request whose reply the person will read, so that
    /// a source learns when an ending it followed no longer stands
    /// ([`ReplyText::OnlyWithWork`]).
    async fn work_goes_on(&self, _execution: &TurnExecutionContext) -> Result<(), AgentError> {
        Ok(())
    }
}

/// One per running turn, even when the agent serves several. The source is
/// asked at every ending the turn comes to, and says itself when it has
/// nothing more to ask.
pub struct Continuations<'a> {
    source: Option<&'a dyn ContinueTurn>,
    account_request: Option<&'a str>,
    account_requested: bool,
}

impl<'a> Continuations<'a> {
    pub(crate) fn new(agent: &'a Agent) -> Self {
        Self {
            source: agent.continuation.as_deref(),
            account_request: None,
            account_requested: false,
        }
    }

    pub async fn work_goes_on(&self, execution: &TurnExecutionContext) -> Result<(), AgentError> {
        match self.source {
            Some(source) => source.work_goes_on(execution).await,
            None => Ok(()),
        }
    }

    /// Only the loop running tool rounds can need a closing account.
    /// A second request alone no longer implies that a tool ran.
    pub(crate) fn after_tool_round(&mut self, config: &'a AgentConfig) {
        self.account_request = Some(&config.closing_account_request);
    }

    pub async fn after_reply(
        &mut self,
        execution: &TurnExecutionContext,
        round: usize,
        text: &str,
        accumulated: &str,
    ) -> Result<Option<Continuation>, AgentError> {
        let account = self
            .account_request
            .filter(|_| closing_account::closing_account_due(text, round, self.account_requested));
        if let Some(source) = self.source
            && let Some(next) = source
                .after_reply(CompletedReply {
                    execution,
                    round,
                    text,
                    accumulated,
                    closing_account_due: account.is_some(),
                    closing_account_requested: self.account_requested,
                })
                .await?
        {
            return Ok(Some(next));
        }
        Ok(account.map(|prompt| {
            self.account_requested = true;
            Continuation {
                prompt: prompt.to_owned(),
                text: ReplyText::Stream,
            }
        }))
    }

    /// Kept separate until schema validation and the final hook settle
    /// what can be shown.
    pub(crate) fn closing_notice(&self, text: &str, accumulated: &str) -> Option<String> {
        if !self.account_requested || !text.trim().is_empty() {
            return None;
        }
        let notice = closing_account::ENDED_WITHOUT_ACCOUNT;
        Some(if accumulated.trim().is_empty() {
            notice.to_owned()
        } else {
            format!("\n\n{notice}")
        })
    }
}
