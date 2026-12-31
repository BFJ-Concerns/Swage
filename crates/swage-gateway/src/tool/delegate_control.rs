//! Tools for waiting on or stopping detached helpers launched by the current
//! conversation (`delegate_wait`, `delegate_stop`).

use std::collections::HashSet;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::{MessageStatus, ToolError};
use swage_protocol::client::conversation::ToolExecution;
use swage_storage::AgentMessage;
use swage_tool::call_stop::CutOff;
use swage_tool::context::ToolContext;
use swage_tool::delegate::{DELEGATE_STOP_TOOL_NAME, DELEGATE_WAIT_TOOL_NAME};
use swage_tool::session_policy::{CallConcurrency, CallEffect};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::AppState;
use crate::tool::Tool;
use crate::turn::{
    ActiveHelperSnapshot, ClaimedHelperResult, announce_active_helpers, claim_results_for_wait,
};

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 120_000;
const MIN_WAIT_TIMEOUT_MS: u64 = 1_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 600_000;

/// Wait for one or more detached helpers launched by this conversation to
/// finish and return their results.
pub struct DelegateWaitTool;

/// Stop one active detached helper launched by this conversation.
pub struct DelegateStopTool;

fn resolve_caller(
    ctx: &dyn ToolContext,
    tool_name: &str,
) -> Result<(AppState, Uuid, Option<Uuid>), ToolError> {
    let gateway = super::require_gateway_context(
        ctx,
        tool_name,
        "helper control tools require gateway execution",
    )?;
    let state = gateway
        .app_state()
        .cloned()
        .ok_or_else(|| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: "gateway state is unavailable".into(),
        })?;
    let session_id =
        Uuid::parse_str(ctx.session_id()).map_err(|error| ToolError::InvalidParameters {
            name: tool_name.to_owned(),
            message: format!("invalid session id: {error}"),
        })?;
    let turn_id = ctx.turn_id();
    Ok((state, session_id, turn_id))
}

async fn resolve_thread_id(
    state: &AppState,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    tool_name: &str,
) -> Result<Uuid, ToolError> {
    if let Some(turn_id) = turn_id
        && let Ok(Some(turn)) = state.storage.get_turn(turn_id).await
    {
        return Ok(turn.thread_id);
    }
    crate::thread_selection::resolve_thread_for_session(state.storage.as_ref(), session_id, None)
        .await
        .map(|thread| thread.id)
        .map_err(|error| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: format!("could not resolve conversation thread: {error}"),
        })
}

fn helper_matches_id(helper: &ActiveHelperSnapshot, id: &str) -> bool {
    let parsed = Uuid::parse_str(id).ok();
    parsed == Some(helper.delegate_message_id)
        || parsed == Some(helper.child_session_id)
        || helper.child_name.as_deref() == Some(id)
}

fn claimed_result_matches_id(claimed: &ClaimedHelperResult, id: &str) -> bool {
    let parsed = Uuid::parse_str(id).ok();
    parsed.is_some()
        && (parsed == claimed.delegate_message_id || parsed == claimed.child_session_id)
        || claimed.child_name.as_deref() == Some(id)
}

fn active_helper_json(helper: &ActiveHelperSnapshot) -> Value {
    let mut entry = json!({
        "delegate_message_id": helper.delegate_message_id,
        "child_session_id": helper.child_session_id,
        "target_agent_id": helper.target_agent_id,
        "started_at": helper.started_at.to_rfc3339(),
    });
    if let Some(name) = &helper.child_name {
        entry["child_name"] = json!(name);
    }
    entry
}

fn claimed_result_json(claimed: &ClaimedHelperResult) -> Value {
    let mut entry = json!({
        "delegate_message_id": claimed.delegate_message_id,
        "child_session_id": claimed.child_session_id,
        "target_agent_id": claimed.sender_agent_id,
        "answer": claimed.rendered,
    });
    if let Some(name) = &claimed.child_name {
        entry["child_name"] = json!(name);
    }
    entry
}

/// The helper of `session_id` that `id` names and has finished, by its last
/// result.
async fn finished_helper(
    state: &AppState,
    session_id: Uuid,
    id: &str,
    tool_name: &str,
) -> Result<Option<AgentMessage>, ToolError> {
    state
        .storage
        .last_helper_result(session_id, id)
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: error.to_string(),
        })
}

fn finished_helper_json(result: &AgentMessage) -> Value {
    let mut entry = json!({
        "delegate_message_id": result.correlation_id,
        "child_session_id": result.payload["child_session_id"],
        "target_agent_id": result.sender_agent_id,
        "status": if result.payload["stopped"] == true {
            "stopped"
        } else if result.status == MessageStatus::Pending {
            "finished"
        } else {
            "already_delivered"
        },
    });
    if let Some(name) = result.payload.get("child_name") {
        entry["child_name"] = name.clone();
    }
    entry
}

#[async_trait]
impl Tool for DelegateWaitTool {
    fn name(&self) -> &str {
        DELEGATE_WAIT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Wait for children you started with `delegate` that are still working in the \
         background, and get their results. Each result reaches you by itself, during your \
         work or by starting this conversation again after your reply, so call this only \
         where you can do nothing more until an answer comes.\n\n\
         It returns once the children chosen have finished, all of them or the first as \
         `wait_for` says, or when `timeout_ms` runs out. Running out of time stops nothing: \
         the children carry on, and their results still reach you by themselves.\n\n\
         The answer gives `results`, each finished child's answer with the ids and name \
         that say which child it is; `still_running`, the chosen children still at work; \
         and `timed_out`. A result given here is not brought to you again. An id you gave \
         that is in neither list matched no child at work and no result waiting. It is in \
         `already_delivered` where its result is found to have reached this conversation \
         before the call, and otherwise in `not_found`."
    }

    fn fixed_effect(&self) -> CallEffect {
        CallEffect::Observe
    }

    fn fixed_concurrency(&self) -> CallConcurrency {
        CallConcurrency::Concurrent
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn returns_delivered_material(&self, result: &Value) -> bool {
        result
            .get("results")
            .and_then(Value::as_array)
            .is_some_and(|results| !results.is_empty())
    }

    fn execution_outcome(&self, result: &Value) -> ToolExecution {
        if result.get("stopped").and_then(Value::as_bool) == Some(true) {
            ToolExecution::cancelled(true)
        } else {
            ToolExecution::succeeded()
        }
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "The children to wait for, each by the `delegate_message_id` or `child_session_id` its `delegate` call returned, or by its `child` name. Leave it out to wait for every child at work for this conversation."
                },
                "wait_for": {
                    "type": "string",
                    "enum": ["all", "any"],
                    "default": "all",
                    "description": "`all`, the default, returns once every chosen child has finished. `any` returns as soon as one has, for when the first answer lets you go on while the others work."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": MIN_WAIT_TIMEOUT_MS,
                    "maximum": MAX_WAIT_TIMEOUT_MS,
                    "default": DEFAULT_WAIT_TIMEOUT_MS,
                    "description": "The longest to wait, in milliseconds: 120000 where left out, at least 1000 and at most 600000. When it runs out the call returns `timed_out: true` with what has finished and what is still running."
                }
            }
        })
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let (state, session_id, turn_id) = resolve_caller(ctx, self.name())?;
        let thread_id = resolve_thread_id(&state, session_id, turn_id, self.name()).await?;
        let agent_id = ctx.agent_id().to_owned();

        let requested_ids: Vec<String> = match params.get("ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut ids = Vec::with_capacity(items.len());
                for item in items {
                    let id = item
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| ToolError::InvalidParameters {
                            name: self.name().to_owned(),
                            message: "each entry in 'ids' must be a non-empty string".into(),
                        })?;
                    ids.push(id.to_owned());
                }
                ids
            }
            Some(_) => {
                return Err(ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message: "'ids' must be an array of strings".into(),
                });
            }
        };

        let wait_any = match params.get("wait_for").and_then(Value::as_str) {
            None | Some("all") => false,
            Some("any") => true,
            Some(other) => {
                return Err(ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message: format!("invalid wait_for '{other}'; expected 'all' or 'any'"),
                });
            }
        };

        let timeout_ms = match params.get("timeout_ms") {
            None | Some(Value::Null) => DEFAULT_WAIT_TIMEOUT_MS,
            Some(value) => value
                .as_u64()
                .ok_or_else(|| ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message: "'timeout_ms' must be a positive integer".into(),
                })?
                .clamp(MIN_WAIT_TIMEOUT_MS, MAX_WAIT_TIMEOUT_MS),
        };

        let _held = state.active_helpers.hold_for_wait(thread_id);
        let mut attended = super::attend_program(ctx, self.name())?;
        let cancel = CancellationToken::new();

        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut collected: Vec<ClaimedHelperResult> = Vec::new();
        let mut timed_out = false;

        // First claim any matching results already waiting in the mailbox.
        let initial_claimed =
            claim_results_for_wait(&state, session_id, &agent_id, thread_id, &requested_ids)
                .await
                .map_err(|error| ToolError::ExecutionFailed {
                    name: self.name().to_owned(),
                    message: error.to_string(),
                })?;
        collected.extend(initial_claimed);

        let should_keep_waiting =
            |collected: &[ClaimedHelperResult], active: &[ActiveHelperSnapshot]| {
                if active.is_empty() {
                    return false;
                }
                if wait_any && !collected.is_empty() {
                    return false;
                }
                true
            };

        loop {
            let active: Vec<ActiveHelperSnapshot> = state
                .active_helpers
                .list_for_session(session_id)
                .into_iter()
                .filter(|helper| {
                    requested_ids.is_empty()
                        || requested_ids.iter().any(|id| helper_matches_id(helper, id))
                })
                .collect();

            if !should_keep_waiting(&collected, &active) {
                break;
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                timed_out = true;
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            let watched_ids: HashSet<Uuid> = active
                .iter()
                .map(|helper| helper.delegate_message_id)
                .collect();

            let wait_result = tokio::select! {
                biased;
                _ = super::program_stop(&mut attended) => Err(()),
                res = state.active_helpers.wait_until(&cancel, Some(remaining), |helpers| {
                    if wait_any {
                        watched_ids.iter().any(|id| !helpers.contains_key(id))
                    } else {
                        watched_ids.iter().all(|id| !helpers.contains_key(id))
                    }
                }) => res.map_err(|_| ()),
            };

            match wait_result {
                Ok(satisfied) => {
                    let newly_claimed = claim_results_for_wait(
                        &state,
                        session_id,
                        &agent_id,
                        thread_id,
                        &requested_ids,
                    )
                    .await
                    .map_err(|error| ToolError::ExecutionFailed {
                        name: self.name().to_owned(),
                        message: error.to_string(),
                    })?;
                    collected.extend(newly_claimed);
                    if !satisfied {
                        timed_out = true;
                        break;
                    }
                }
                Err(()) => {
                    if let Some(stop) = attended.take() {
                        return Err(stop.cut_off(CutOff::Started, self.name()));
                    }
                    return Ok(json!({
                        "stopped": true,
                        "results": collected.iter().map(claimed_result_json).collect::<Vec<_>>(),
                    }));
                }
            }
        }

        if let Some(stop) = attended.take() {
            stop.answered();
        }

        let still_running: Vec<ActiveHelperSnapshot> = state
            .active_helpers
            .list_for_session(session_id)
            .into_iter()
            .filter(|helper| {
                requested_ids.is_empty()
                    || requested_ids.iter().any(|id| helper_matches_id(helper, id))
            })
            .collect();

        let mut already_delivered = Vec::new();
        let mut not_found = Vec::new();
        for id in &requested_ids {
            let matched = collected
                .iter()
                .any(|claimed| claimed_result_matches_id(claimed, id))
                || still_running
                    .iter()
                    .any(|helper| helper_matches_id(helper, id));
            if !matched {
                match finished_helper(&state, session_id, id, self.name()).await? {
                    // One that waits still is for another thread of this
                    // conversation, and has reached nobody.
                    Some(result) if result.status != MessageStatus::Pending => {
                        already_delivered.push(finished_helper_json(&result));
                    }
                    _ => not_found.push(id.clone()),
                }
            }
        }

        let mut response = json!({
            "results": collected.iter().map(claimed_result_json).collect::<Vec<_>>(),
            "still_running": still_running.iter().map(active_helper_json).collect::<Vec<_>>(),
            "timed_out": timed_out,
        });
        if !already_delivered.is_empty() {
            response["already_delivered"] = json!(already_delivered);
        }
        if !not_found.is_empty() {
            response["not_found"] = json!(not_found);
        }
        Ok(response)
    }
}

#[async_trait]
impl Tool for DelegateStopTool {
    fn name(&self) -> &str {
        DELEGATE_STOP_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Stop one child you started with `delegate` that is still at work, when its work is \
         no longer wanted. Only that child stops: your other children and your own work go \
         on. A child you stop sends you nothing more, and its ending does not start this \
         conversation again.\n\n\
         The answer is `stopped: true` with the child's `delegate_message_id`, \
         `child_session_id`, `target_agent_id` and, where it has a name, `child_name`. A \
         child that had already finished is not stopped, and its result reaches you as any \
         other does: the answer is then `stopped: false` and `already_finished: true`, with \
         `helper` saying which child it was."
    }

    fn fixed_effect(&self) -> CallEffect {
        CallEffect::Act
    }

    fn fixed_concurrency(&self) -> CallConcurrency {
        CallConcurrency::Concurrent
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["id"],
            "properties": {
                "id": {
                    "type": "string",
                    "description": "The child to stop, by the `delegate_message_id` or `child_session_id` its `delegate` call returned, or by its `child` name."
                }
            }
        })
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let (state, session_id, _turn_id) = resolve_caller(ctx, self.name())?;
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "'id' must be a non-empty string".into(),
            })?;

        if let Some(snapshot) = state.active_helpers.stop_helper(session_id, id) {
            let _ = crate::turn::cancel_turn_for(
                &state,
                snapshot.child_session_id,
                std::borrow::Cow::Borrowed(swage_agent::STOPPED_DELEGATE),
            )
            .await;
            announce_active_helpers(&state, session_id);
            let mut result = json!({
                "stopped": true,
                "delegate_message_id": snapshot.delegate_message_id,
                "child_session_id": snapshot.child_session_id,
                "target_agent_id": snapshot.target_agent_id,
            });
            if let Some(name) = snapshot.child_name {
                result["child_name"] = json!(name);
            }
            return Ok(result);
        }

        if let Some(result) = finished_helper(&state, session_id, id, self.name()).await? {
            return Ok(json!({
                "stopped": false,
                "already_finished": true,
                "helper": finished_helper_json(&result),
            }));
        }

        Err(ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: format!("no active helper matched '{id}' in this conversation"),
        }
        .before_execution())
    }
}
