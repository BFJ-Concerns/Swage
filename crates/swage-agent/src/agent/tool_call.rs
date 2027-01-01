//! One tool call of a turn, from its record opening to the event that ends
//! it.
//!
//! Every runtime a turn runs on makes its calls here: the agent's own loop,
//! and a turn whose model runs inside another program
//! ([`super::hosted_turn`]). So whatever raised the call, it opens a record
//! before it runs, meets the hooks and the dispatcher's gates, asks the
//! person where one asks, and settles with its result masked.

use std::collections::BTreeMap;

use crate::repeated_failures::{CallProgress, FailureRun, attempt};
use swage_protocol::client::conversation::ToolOutcome;

use super::{
    Agent, AgentConfig, AgentError, AgentEvent, Arc, ChatMessage, NewToolCall, PreToolUseOutcome,
    ToolCall, ToolDispatchResult, TurnApprovalScope, TurnExecutionContext, Value,
    compact_tool_result_for_model_with_reference, extract_tool_result_metadata,
    tool_dispatch_result, tool_result_reference,
};

/// Settlements and deferred `ToolEnd` events held in memory until the turn's
/// ending commit (`end_turn`) makes them durable.
#[derive(Default)]
pub(super) struct CallEnding {
    pub(super) settlements: Vec<swage_storage::model::ToolCallSettlement>,
    pub(super) events: Vec<AgentEvent>,
}

/// A call that has settled, as the model is handed it.
pub(super) struct SettledCall {
    pub(super) record_id: Option<uuid::Uuid>,
    pub(super) content: String,
    pub(super) is_error: bool,
    pub(super) images: Vec<swage_core::ToolResultImage>,
    /// Evidence for the failure limit. No evidence where a person
    /// declined or the call could not open its record.
    pub(super) outcome: Option<swage_protocol::client::conversation::ToolOutcome>,
}

/// Repeated refusals count in every turn. When a person is watching,
/// leave it to them to stop a command that ran and failed.
///
/// Calls may finish in any order, and one still running holds back no other:
/// each counts when it finishes, at its place among the calls the turn made.
/// A success gives a fresh attempt to the calls made after it, whenever it
/// finishes.
#[derive(Default)]
pub(super) struct IdenticalFailures {
    run: FailureRun,
    /// The failures in `run`, by the place of the call.
    failed: BTreeMap<i32, (ToolCall, ToolOutcome)>,
    /// The place of the latest call to succeed.
    succeeded: Option<i32>,
}

impl IdenticalFailures {
    pub(super) fn note(
        &mut self,
        position: i32,
        call: &ToolCall,
        outcome: ToolOutcome,
        content: &str,
        config: &AgentConfig,
    ) -> Result<(), AgentError> {
        if config.approval_prompts_enabled
            && matches!(outcome, ToolOutcome::Failed | ToolOutcome::Rejected)
        {
            return Ok(());
        }
        if self.succeeded.is_some_and(|fresh| position < fresh) {
            return Ok(());
        }
        let (count, all_refused) = match self.run.observe(&call.name, &call.arguments, outcome) {
            CallProgress::Failure { count, all_refused } => (count, all_refused),
            CallProgress::Success => {
                self.succeeded = Some(position);
                self.failed = self.failed.split_off(&position);
                for (call, outcome) in self.failed.values() {
                    self.run.observe(&call.name, &call.arguments, *outcome);
                }
                return Ok(());
            }
            CallProgress::Ignored => return Ok(()),
        };
        self.failed.insert(position, (call.clone(), outcome));
        if count < config.max_identical_tool_failures.clamp(1, 100) as usize {
            return Ok(());
        }
        Err(AgentError::RepeatedToolFailure(reason_for_ending(
            &call.name,
            count,
            all_refused,
            content,
        )))
    }
}

/// What a turn ended by the same call failing again and again tells the
/// person: which tool, how many times, whether none of those times ran,
/// and the last call's result.
fn reason_for_ending(tool: &str, times: usize, all_refused: bool, last: &str) -> String {
    let times = match times {
        1 => "once".to_owned(),
        2 => "twice".to_owned(),
        n => format!("{n} times"),
    };
    if all_refused {
        format!(
            "Stopped after `{tool}` was refused {times} for the same arguments without running. The last refusal: {last}"
        )
    } else {
        format!(
            "Stopped after `{tool}` failed {times} with the same arguments. The last call's result: {last}"
        )
    }
}

impl Agent {
    /// Tokio queues readers and writers fairly. A change waits for all
    /// earlier observations and holds back later calls until it settles.
    pub(super) async fn call_slot<'a>(
        &self,
        order: &'a tokio::sync::RwLock<()>,
        call: &ToolCall,
    ) -> impl Send + use<'a> {
        if self
            .tool_dispatcher
            .as_ref()
            .is_some_and(|dispatcher| dispatcher.only_observes(call))
        {
            (Some(order.read().await), None)
        } else {
            (None, Some(order.write().await))
        }
    }

    /// Read a call before the steps after the model call see it. The provider
    /// owns the id, even when the arguments supply the tool to call.
    pub(super) fn resolve_call(&self, call: &ToolCall) -> Option<ToolCall> {
        // A malformed route has no target to show. Leave that call intact
        // so run_tool_call can record it and return the decoder's error to
        // the model, just like any other argument error.
        let target = self
            .tool_dispatcher
            .as_ref()?
            .registry()
            .resolve_call(&call.name, &call.arguments)
            .ok()??;
        Some(ToolCall {
            call_id: call.call_id.clone(),
            name: target.tool,
            arguments: target.arguments,
        })
    }

    /// Run `call`, the turn's `position`th, raised in `round`, over
    /// `current_context`, which a delegate it starts may be handed.
    ///
    /// An error ends the turn: a Stop, a question nobody answered in time, or
    /// a required step that failed. A call whose record cannot be opened does
    /// not run, and one whose result cannot be recorded fails; either is
    /// given back as the call's result, and the turn goes on.
    /// What the call had done by then is in `ending_calls` where the turn's
    /// ending is to write it, and on its own record otherwise.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_tool_call(
        &self,
        call: &ToolCall,
        round: usize,
        position: i32,
        execution: &TurnExecutionContext,
        current_context: &[ChatMessage],
        event_tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        cancel_token: &tokio_util::sync::CancellationToken,
        approval_scope: &mut TurnApprovalScope,
        ending_calls: &mut CallEnding,
    ) -> Result<SettledCall, AgentError> {
        // A stopped turn starts no further call. Whoever holds the turn's
        // partial reply ends it.
        if cancel_token.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        // The call's record opens when the model selects it and is
        // settled when execution finishes — both writes
        // constitutive (record_durability.rs, class 1), so a turn
        // killed mid-execution leaves a started row that recovery
        // settles as interrupted rather than no row at all. A
        // failed open refuses the dispatch: a call the record
        // cannot show must not run.
        let record = match self
            .storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: execution.turn_id,
                agent_id: self.config.agent_id.clone(),
                call_id: call.call_id.clone(),
                tool: call.name.clone(),
                arguments: serde_json::to_string(&call.arguments).unwrap_or_default(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: round as i32,
                position,
                parent_call_id: None,
                display_summary: self.tool_display_summary(call),
            })
            .await
        {
            Ok(record) => record,
            Err(error) => {
                let refusal =
                    format!("tool call refused: its record could not be written: {error}");
                let _ = event_tx.send(AgentEvent::ToolEnd {
                    admitted_as: None,
                    execution: Some(swage_protocol::client::conversation::ToolExecution::refused()),
                    call_id: call.call_id.clone(),
                    tool_name: call.name.clone(),
                    result: Value::String(refusal.clone()),
                    status: "error".to_string(),
                    duration_ms: Some(0),
                    parent_call_id: None,
                });
                return Ok(SettledCall {
                    record_id: None,
                    content: refusal,
                    is_error: true,
                    images: Vec::new(),
                    outcome: None,
                });
            }
        };

        // What the dispatcher hands to execution for this call is
        // reported here, whichever of the call's dispatches gets
        // that far: written onto the call's row at the handover,
        // and read against the raised call when the row is
        // settled (swage_tool::admission).
        let closed = approval_scope.closed.clone();
        let round_closed = approval_scope.round_closed.clone();
        let stop = cancel_token.clone();
        let admission = crate::context::recorded_admission(
            Arc::clone(&self.storage),
            record.id,
            &call.name,
            &call.arguments,
        )
        .while_open(move || {
            !stop.is_cancelled()
                && !closed.is_cancelled()
                && !round_closed
                    .as_ref()
                    .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        });

        let start = std::time::Instant::now();
        approval_scope
            .follow_what_was_taken_back(self.tool_dispatcher.as_ref())
            .await;

        // Keep the same evidence through every gate. A tool can ask
        // before it starts, or after an action such as a browser click.
        let mut ctx = self.tool_context(call, execution, Some(record.id), &admission);
        // PreToolUse hook — may block, request approval, or proceed.
        let dispatch_result = async {
            if let Some(dispatcher) = &self.tool_dispatcher
                && let Err(error) = dispatcher
                    .registry()
                    .resolve_call(&call.name, &call.arguments)
            {
                return tool_dispatch_result(Err(error));
            }
            Ok(
                match self
                    .dispatch_pre_tool_use(&call.name, &call.arguments)
                    .await
                {
                    Err(AgentError::HookBlocked { reason, .. }) => {
                        (reason, true, "blocked".to_string()).into()
                    }
                    Err(e) => (format!("hook error: {e}"), true, "error".to_string()).into(),
                    Ok(PreToolUseOutcome::RequestApproval {
                        prompt,
                        context,
                        timeout,
                    }) => {
                        // A hook's request is a review of a call
                        // the session is granted: the same
                        // question the tool's own approval
                        // requirement asks, about the same
                        // subject.
                        let question = self.hook_question(call, &ctx, prompt).await;
                        let (subject, prompt) = match question {
                            Ok(question) => question,
                            Err(refusal) => return tool_dispatch_result(Err(refusal)),
                        };
                        let asking = approval_scope
                            .review_needed(self.tool_dispatcher.as_ref(), cancel_token, |scope| {
                                scope.passes_hook_review(&subject)
                            })
                            .await?;
                        if asking.is_none() {
                            self.dispatch_tool_call_in_turn(
                                call,
                                execution,
                                current_context,
                                event_tx,
                                cancel_token,
                                approval_scope,
                                &mut ctx,
                                ending_calls,
                            )
                            .await?
                        } else {
                            // Hook-driven approval gate.
                            use crate::approval::ApprovalGateOutcome;
                            let timer = self.question_timer(subject.kind(), timeout, None);
                            let context = match &self.tool_dispatcher {
                                Some(dispatcher) => {
                                    dispatcher
                                        .question_context(
                                            &call.name,
                                            &call.arguments,
                                            context,
                                            &ctx,
                                        )
                                        .await
                                }
                                None => context,
                            };
                            match self
                                .ask_about_call(
                                    asking,
                                    execution,
                                    Some(&call.call_id),
                                    subject,
                                    &call.name,
                                    &call.arguments,
                                    prompt,
                                    context,
                                    timer,
                                    event_tx,
                                    cancel_token,
                                    approval_scope,
                                )
                                .await?
                            {
                                ApprovalGateOutcome::Approved { scope, login_marks } => {
                                    // Approved — proceed with normal dispatch.
                                    admission.allow(login_marks);
                                    crate::approval::with_user_approval_note(
                                        self.dispatch_tool_call_in_turn(
                                            call,
                                            execution,
                                            current_context,
                                            event_tx,
                                            cancel_token,
                                            approval_scope,
                                            &mut ctx,
                                            ending_calls,
                                        )
                                        .await?,
                                        scope,
                                    )
                                }
                                ApprovalGateOutcome::Rejected { feedback } => {
                                    (feedback, true, "rejected".to_string()).into()
                                }
                                ApprovalGateOutcome::Expired { feedback, .. } => {
                                    (feedback, true, "expired".to_string()).into()
                                }
                                ApprovalGateOutcome::Waiting { feedback } => {
                                    (feedback, true, "waiting".to_string()).into()
                                }
                                ApprovalGateOutcome::NobodyToAsk { feedback } => {
                                    (feedback, true, "refused".to_string()).into()
                                }
                                ApprovalGateOutcome::TimedOut => {
                                    return Err(AgentError::ApprovalTimedOut);
                                }
                                ApprovalGateOutcome::Interrupted => {
                                    return Err(AgentError::Cancelled);
                                }
                            }
                        }
                    }
                    Ok(PreToolUseOutcome::Proceed) => {
                        self.dispatch_tool_call_in_turn(
                            call,
                            execution,
                            current_context,
                            event_tx,
                            cancel_token,
                            approval_scope,
                            &mut ctx,
                            ending_calls,
                        )
                        .await?
                    }
                },
            )
        }
        .await;
        let (dispatch_result, interruption) = match dispatch_result {
            // The dispatch has unwound, including any final report on drop.
            Err(AgentError::Cancelled)
                if approval_scope.reply_closed() && !cancel_token.is_cancelled() =>
            {
                use swage_protocol::client::conversation::ToolCompletion;
                use swage_storage::store;
                let execution = ctx.stop.interrupted_execution();
                let reason = match execution.completion {
                    ToolCompletion::NotRun => "Tool call withdrawn before execution",
                    ToolCompletion::Confirmed => store::TOOL_RESULT_UNAVAILABLE,
                    ToolCompletion::Unknown => store::INTERRUPTED_TOOL_RESULT,
                };
                let account = self.tool_dispatcher.as_ref().and_then(|dispatcher| {
                    ctx.progress
                        .cut_short_account()
                        .map(|text| self.masked_account(dispatcher, text))
                });
                let mut result: ToolDispatchResult = (
                    store::cut_short_result(reason, account.as_deref()),
                    true,
                    store::INTERRUPTED_TOOL_STATUS.to_owned(),
                )
                    .into();
                result.execution = execution;
                (result, None)
            }
            Err(AgentError::Cancelled) => {
                // A call waiting its turn to ask can see withdrawal while
                // Stop is still being recorded. It cannot stop its siblings
                // or settle an open question on the turn owner's behalf.
                if approval_scope
                    .round_closed
                    .as_ref()
                    .is_some_and(|closed| closed.is_cancelled())
                {
                    cancel_token.cancelled().await;
                }
                // One stopped in dispatch has said how far it got. One that
                // was still waiting for a yes, or for its turn to ask, had
                // not begun, and only this knows it.
                if !ending_calls
                    .settlements
                    .iter()
                    .any(|settled| settled.id == record.id)
                {
                    self.leave_to_the_turns_ending(
                        call,
                        execution,
                        approval_scope,
                        &ctx,
                        ctx.stop.interrupted_execution(),
                        start,
                        ending_calls,
                    )
                    .await;
                }
                return Err(AgentError::Cancelled);
            }
            Err(error @ AgentError::ApprovalTimedOut) => (
                (
                    "Tool call rejected: approval timed out before execution".to_owned(),
                    true,
                    "expired".to_owned(),
                )
                    .into(),
                Some(error),
            ),
            Err(AgentError::ToolQuestionTimedOut { account, execution }) => {
                let error = AgentError::ToolQuestionTimedOut {
                    execution,
                    account: account.clone(),
                };
                let settled =
                    swage_storage::store::cut_short_result(&error.to_string(), account.as_deref());
                let mut result: ToolDispatchResult = (settled, true, "expired".to_owned()).into();
                result.execution = execution;
                (result, Some(error))
            }
            result => (result?, None),
        };
        // A tool may ask after it has started and return an ordinary
        // error when the person says no. Keep the tool's account of what
        // ran, and the decision that stopped it, together on the record.
        let mut dispatch_result = dispatch_result;
        if dispatch_result.status == "error" {
            match dispatch_result.execution.outcome {
                ToolOutcome::Refused | ToolOutcome::Failed if approval_scope.declined_by_person => {
                    dispatch_result.status = "rejected".to_owned();
                }
                ToolOutcome::Cancelled => {
                    dispatch_result.status = if approval_scope.call_interruption.get().is_some()
                        || approval_scope.reply_closed()
                    {
                        swage_storage::store::INTERRUPTED_TOOL_STATUS
                    } else {
                        self.stopped_call_settlement(execution.turn_id).await.1
                    }
                    .to_owned();
                }
                _ => {}
            }
        }

        let duration_ms = start.elapsed().as_millis() as u64;
        let (result_content, mut result_images) = self.take_result_images(&dispatch_result.content);
        let result_content = &result_content;
        let mut is_error = dispatch_result.is_error;
        let status = &dispatch_result.status;

        let result_value: Value = serde_json::from_str(result_content)
            .unwrap_or_else(|_| Value::String(result_content.clone()));
        let result_metadata = extract_tool_result_metadata(&result_value);

        let status = status.clone();

        // PostToolUse hook — informational, fire-and-forget.
        self.dispatch_post_tool_use(&call.name, &call.arguments, &result_value)
            .await;

        // Leak detection on tool result before feeding back to the model.
        let scanned_result = self.scan_output(result_content);
        let reference = tool_result_reference(
            &execution.turn_id.to_string(),
            &call.call_id,
            Some(record.id),
        );
        // Delivered material is compacted bare, so the replay's
        // preview and digest match the stored result, and carries
        // the flag that has every reader frame the whole of it;
        // the immediate result carries the same frame.
        let (model_result, immediate_result) = if dispatch_result.delivered {
            (
                swage_core::compact_delivered_tool_result_for_model(
                    &scanned_result,
                    is_error,
                    Some(reference),
                ),
                self.config.delivered_material_frame.wrap(&scanned_result),
            )
        } else {
            (
                compact_tool_result_for_model_with_reference(&scanned_result, is_error, reference),
                scanned_result,
            )
        };

        let model_result = dispatch_result.model_content(&model_result);
        let safe_result = dispatch_result.model_content(&immediate_result);

        // Settle the started row. The raw result stays in the
        // store; the scanned model-facing text is what history
        // replays. A settlement that fails fails the call with the
        // record failure named, never a result the trail omits —
        // for the model and the client alike, so ToolEnd follows
        // the settlement and carries its outcome. A call whose question
        // ran out of time is settled by the turn's ending instead.
        let mut safe_result = safe_result;
        let mut end_result = result_value;
        let mut end_status = status.clone();
        let mut execution_outcome = Some(dispatch_result.execution);
        let admitted_as = self.mask_admitted_invocation(admission.admitted_as(
            &call.name,
            &call.arguments,
            &dispatch_result.execution,
        ));
        let settled = if interruption.is_some() {
            ending_calls
                .settlements
                .push(swage_storage::model::ToolCallSettlement {
                    id: record.id,
                    result: result_content.clone(),
                    model_result: model_result.clone(),
                    status: status.clone(),
                    duration_ms: duration_ms as i64,
                    truncated: result_metadata.truncated,
                    total_bytes: result_metadata.total_bytes,
                    execution: Some(dispatch_result.execution),
                    admitted_as: admitted_as.clone(),
                });
            Ok(true)
        } else {
            self.storage
                .update_tool_call_result(
                    record.id,
                    result_content,
                    &model_result,
                    &status,
                    duration_ms as i64,
                    result_metadata.truncated,
                    result_metadata.total_bytes,
                    Some(dispatch_result.execution),
                    admitted_as.clone(),
                )
                .await
        };
        // The turn ended without waiting, and its ending settled the call.
        let other_ending = match settled {
            Ok(false) => self.storage.get_tool_call(record.id).await.ok().flatten(),
            _ => None,
        };
        if let Some(kept) = other_ending {
            let result = kept.result.unwrap_or_default();
            safe_result = kept.model_result.unwrap_or_else(|| result.clone());
            is_error = true;
            result_images.clear();
            end_result = Value::String(result);
            end_status = kept.status.unwrap_or(end_status);
            execution_outcome = kept.execution;
        } else if let Err(error) = settled {
            let reason = format!("tool '{}' record could not be settled: {error}", call.name);
            let _ = event_tx.send(AgentEvent::RecordIntegrityLost {
                turn_id: execution.turn_id,
                reason: reason.clone(),
            });
            safe_result = reason;
            is_error = true;
            result_images.clear();
            end_result = Value::String(safe_result.clone());
            end_status = "error".to_string();
        } else if let Some(outputs) = dispatch_result.outputs {
            outputs.retain_named(&immediate_result);
        }
        let end_event = AgentEvent::ToolEnd {
            admitted_as,
            execution: execution_outcome,
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            result: end_result,
            status: end_status,
            duration_ms: Some(duration_ms),
            parent_call_id: None,
        };
        if interruption.is_some() {
            // Settlement is held in `ending_calls` until the turn's ending
            // commits; announce `ToolEnd` only once that write succeeds.
            ending_calls.events.push(end_event);
        } else {
            let _ = event_tx.send(end_event);
        }
        // Keep the interrupting cause (e.g. approval/question timeout or a
        // required step failure) ahead of sibling cancellation while unwinding.
        if let Some(error) = interruption.or_else(|| self.required_step_error()) {
            return Err(error);
        }
        // The call's own result is saved even if it answered a Stop.
        // Settle the partial reply before processing any further work.
        if cancel_token.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        if !is_error && let Some(dispatcher) = &self.tool_dispatcher {
            dispatcher.model_answered(&safe_result);
        }
        Ok(SettledCall {
            record_id: Some(record.id),
            content: safe_result,
            is_error,
            images: result_images,
            outcome: attempt(&status, Some(dispatch_result.execution)),
        })
    }
}
