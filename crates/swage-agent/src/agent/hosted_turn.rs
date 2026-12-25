//! A turn whose model runs inside another program, such as a coding tool
//! driven over its own protocol.
//!
//! The program holds the conversation with the model and carries out some of
//! what the model decides itself, so the agent's own loop does not run. What
//! the turn owes the person is the same as on any turn, and a
//! [`HostedTurn`] is how a gateway adapter gives it to them:
//!
//! - **A tool the program calls** goes through [`HostedTurn::call_tool`]:
//!   its record, hooks, gates, questions and masked result are those of a
//!   call the agent's own loop makes.
//! - **An action the program would carry out itself**, and asks leave for,
//!   goes through [`HostedTurn::review`], judged as the call of the
//!   session's own tool it amounts to. The same hooks, grants, session
//!   preset, remembered answers and question decide it.
//! - **Something an action needs that a call of that tool does not say**, such
//!   as a folder outside the session's, is settled in [`HostedTurn::settling`].
//! - **The reply** is shown to views through [`HostedTurn::show`], and kept as
//!   [`HostedTurn::safe_reply`] gives it.
//!
//! The adapter says which tool an action amounts to, and tells the program
//! the answer. A review judges the action as that tool's call and no more, so
//! what the call cannot express is the adapter's to settle, before the review
//! or after it: a wider sandbox, network access, a path outside what the
//! session may write. It never allows what a review refused.
//!
//! Calls and reviews are served one at a time, in the order they are asked
//! for: a turn waits on one question at a time, and its recorded state says
//! which wait it is in.

use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use super::{
    Agent, AgentConfig, AgentError, AgentEvent, AgentToolContext, ChatMessage, PreToolUseOutcome,
    ReplyEvents, ToolCall, ToolDispatcher, TurnApprovalScope, TurnExecutionContext, TurnState,
    Value,
};
use crate::approval::ApprovalGateOutcome;
use swage_protocol::client::resource::RefusedBecause;
use swage_storage::Decision;

/// Something the program asks leave to do itself.
#[derive(Debug, Clone)]
pub struct ProposedAction {
    /// The program's name for the action, by which the record knows it.
    pub id: String,
    /// The session's tool the action amounts to: whether it is granted, and
    /// what a remembered answer about it covers, are that tool's.
    pub tool: String,
    /// What the person is shown of the action.
    pub arguments: Value,
    /// Whether the program keeps the action inside its own sandbox.
    pub confined: bool,
    /// What the person should know beyond the question itself, shown
    /// beneath it.
    pub note: Option<String>,
}

/// Whether an action may go ahead, and why, in words for the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionReview {
    Allowed(String),
    Declined(String),
}

impl ActionReview {
    fn declined(reason: impl Into<String>) -> Self {
        Self::Declined(reason.into())
    }
}

/// A tool call's result, as the program's model is handed it.
#[derive(Debug, Clone)]
pub struct HostedToolResult {
    pub content: String,
    pub is_error: bool,
}

/// What stands between a proposed action and its going ahead: the session's
/// review, a hook's, or both.
struct OpenQuestion {
    gate: Option<swage_core::PausedCall>,
    hook_prompt: Option<String>,
    hook_context: Option<Value>,
    hook_timeout: Option<std::time::Duration>,
}

pub struct HostedTurn {
    agent: Agent,
    execution: TurnExecutionContext,
    /// The context the program was handed, for a delegate the turn starts.
    context: Vec<ChatMessage>,
    event_tx: mpsc::UnboundedSender<AgentEvent>,
    cancel_token: CancellationToken,
    progress: Mutex<Progress>,
}

struct Progress {
    approval_scope: TurnApprovalScope,
    /// How many calls the turn has made.
    calls: u32,
    /// Calls the turn ended on, whose records its ending settles.
    ending_calls: Vec<swage_storage::model::ToolCallSettlement>,
}

impl HostedTurn {
    pub fn new(
        agent: Agent,
        execution: TurnExecutionContext,
        context: Vec<ChatMessage>,
        event_tx: mpsc::UnboundedSender<AgentEvent>,
        cancel_token: CancellationToken,
    ) -> Self {
        let progress = Mutex::new(Progress {
            approval_scope: agent.starting_approval_scope(),
            calls: 0,
            ending_calls: Vec::new(),
        });
        Self {
            agent,
            execution,
            context,
            event_tx,
            // The turn's own, so that ending it stops its calls without
            // stopping whatever else the caller's token reaches.
            cancel_token: cancel_token.child_token(),
            progress,
        }
    }

    pub fn execution(&self) -> &TurnExecutionContext {
        &self.execution
    }

    pub fn config(&self) -> &AgentConfig {
        &self.agent.config
    }

    pub fn context(&self) -> &[ChatMessage] {
        &self.context
    }

    /// The tools the turn offers, and the grants and policy that decide
    /// their calls.
    pub fn dispatcher(&self) -> Option<&ToolDispatcher> {
        self.agent.tool_dispatcher.as_ref()
    }

    /// Tell the turn's views and record of something that happened in it.
    pub fn send(&self, event: AgentEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Resolves once the turn is to stop.
    pub async fn stopped(&self) {
        self.cancel_token.cancelled().await;
    }

    pub fn is_stopped(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    /// Stop the turn's calls and questions, because the turn is ending. A
    /// call being served hears it, and a question open is withdrawn.
    pub fn stop(&self) {
        self.cancel_token.cancel();
    }

    /// Run a call the program's model made of one of the session's tools.
    ///
    /// An error ends the turn, as it ends one on the agent's own loop, and
    /// the program is owed no result.
    pub async fn call_tool(
        &self,
        call: &ToolCall,
        round: usize,
    ) -> Result<HostedToolResult, AgentError> {
        let progress = &mut *self.progress.lock().await;
        let settled = self
            .agent
            .run_tool_call(
                call,
                round,
                i32::try_from(progress.calls).unwrap_or(i32::MAX),
                &self.execution,
                &self.context,
                &self.event_tx,
                &self.cancel_token,
                &mut progress.approval_scope,
                &mut progress.ending_calls,
            )
            .await?;
        progress.calls += 1;
        Ok(HostedToolResult {
            content: settled.content,
            is_error: settled.is_error,
        })
    }

    /// Decide an action the program asks leave to carry out itself, asking
    /// the person where a call of the same tool would. An error ends the
    /// turn: a Stop, or a question nobody answered in time.
    pub async fn review(&self, action: ProposedAction) -> Result<ActionReview, AgentError> {
        self.review_all(vec![action]).await
    }

    /// [`Self::review`] for what the program does whole or not at all, though
    /// it amounts to calls of several tools: `parts`, one for each. It goes
    /// ahead only where every part may. A part that is refused outright
    /// refuses the whole before the person is asked about any other.
    pub async fn review_all(&self, parts: Vec<ProposedAction>) -> Result<ActionReview, AgentError> {
        let progress = &mut *self.progress.lock().await;
        if self.cancel_token.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let Some(dispatcher) = &self.agent.tool_dispatcher else {
            return Ok(ActionReview::declined("the turn has no tools"));
        };
        if parts.is_empty() {
            return Ok(ActionReview::declined("it amounts to no tool's call"));
        }
        let one_of_several = parts.len() > 1;
        let named = |tool: &str, reason: String| match one_of_several {
            true => format!("{tool}: {reason}"),
            false => reason,
        };
        let mut weighed = Vec::with_capacity(parts.len());
        for part in parts {
            let question = tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                question = self.weigh(dispatcher, &part) => question,
            };
            // A step the turn cannot go on without may have failed here.
            if let Some(error) = self.agent.required_step_error() {
                return Err(error);
            }
            match question {
                Ok(question) => weighed.push((part, question)),
                Err(reason) => return Ok(ActionReview::Declined(named(&part.tool, reason))),
            }
        }
        let mut reasons = Vec::with_capacity(weighed.len());
        for (part, question) in weighed {
            let tool = part.tool.clone();
            let review = match question {
                Some(question) => self.ask(progress, dispatcher, part, question).await?,
                None => ActionReview::Allowed("granted to the session without a question".into()),
            };
            match review {
                ActionReview::Allowed(reason) => reasons.push(named(&tool, reason)),
                ActionReview::Declined(reason) => {
                    return Ok(ActionReview::Declined(named(&tool, reason)));
                }
            }
        }
        // A Stop that came meanwhile outranks the leave.
        if self.is_stopped() {
            return Err(AgentError::Cancelled);
        }
        Ok(ActionReview::Allowed(reasons.join("; ")))
    }

    /// Run `settle`, which decides something of an action the program asks
    /// leave for that no tool's call can express, in a context that can put a
    /// question to the person where the turn has somebody to ask. `call_id`
    /// is the program's name for the action. An error ends the turn, as it
    /// does in [`Self::review`].
    pub async fn settling<T, F>(
        &self,
        call_id: &str,
        settle: impl FnOnce(AgentToolContext) -> F,
    ) -> Result<T, AgentError>
    where
        F: Future<Output = T>,
    {
        let scope = &mut self.progress.lock().await.approval_scope;
        let (questions, mut asked) = crate::tool_questions::channel();
        let mut ctx = self.action_context(call_id);
        ctx.questions = scope.asks_the_person().then_some(questions);
        let settling = settle(ctx);
        tokio::pin!(settling);
        loop {
            tokio::select! {
                biased;
                () = self.cancel_token.cancelled() => return Err(AgentError::Cancelled),
                settled = &mut settling => return Ok(settled),
                Some(question) = asked.recv() => {
                    self.agent
                        .answer_tool_question(
                            question,
                            &self.execution,
                            &self.event_tx,
                            &self.cancel_token,
                            scope,
                        )
                        .await?;
                }
            }
        }
    }

    /// The turn, as an action the program calls `call_id` is judged in it.
    /// It asks nobody anything ([`Self::settling`]).
    pub fn action_context(&self, call_id: &str) -> AgentToolContext {
        self.tool_context().with_call_id(call_id)
    }

    /// What a proposed action is judged in: the turn, and no call of its own.
    fn tool_context(&self) -> AgentToolContext {
        AgentToolContext::new(
            &self.agent.config.agent_id,
            self.execution.session_id.to_string(),
            self.agent.config.working_directory.clone(),
        )
        .with_turn_id(self.execution.turn_id)
        .with_thread_id(self.execution.thread_id)
    }

    /// What is to be asked about `action`, where anything is, or why it is
    /// refused.
    async fn weigh(
        &self,
        dispatcher: &ToolDispatcher,
        action: &ProposedAction,
    ) -> Result<Option<OpenQuestion>, String> {
        let ProposedAction {
            tool, arguments, ..
        } = action;
        let gate = match dispatcher
            .review_action(tool, arguments, action.confined, &self.tool_context())
            .await
        {
            Ok(()) => None,
            Err(swage_core::ToolError::RequiresApproval { call }) => Some(*call),
            Err(refused) => {
                self.record_refusal(dispatcher, action, &refused).await;
                return Err(refused.to_string());
            }
        };
        let hook = match self.agent.dispatch_pre_tool_use(tool, arguments).await {
            Ok(PreToolUseOutcome::Proceed) => None,
            Ok(PreToolUseOutcome::RequestApproval {
                prompt,
                context,
                timeout,
            }) => Some((prompt, context, timeout)),
            Err(AgentError::HookBlocked { reason, .. }) => return Err(reason),
            Err(error) => return Err(format!("hook error: {error}")),
        };
        if gate.is_none() && hook.is_none() {
            return Ok(None);
        }
        let (hook_prompt, hook_context, hook_timeout) = hook
            .map_or((None, None, None), |(prompt, context, timeout)| {
                (Some(prompt), context, timeout)
            });
        Ok(Some(OpenQuestion {
            gate,
            hook_prompt,
            hook_context,
            hook_timeout,
        }))
    }

    /// Record that `action` waited for a yes nobody was there to give, which
    /// is what the record says of a call the session runs itself. It stays
    /// refused where that cannot be written.
    async fn record_refusal(
        &self,
        dispatcher: &ToolDispatcher,
        action: &ProposedAction,
        refused: &swage_core::ToolError,
    ) {
        let swage_core::ToolError::PermissionDenied {
            reason: swage_core::PermissionDeniedReason::NobodyToAllowChange,
            ..
        } = refused
        else {
            return;
        };
        let recorded = self
            .agent
            .record_decision(
                &self.execution,
                &action.tool,
                Some(&action.id),
                &dispatcher.approval_subject(&action.tool, &action.arguments),
                &Decision::Refused(Some(RefusedBecause::NobodyToAsk)),
            )
            .await;
        if let Err(error) = recorded {
            tracing::warn!(%error, "a refusal is missing from the turn's record");
        }
    }

    /// Put `question` about `action` to the person, unless an answer they
    /// gave already covers it.
    async fn ask(
        &self,
        progress: &mut Progress,
        dispatcher: &ToolDispatcher,
        action: ProposedAction,
        question: OpenQuestion,
    ) -> Result<ActionReview, AgentError> {
        let ProposedAction {
            id,
            tool,
            arguments,
            note,
            ..
        } = action;
        let OpenQuestion {
            gate,
            hook_prompt,
            hook_context,
            hook_timeout,
        } = question;
        let subject = match &gate {
            Some(paused) => paused.subject.clone(),
            None => dispatcher.approval_subject(&tool, &arguments),
        };
        if progress.approval_scope.passes_review(&subject)
            && !dispatcher.asks_each_time(&subject, &tool, &arguments)
        {
            return Ok(ActionReview::Allowed("already allowed".into()));
        }
        let ctx = self.tool_context();
        let (mut prompt, tool_note) = match hook_prompt {
            Some(prompt) => (
                prompt,
                dispatcher.approval_note(&tool, &arguments, &ctx).await,
            ),
            None => (
                dispatcher
                    .approval_prompt(&tool, None, &arguments, &ctx)
                    .await,
                None,
            ),
        };
        for note in tool_note.into_iter().chain(note) {
            prompt.push_str("\n\n");
            prompt.push_str(&note);
        }
        let (gate_timeout, gate_policy) = gate.map_or((None, None), |paused| {
            (
                paused.timeout_secs.map(std::time::Duration::from_secs),
                paused.timeout_policy,
            )
        });
        let timer =
            self.agent
                .question_timer(subject.kind(), hook_timeout.or(gate_timeout), gate_policy);
        let outcome = self
            .agent
            .ask_about_call(
                &self.execution,
                Some(&id),
                subject,
                &tool,
                &arguments,
                prompt,
                hook_context,
                timer,
                &self.event_tx,
                &self.cancel_token,
                &mut progress.approval_scope,
            )
            .await?;
        match outcome {
            ApprovalGateOutcome::Approved { .. } => {
                Ok(ActionReview::Allowed("allowed by the person".into()))
            }
            ApprovalGateOutcome::Rejected { .. } => {
                Ok(ActionReview::declined("refused by the person"))
            }
            ApprovalGateOutcome::Expired { .. } => {
                Ok(ActionReview::declined("nobody answered in time"))
            }
            ApprovalGateOutcome::TimedOut => Err(AgentError::ApprovalTimedOut),
            ApprovalGateOutcome::Interrupted => Err(AgentError::Cancelled),
        }
    }

    /// End the turn short of its reply, in one write: `text`, the safe text
    /// ([`Self::safe_reply`]) it had reached, joins the transcript, with the
    /// calls the turn ended on. `None` keeps no reply, for a turn whose reply
    /// is already recorded or was never the person's to see. A call or question
    /// still being served is waited for, so stop them first ([`Self::stop`]).
    ///
    /// Returns the state the turn ended in, which is another's where
    /// something else ended it first, or `None` where the ending could not
    /// be recorded.
    pub async fn end_short(
        &self,
        text: Option<&str>,
        ending: swage_storage::model::TurnEnding,
    ) -> Option<TurnState> {
        use swage_storage::model::TurnEnding;
        let TurnExecutionContext {
            thread_id, turn_id, ..
        } = self.execution;
        let calls = std::mem::take(&mut self.progress.lock().await.ending_calls);
        let kept = match (text, &ending) {
            (None, _) => None,
            (Some(text), TurnEnding::Cancelled | TurnEnding::ShutDown(_)) => (!text.is_empty())
                .then(|| {
                    self.agent
                        .assistant_reply(thread_id, turn_id, text.to_owned())
                }),
            (Some(text), _) => self.agent.terminal_reply(&self.execution, text).await,
        };
        let mut views = ReplyEvents {
            sender: &self.event_tx,
            shown_since_record: String::new(),
        };
        self.agent
            .end_turn_with_reply(thread_id, turn_id, kept, calls, ending, &mut views)
            .await
    }

    /// Show views the next piece of the reply, as the model wrote it. What
    /// is kept of the reply is [`Self::safe_reply`]'s, which takes the place
    /// of what was shown once the turn ends.
    pub fn show(&self, text: &str) {
        if !text.is_empty() {
            self.send(AgentEvent::Token {
                content: text.to_owned(),
            });
        }
    }

    /// `text` as it may be kept, and handed to anything but the turn's own
    /// views: registered secrets masked, inside the strings of a JSON reply
    /// where the session asked for one.
    pub fn safe_reply(&self, text: &str) -> String {
        self.agent.scan_reply(text)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;
    use swage_storage::model::{NewSession, NewThread, NewTurn, TurnEnding};
    use swage_storage::store::{
        ApprovalStore, MessageStore, SecretStore, SessionStore, ThreadStore, TopicStore, TurnStore,
    };
    use swage_storage::{ApprovalState, SqliteStorage};
    use swage_tool::context::ToolContext;
    use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};
    use swage_tool::tool::Tool;

    use super::super::{ApprovalChannelRegistrar, LeakDetector, Storage};
    use super::*;
    use crate::approval::ApprovalDecisionValue;

    const SECRET: &str = "sk-registered-value-0123456789";

    /// Returns a registered secret, as a program's output might hold one.
    struct Leaky;

    #[async_trait]
    impl Tool for Leaky {
        fn name(&self) -> &str {
            "leaky"
        }
        fn description(&self) -> &str {
            "test double"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            _: Value,
            _: &dyn ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            Ok(json!({ "output": format!("token {SECRET} ends") }))
        }
    }

    struct Hosted {
        turn: HostedTurn,
        storage: Arc<SqliteStorage>,
        events: mpsc::UnboundedReceiver<AgentEvent>,
        /// The caller's, which reaches more than the turn.
        caller: CancellationToken,
    }

    /// A turn granted `leaky`, asked about where `asks`, whose every question
    /// is given `answer`.
    async fn hosted(asks: bool, answer: ApprovalDecisionValue) -> Hosted {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        storage
            .registered_secret_values()
            .replace(vec![SECRET.to_owned()]);
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            storage.as_ref(),
            NewThread {
                session_id: session.id,
                agent_id: "agent".into(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent".into(),
                state: TurnState::Processing,
                user_input: Some("go".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let mut registry = swage_tool::registry::ToolRegistry::new();
        registry.register(Arc::new(Leaky)).unwrap();
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["leaky".into()],
                require_approval: asks
                    .then(|| RequireApprovalEntry {
                        tool_name: "leaky".into(),
                        timeout_secs: None,
                        timeout_policy: None,
                    })
                    .into_iter()
                    .collect(),
                ..PermissionConfig::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );
        let answers = Arc::clone(&storage);
        let registrar: ApprovalChannelRegistrar = Arc::new(move |id, sender| {
            let answers = Arc::clone(&answers);
            tokio::spawn(async move {
                let state = match answer {
                    ApprovalDecisionValue::Approved => ApprovalState::Approved,
                    ApprovalDecisionValue::Rejected => ApprovalState::Rejected,
                };
                answers
                    .update_approval_state(id, state, None)
                    .await
                    .unwrap();
                let _ = sender.send(crate::approval::ApprovalDecision {
                    decision: answer,
                    scope: crate::approval::AnswerScope::Once,
                    reason: None,
                });
            });
            crate::approval::ApprovalChannelRegistration::default()
        });
        let agent = Agent {
            config: Arc::new(
                AgentConfig::new("agent").with_workspace("/work", vec!["/work".into()]),
            ),
            provider: Arc::new(swage_provider::UnsupportedLlmProvider::new("not called")),
            storage: Arc::clone(&storage) as Arc<dyn Storage>,
            tool_dispatcher: Some(dispatcher),
            hook_registry: None,
            leak_detector: None,
            approval_registrar: Some(registrar),
            request_judge: None,
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            delegation_handler: None,
            context_transfer_config: swage_config::ContextTransferConfig::default(),
            compaction_summariser: None,
            standing_changes: None,
            failure_explanation: None,
        };
        let (event_tx, events) = mpsc::unbounded_channel();
        let caller = CancellationToken::new();
        let turn = HostedTurn::new(
            agent,
            TurnExecutionContext {
                session_id: session.id,
                thread_id: thread.id,
                turn_id: turn.id,
                topic_id: Some(topic.id),
            },
            Vec::new(),
            event_tx,
            caller.clone(),
        );
        Hosted {
            turn,
            storage,
            events,
            caller,
        }
    }

    fn proposal(tool: &str) -> ProposedAction {
        ProposedAction {
            id: "item".to_owned(),
            tool: tool.to_owned(),
            arguments: json!({"command": "make"}),
            confined: false,
            note: Some("The program runs it.".to_owned()),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_result_handed_to_the_program_holds_no_registered_secret() {
        let hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let call = ToolCall {
            call_id: "call-1".into(),
            name: "leaky".into(),
            arguments: json!({}),
        };
        let result = hosted.turn.call_tool(&call, 0).await.unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("token "), "{}", result.content);
        assert!(!result.content.contains(SECRET), "{}", result.content);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proposed_action_goes_by_the_person_s_answer() {
        for (answer, expected) in [
            (
                ApprovalDecisionValue::Approved,
                ActionReview::Allowed("allowed by the person".into()),
            ),
            (
                ApprovalDecisionValue::Rejected,
                ActionReview::Declined("refused by the person".into()),
            ),
        ] {
            let mut hosted = hosted(true, answer).await;
            let review = hosted.turn.review(proposal("leaky")).await.unwrap();
            assert_eq!(review, expected);
            let asked = std::iter::from_fn(|| hosted.events.try_recv().ok())
                .find_map(|event| match event {
                    AgentEvent::ApprovalRequired { prompt, .. } => Some(prompt),
                    _ => None,
                })
                .expect("the person is asked");
            assert!(asked.ends_with("The program runs it."), "{asked}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_no_granted_tool_covers_is_declined_without_a_question() {
        let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        let review = hosted.turn.review(proposal("shell")).await.unwrap();
        assert!(matches!(review, ActionReview::Declined(_)), "{review:?}");
        assert!(hosted.events.try_recv().is_err(), "nobody is asked");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_action_of_several_parts_needs_leave_for_each() {
        // One part would be asked about and the other is granted to nobody:
        // the person is not troubled for an action that cannot go ahead.
        for tools in [["leaky", "shell"], ["shell", "leaky"]] {
            let mut hosted = hosted(true, ApprovalDecisionValue::Approved).await;
            let review = hosted
                .turn
                .review_all(tools.map(proposal).into())
                .await
                .unwrap();
            assert!(
                matches!(&review, ActionReview::Declined(reason) if reason.starts_with("shell: ")),
                "{review:?}"
            );
            assert!(hosted.events.try_recv().is_err(), "nobody is asked");
        }

        let hosted = hosted(true, ApprovalDecisionValue::Approved).await;
        assert_eq!(
            hosted
                .turn
                .review_all(["leaky", "leaky"].map(proposal).into())
                .await
                .unwrap(),
            ActionReview::Allowed(
                "leaky: allowed by the person; leaky: allowed by the person".into()
            )
        );
        let nothing = hosted.turn.review_all(Vec::new()).await.unwrap();
        assert!(matches!(nothing, ActionReview::Declined(_)), "{nothing:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_is_shown_as_it_is_written_and_kept_without_its_secret() {
        let mut hosted = hosted(false, ApprovalDecisionValue::Approved).await;
        let (start, end) = SECRET.split_at(9);
        let pieces = ["The key is ", start, end, ", keep it."];
        for piece in pieces {
            hosted.turn.show(piece);
        }
        let safe = hosted.turn.safe_reply(&pieces.concat());
        assert!(!safe.contains(SECRET), "{safe}");
        hosted.turn.stop();
        let ended = hosted
            .turn
            .end_short(Some(&safe), TurnEnding::Cancelled)
            .await;
        assert_eq!(ended, Some(TurnState::Cancelled));

        let shown: Vec<_> = std::iter::from_fn(|| hosted.events.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content),
                _ => None,
            })
            .collect();
        assert_eq!(shown, pieces);
        let kept = hosted
            .storage
            .list_messages_by_thread(hosted.turn.execution().thread_id)
            .await
            .unwrap();
        assert_eq!(kept.last().unwrap().content, safe);
        assert!(
            !hosted.caller.is_cancelled(),
            "ending the turn stops nothing else of the caller's"
        );
    }
}
