//! One tool call of a turn, from its record opening to the event that ends
//! it.
//!
//! Every runtime a turn runs on makes its calls here: the agent's own loop,
//! and a turn whose model runs inside another program
//! ([`super::hosted_turn`]). So whatever raised the call, it opens a record
//! before it runs, meets the hooks and the dispatcher's gates, asks the
//! person where one asks, and settles with its result masked.

use std::collections::HashMap;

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
    pub(super) content: String,
    pub(super) is_error: bool,
    pub(super) images: Vec<swage_core::ToolResultImage>,
    /// How the call's execution went, or `None` for a call refused because
    /// no record of it could be opened.
    pub(super) outcome: Option<swage_protocol::client::conversation::ToolOutcome>,
}

/// The calls of a turn that keep failing with the same arguments.
///
/// Keyed by the tool and its arguments with every object's keys sorted, so a
/// call whose arguments differ only in key order is the same call. Each holds
/// how many times it failed and whether every one of those was refused
/// without running.
#[derive(Default)]
pub(super) struct IdenticalFailures(HashMap<(String, Vec<u8>), (u32, bool)>);

impl IdenticalFailures {
    /// Count `call`, which settled as `settled`, where it failed.
    ///
    /// The same call failing again and again ends the turn at the bound,
    /// saying what failed. A call refused before it ran counts in every
    /// turn: nothing it changes can make the same arguments pass, and a
    /// person watching cannot tell a model correcting itself from one that
    /// will never stop. A call that ran and failed counts only in a turn
    /// nobody attends, since a command that fails, a test run among them, can
    /// fairly be run again once the work it checks has changed.
    pub(super) fn note(
        &mut self,
        call: &ToolCall,
        settled: &SettledCall,
        config: &AgentConfig,
    ) -> Result<(), AgentError> {
        use swage_protocol::client::conversation::ToolOutcome;
        let Some(outcome) = settled.outcome.filter(|_| settled.is_error) else {
            return Ok(());
        };
        let refused = outcome == ToolOutcome::Refused;
        if !refused && config.approval_prompts_enabled {
            return Ok(());
        }
        let identity = (
            call.name.clone(),
            swage_core::canonical_json_bytes(&call.arguments),
        );
        let (failures, all_refused) = self.0.entry(identity).or_insert((0, true));
        *failures += 1;
        *all_refused &= refused;
        if *failures < config.max_identical_tool_failures.clamp(1, 100) {
            return Ok(());
        }
        Err(AgentError::RepeatedToolFailure(reason_for_ending(
            &call.name,
            *failures,
            *all_refused,
            &settled.content,
        )))
    }
}

/// What a turn ended by the same call failing again and again tells the
/// person: which tool, how many times, whether none of those times ran,
/// and the last call's result.
fn reason_for_ending(tool: &str, times: u32, all_refused: bool, last: &str) -> String {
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

/// Coordinates overlapping calls for a hosted turn using the same
/// [`CallConcurrency`](swage_tool::session_policy::CallConcurrency) rule as
/// the native round runner: concurrent calls share a read lock, scoped calls
/// also hold a per-scope mutex, and serial calls take the write lock alone.
#[derive(Default)]
pub(super) struct CallOrder {
    barrier: tokio::sync::RwLock<()>,
    scopes:
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

impl CallOrder {
    pub(super) async fn write(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.barrier.write().await
    }

    fn scope_lock(&self, key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut scopes = self
            .scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::sync::Arc::clone(scopes.entry(key.to_owned()).or_default())
    }
}

impl Agent {
    /// Tokio queues readers and writers fairly. A serial call waits for all
    /// earlier concurrent and scoped calls and holds back later calls until it
    /// settles; scoped calls sharing a key run in order without blocking other
    /// scopes or concurrent calls.
    pub(super) async fn call_slot<'a>(
        &self,
        order: &'a CallOrder,
        call: &ToolCall,
    ) -> impl Send + use<'a> {
        use swage_tool::session_policy::CallConcurrency;
        let concurrency = self
            .tool_dispatcher
            .as_ref()
            .map_or(CallConcurrency::Serial, |dispatcher| {
                dispatcher.call_concurrency(call)
            });
        match concurrency {
            CallConcurrency::Concurrent => (Some(order.barrier.read().await), None, None),
            CallConcurrency::Scoped(key) => {
                // Acquire the per-scope mutex before the shared barrier read
                // guard so a waiting serial call is not blocked behind a
                // second call waiting on the same scope.
                let scope_lock = order.scope_lock(key.as_ref()).lock_owned().await;
                let shared = order.barrier.read().await;
                (Some(shared), Some(scope_lock), None)
            }
            CallConcurrency::Serial => (None, None, Some(order.barrier.write().await)),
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
                });
                return Ok(SettledCall {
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
        let admission = crate::context::recorded_admission(
            Arc::clone(&self.storage),
            record.id,
            &call.name,
            &call.arguments,
        );

        let start = std::time::Instant::now();
        approval_scope
            .follow_what_was_taken_back(self.tool_dispatcher.as_ref())
            .await;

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
                        let ctx = self.tool_context(call, execution, Some(record.id), &admission);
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
                                Some(record.id),
                                &admission,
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
                                            Some(record.id),
                                            &admission,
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
                            Some(record.id),
                            &admission,
                            ending_calls,
                        )
                        .await?
                    }
                },
            )
        }
        .await;
        let (dispatch_result, interruption) = match dispatch_result {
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
        // A call that answered a stop with what it had done is
        // settled with a stopped call's status, as one cut off
        // is, so its record and its event say one thing.
        let mut dispatch_result = dispatch_result;
        if dispatch_result.execution.outcome
            == swage_protocol::client::conversation::ToolOutcome::Cancelled
            && dispatch_result.status == "error"
        {
            dispatch_result.status = self
                .stopped_call_settlement(execution.turn_id)
                .await
                .1
                .to_owned();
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
            Ok(())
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
        if let Err(error) = settled {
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
            execution: Some(dispatch_result.execution),
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            result: end_result,
            status: end_status,
            duration_ms: Some(duration_ms),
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
            content: safe_result,
            is_error,
            images: result_images,
            outcome: Some(dispatch_result.execution.outcome),
        })
    }
}
