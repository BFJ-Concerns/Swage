//! The record shared by a reply action and the tools it invokes.

use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use swage_config::QuestionTimers;
use swage_plugin::HostCallFailure;
use swage_protocol::client::{
    conversation::{ToolExecution, ToolInvocation, ToolOutcome},
    question::{
        AlsoOpens, AnswerScope, QuestionOwner, QuestionPlace, QuestionSubject, ReplyActionRef,
    },
};
use swage_storage::{NewApprovalRequest, NewAuditEvent, Storage};

use crate::plugin::invocation::{EffectError, InvocationCall, InvocationEffect};
use crate::tool::nested_tool_runtime::NestedRun;
use crate::websocket::ServerEvent;
use swage_tool::{
    admission::Admission,
    call_stop::CallStop,
    output::ToolOutput,
    question::{AskQuestion, ClockChange, QuestionClock, QuestionError, ToolQuestion},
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
    /// The limits of the agent that runs the control, where one does.
    handed_on: Option<crate::turn::HandedOn>,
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
    /// What the call was handed to execution as, where that differs from
    /// the call as raised (`swage_tool::admission`).
    #[serde(skip_serializing_if = "Option::is_none")]
    admitted_as: Option<ToolInvocation>,
}

/// Why a control's call returned no output, and how far its execution got:
/// a call refused before it ran, or one that ran and failed, which keeps
/// what it was handed over as.
pub(crate) struct DispatchFailure {
    pub failure: HostCallFailure,
    pub execution: ToolExecution,
}

/// A control's call that did not succeed: why, and the result its tool
/// returned with the failure, where it ran and returned one.
pub(crate) struct FailedCall {
    pub failure: HostCallFailure,
    pub result: Option<Value>,
}

/// A failure before the call was handed to execution.
impl From<HostCallFailure> for DispatchFailure {
    fn from(failure: HostCallFailure) -> Self {
        Self {
            failure,
            execution: ToolExecution::refused(),
        }
    }
}

/// A reply control's call, as the place its admission writes what the call
/// is handed over as: an audit event of its own, written at the handover,
/// before any of the call's work starts.
struct ReplyControlCallHandover {
    storage: Arc<dyn Storage>,
    session_id: Uuid,
    plugin: String,
    invocation_id: Uuid,
    call_id: String,
    parent_call_id: Option<String>,
}

#[async_trait::async_trait]
impl swage_tool::admission::HandoverRecord for ReplyControlCallHandover {
    async fn write(&self, admitted: Option<ToolInvocation>) {
        let admitted = admitted.map(|invocation| {
            swage_tool::admission::masked(invocation, &self.storage.registered_secret_values())
        });
        let recorded = self
            .storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(self.session_id),
                entity_kind: "plugin".to_owned(),
                entity_id: self.plugin.clone(),
                event_kind: "plugin_reply_control_call_handed_over".to_owned(),
                summary: match &admitted {
                    Some(invocation) => format!(
                        "Plugin {}'s call from a reply control is handed over as {}",
                        self.plugin, invocation.tool
                    ),
                    None => format!(
                        "Plugin {}'s call from a reply control is waiting and runs nothing",
                        self.plugin
                    ),
                },
                metadata: json!({
                    "invocation_id": self.invocation_id,
                    "call_id": self.call_id,
                    "parent_call_id": self.parent_call_id,
                    "admitted_as": admitted,
                }),
            })
            .await;
        if let Err(error) = recorded {
            tracing::warn!(%error, call_id = %self.call_id, "could not record what a reply control's call was handed over as");
        }
    }
}

impl ReplyAction {
    pub(super) fn new(
        lifetime: crate::plugin::invocation::InvocationLifetime,
        reply: &swage_storage::Message,
        label: &str,
        place: QuestionPlace,
        hitl: swage_config::HitlConfig,
        handed_on: Option<crate::turn::HandedOn>,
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
            handed_on,
            calls: Mutex::default(),
        }
    }

    /// Record intent before entering the governed dispatcher. A nested caller
    /// supplies its own call ID as the parent. `dispatch` is handed the
    /// call's ID and its admission, which the context it dispatches under
    /// carries, so what the call is handed over as is on the record before
    /// its work starts. Each result joins this action's account, including a
    /// refusal before the tool ran.
    pub(crate) async fn call<F>(
        &self,
        storage: &Arc<dyn Storage>,
        parent_call_id: Option<&str>,
        tool: &str,
        arguments: &Value,
        dispatch: impl FnOnce(String, Admission, CallStop) -> F,
    ) -> Result<Value, HostCallFailure>
    where
        F: Future<Output = Result<ToolOutput, DispatchFailure>>,
    {
        self.call_keeping_result(storage, parent_call_id, tool, arguments, dispatch)
            .await
            .map_err(|failed| failed.failure)
    }

    /// As [`Self::call`], and a call that ran and failed keeps the result
    /// its tool returned with the failure: a failed command's output.
    ///
    /// `dispatch` is handed the call's stop as well. Stopping the action
    /// raises the stop of a call it made directly and waits, within the
    /// time a stop allows, for the call to answer with what it had done. A
    /// call a Python program made (`parent_call_id` set) is stopped by that
    /// program's host instead, out of the program's own time to answer.
    pub(crate) async fn call_keeping_result<F>(
        &self,
        storage: &Arc<dyn Storage>,
        parent_call_id: Option<&str>,
        tool: &str,
        arguments: &Value,
        dispatch: impl FnOnce(String, Admission, CallStop) -> F,
    ) -> Result<Value, FailedCall>
    where
        F: Future<Output = Result<ToolOutput, DispatchFailure>>,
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
                    status: STOPPED_CALL_STATUS,
                    result: Value::String(message.clone()),
                    admitted_as: None,
                });
            return Err(FailedCall {
                failure: HostCallFailure {
                    name: "InterruptedError".into(),
                    message,
                },
                result: None,
            });
        }
        let admission = Admission::recorded(
            tool,
            arguments,
            Arc::new(ReplyControlCallHandover {
                storage: Arc::clone(storage),
                session_id: self.place.session_id,
                plugin: self.lifetime.plugin.clone(),
                invocation_id: self.reference.invocation_id,
                call_id: call_id.clone(),
                parent_call_id: parent_call_id.map(str::to_owned),
            }),
        );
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
        // Dropped part-way — the execution running the call ended first —
        // the call is still settled and accounted for, until its settlement
        // is written below.
        let mut unfinished = intent.is_ok().then(|| UnfinishedCall {
            ticket: ticket.take(),
            action: self,
            storage,
            call_id: &call_id,
            parent_call_id,
            tool,
            arguments,
            admission: &admission,
            ended: None,
        });
        let outcome = match &intent {
            Ok(_) => {
                // A stopped action stops its calls where they are: a Python
                // program is ended with its worker, a waiting question is
                // settled, and the call is accounted as not finished.
                let stop = self.lifetime.execution_token();
                let interrupted = || DispatchFailure {
                    failure: HostCallFailure {
                        name: "InterruptedError".into(),
                        message: format!(
                            "'{tool}' did not finish: {}",
                            self.lifetime.interruption().unwrap_or("the action ended")
                        ),
                    },
                    // Cut short where it was: a call handed over keeps
                    // what it ran as, one that never was has none.
                    execution: ToolExecution::cancelled(true),
                };
                let call_stop = CallStop::default();
                let dispatch = dispatch(call_id.clone(), admission.clone(), call_stop.clone());
                tokio::pin!(dispatch);
                // The stop is looked at first, so a call is never polled on
                // past a stop it has not been asked about.
                let outcome = tokio::select! {
                    biased;
                    () = stop.cancelled(), if parent_call_id.is_none() => {
                        match call_stop.raise() {
                            Some(answer_by) => tokio::time::timeout_at(answer_by, &mut dispatch)
                                .await
                                .unwrap_or_else(|_| Err(interrupted())),
                            None => Err(interrupted()),
                        }
                    }
                    outcome = &mut dispatch => outcome,
                };
                outcome
            }
            Err(error) => Err(DispatchFailure::from(HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!("'{tool}' was not run: its call could not be recorded ({error})"),
            })),
        };
        let execution = match &outcome {
            Ok(output) => output.execution,
            Err(failure) => failure.execution,
        };
        let admitted_as = admission
            .admitted_as(tool, arguments, &execution)
            .map(|invocation| {
                swage_tool::admission::masked(invocation, &storage.registered_secret_values())
            });
        let (result, mut error, mut returned) = match outcome {
            Ok(output) => {
                let error =
                    (output.execution.outcome != ToolOutcome::Succeeded).then(|| HostCallFailure {
                        name: "ToolError".into(),
                        message: output.result.to_string(),
                    });
                let returned = error.is_some().then(|| output.result.clone());
                (output.result, error, returned)
            }
            Err(DispatchFailure { failure, .. }) => {
                (Value::String(failure.message.clone()), Some(failure), None)
            }
        };
        let mut status = call_status(execution, error.is_some());
        // The settlement is the second half of the call's record: a call that
        // ran is on the record with its outcome even where the action is cut
        // short before its own account is written. A call whose outcome
        // cannot be written did not auditably happen, so the handler is told.
        let settlement = self.settlement(
            &call_id,
            parent_call_id,
            tool,
            status,
            &result,
            admitted_as.as_ref(),
        );
        if let Some(unfinished) = &mut unfinished {
            // Dropped while the settlement is written, the call is settled
            // with the outcome it returned.
            unfinished.ended = Some(EndedCall {
                status,
                result: result.clone(),
                admitted_as: admitted_as.clone(),
                settlement: settlement.clone(),
            });
        }
        if intent.is_ok()
            && let Err(settlement) = storage.create_audit_event(settlement).await
        {
            error = Some(HostCallFailure {
                name: "HostUnavailableError".into(),
                message: format!(
                    "'{tool}' ran but its outcome could not be recorded ({settlement})"
                ),
            });
            returned = None;
            status = "error";
        }
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedCall {
                call_id: call_id.clone(),
                parent_call_id: parent_call_id.map(str::to_owned),
                tool: tool.to_owned(),
                arguments: arguments.clone(),
                status,
                result: result.clone(),
                admitted_as,
            });
        if let Some(mut unfinished) = unfinished {
            ticket = unfinished.ticket.take();
        }
        drop(ticket);
        match error {
            Some(failure) => Err(FailedCall {
                failure,
                result: returned,
            }),
            None => Ok(result),
        }
    }

    /// The record that a call of the action ended, with its outcome and what
    /// it was handed over as in place of the call raised.
    fn settlement(
        &self,
        call_id: &str,
        parent_call_id: Option<&str>,
        tool: &str,
        status: &str,
        result: &Value,
        admitted_as: Option<&ToolInvocation>,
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
                "admitted_as": admitted_as,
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
    admission: &'a Admission,
    /// How the call ended, once its dispatch has returned, written by the
    /// drop where the write in hand was dropped first.
    ended: Option<EndedCall>,
}

/// A call of the action as it ended: its account and its settlement.
struct EndedCall {
    status: &'static str,
    result: Value,
    admitted_as: Option<ToolInvocation>,
    settlement: NewAuditEvent,
}

impl Drop for UnfinishedCall<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket.take() else {
            return;
        };
        if let Some(EndedCall {
            status,
            result,
            admitted_as,
            settlement,
        }) = self.ended.take()
        {
            self.action
                .calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedCall {
                    call_id: self.call_id.to_owned(),
                    parent_call_id: self.parent_call_id.map(str::to_owned),
                    tool: self.tool.to_owned(),
                    arguments: self.arguments.clone(),
                    status,
                    result,
                    admitted_as,
                });
            write_settlement(self.storage, ticket, settlement);
            return;
        }
        let result = Value::String(format!(
            "'{}' did not finish: what was running it ended first",
            self.tool
        ));
        // Cut short while it ran: it keeps what it was handed over as.
        let admitted_as = self
            .admission
            .admitted_as(self.tool, self.arguments, &ToolExecution::cancelled(true))
            .map(|invocation| {
                swage_tool::admission::masked(invocation, &self.storage.registered_secret_values())
            });
        let settlement = self.action.settlement(
            self.call_id,
            self.parent_call_id,
            self.tool,
            STOPPED_CALL_STATUS,
            &result,
            admitted_as.as_ref(),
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
                status: STOPPED_CALL_STATUS,
                result,
                admitted_as,
            });
        write_settlement(self.storage, ticket, settlement);
    }
}

/// Write a call's settlement on its own, keeping the action open until it
/// is written. Where the write in hand already landed, the settlement's id
/// is taken and this one is refused.
fn write_settlement(
    storage: &Arc<dyn Storage>,
    ticket: crate::plugin::invocation::SettlementTicket,
    settlement: NewAuditEvent,
) {
    let storage = Arc::clone(storage);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let _ticket = ticket;
            if let Err(error) = storage.create_audit_event(settlement).await {
                tracing::warn!(%error, "cannot record the end of an unfinished reply action call");
            }
        });
    }
}

/// The status a call of the action that was stopped, or cut short where it
/// was, is accounted with.
const STOPPED_CALL_STATUS: &str = "cancelled";

/// A call's status from how its execution ended: a stopped call is
/// accounted as stopped, not as failed.
fn call_status(execution: ToolExecution, failed: bool) -> &'static str {
    if execution.outcome == ToolOutcome::Cancelled {
        STOPPED_CALL_STATUS
    } else if failed {
        "error"
    } else {
        "success"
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
    /// Whether it is answered for this once, whatever was answered before
    /// (`ToolDispatcher::asks_each_time`).
    pub each_time: bool,
    /// How long the question waits, and what its running out means; `None`
    /// where it waits until answered.
    pub clock: QuestionClock,
}

/// What the person answered a reply action's question.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ActionAnswer {
    /// By an answer remembered from an earlier question.
    AllowedBefore,
    Allowed(AnswerScope, Option<u32>),
    Refused(String),
    Expired(String),
    /// What it was about went before the person had answered.
    Gone(String),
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
    ) -> Result<ToolOutput, DispatchFailure> {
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
            let (subject, prompt, tells, timeout_secs, timeout_policy) = match dispatched {
                Err(swage_core::ToolError::RequiresApproval { call }) if !tool_allowed => {
                    let swage_core::PausedCall {
                        name: gated_name,
                        arguments: gated_arguments,
                        subject,
                        timeout_secs,
                        timeout_policy,
                        ..
                    } = *call;
                    // The approval is of the call as the gates saw it, and
                    // is asked about the subject they gave it.
                    name = gated_name;
                    arguments = gated_arguments;
                    let mut prompt = format!("Run tool: {name}");
                    if let Some(note) = dispatcher.approval_note(&name, &arguments, &context).await
                    {
                        prompt.push_str("\n\n");
                        prompt.push_str(&note);
                    }
                    let tells = dispatcher
                        .question_context(&name, &arguments, None, &context)
                        .await;
                    (subject, prompt, tells, timeout_secs, timeout_policy)
                }
                Err(swage_core::ToolError::RequiresLocationApproval { request })
                    if !locations_asked.contains(&request.path) =>
                {
                    let swage_core::LocationRequest {
                        path,
                        access,
                        holds,
                        within_private,
                        timeout_secs,
                        timeout_policy,
                        ..
                    } = *request;
                    locations_asked.push(path.clone());
                    // Asked from inside execution, the call came back having
                    // done nothing and waits on the location: a call cut
                    // short now ran nothing, so its handover is withdrawn
                    // until it is handed over again.
                    if let Some(admission) = context.call_admission() {
                        admission.withdraw().await;
                    }
                    // What the person has already allowed is weighed by the
                    // shared filesystem authority, which never opens a
                    // protected place through an answer for the place
                    // holding it.
                    if let Some(root) = crate::question::remembered_location_root(
                        state,
                        self.place.session_id,
                        Some(&self.place),
                        std::path::Path::new(&path),
                        access,
                        within_private.as_deref().map(std::path::Path::new),
                        self.handed_on.as_ref(),
                    )
                    .await
                    {
                        context = context.with_allowed_path(root);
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
                            )
                            .into());
                        }
                        Reach::Granted(root) => {
                            context = context.with_allowed_path(root);
                            continue;
                        }
                        Reach::AllowAndRecord(root, subject) => {
                            let recorded = crate::question::record_unanswered_reach(
                                state.storage.as_ref(),
                                Some(self.place.session_id),
                                QuestionOwner::ReplyAction(self.reference),
                                (&name, parent_call_id),
                                &subject,
                                policy.session.permission_choice(),
                            )
                            .await;
                            if !recorded {
                                return Err(refuse(
                                    "ToolError",
                                    format!(
                                        "'{name}' was not run: its access to {path} could not be recorded"
                                    ),
                                ).into());
                            }
                            context = context.with_allowed_path(root);
                            continue;
                        }
                    };
                    let mut prompt = format!("{access} location: {path}");
                    if let Some(holds) = holds {
                        prompt = format!("{prompt}\n\n{holds}");
                    }
                    (subject, prompt, None, timeout_secs, timeout_policy)
                }
                other => break other,
            };
            let timer = self.question_timer(subject.kind(), timeout_secs, timeout_policy);
            let location = match &subject {
                QuestionSubject::Location { path, .. } => Some(std::path::PathBuf::from(path)),
                _ => None,
            };
            let agent_id = context.agent_id().to_owned();
            let each_time = dispatcher.asks_each_time(&subject, &name, &arguments);
            let answer = self
                .ask(
                    state,
                    ActionQuestion {
                        agent_id: &agent_id,
                        subject,
                        tool_name: Some(name.clone()),
                        tool_arguments: Some(arguments.clone()),
                        prompt,
                        context: tells,
                        each_time,
                        clock: timer.into(),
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
                // The person was asked nothing now, so nothing beside the
                // tool is opened by it.
                ActionAnswer::AllowedBefore => tool_allowed = true,
                ActionAnswer::Allowed(_, login_marks) => match location {
                    Some(path) => context = context.with_allowed_path(path),
                    None => {
                        tool_allowed = true;
                        if let Some(admission) = context.call_admission() {
                            admission.allow(login_marks);
                        }
                    }
                },
                ActionAnswer::Refused(reason)
                | ActionAnswer::Expired(reason)
                | ActionAnswer::Gone(reason) => {
                    return Err(
                        refuse("ToolError", format!("'{name}' was not run: {reason}")).into(),
                    );
                }
            }
        };
        // The dispatcher's error says how far the call got: refused before
        // it ran, or handed to execution and failed there.
        dispatched.map_err(|error| DispatchFailure {
            execution: error.execution(),
            failure: refuse("ToolError", error.to_string()),
        })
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
    /// already weighed, and for a question answered each time.
    pub(crate) async fn ask(
        &self,
        state: &crate::state::AppState,
        question: ActionQuestion<'_>,
    ) -> Result<ActionAnswer, HostCallFailure> {
        // A location's remembered answers are the shared filesystem
        // authority's to weigh (`dispatch_asking`): an answer for a place
        // covers it here without knowing which protected places it holds.
        let remembered = !question.each_time
            && !matches!(question.subject, QuestionSubject::Location { .. })
            && crate::question::SessionAnswers::load_at(state, &self.place)
                .await
                .within(self.handed_on.as_ref())
                .cover(&question.subject);
        if remembered {
            return Ok(ActionAnswer::AllowedBefore);
        }
        let mut offered = question.subject.offered_scopes(&self.place);
        if question.each_time {
            offered.retain(AnswerScope::is_once);
        }
        let timeout_policy = question
            .clock
            .timer
            .as_ref()
            .map(|timer| timer.policy.clone())
            .unwrap_or_default();
        // The wait is an effect of the action's invocation: an interrupted
        // or stopped action, or a gateway shutting down, ends it and settles
        // the stored question, as the question's answer or timer would.
        let mut context = json!({ "plugin": self.lifetime.plugin });
        let call = question
            .tool_name
            .clone()
            .zip(question.tool_arguments.clone());
        let prompt = crate::question::wording::in_words_for_place(
            state,
            self.place.session_id,
            question.agent_id,
            self.place.schedule_id,
            &question.subject,
            call.as_ref(),
            question.prompt,
        )
        .await;
        let tells = AlsoOpens::told_in(question.context.as_ref());
        let prompt = AlsoOpens::said_with(&tells, prompt);
        if let Some(detail) = question.context {
            context["tool_question"] = detail;
        }
        let waited = self
            .lifetime
            .effect(QuestionWait {
                state: state.clone(),
                owner: self.reference,
                place: self.place.clone(),
                agent_id: question.agent_id.to_owned(),
                subject: question.subject,
                offered,
                tool_name: question.tool_name,
                tool_arguments: question.tool_arguments,
                prompt: format!("{} — {prompt}", self.label),
                context,
                clock: question.clock,
                open: None,
            })
            .await?;
        Ok(match waited {
            Waited::Answered(decision, marks) if decision.is_approved() => {
                ActionAnswer::Allowed(decision.scope, marks)
            }
            Waited::Answered(decision, _) => ActionAnswer::Refused(match decision.reason {
                Some(reason) => format!("the person declined: {reason}"),
                None => "the person declined".to_owned(),
            }),
            Waited::Gone(why) => ActionAnswer::Gone(why.to_owned()),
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
        self.ask_with_marks(question).await.map(|(scope, _)| scope)
    }

    async fn ask_with_marks(
        &self,
        question: ToolQuestion,
    ) -> Result<(AnswerScope, Option<u32>), QuestionError> {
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
                    each_time: false,
                    clock: QuestionClock::new(timer, question.under_way).until(question.gone),
                },
            )
            .await
            .map_err(|_| QuestionError::Unavailable)?
        {
            ActionAnswer::AllowedBefore => Ok((AnswerScope::Once, None)),
            ActionAnswer::Allowed(scope, marks) => Ok((scope, marks)),
            ActionAnswer::Refused(_) => Err(QuestionError::Rejected),
            ActionAnswer::Expired(_) => Err(QuestionError::Expired),
            ActionAnswer::Gone(_) => Err(QuestionError::Gone),
        }
    }
}

/// How an action's question ended while the action still ran.
enum Waited {
    Answered(swage_agent::ApprovalDecision, Option<u32>),
    /// Its timer ran out.
    Lapsed,
    /// What it was about is gone, for this reason.
    Gone(&'static str),
}

/// An action's question, from being stored and offered to its settlement.
struct QuestionWait {
    state: crate::state::AppState,
    owner: ReplyActionRef,
    place: QuestionPlace,
    agent_id: String,
    subject: QuestionSubject,
    offered: Vec<swage_protocol::client::question::AnswerScope>,
    tool_name: Option<String>,
    tool_arguments: Option<Value>,
    prompt: String,
    context: Value,
    clock: QuestionClock,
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
        let session_id = self.place.session_id;
        let timeout_at = self.clock.deadline();
        let timeout_policy = self
            .clock
            .timer
            .as_ref()
            .map(|timer| timer.policy.clone())
            .unwrap_or_default();
        // Registered before the question is stored: whoever reads it may
        // answer at once, and an answer that finds nobody waiting expires it.
        let approval_id = Uuid::new_v4();
        let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
        let registration = crate::turn::build_approval_registrar(state.approval_channels.clone())(
            approval_id,
            decision_tx,
        );
        let approval = state
            .storage
            .create_approval_as(
                approval_id,
                NewApprovalRequest {
                    alternatives: self.subject.alternatives(),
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
                    place: Some(self.place.clone()),
                },
            )
            .await
            .map_err(unrecorded)?;
        self.open = Some((approval.id, timeout_policy.to_string()));
        state
            .send_to_session(
                session_id,
                &ServerEvent::ApprovalRequired {
                    approval_id: approval.id,
                    owner: approval.owner,
                    agent_id: approval.agent_id.clone(),
                    subject: approval.subject.clone(),
                    alternatives: approval.alternatives.clone(),
                    offered: approval.offered.clone(),
                    tool_name: approval.tool_name.clone(),
                    tool_arguments: approval.tool_arguments.clone(),
                    prompt: approval.prompt.clone(),
                    context: approval.context.clone(),
                    timeout_at: timeout_at.map(|at| at.to_rfc3339()),
                    timeout_policy: timeout_policy.to_string(),
                },
            )
            .await;
        crate::service::announce_session_updated(&state.broadcast, session_id);
        crate::question::chats::tell_of(&state, approval.id);

        let mut decision_rx = decision_rx;
        // An answer already given comes before what it was about going.
        let ended = loop {
            tokio::select! {
                biased;
                decision = &mut decision_rx => break decision.map_err(|_| None),
                change = self.clock.change() => match change {
                    ClockChange::RanOut => break Err(None),
                    ClockChange::Gone(why) => break Err(Some(why)),
                    ClockChange::Stopped | ClockChange::Running => {}
                },
            }
            // An answer is weighed against the stored deadline too.
            if let Err(error) = state
                .storage
                .set_approval_deadline(approval.id, self.clock.deadline())
                .await
            {
                tracing::warn!(approval_id = %approval.id, %error, "could not move a question's deadline");
            }
        };
        let waited = match ended {
            // The decision route settled the row and kept any remembered
            // answer before handing the decision over.
            Ok(decision) => {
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
                Waited::Answered(decision, registration.login_marks.get().copied())
            }
            Err(gone) => {
                state
                    .storage
                    .update_approval_state(
                        approval.id,
                        swage_storage::ApprovalState::Expired,
                        Some(gone.unwrap_or("approval timed out")),
                    )
                    .await
                    .map_err(unrecorded)?;
                self.open = None;
                state
                    .send_to_session(
                        session_id,
                        &ServerEvent::ApprovalExpired {
                            approval_id: approval.id,
                            timeout_policy: if gone.is_some() {
                                swage_core::ApprovalTimeoutPolicy::Reject.to_string()
                            } else {
                                timeout_policy.to_string()
                            },
                        },
                    )
                    .await;
                gone.map_or(Waited::Lapsed, Waited::Gone)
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
        if let Err(error) = state
            .storage
            .update_approval_state(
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
                self.place.session_id,
                &ServerEvent::ApprovalExpired {
                    approval_id,
                    timeout_policy,
                },
            )
            .await;
        crate::service::announce_session_updated(&state.broadcast, self.place.session_id);
        Ok(())
    }
}

/// The host a Python program run from a reply action calls tools through:
/// each child call joins the action's account under the `python_execute`
/// call that ran it, through the session's nested dispatcher, which carries
/// the answer already given to that call. A location question belongs to
/// the reply action.
pub(crate) struct ActionPythonHost {
    /// The stops of the program's calls in flight, raised when the program
    /// is stopped.
    pub stops: crate::tool::nested_tool_runtime::NestedStops,
    pub action: Arc<ReplyAction>,
    pub dispatcher: Arc<swage_tool::dispatch::ToolDispatcher>,
    pub context: crate::tool_executor::GatewayToolContext,
    pub parent_call_id: String,
    pub storage: Arc<dyn Storage>,
}

#[async_trait::async_trait]
impl swage_python::NestedToolHost for ActionPythonHost {
    fn stop_dispatch(&self, answer_by: tokio::time::Instant) {
        self.stops.stop_all(answer_by);
    }

    async fn dispatch_tool(
        &self,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value, swage_python::worker_protocol::WorkerToolError> {
        let call =
            crate::tool::nested_tool_runtime::nested_call(&self.dispatcher, tool_name, arguments)?;
        let tool_name = call.tool.as_str();
        let arguments = &call.arguments;
        self.action
            .call_keeping_result(
                &self.storage,
                Some(&self.parent_call_id),
                tool_name,
                arguments,
                |call_id, admission, stop| async move {
                    // Boxed: any granted tool's work runs in it, however large.
                    let dispatch = Box::pin(async {
                        let Some(state) = self.context.app_state() else {
                            return Err(HostCallFailure {
                                name: "HostUnavailableError".into(),
                                message: format!(
                                    "'{tool_name}' was not run: the conversation's questions cannot be reached"
                                ),
                            }
                            .into());
                        };
                        self.action
                            .dispatch_asking(
                                state,
                                &self.dispatcher,
                                self.context
                                    .clone()
                                    .with_call_id(call_id)
                                    .with_call_admission(admission)
                                    .with_call_stop(stop.clone()),
                                tool_name,
                                arguments.clone(),
                                Some(&self.parent_call_id),
                            )
                            .await
                    });
                    let stopped = |message: String, execution| {
                        Err(DispatchFailure {
                            failure: HostCallFailure {
                                name: "InterruptedError".into(),
                                message,
                            },
                            execution,
                        })
                    };
                    match self.stops.run(&stop, dispatch).await {
                        NestedRun::Ran(dispatched) => dispatched,
                        NestedRun::NotRun => stopped(
                            format!("'{tool_name}' was not run: the program was stopped first"),
                            ToolExecution::cancelled(false),
                        ),
                        NestedRun::CutOff => stopped(
                            format!("'{tool_name}' did not finish: the program was stopped"),
                            stop.reported_cut_off()
                                .map_or(ToolExecution::cancelled(true), |how_far| {
                                    how_far.execution()
                                }),
                        ),
                    }
                },
            )
            .await
            .map_err(|failed| swage_python::worker_protocol::WorkerToolError {
                message: failed.failure.message,
                result: failed.result,
            })
    }
}
