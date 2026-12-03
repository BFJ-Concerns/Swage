//! The record shared by a reply action and the tools it invokes.

use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use swage_config::QuestionTimers;
use swage_plugin::HostCallFailure;
use swage_protocol::client::{
    conversation::ToolOutcome,
    question::{AnswerScope, QuestionOwner, QuestionPlace, QuestionSubject, ReplyActionRef},
};
use swage_storage::{NewApprovalRequest, NewAuditEvent, Storage};

use crate::plugin::invocation::{EffectError, InvocationCall, InvocationEffect};
use crate::websocket::ServerEvent;
use swage_tool::{
    output::ToolOutput,
    question::{AskQuestion, QuestionError, ToolQuestion},
};
use uuid::Uuid;

/// The gateway creates this after checking the reply's thread and session.
/// Questions use the session's question place and the action's invocation
/// ID. The reply's turn, when present, identifies who produced the reply.
pub(crate) struct ReplyAction {
    pub reference: ReplyActionRef,
    pub thread_id: Uuid,
    pub reply_turn_id: Option<Uuid>,
    pub place: QuestionPlace,
    label: String,
    pub(super) lifetime: crate::plugin::invocation::InvocationLifetime,
    /// The session's question timers and policies, for the questions the
    /// action asks.
    hitl: swage_config::HitlConfig,
    calls: Mutex<Vec<RecordedCall>>,
}

#[derive(serde::Serialize)]
pub(super) struct RecordedCall {
    call_id: String,
    parent_call_id: Option<String>,
    tool: String,
    arguments: Value,
    status: &'static str,
    result: Value,
}

impl ReplyAction {
    pub(super) fn new(
        lifetime: crate::plugin::invocation::InvocationLifetime,
        reply: &swage_storage::Message,
        label: &str,
        place: QuestionPlace,
        hitl: swage_config::HitlConfig,
    ) -> Self {
        Self {
            reference: ReplyActionRef {
                invocation_id: lifetime.id,
                message_id: reply.id,
            },
            thread_id: reply.thread_id,
            reply_turn_id: reply.turn_id,
            place,
            label: label.to_owned(),
            lifetime,
            hitl,
            calls: Mutex::default(),
        }
    }

    /// Record intent before entering the governed dispatcher. A nested caller
    /// supplies its own call ID as the parent. Each result joins this action's
    /// account, including a refusal before the tool ran.
    pub(crate) async fn call<F>(
        &self,
        storage: &Arc<dyn Storage>,
        parent_call_id: Option<&str>,
        tool: &str,
        arguments: &Value,
        dispatch: impl FnOnce(String) -> F,
    ) -> Result<Value, HostCallFailure>
    where
        F: Future<Output = Result<ToolOutput, HostCallFailure>>,
    {
        let call_id = format!("{}:{}", self.reference.invocation_id, Uuid::new_v4());
        // The action is not over until this call is on the record, even
        // where the handler awaiting it is terminated first.
        let mut ticket = Some(self.lifetime.settlement_ticket());
        if let Some(reason) = self.lifetime.interruption() {
            let message = format!("'{tool}' was not run: {reason}");
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedCall {
                    call_id,
                    parent_call_id: parent_call_id.map(str::to_owned),
                    tool: tool.to_owned(),
                    arguments: arguments.clone(),
                    status: "error",
                    result: Value::String(message.clone()),
                });
            return Err(HostCallFailure {
                name: "InterruptedError".into(),
                message,
            });
        }
        let intent = storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(self.place.session_id),
                entity_kind: "plugin".to_owned(),
                entity_id: self.lifetime.plugin.clone(),
                event_kind: "plugin_reply_control_call".to_owned(),
                summary: format!(
                    "Plugin {} calls {tool} from a reply control",
                    self.lifetime.plugin
                ),
                metadata: json!({
                    "invocation_id": self.reference.invocation_id,
                    "call_id": call_id,
                    "parent_call_id": parent_call_id,
                    "tool": tool,
                    "arguments": arguments,
                }),
            })
            .await;
        let outcome = match &intent {
            Ok(_) => {
                // Dropped part-way — the execution running the call ended
                // first — the call is still settled and accounted for.
                let mut unfinished = UnfinishedCall {
                    ticket: ticket.take(),
                    action: self,
                    storage,
                    call_id: &call_id,
                    parent_call_id,
                    tool,
                    arguments,
                };
                // A stopped action stops its calls where they are: a Python
                // program is ended with its worker, a waiting question is
                // settled, and the call is accounted as not finished.
                let stop = self.lifetime.execution_token();
                let outcome = tokio::select! {
                    biased;
                    () = stop.cancelled() => Err(HostCallFailure {
                        name: "InterruptedError".into(),
                        message: format!(
                            "'{tool}' did not finish: {}",
                            self.lifetime.interruption().unwrap_or("the action ended")
                        ),
                    }),
                    outcome = dispatch(call_id.clone()) => outcome,
                };
                // Settled below, while the ticket is still held.
                ticket = unfinished.ticket.take();
                outcome
            }
            Err(error) => Err(HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!("'{tool}' was not run: its call could not be recorded ({error})"),
            }),
        };
        let (result, mut error) = match outcome {
            Ok(output) => {
                let error =
                    (output.execution.outcome != ToolOutcome::Succeeded).then(|| HostCallFailure {
                        name: "ToolError".into(),
                        message: output.result.to_string(),
                    });
                (output.result, error)
            }
            Err(error) => (Value::String(error.message.clone()), Some(error)),
        };
        let status = if error.is_some() { "error" } else { "success" };
        // The settlement is the second half of the call's record: a call that
        // ran is on the record with its outcome even where the action is cut
        // short before its own account is written. A call whose outcome
        // cannot be written did not auditably happen, so the handler is told.
        if intent.is_ok()
            && let Err(settlement) = storage
                .create_audit_event(self.settlement(
                    &call_id,
                    parent_call_id,
                    tool,
                    status,
                    &result,
                ))
                .await
        {
            error = Some(HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!(
                    "'{tool}' ran but its outcome could not be recorded ({settlement})"
                ),
            });
        }
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedCall {
                call_id,
                parent_call_id: parent_call_id.map(str::to_owned),
                tool: tool.to_owned(),
                arguments: arguments.clone(),
                status: if error.is_some() { "error" } else { "success" },
                result: result.clone(),
            });
        drop(ticket);
        match error {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }

    /// The record that a call of the action ended, with its outcome.
    fn settlement(
        &self,
        call_id: &str,
        parent_call_id: Option<&str>,
        tool: &str,
        status: &str,
        result: &Value,
    ) -> NewAuditEvent {
        NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(self.place.session_id),
            entity_kind: "plugin".to_owned(),
            entity_id: self.lifetime.plugin.clone(),
            event_kind: "plugin_reply_control_call_settled".to_owned(),
            summary: format!(
                "Plugin {}'s call to {tool} from a reply control ended: {status}",
                self.lifetime.plugin
            ),
            metadata: json!({
                "invocation_id": self.reference.invocation_id,
                "call_id": call_id,
                "parent_call_id": parent_call_id,
                "tool": tool,
                "status": status,
                "result": result,
            }),
        }
    }

    pub(super) fn take_calls(&self) -> Vec<RecordedCall> {
        std::mem::take(&mut *self.calls.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// A call of the action whose intent is recorded and whose dispatch has
/// not returned. Dropped so — the execution running it ended first — the
/// call joins the action's account as an error and its settlement is
/// written, so no started call is left without an outcome.
struct UnfinishedCall<'a> {
    /// Held until the dispatch returns, when the call is settled as usual;
    /// still held at drop, it keeps the action open for the settlement.
    ticket: Option<crate::plugin::invocation::SettlementTicket>,
    action: &'a ReplyAction,
    storage: &'a Arc<dyn Storage>,
    call_id: &'a str,
    parent_call_id: Option<&'a str>,
    tool: &'a str,
    arguments: &'a Value,
}

impl Drop for UnfinishedCall<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        let result = Value::String(format!(
            "'{}' did not finish: what was running it ended first",
            self.tool
        ));
        let settlement = self.action.settlement(
            self.call_id,
            self.parent_call_id,
            self.tool,
            "error",
            &result,
        );
        self.action
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedCall {
                call_id: self.call_id.to_owned(),
                parent_call_id: self.parent_call_id.map(str::to_owned),
                tool: self.tool.to_owned(),
                arguments: self.arguments.clone(),
                status: "error",
                result,
            });
        let storage = Arc::clone(self.storage);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ticket = ticket;
                if let Err(error) = storage.create_audit_event(settlement).await {
                    tracing::warn!(%error, "cannot record the end of an unfinished reply action call");
                }
            });
        }
    }
}

/// A question a reply action puts to the person before a call runs.
pub(crate) struct ActionQuestion<'a> {
    pub agent_id: &'a str,
    pub subject: QuestionSubject,
    pub tool_name: Option<String>,
    pub tool_arguments: Option<Value>,
    pub prompt: String,
    pub context: Option<Value>,
    /// How long the question waits, and what its running out means; `None`
    /// where it waits until answered.
    pub timer: Option<swage_core::QuestionTimer>,
}

/// What the person answered a reply action's question.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ActionAnswer {
    Allowed(AnswerScope),
    Refused(String),
    Expired(String),
}

impl ReplyAction {
    /// Run a call under the reply's session policy. Ask in the reply's
    /// conversation when a tool or a location requires an answer.
    pub(crate) async fn dispatch_asking(
        &self,
        state: &crate::state::AppState,
        dispatcher: &swage_tool::dispatch::ToolDispatcher,
        mut context: crate::tool_executor::GatewayToolContext,
        name: &str,
        arguments: Value,
        parent_call_id: Option<&str>,
    ) -> Result<ToolOutput, HostCallFailure> {
        use swage_tool::context::ToolContext;
        use swage_tool::session_policy::Reach;
        let refuse = |name: &str, message: String| HostCallFailure {
            name: name.to_owned(),
            message,
        };
        let mut name = name.to_owned();
        let mut arguments = arguments;
        let mut tool_allowed = false;
        let mut locations_asked = Vec::new();
        let dispatched = loop {
            let dispatched = if tool_allowed {
                crate::tool::nested_tool_runtime::dispatch_approved_on_behalf(
                    dispatcher,
                    &name,
                    arguments.clone(),
                    &context,
                )
                .await
            } else {
                crate::tool::nested_tool_runtime::dispatch_on_behalf(
                    dispatcher,
                    &name,
                    arguments.clone(),
                    &context,
                )
                .await
            };
            let (subject, prompt, timeout_secs, timeout_policy) = match dispatched {
                Err(swage_core::ToolError::RequiresApproval {
                    name: gated_name,
                    arguments: gated_arguments,
                    timeout_secs,
                    timeout_policy,
                }) if !tool_allowed => {
                    // The approval is of the call as the gates saw it.
                    name = gated_name;
                    arguments = gated_arguments;
                    let prompt =
                        format!("Plugin {} asks to run tool: {name}", self.lifetime.plugin);
                    let subject = QuestionSubject::ToolCall { tool: name.clone() };
                    (subject, prompt, timeout_secs, timeout_policy)
                }
                Err(swage_core::ToolError::RequiresLocationApproval {
                    path,
                    access,
                    holds,
                    within_private,
                    timeout_secs,
                    timeout_policy,
                    ..
                }) if !locations_asked.contains(&(path.clone(), access)) => {
                    locations_asked.push((path.clone(), access));
                    // What the person has already allowed is weighed by the
                    // shared filesystem authority, which never opens a
                    // protected place through an answer for the place
                    // holding it.
                    if let Some(root) = crate::question::remembered_location_root(
                        state,
                        self.place.session_id,
                        std::path::Path::new(&path),
                        access,
                        within_private.as_deref().map(std::path::Path::new),
                    )
                    .await
                    {
                        context = context.with_location_grant(root, access);
                        continue;
                    }
                    let policy = dispatcher.call_policy().ok_or_else(|| {
                        refuse(
                            "HostUnavailableError",
                            format!("'{name}' was not run: the session's permission policy is unavailable"),
                        )
                    })?;
                    let subject = QuestionSubject::Location {
                        path: path.clone(),
                        access,
                    };
                    let root = std::path::PathBuf::from(&path);
                    let subject = match policy.session.unanswered(root, subject, policy.attendance)
                    {
                        Reach::Ask(subject) => subject,
                        Reach::Refuse(reason) => {
                            return Err(refuse(
                                "ToolError",
                                format!("'{name}' was not run: {reason} ({access} {path})"),
                            ));
                        }
                        Reach::Granted(root) => {
                            context = context.with_location_grant(root, access);
                            continue;
                        }
                        Reach::AllowAndRecord(root, subject) => {
                            let recorded = crate::question::record_unanswered_reach(
                                state.storage.as_ref(),
                                crate::question::UnansweredReach {
                                    session_id: Some(self.place.session_id),
                                    owner: QuestionOwner::ReplyAction(self.reference),
                                    tool: &name,
                                    parent_call_id,
                                    subject: &subject,
                                    reached: format!("{access} {path}"),
                                    policy: &policy.session,
                                },
                            )
                            .await;
                            if !recorded {
                                return Err(refuse(
                                    "ToolError",
                                    format!(
                                        "'{name}' was not run: its access to {path} could not be recorded"
                                    ),
                                ));
                            }
                            context = context.with_location_grant(root, access);
                            continue;
                        }
                    };
                    let mut prompt = format!(
                        "Plugin {} asks to {access} location: {path}",
                        self.lifetime.plugin
                    );
                    if let Some(holds) = holds {
                        prompt = format!("{prompt}\n\n{holds}");
                    }
                    (subject, prompt, timeout_secs, timeout_policy)
                }
                other => break other,
            };
            let timer = self.question_timer(subject.kind(), timeout_secs, timeout_policy);
            let location = match &subject {
                QuestionSubject::Location { path, access } => {
                    Some((std::path::PathBuf::from(path), *access))
                }
                _ => None,
            };
            let agent_id = context.agent_id().to_owned();
            let answer = self
                .ask(
                    state,
                    ActionQuestion {
                        agent_id: &agent_id,
                        subject,
                        tool_name: Some(name.clone()),
                        tool_arguments: Some(arguments.clone()),
                        prompt,
                        context: None,
                        timer,
                    },
                )
                .await
                .map_err(|failure| match self.lifetime.interruption() {
                    Some(reason) => refuse(
                        "InterruptedError",
                        format!("'{name}' was not run: {reason}"),
                    ),
                    None => refuse(
                        "HostUnavailableError",
                        format!(
                            "'{name}' was not run: its question could not be asked ({})",
                            failure.message
                        ),
                    ),
                })?;
            match answer {
                ActionAnswer::Allowed(_) => match location {
                    Some((path, access)) => context = context.with_location_grant(path, access),
                    None => tool_allowed = true,
                },
                ActionAnswer::Refused(reason) | ActionAnswer::Expired(reason) => {
                    return Err(refuse(
                        "ToolError",
                        format!("'{name}' was not run: {reason}"),
                    ));
                }
            }
        };
        dispatched.map_err(|error| refuse("ToolError", error.to_string()))
    }

    fn question_timer(
        &self,
        kind: swage_protocol::client::question::QuestionKind,
        seconds: Option<u64>,
        policy: Option<swage_core::ApprovalTimeoutPolicy>,
    ) -> Option<swage_core::QuestionTimer> {
        let after = seconds
            .map(std::time::Duration::from_secs)
            .or_else(|| self.hitl.timer_for(kind).map(|timer| timer.after))?;
        Some(swage_core::QuestionTimer {
            after,
            policy: policy.unwrap_or_else(|| self.hitl.policy_for(kind)),
        })
    }

    /// Put a question to the person in the reply's conversation and wait for
    /// the answer. The question is the action's own: it is stored, offered,
    /// answered, remembered and expired through the same rows and routes as
    /// a turn's, with the action as the owner, so pressing the control is
    /// never the answer. An answer the person has already remembered for
    /// this conversation, its topic or everywhere is taken without asking,
    /// save for a location, whose remembered answers the caller has
    /// already weighed.
    pub(crate) async fn ask(
        &self,
        state: &crate::state::AppState,
        question: ActionQuestion<'_>,
    ) -> Result<ActionAnswer, HostCallFailure> {
        let session_id = self.place.session_id;
        // A location's remembered answers are the shared filesystem
        // authority's to weigh (`dispatch_asking`): an answer for a place
        // covers it here without knowing which protected places it holds.
        let remembered = !matches!(question.subject, QuestionSubject::Location { .. })
            && crate::question::SessionAnswers::load(state, Some(session_id), self.place.topic_id)
                .await
                .cover(&question.subject);
        if remembered {
            return Ok(ActionAnswer::Allowed(AnswerScope::Once));
        }
        let offered = question.subject.offered_scopes(&self.place);
        let timeout_policy = question
            .timer
            .as_ref()
            .map(|timer| timer.policy.clone())
            .unwrap_or_default();
        // The wait is an effect of the action's invocation: an interrupted
        // or stopped action, or a gateway shutting down, ends it and settles
        // the stored question, as the question's answer or timer would.
        let mut context = json!({ "plugin": self.lifetime.plugin });
        if let Some(detail) = question.context {
            context["tool_question"] = detail;
        }
        let waited = self
            .lifetime
            .effect(QuestionWait {
                state: state.clone(),
                owner: self.reference,
                session_id,
                agent_id: question.agent_id.to_owned(),
                subject: question.subject,
                offered,
                tool_name: question.tool_name,
                tool_arguments: question.tool_arguments,
                prompt: format!("{} — {}", self.label, question.prompt),
                context,
                timer: question.timer,
                open: None,
            })
            .await?;
        Ok(match waited {
            Waited::Answered(decision) if decision.is_approved() => {
                ActionAnswer::Allowed(decision.scope)
            }
            Waited::Answered(decision) => ActionAnswer::Refused(match decision.reason {
                Some(reason) => format!("the person declined: {reason}"),
                None => "the person declined".to_owned(),
            }),
            Waited::Lapsed => {
                let reason = "the question was not answered in time".to_owned();
                // Under the interrupt policy a lapsed question ends the whole
                // action, as it ends a turn; under reject only this call fails.
                if timeout_policy == swage_core::ApprovalTimeoutPolicy::Interrupt {
                    self.lifetime
                        .interrupt(format!("the action was interrupted: {reason}"));
                }
                ActionAnswer::Expired(reason)
            }
        })
    }
}

pub(super) struct ReplyActionQuestions {
    pub(super) state: crate::state::AppState,
    pub(super) action: Arc<ReplyAction>,
    pub(super) agent_id: String,
}

#[async_trait::async_trait]
impl AskQuestion for ReplyActionQuestions {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
        if !matches!(
            question.subject,
            QuestionSubject::ToolCall { .. }
                | QuestionSubject::Location { .. }
                | QuestionSubject::Site { .. }
        ) {
            return Err(QuestionError::UnsupportedSubject);
        }
        let timer = self.action.question_timer(
            question.subject.kind(),
            question.timeout_secs,
            question.timeout_policy,
        );
        match self
            .action
            .ask(
                &self.state,
                ActionQuestion {
                    agent_id: &self.agent_id,
                    subject: question.subject,
                    tool_name: Some(question.tool_name),
                    tool_arguments: Some(question.arguments),
                    prompt: question.prompt,
                    context: question.context,
                    timer,
                },
            )
            .await
            .map_err(|_| QuestionError::Unavailable)?
        {
            ActionAnswer::Allowed(scope) => Ok(scope),
            ActionAnswer::Refused(_) => Err(QuestionError::Rejected),
            ActionAnswer::Expired(_) => Err(QuestionError::Expired),
        }
    }
}

/// How an action's question ended while the action still ran.
enum Waited {
    Answered(swage_agent::ApprovalDecision),
    /// Its timer ran out.
    Lapsed,
}

/// An action's question, from being stored and offered to its settlement.
struct QuestionWait {
    state: crate::state::AppState,
    owner: ReplyActionRef,
    session_id: Uuid,
    agent_id: String,
    subject: QuestionSubject,
    offered: Vec<swage_protocol::client::question::AnswerScope>,
    tool_name: Option<String>,
    tool_arguments: Option<Value>,
    prompt: String,
    context: Value,
    timer: Option<swage_core::QuestionTimer>,
    /// The stored question and its timeout policy while it waits; taken
    /// once its answer or timer has settled it.
    open: Option<(Uuid, String)>,
}

#[async_trait::async_trait]
impl InvocationEffect for QuestionWait {
    type Output = Waited;

    async fn run(&mut self, _call: &InvocationCall) -> Result<Waited, HostCallFailure> {
        let unrecorded = |error: swage_core::StorageError| HostCallFailure {
            name: "HostUnavailableError".into(),
            message: error.to_string(),
        };
        let state = self.state.clone();
        let session_id = self.session_id;
        let timeout_at = self.timer.as_ref().and_then(|timer| {
            chrono::Utc::now().checked_add_signed(chrono::Duration::from_std(timer.after).ok()?)
        });
        let timeout_policy = self
            .timer
            .as_ref()
            .map(|timer| timer.policy.clone())
            .unwrap_or_default();
        let place = crate::question::question_place(&state, session_id)
            .await
            .map_err(|error| HostCallFailure {
                name: "HostUnavailableError".into(),
                message: error.to_string(),
            })?;
        let approval = crate::question::issue(
            &state,
            place,
            NewApprovalRequest {
                owner: QuestionOwner::ReplyAction(self.owner),
                agent_id: self.agent_id.clone(),
                subject: self.subject.clone(),
                offered: self.offered.clone(),
                tool_name: self.tool_name.clone(),
                tool_arguments: self.tool_arguments.clone(),
                hook_name: None,
                prompt: self.prompt.clone(),
                context: Some(self.context.clone()),
                timeout_at,
                timeout_policy: timeout_policy.clone(),
            },
        )
        .await
        .map_err(unrecorded)?;
        self.open = Some((approval.id, timeout_policy.to_string()));
        let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
        let _registration = crate::turn::build_approval_registrar(state.approval_channels.clone())(
            approval.id,
            decision_tx,
        );
        state
            .send_to_session(
                session_id,
                &ServerEvent::ApprovalRequired {
                    approval_id: approval.id,
                    owner: approval.owner,
                    agent_id: approval.agent_id.clone(),
                    subject: self.subject.clone(),
                    offered: self.offered.clone(),
                    tool_name: self.tool_name.clone(),
                    tool_arguments: self.tool_arguments.clone(),
                    prompt: self.prompt.clone(),
                    context: approval.context.clone(),
                    timeout_at: timeout_at.map(|at| at.to_rfc3339()),
                    timeout_policy: timeout_policy.to_string(),
                },
            )
            .await;
        crate::service::announce_session_updated(&state.broadcast, session_id);

        let after = self.timer.as_ref().map(|timer| timer.after);
        let decision = tokio::select! {
            decision = decision_rx => decision.ok(),
            () = async {
                match after {
                    Some(after) => tokio::time::sleep(after).await,
                    None => std::future::pending().await,
                }
            } => None,
        };
        let waited = match decision {
            // The decision route settled the row and kept any remembered
            // answer before handing the decision over.
            Some(decision) => {
                self.open = None;
                state
                    .send_to_session(
                        session_id,
                        &ServerEvent::ApprovalConfirmed {
                            approval_id: approval.id,
                            decision: if decision.is_approved() {
                                "approved"
                            } else {
                                "rejected"
                            }
                            .to_owned(),
                            reason: decision.reason.clone(),
                        },
                    )
                    .await;
                Waited::Answered(decision)
            }
            None => {
                crate::question::update_issued_state(
                    &state,
                    approval.id,
                    swage_storage::ApprovalState::Expired,
                    Some("approval timed out"),
                )
                .await
                .map_err(unrecorded)?;
                self.open = None;
                state
                    .send_to_session(
                        session_id,
                        &ServerEvent::ApprovalExpired {
                            approval_id: approval.id,
                            timeout_policy: timeout_policy.to_string(),
                        },
                    )
                    .await;
                Waited::Lapsed
            }
        };
        crate::service::announce_session_updated(&state.broadcast, session_id);
        Ok(waited)
    }

    /// A question still open here was neither answered nor timed out: what
    /// asked it ended first. It is expired and its listeners told, so it is
    /// not left offered with nothing to answer it.
    async fn settle(
        &mut self,
        _call: &InvocationCall,
        _result: &Result<Waited, EffectError>,
    ) -> Result<(), HostCallFailure> {
        let Some((approval_id, timeout_policy)) = self.open.take() else {
            return Ok(());
        };
        let state = &self.state;
        if let Err(error) = crate::question::update_issued_state(
            state,
            approval_id,
            swage_storage::ApprovalState::Expired,
            Some("what asked the question ended before it was answered"),
        )
        .await
        {
            tracing::warn!(%approval_id, %error, "cannot expire an ended reply action's question");
        }
        state
            .send_to_session(
                self.session_id,
                &ServerEvent::ApprovalExpired {
                    approval_id,
                    timeout_policy,
                },
            )
            .await;
        crate::service::announce_session_updated(&state.broadcast, self.session_id);
        Ok(())
    }
}

/// The host a Python program run from a reply action calls tools through:
/// each child call joins the action's account under the `python_execute`
/// call that ran it, through the session's nested dispatcher, which carries
/// the answer already given to that call. A location question belongs to
/// the reply action.
pub(crate) struct ActionPythonHost {
    pub action: Arc<ReplyAction>,
    pub dispatcher: Arc<swage_tool::dispatch::ToolDispatcher>,
    pub context: crate::tool_executor::GatewayToolContext,
    pub parent_call_id: String,
    pub storage: Arc<dyn Storage>,
}

#[async_trait::async_trait]
impl swage_python::NestedToolHost for ActionPythonHost {
    async fn dispatch_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, swage_python::worker_protocol::WorkerToolError> {
        self.action
            .call(
                &self.storage,
                Some(&self.parent_call_id),
                tool_name,
                &arguments,
                |call_id| async {
                    let Some(state) = self.context.app_state() else {
                        return Err(HostCallFailure {
                            name: "HostUnavailableError".into(),
                            message: format!(
                                "'{tool_name}' was not run: the conversation's questions cannot be reached"
                            ),
                        });
                    };
                    self.action
                        .dispatch_asking(
                            state,
                            &self.dispatcher,
                            self.context.clone().with_call_id(call_id),
                            tool_name,
                            arguments.clone(),
                            Some(&self.parent_call_id),
                        )
                        .await
                },
            )
            .await
            .map_err(|failure| swage_python::worker_protocol::WorkerToolError {
                message: failure.message,
                result: None,
            })
    }
}
