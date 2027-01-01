//! Tools for waiting on or stopping detached helpers launched by the current
//! conversation (`delegate_wait`, `delegate_stop`).

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_agent::STOPPED_DELEGATE;
use swage_core::{MessageStatus, ToolError};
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
    ActiveHelperSnapshot, announce_active_helpers, give_in_answer, results_waiting_for,
};

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 120_000;
const MIN_WAIT_TIMEOUT_MS: u64 = 1_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 600_000;

/// How long a stop waits for the child's own account of how it ended. A child
/// that takes longer is said to be stopped, and anything it had found after
/// all still reaches the conversation.
const STOPPED_ENDING_WAIT: Duration = Duration::from_secs(5);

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

fn result_matches_id(result: &AgentMessage, id: &str) -> bool {
    let parsed = Uuid::parse_str(id).ok();
    parsed.is_some_and(|parsed| {
        result.correlation_id == Some(parsed)
            || result.payload["child_session_id"] == parsed.to_string()
    }) || result.payload["child_name"] == id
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

/// The helper that `result` is from.
fn helper_of_json(result: &AgentMessage) -> Value {
    let mut entry = json!({
        "delegate_message_id": result.correlation_id,
        "child_session_id": result.payload["child_session_id"],
        "target_agent_id": result.sender_agent_id,
    });
    if let Some(name) = result.payload.get("child_name") {
        entry["child_name"] = name.clone();
    }
    entry
}

/// The helper that `id` names and has finished, by its last result that is for
/// `thread_id` or in what it was branched from.
async fn finished_helper(
    state: &AppState,
    thread_id: Uuid,
    id: &str,
    tool_name: &str,
) -> Result<Option<AgentMessage>, ToolError> {
    state
        .storage
        .last_helper_result(thread_id, id)
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: tool_name.to_owned(),
            message: error.to_string(),
        })
}

fn finished_helper_json(result: &AgentMessage) -> Value {
    let mut entry = helper_of_json(result);
    entry["status"] = json!(if result.payload["stopped"] == true {
        "stopped"
    } else if result.status == MessageStatus::Pending {
        "finished"
    } else {
        "already_delivered"
    });
    entry
}

fn already_finished_json(result: &AgentMessage) -> Value {
    json!({
        "stopped": false,
        "already_finished": true,
        "helper": finished_helper_json(result),
    })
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
         and `timed_out`. A result given here is not brought to you again. \
         `in_conversation` lists finished children whose answers come as messages in \
         this conversation instead. An id you gave \
         that is in none of these lists matched no child at work and no result waiting. It is in \
         `already_delivered` where its result is found to have reached this conversation \
         before the call, and otherwise in `not_found`."
    }

    fn fixed_effect(&self) -> CallEffect {
        CallEffect::Observe
    }

    /// It can wait only for children that have started, and one sent off in
    /// the same reply has not until its call ends, which may be after the
    /// person's yes.
    fn fixed_concurrency(&self) -> CallConcurrency {
        CallConcurrency::Serial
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
        let failed = |error: swage_agent::AgentError| ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: error.to_string(),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let never_cancelled = CancellationToken::new();
        let mut timed_out = false;

        // What finishes stays in the mailbox while the rest are waited for, so
        // a wait that is cut short has taken nothing.
        let (mut still_running, finished) = loop {
            // Read before the mailbox: a helper is listed until its result is
            // there, so one that ends between the two is found in either.
            let mut active = state.active_helpers.list_for_thread(thread_id);
            let mut finished = results_waiting_for(&state, &agent_id, session_id, thread_id)
                .await
                .map_err(failed)?;
            if !requested_ids.is_empty() {
                active
                    .retain(|helper| requested_ids.iter().any(|id| helper_matches_id(helper, id)));
                finished
                    .retain(|result| requested_ids.iter().any(|id| result_matches_id(result, id)));
            }
            if active.is_empty() || (wait_any && !finished.is_empty()) {
                break (active, finished);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break (active, finished);
            }
            let watched: Vec<Uuid> = active
                .iter()
                .map(|helper| helper.delegate_message_id)
                .collect();
            tokio::select! {
                biased;
                _ = super::program_stop(&mut attended) => {
                    if let Some(stop) = attended.take() {
                        return Err(stop.cut_off(CutOff::Started, self.name()));
                    }
                }
                ended = state.active_helpers.wait_until(&never_cancelled, Some(remaining), |helpers| {
                    let mut ended = watched.iter().map(|id| !helpers.contains_key(id));
                    if wait_any { ended.any(|ended| ended) } else { ended.all(|ended| ended) }
                }) => {
                    ended.map_err(failed)?;
                }
            }
        };

        if let Some(stop) = attended.take() {
            stop.answered();
        }

        let answer = give_in_answer(&state, thread_id, ctx.tool_call_record_id(), finished)
            .await
            .map_err(failed)?;
        let results = answer.results;
        let in_conversation = answer.in_conversation;
        still_running.retain(|helper| {
            !results
                .iter()
                .map(|(result, _)| result)
                .chain(&in_conversation)
                .any(|result| result.correlation_id == Some(helper.delegate_message_id))
        });

        let mut already_delivered = Vec::new();
        let mut not_found = Vec::new();
        for id in &requested_ids {
            let matched = results
                .iter()
                .map(|(result, _)| result)
                .chain(&in_conversation)
                .any(|result| result_matches_id(result, id))
                || still_running
                    .iter()
                    .any(|helper| helper_matches_id(helper, id));
            if !matched {
                match finished_helper(&state, thread_id, id, self.name()).await? {
                    Some(result) => already_delivered.push(finished_helper_json(&result)),
                    None => not_found.push(id.clone()),
                }
            }
        }
        let results: Vec<Value> = results
            .iter()
            .map(|(result, answer)| {
                let mut entry = helper_of_json(result);
                entry["answer"] = json!(answer);
                entry
            })
            .collect();

        let mut response = json!({
            "results": results,
            "still_running": still_running.iter().map(active_helper_json).collect::<Vec<_>>(),
            "timed_out": timed_out,
        });
        if !in_conversation.is_empty() {
            response["in_conversation"] = json!(
                in_conversation
                    .iter()
                    .map(helper_of_json)
                    .collect::<Vec<_>>()
            );
        }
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
        let (state, session_id, turn_id) = resolve_caller(ctx, self.name())?;
        let thread_id = resolve_thread_id(&state, session_id, turn_id, self.name()).await?;
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message: "'id' must be a non-empty string".into(),
            })?;

        let at = chrono::Utc::now();
        if let Some(snapshot) = state.active_helpers.stop_helper(thread_id, id) {
            let saved =
                crate::turn::stop_helper_turn(&state, &snapshot, STOPPED_DELEGATE.into(), at).await;
            announce_active_helpers(&state, session_id);
            // The child may have ended by itself just before. Its result says
            // which came first, and is there once it is no longer at work.
            let ended = state
                .active_helpers
                .wait_until(
                    &CancellationToken::new(),
                    Some(STOPPED_ENDING_WAIT),
                    |helpers| !helpers.contains_key(&snapshot.delegate_message_id),
                )
                .await
                .unwrap_or(false);
            let sent = snapshot.delegate_message_id.to_string();
            if ended
                && let Some(result) = finished_helper(&state, thread_id, &sent, self.name()).await?
                && result.payload["stopped"] != true
            {
                return Ok(already_finished_json(&result));
            }
            if !saved {
                return Err(ToolError::ExecutionFailed {
                    name: self.name().to_owned(),
                    message: crate::turn::UNSAVED_STOP_MESSAGE.to_owned(),
                });
            }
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

        if let Some(result) = finished_helper(&state, thread_id, id, self.name()).await? {
            return Ok(already_finished_json(&result));
        }

        Err(ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: format!("no active helper matched '{id}' in this conversation"),
        }
        .before_execution())
    }
}
