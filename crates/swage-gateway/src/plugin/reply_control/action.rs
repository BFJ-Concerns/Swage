//! The record shared by a reply action and the tools it invokes.

use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use swage_plugin::HostCallFailure;
use swage_protocol::client::{
    conversation::ToolOutcome,
    question::{QuestionOwner, QuestionPlace, QuestionSubject, ReplyActionRef},
};
use swage_storage::{NewApprovalRequest, NewAuditEvent, Storage};

use crate::websocket::ServerEvent;
use swage_tool::output::ToolOutput;
use uuid::Uuid;

/// The gateway creates this after checking the reply's thread and session.
/// Questions use the session's question place and the action's invocation
/// ID. The reply's turn, when present, identifies who produced the reply.
pub(crate) struct ReplyAction {
    pub reference: ReplyActionRef,
    pub thread_id: Uuid,
    pub reply_turn_id: Option<Uuid>,
    pub place: QuestionPlace,
    plugin: String,
    /// The session's question timers and policies, for the questions the
    /// action asks.
    hitl: swage_config::HitlConfig,
    calls: Mutex<Vec<RecordedCall>>,
    /// Why the action was interrupted, once it is: a question it asked ran
    /// out under the interrupt policy. No further call runs, and the action
    /// ends interrupted whatever its handler returns.
    interrupted: Mutex<Option<String>>,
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
        plugin: &str,
        reply: &swage_storage::Message,
        place: QuestionPlace,
        hitl: swage_config::HitlConfig,
    ) -> Self {
        Self {
            reference: ReplyActionRef {
                invocation_id: Uuid::new_v4(),
                message_id: reply.id,
            },
            thread_id: reply.thread_id,
            reply_turn_id: reply.turn_id,
            place,
            plugin: plugin.to_owned(),
            hitl,
            calls: Mutex::default(),
            interrupted: Mutex::default(),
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
        if let Some(reason) = self.interruption() {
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
                entity_id: self.plugin.clone(),
                event_kind: "plugin_reply_control_call".to_owned(),
                summary: format!("Plugin {} calls {tool} from a reply control", self.plugin),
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
                    finished: false,
                    action: self,
                    storage,
                    call_id: &call_id,
                    parent_call_id,
                    tool,
                    arguments,
                };
                let outcome = dispatch(call_id.clone()).await;
                unfinished.finished = true;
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
            entity_id: self.plugin.clone(),
            event_kind: "plugin_reply_control_call_settled".to_owned(),
            summary: format!(
                "Plugin {}'s call to {tool} from a reply control ended: {status}",
                self.plugin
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

    /// Why the action was interrupted, where it was.
    pub(crate) fn interruption(&self) -> Option<String> {
        self.interrupted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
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
    /// Set once the dispatch returns; the call is then settled as usual.
    finished: bool,
    action: &'a ReplyAction,
    storage: &'a Arc<dyn Storage>,
    call_id: &'a str,
    parent_call_id: Option<&'a str>,
    tool: &'a str,
    arguments: &'a Value,
}

impl Drop for UnfinishedCall<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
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
                if let Err(error) = storage.create_audit_event(settlement).await {
                    tracing::warn!(%error, "cannot record the end of an unfinished reply action call");
                }
            });
        }
    }
}

/// A question of the action still waiting for its answer. Dropped so — the
/// execution that asked it ended first — the question is expired and its
/// listeners told, so it is not left waiting with nothing to answer.
struct WaitingQuestion {
    /// Set once the question's row is settled by its answer or its timer.
    settled: bool,
    state: crate::state::AppState,
    approval_id: Uuid,
    session_id: Uuid,
    timeout_policy: String,
}

impl Drop for WaitingQuestion {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (state, approval_id, session_id, timeout_policy) = (
            self.state.clone(),
            self.approval_id,
            self.session_id,
            std::mem::take(&mut self.timeout_policy),
        );
        runtime.spawn(async move {
            if let Err(error) = state
                .storage
                .update_approval_state(
                    approval_id,
                    swage_storage::ApprovalState::Expired,
                    Some("what asked the question ended before it was answered"),
                )
                .await
            {
                tracing::warn!(%approval_id, %error, "cannot expire an abandoned reply action question");
            }
            state
                .send_to_session(
                    session_id,
                    &ServerEvent::ApprovalExpired {
                        approval_id,
                        timeout_policy,
                    },
                )
                .await;
            crate::service::announce_session_updated(&state.broadcast, session_id);
        });
    }
}

/// A question a reply action puts to the person before a call runs.
pub(crate) struct ActionQuestion<'a> {
    pub agent_id: &'a str,
    pub subject: QuestionSubject,
    pub tool_name: Option<String>,
    pub tool_arguments: Option<Value>,
    pub prompt: String,
    /// How long the question waits, and what its running out means; `None`
    /// where it waits until answered.
    pub timer: Option<swage_core::QuestionTimer>,
}

/// What the person answered a reply action's question.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ActionAnswer {
    Allowed,
    /// Refused, or not answered in time; the reason is the handler's.
    Refused(String),
}

impl ReplyAction {
    /// Run a call of the action, asking in the reply's conversation about
    /// each gate it meets, as a turn's call is asked about: the tool where
    /// it needs approval, then each location outside what the session may
    /// reach. The call runs once every gate is allowed; a refusal fails it
    /// with the person's reason.
    pub(crate) async fn dispatch_asking(
        &self,
        state: &crate::state::AppState,
        dispatcher: &swage_tool::dispatch::ToolDispatcher,
        mut context: crate::tool_executor::GatewayToolContext,
        name: &str,
        arguments: Value,
    ) -> Result<ToolOutput, HostCallFailure> {
        use swage_tool::context::ToolContext;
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
                    let prompt = format!("Plugin {} asks to run tool: {name}", self.plugin);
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
                }) if !locations_asked.contains(&path) => {
                    locations_asked.push(path.clone());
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
                        context = context.with_allowed_path(root);
                        continue;
                    }
                    let mut prompt =
                        format!("Plugin {} asks to {access} location: {path}", self.plugin);
                    if let Some(holds) = holds {
                        prompt = format!("{prompt}\n\n{holds}");
                    }
                    let subject = QuestionSubject::Location { path, access };
                    (subject, prompt, timeout_secs, timeout_policy)
                }
                other => break other,
            };
            let timer = timeout_secs
                .map(std::time::Duration::from_secs)
                .or_else(|| self.hitl.timer_for(subject.kind()).map(|timer| timer.after))
                .map(|after| swage_core::QuestionTimer {
                    after,
                    policy: timeout_policy
                        .clone()
                        .unwrap_or_else(|| self.hitl.policy_for(subject.kind())),
                });
            let location = match &subject {
                QuestionSubject::Location { path, .. } => Some(std::path::PathBuf::from(path)),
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
                        timer,
                    },
                )
                .await
                .map_err(|error| {
                    refuse(
                        "HostUnavailableError",
                        format!("'{name}' was not run: its question could not be asked ({error})"),
                    )
                })?;
            match answer {
                ActionAnswer::Allowed => match location {
                    Some(path) => context = context.with_allowed_path(path),
                    None => tool_allowed = true,
                },
                ActionAnswer::Refused(reason) => {
                    return Err(refuse(
                        "ToolError",
                        format!("'{name}' was not run: {reason}"),
                    ));
                }
            }
        };
        dispatched.map_err(|error| refuse("ToolError", error.to_string()))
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
    ) -> Result<ActionAnswer, swage_core::StorageError> {
        let session_id = self.place.session_id;
        // A location's remembered answers are the shared filesystem
        // authority's to weigh (`dispatch_asking`): an answer for a place
        // covers it here without knowing which protected places it holds.
        let remembered = !matches!(question.subject, QuestionSubject::Location { .. })
            && crate::question::SessionAnswers::load(state, Some(session_id), self.place.topic_id)
                .await
                .cover(&question.subject);
        if remembered {
            return Ok(ActionAnswer::Allowed);
        }
        let offered = question.subject.offered_scopes(&self.place);
        let timeout_at = question.timer.as_ref().and_then(|timer| {
            chrono::Utc::now().checked_add_signed(chrono::Duration::from_std(timer.after).ok()?)
        });
        let timeout_policy = question
            .timer
            .as_ref()
            .map(|timer| timer.policy.clone())
            .unwrap_or_default();
        let approval = state
            .storage
            .create_approval(NewApprovalRequest {
                owner: QuestionOwner::ReplyAction(self.reference),
                agent_id: question.agent_id.to_owned(),
                subject: question.subject.clone(),
                offered: offered.clone(),
                tool_name: question.tool_name.clone(),
                tool_arguments: question.tool_arguments.clone(),
                hook_name: None,
                prompt: question.prompt.clone(),
                context: Some(json!({ "plugin": self.plugin })),
                timeout_at,
                timeout_policy: timeout_policy.clone(),
            })
            .await?;
        let mut waiting = WaitingQuestion {
            settled: false,
            state: state.clone(),
            approval_id: approval.id,
            session_id,
            timeout_policy: timeout_policy.to_string(),
        };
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
                    subject: question.subject,
                    offered,
                    tool_name: question.tool_name,
                    tool_arguments: question.tool_arguments,
                    prompt: question.prompt,
                    context: approval.context.clone(),
                    timeout_at: timeout_at.map(|at| at.to_rfc3339()),
                    timeout_policy: timeout_policy.to_string(),
                },
            )
            .await;
        crate::service::announce_session_updated(&state.broadcast, session_id);

        let decision = tokio::select! {
            decision = decision_rx => decision.ok(),
            () = async {
                match &question.timer {
                    Some(timer) => tokio::time::sleep(timer.after).await,
                    None => std::future::pending().await,
                }
            } => None,
        };
        let answer = match decision {
            // The decision route settled the row and kept any remembered
            // answer before handing the decision over.
            Some(decision) => {
                waiting.settled = true;
                let approved = decision.is_approved();
                state
                    .send_to_session(
                        session_id,
                        &ServerEvent::ApprovalConfirmed {
                            approval_id: approval.id,
                            decision: if approved { "approved" } else { "rejected" }.to_owned(),
                            reason: decision.reason.clone(),
                        },
                    )
                    .await;
                if approved {
                    ActionAnswer::Allowed
                } else {
                    ActionAnswer::Refused(match decision.reason {
                        Some(reason) => format!("the person declined: {reason}"),
                        None => "the person declined".to_owned(),
                    })
                }
            }
            None => {
                state
                    .storage
                    .update_approval_state(
                        approval.id,
                        swage_storage::ApprovalState::Expired,
                        Some("approval timed out"),
                    )
                    .await?;
                waiting.settled = true;
                state
                    .send_to_session(
                        session_id,
                        &ServerEvent::ApprovalExpired {
                            approval_id: approval.id,
                            timeout_policy: timeout_policy.to_string(),
                        },
                    )
                    .await;
                let reason = "the question was not answered in time".to_owned();
                // Under the interrupt policy a lapsed question ends the whole
                // action, as it ends a turn; under reject only this call fails.
                if timeout_policy == swage_core::ApprovalTimeoutPolicy::Interrupt {
                    *self.interrupted.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("the action was interrupted: {reason}"));
                }
                ActionAnswer::Refused(reason)
            }
        };
        crate::service::announce_session_updated(&state.broadcast, session_id);
        Ok(answer)
    }
}

/// The host a Python program run from a reply action calls tools through:
/// each child call joins the action's account under the `python_execute`
/// call that ran it, through the session's nested dispatcher, which carries
/// the answer already given to that call. A location the child reaches
/// outside the session is asked about as the action's own question.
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
