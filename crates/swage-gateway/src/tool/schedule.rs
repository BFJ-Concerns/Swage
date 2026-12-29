//! Schedule tools — the agent's hands on the gateway's schedule service.
//!
//! Two tools live here, both driving the same service the settings UI and the
//! HTTP surface use (`crate::schedule`), so an agent's standing work is a
//! first-class schedule, recorded and attributed like any other:
//!
//! - **`schedule`** — create, list, change, pause, resume, and remove standing schedules.
//! - **`wake_me_later`** — resume the current session once after a delay.
//!
//! Both need the live gateway state, so both run on the host
//! (`requires_device_execution`) and reach the state through the gateway tool
//! context. Every schedule they create is stamped with the calling agent's id
//! as its creator, so the audit trail can tell an agent's schedule from a
//! person's.

use async_trait::async_trait;
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use swage_core::{GatewayError, ToolError};
use swage_protocol::client::delivery::{DeliveryRoutingRequest, DeliveryTarget};
use swage_protocol::client::resource::{Resource, UnreadableName};
use swage_protocol::client::schedule as wire;
use swage_storage::{ScheduleCreator, Storage, TopicStore};
use swage_tool::approval_subject::{ReviewedVersion, VersionReview};
use swage_tool::context::ToolContext;

use crate::config_change::AgentCaller;
use crate::state::AppState;
use crate::tool::Tool;
use crate::turn::Limits;
use crate::work_behind::{AskedIn, Asker};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Reach the live gateway state through the host tool context. Both schedule
/// tools require it; a call that never reached the host path is a wiring bug,
/// reported as an execution failure rather than silently degrading.
fn gateway_state<'ctx>(
    tool: &str,
    ctx: &'ctx dyn ToolContext,
) -> Result<&'ctx AppState, ToolError> {
    super::require_gateway_state(
        ctx,
        tool,
        "the schedule tools run only inside a gateway host turn",
    )
}

fn invalid(tool: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: tool.to_owned(),
        message: message.into(),
    }
}

/// Map a schedule-service error onto the right tool error: a validation
/// failure is the model's to fix (bad spec, unknown topic, empty message), so
/// it is `InvalidParameters`; anything else is an execution failure.
fn map_service_error(tool: &str, error: GatewayError) -> ToolError {
    match error {
        GatewayError::ValidationError(message) => invalid(tool, message),
        GatewayError::TopicNotFound { .. } | GatewayError::ConversationNotFound { .. } => {
            invalid(tool, error.to_string())
        }
        other => ToolError::ExecutionFailed {
            name: tool.to_owned(),
            message: other.to_string(),
        },
    }
}

fn map_change_error(tool: &str, error: crate::schedule::ScheduleChangeError) -> ToolError {
    use crate::schedule::ScheduleChangeError;

    match error {
        ScheduleChangeError::Unconfirmed(error) => map_service_error(tool, error),
        ScheduleChangeError::Applied(error) => ToolError::ExecutionFailed {
            name: tool.to_owned(),
            message: format!("The schedule change was applied: {error}"),
        }
        .after_execution(),
    }
}

fn required_str<'p>(tool: &str, params: &'p Value, key: &str) -> Result<&'p str, ToolError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(tool, format!("'{key}' is required")))
}

fn parse_uuid(tool: &str, key: &str, value: &str) -> Result<Uuid, ToolError> {
    Uuid::parse_str(value.trim())
        .map_err(|_| invalid(tool, format!("'{key}' must be a UUID, got '{value}'")))
}

/// Parse a natural-language delay like `"30 minutes"` or `"2 hours"` into a
/// duration. Shares the vocabulary of interval schedules minus the `every`
/// prefix, since a wake is a single delay, not a recurrence.
fn parse_delay(tool: &str, text: &str) -> Result<Duration, ToolError> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    let malformed = || {
        invalid(
            tool,
            "'delay' must look like 'N seconds|minutes|hours|days', e.g. two words",
        )
    };
    if parts.len() != 2 {
        return Err(malformed());
    }
    let quantity: i64 = parts[0].parse().map_err(|_| malformed())?;
    if quantity <= 0 {
        return Err(invalid(tool, "'delay' must be a positive amount of time"));
    }
    let seconds = match parts[1] {
        "second" | "seconds" => quantity,
        "minute" | "minutes" => quantity * 60,
        "hour" | "hours" => quantity * 60 * 60,
        "day" | "days" => quantity * 60 * 60 * 24,
        other => return Err(invalid(tool, format!("unknown time unit '{other}'"))),
    };
    Ok(Duration::seconds(seconds))
}

// ---------------------------------------------------------------------------
// ScheduleTool
// ---------------------------------------------------------------------------

pub struct ScheduleTool;

const SCHEDULE_TOOL: &str = swage_tool::configuration::SCHEDULE.kind();

const ADMINISTRATOR_COMMANDS_DESCRIPTION: &str = "For create and update, give one `administrator_command` argument object per command \
     and destination, with that machine's `login` where needed. Swage asks about all \
     of them together at setup without running them. In `message`, tell the \
     scheduled agent when to call `administrator_command` and give it the exact arguments \
     to use. The schedule's own `script` runs before the agent and cannot make these calls.";

/// How long `run_now` waits for a run to begin, its script included, before
/// it answers with the run as it stands.
const RUN_NOW_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn delivery_target_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {
                "type": "string",
                "enum": ["channel", "local_storage", "webhook"]
            },
            "integration": {
                "type": "string",
                "enum": ["dev_dm", "dev_thread", "telegram"]
            },
            "account": {"type": "string"},
            "conversation": {"type": "string"},
            "url": {"type": "string"}
        },
        "additionalProperties": false,
        "oneOf": [
            {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "const": "channel"},
                    "integration": {
                        "type": "string",
                        "enum": ["dev_dm", "dev_thread", "telegram"]
                    },
                    "account": {"type": "string"},
                    "conversation": {"type": "string"}
                },
                "required": ["kind", "integration", "account", "conversation"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "const": "local_storage"}
                },
                "required": ["kind"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "const": "webhook"},
                    "url": {"type": "string"}
                },
                "required": ["kind", "url"],
                "additionalProperties": false
            }
        ]
    })
}

fn nullable_delivery_target_schema() -> Value {
    let mut schema = delivery_target_schema();
    schema["type"] = json!(["object", "null"]);
    schema["oneOf"]
        .as_array_mut()
        .expect("delivery target variants are an array")
        .insert(0, json!({"type": "null"}));
    schema
}

/// Full untruncated description of a schedule's resulting script and check,
/// shared between `VersionReview` and `wording::schedule_words`.
pub(crate) fn append_resolved_work(
    text: &mut String,
    script: Option<&wire::ScheduleScript>,
    removed_script: bool,
    gate: Option<&wire::GateConfig>,
    cleared_gate: bool,
) {
    if removed_script {
        text.push_str("\n\nIt will no longer run a script.");
    } else if let Some(script) = script {
        text.push_str("\n\nEach run starts with this script.\n\n");
        text.push_str(&script.command);
        text.push_str("\n\n");
        if !script.needs.is_empty() {
            text.push_str(&format!("The script needs {}. ", script.needs.join(", ")));
        }
        if let Some(seconds) = script.timeout_secs {
            let unit = if seconds == 1 { "second" } else { "seconds" };
            text.push_str(&format!("It can run for up to {seconds} {unit}. "));
        }
        text.push_str(match script.then {
            wire::ScriptFollowUp::DeliverOutput => "Swage delivers the output directly.",
            wire::ScriptFollowUp::WakeAgent => "The script can wake the agent with its output.",
        });
    }
    if cleared_gate {
        text.push_str("\n\nIt will no longer check whether the agent needs to wake.");
    } else if let Some(gate) = gate {
        text.push_str(&format!(
            "\n\nA check decides whether to wake the agent. It runs on “{}”.",
            gate.model
        ));
        if let Some(criteria) = gate
            .criteria
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            text.push_str(&format!("\n\nCheck criteria:\n\n{criteria}"));
        }
        if !gate.observations.is_empty() {
            let files: Vec<&str> = gate
                .observations
                .iter()
                .map(|wire::GateObservation::File { path }| path.as_str())
                .collect();
            text.push_str(&format!(
                "\n\nCheck observes files:\n\n- {}",
                files.join("\n- ")
            ));
        }
    }
}

fn same_routing(a: &DeliveryRoutingRequest, b: &DeliveryRoutingRequest) -> bool {
    a.deliver_to_origin == b.deliver_to_origin
        && a.home_target == b.home_target
        && a.explicit_targets == b.explicit_targets
        && a.store_local_output == b.store_local_output
}

fn delivery_targets_for_display(routing: &DeliveryRoutingRequest) -> Vec<DeliveryTarget> {
    let mut targets = Vec::new();
    if let Some(home) = &routing.home_target {
        crate::channel_gateway::push_unique_target(&mut targets, home.clone());
    }
    for target in &routing.explicit_targets {
        crate::channel_gateway::push_unique_target(&mut targets, target.clone());
    }
    if routing.store_local_output {
        crate::channel_gateway::push_unique_target(&mut targets, DeliveryTarget::LocalStorage);
    }
    targets
}

fn describe_delivery_target(target: &DeliveryTarget) -> String {
    match target {
        DeliveryTarget::LocalStorage => "Swage (local log)".to_owned(),
        DeliveryTarget::Channel {
            integration,
            conversation,
            account,
        } => format!(
            "{} chat {conversation} via {account}",
            integration.as_metadata_value()
        ),
        DeliveryTarget::Surface { surface_id } => format!("Surface {surface_id}"),
        DeliveryTarget::Webhook { url } => {
            // A webhook's path and query often hold a key, so show only the origin.
            let origin = reqwest::Url::parse(url)
                .map(|parsed| parsed.origin().ascii_serialization())
                .unwrap_or_else(|_| "unreadable address".to_owned());
            format!("Webhook ({origin})")
        }
    }
}

/// Human-readable description of a schedule's output destinations.
pub(crate) fn append_delivery_routing(
    text: &mut String,
    heading: &str,
    routing: &DeliveryRoutingRequest,
) {
    let targets = delivery_targets_for_display(routing);
    let has_external = targets
        .iter()
        .any(|target| !matches!(target, DeliveryTarget::LocalStorage));
    if !has_external {
        text.push_str(&format!(
            "\n\n{heading}: Swage only (no external destinations)."
        ));
    } else {
        let lines: Vec<String> = targets
            .iter()
            .map(|target| format!("- {}", describe_delivery_target(target)))
            .collect();
        text.push_str(&format!("\n\n{heading}:\n\n{}", lines.join("\n")));
    }
}

/// Human-readable description of a stored schedule's output destinations.
pub(crate) fn append_stored_delivery_routing(text: &mut String, heading: &str, raw: &Value) {
    match serde_json::from_value::<DeliveryRoutingRequest>(raw.clone()) {
        Ok(routing) => append_delivery_routing(text, heading, &routing),
        Err(_) => text.push_str(&format!("\n\n{heading}: unreadable stored destinations.")),
    }
}

/// Append output destinations only when the stored schedule sends outside Swage.
pub(crate) fn append_external_delivery_routing(text: &mut String, heading: &str, raw: &Value) {
    let Ok(routing) = serde_json::from_value::<DeliveryRoutingRequest>(raw.clone()) else {
        return;
    };
    let targets = delivery_targets_for_display(&routing);
    if targets
        .iter()
        .any(|target| !matches!(target, DeliveryTarget::LocalStorage))
    {
        append_delivery_routing(text, heading, &routing);
    }
}

pub(crate) fn describe_timing(kind: swage_storage::ScheduleKind, expression: &str) -> String {
    match kind {
        swage_storage::ScheduleKind::OneShot => format!("once at {expression}"),
        swage_storage::ScheduleKind::Interval => {
            if expression.to_ascii_lowercase().starts_with("every ") {
                expression.to_owned()
            } else {
                format!("every {expression}")
            }
        }
        swage_storage::ScheduleKind::Cron => format!("on cron {expression}"),
    }
}

pub(crate) fn describe_spec(spec: &wire::ScheduleSpec) -> String {
    match spec {
        wire::ScheduleSpec::OneShot { at } => {
            describe_timing(swage_storage::ScheduleKind::OneShot, at)
        }
        wire::ScheduleSpec::Interval { every } => {
            describe_timing(swage_storage::ScheduleKind::Interval, every)
        }
        wire::ScheduleSpec::Cron { cron } => {
            describe_timing(swage_storage::ScheduleKind::Cron, cron)
        }
    }
}

fn spec_matches_stored(
    spec: &wire::ScheduleSpec,
    kind: swage_storage::ScheduleKind,
    expression: &str,
) -> bool {
    match (spec, kind) {
        (wire::ScheduleSpec::OneShot { at }, swage_storage::ScheduleKind::OneShot) => {
            at == expression
        }
        (wire::ScheduleSpec::Interval { every }, swage_storage::ScheduleKind::Interval) => {
            describe_timing(kind, every) == describe_timing(kind, expression)
        }
        (wire::ScheduleSpec::Cron { cron }, swage_storage::ScheduleKind::Cron) => {
            cron == expression
        }
        _ => false,
    }
}

/// Append the resulting timing for a `schedule` create or update call,
/// shared between `VersionReview` and `wording::schedule_words`.
pub(crate) fn append_call_timing(
    text: &mut String,
    arguments: &Value,
    existing: Option<&swage_storage::Schedule>,
) {
    if arguments.get("timing").is_some()
        && let Ok(spec) = build_spec(arguments)
    {
        let heading = match existing {
            Some(schedule) if !spec_matches_stored(&spec, schedule.kind, &schedule.expression) => {
                "New timing"
            }
            _ => "Timing",
        };
        text.push_str(&format!("\n\n{heading}: {}.", describe_spec(&spec)));
    } else if let Some(schedule) = existing {
        text.push_str(&format!(
            "\n\nTiming: {}.",
            describe_timing(schedule.kind, &schedule.expression)
        ));
    }
}

/// Append the resulting destinations for a `schedule` create or update call,
/// shared between `VersionReview` and `wording::schedule_words`.
pub(crate) fn append_call_delivery_routing(
    text: &mut String,
    arguments: &Value,
    existing: Option<&swage_storage::Schedule>,
) {
    match build_routing(arguments) {
        Ok(Some(new_routing)) => {
            let changed = existing.is_some_and(|schedule| {
                serde_json::from_value::<DeliveryRoutingRequest>(schedule.delivery_routing.clone())
                    .ok()
                    .is_none_or(|old| !same_routing(&old, &new_routing))
            });
            let heading = if changed {
                "New destinations"
            } else {
                "Sends output to"
            };
            append_delivery_routing(text, heading, &new_routing);
        }
        Ok(None) => match existing {
            Some(schedule) => {
                append_stored_delivery_routing(text, "Sends output to", &schedule.delivery_routing);
            }
            None => append_delivery_routing(
                text,
                "Sends output to",
                &DeliveryRoutingRequest::local_only(),
            ),
        },
        Err(_) => {}
    }
}

struct CreateSchedulePlan {
    request: wire::CreateScheduleRequest,
    needs: Vec<Resource>,
    identity: Value,
    note: String,
}

struct UpdateSchedulePlan {
    schedule_id: Uuid,
    before_work_digest: Value,
    request: wire::UpdateScheduleRequest,
    needs: Vec<Resource>,
    identity: Value,
    note: String,
}

struct ExistingScheduleActionPlan {
    work_digest: Value,
    identity: Value,
    note: String,
}

struct StopScriptPlan {
    run_id: Uuid,
    identity: Value,
    note: String,
}

struct SendAgainPlan {
    schedule_id: Uuid,
    run_id: Uuid,
    destination: Option<u32>,
    expected: Vec<wire::ExpectedDelivery>,
    identity: Value,
    note: String,
}

async fn resolve_existing_action_plan(
    state: &AppState,
    action: &str,
    params: &Value,
) -> Result<ExistingScheduleActionPlan, ToolError> {
    let schedule_id = schedule_id(params)?;
    let existing = state
        .storage
        .get_schedule(schedule_id)
        .await
        .map_err(|error| map_service_error(SCHEDULE_TOOL, error.into()))?
        .ok_or_else(|| invalid(SCHEDULE_TOOL, format!("no schedule with id {schedule_id}")))?;
    let work_digest = swage_storage::model::schedule_work_digest(&existing);
    let identity = json!({
        "action": action,
        "schedule_id": schedule_id,
        "work_digest": work_digest,
    });
    let mut note = format!("Instructions:\n\n{}", existing.message);
    note.push_str(&format!(
        "\n\nTiming: {}.",
        describe_timing(existing.kind, &existing.expression)
    ));
    append_resolved_work(
        &mut note,
        existing.script.as_ref(),
        false,
        existing.gate.as_ref(),
        false,
    );
    append_stored_delivery_routing(&mut note, "Sends output to", &existing.delivery_routing);
    Ok(ExistingScheduleActionPlan {
        work_digest,
        identity,
        note,
    })
}

async fn resolve_stop_script_plan(
    state: &AppState,
    params: &Value,
) -> Result<StopScriptPlan, ToolError> {
    let schedule_id = schedule_id(params)?;
    let existing = state
        .storage
        .get_schedule(schedule_id)
        .await
        .map_err(|error| map_service_error(SCHEDULE_TOOL, error.into()))?
        .ok_or_else(|| invalid(SCHEDULE_TOOL, format!("no schedule with id {schedule_id}")))?;
    let run_id = crate::schedule::running_script_run_id(state, schedule_id).ok_or_else(|| {
        invalid(
            SCHEDULE_TOOL,
            "This schedule is running no script now. It may have just ended.",
        )
    })?;
    let run_script = state
        .storage
        .get_schedule_run(run_id)
        .await
        .ok()
        .flatten()
        .and_then(|run| run.script)
        .map(|script| script.script);
    let identity = json!({
        "action": "stop_script",
        "schedule_id": schedule_id,
        "run_id": run_id,
    });
    let mut note = format!("Run: {run_id}\n\nInstructions:\n\n{}", existing.message);
    append_resolved_work(
        &mut note,
        run_script.as_ref().or(existing.script.as_ref()),
        false,
        None,
        false,
    );
    Ok(StopScriptPlan {
        run_id,
        identity,
        note,
    })
}

fn parse_send_again_params(params: &Value) -> Result<(Uuid, Uuid, Option<u32>), ToolError> {
    let schedule_id = schedule_id(params)?;
    let run_id = parse_uuid(
        SCHEDULE_TOOL,
        "run_id",
        required_str(SCHEDULE_TOOL, params, "run_id")?,
    )?;
    let destination = params
        .get("destination")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_u64()
                .and_then(|position| u32::try_from(position).ok())
                .ok_or_else(|| {
                    invalid(
                        SCHEDULE_TOOL,
                        "`destination` is the `position` of one of the run's `deliveries`"
                            .to_owned(),
                    )
                })
        })
        .transpose()?;
    Ok((schedule_id, run_id, destination))
}

async fn resolve_send_again_plan(
    state: &AppState,
    params: &Value,
) -> Result<SendAgainPlan, ToolError> {
    let (schedule_id, run_id, destination) = parse_send_again_params(params)?;
    let (schedule, _run, again) =
        crate::schedule::resolve_send_again_targets(state, schedule_id, run_id, destination)
            .await
            .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
    let expected: Vec<wire::ExpectedDelivery> = again
        .iter()
        .map(|delivery| wire::ExpectedDelivery {
            position: delivery.position,
            at: delivery.updated_at,
        })
        .collect();
    let expected_identity: Vec<Value> = again
        .iter()
        .map(|delivery| {
            json!({
                "position": delivery.position,
                "at": delivery.updated_at,
                "status": delivery.status,
                "target": delivery.target,
            })
        })
        .collect();
    let identity = json!({
        "action": "send_again",
        "schedule_id": schedule_id,
        "run_id": run_id,
        "destination": destination,
        "expected": expected_identity,
    });
    let lines: Vec<String> = again
        .iter()
        .map(|delivery| {
            let label = serde_json::from_value::<DeliveryTarget>(delivery.target.clone())
                .map(|target| describe_delivery_target(&target))
                .unwrap_or_else(|_| format!("Destination {}", delivery.position));
            let state_words = match delivery.status {
                wire::RunDeliveryStatus::Uncertain => "uncertain — may already have arrived",
                wire::RunDeliveryStatus::Waiting if delivery.received_bytes > 0 => {
                    "partly received"
                }
                wire::RunDeliveryStatus::Waiting => "not sent yet",
                wire::RunDeliveryStatus::Failed if delivery.received_bytes > 0 => {
                    "failed after partial delivery"
                }
                wire::RunDeliveryStatus::Failed => "failed",
                wire::RunDeliveryStatus::Sending => "sending",
                wire::RunDeliveryStatus::Sent => "sent",
                wire::RunDeliveryStatus::NotSent => "not sent",
            };
            format!("- {label} ({state_words})")
        })
        .collect();
    let note = format!(
        "Run: {run_id}\n\nSchedule: {}\n\nWill send again to:\n\n{}",
        schedule.message,
        lines.join("\n")
    );
    Ok(SendAgainPlan {
        schedule_id,
        run_id,
        destination,
        expected,
        identity,
        note,
    })
}

async fn resolve_create_plan(
    state: &AppState,
    params: &Value,
    calling_session_id: Uuid,
) -> Result<CreateSchedulePlan, ToolError> {
    let message = required_str(SCHEDULE_TOOL, params, "message")?.to_owned();
    let spec = build_spec(params)?;
    let session = build_session(
        state.storage.as_ref(),
        state.topic_store.as_ref(),
        params,
        calling_session_id,
    )
    .await?;
    let gate = build_gate(params)?;
    let routing = build_routing(params)?;
    let needs = runs_need(state, params).await?;
    let script = build_script(params, None)?;

    let request = wire::CreateScheduleRequest {
        message: message.clone(),
        spec: spec.clone(),
        session: session.clone(),
        routing: routing.clone(),
        gate: gate.clone(),
        script: script.clone(),
    };
    let identity = json!({
        "action": "create",
        "message": message,
        "spec": spec,
        "session": session,
        "routing": routing,
        "gate": gate,
        "script": script,
        "runs_need": needs.iter().map(ToString::to_string).collect::<Vec<_>>(),
    });
    let mut note = format!("Instructions:\n\n{message}");
    note.push_str(&format!("\n\nTiming: {}.", describe_spec(&spec)));
    append_resolved_work(&mut note, script.as_ref(), false, gate.as_ref(), false);
    let effective_routing = routing
        .clone()
        .unwrap_or_else(DeliveryRoutingRequest::local_only);
    append_delivery_routing(&mut note, "Sends output to", &effective_routing);
    if !needs.is_empty() {
        note.push_str(&format!(
            "\n\nRuns need: {}.",
            needs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(CreateSchedulePlan {
        request,
        needs,
        identity,
        note,
    })
}

async fn resolve_update_plan(
    state: &AppState,
    params: &Value,
) -> Result<UpdateSchedulePlan, ToolError> {
    let schedule_id = parse_uuid(
        SCHEDULE_TOOL,
        "schedule_id",
        required_str(SCHEDULE_TOOL, params, "schedule_id")?,
    )?;
    let existing = state
        .storage
        .get_schedule(schedule_id)
        .await
        .map_err(|error| map_service_error(SCHEDULE_TOOL, error.into()))?
        .ok_or_else(|| invalid(SCHEDULE_TOOL, format!("no schedule with id {schedule_id}")))?;
    let spec = if params.get("timing").is_some() {
        Some(build_spec(params)?)
    } else {
        None
    };
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let gate = build_gate_update(params)?;
    let routing = build_routing(params)?;
    let needs = runs_need(state, params).await?;
    let script = build_script_update(state, params, schedule_id).await?;
    let changed_agent = params
        .get("agent_id")
        .map(|_| required_str(SCHEDULE_TOOL, params, "agent_id").map(str::to_owned))
        .transpose()?;

    let resulting_message = message.clone().unwrap_or_else(|| existing.message.clone());
    let (resulting_script, removed_script) = match &script {
        Some(wire::ScheduleScriptUpdate::Set(s)) => (Some(s.clone()), false),
        Some(wire::ScheduleScriptUpdate::Clear) => (None, true),
        None => (existing.script.clone(), false),
    };
    let (resulting_gate, cleared_gate) = match &gate {
        Some(wire::ScheduleGateUpdate::Set(g)) => (Some(g.clone()), false),
        Some(wire::ScheduleGateUpdate::Clear) => (None, true),
        None => (existing.gate.clone(), false),
    };

    let request = wire::UpdateScheduleRequest {
        agent_id: changed_agent.clone(),
        message: message.clone(),
        spec: spec.clone(),
        routing: routing.clone(),
        expected_routing: None,
        gate: gate.clone(),
        script: script.clone(),
    };
    let before_work_digest = swage_storage::model::schedule_work_digest(&existing);
    let identity = json!({
        "action": "update",
        "schedule_id": schedule_id,
        "existing_work": before_work_digest,
        "existing_expression": existing.expression,
        "existing_routing": existing.delivery_routing,
        "agent_id": changed_agent,
        "resulting_message": resulting_message,
        "spec": spec,
        "routing": routing,
        "resulting_gate": resulting_gate,
        "resulting_script": resulting_script,
        "runs_need": needs.iter().map(ToString::to_string).collect::<Vec<_>>(),
    });
    let mut note = String::new();
    if let Some(new_msg) = &message
        && new_msg != &existing.message
    {
        note.push_str(&format!("New instructions:\n\n{new_msg}"));
    } else {
        note.push_str(&format!("Instructions:\n\n{}", existing.message));
    }
    match &spec {
        Some(new_spec) if !spec_matches_stored(new_spec, existing.kind, &existing.expression) => {
            note.push_str(&format!("\n\nNew timing: {}.", describe_spec(new_spec)));
        }
        Some(same_spec) => {
            note.push_str(&format!("\n\nTiming: {}.", describe_spec(same_spec)));
        }
        None => {
            note.push_str(&format!(
                "\n\nTiming: {}.",
                describe_timing(existing.kind, &existing.expression)
            ));
        }
    }
    append_resolved_work(
        &mut note,
        resulting_script.as_ref(),
        removed_script,
        resulting_gate.as_ref(),
        cleared_gate,
    );
    match &routing {
        Some(new_routing) => {
            let existing_routing =
                serde_json::from_value::<DeliveryRoutingRequest>(existing.delivery_routing.clone())
                    .ok();
            let heading = if existing_routing
                .as_ref()
                .is_none_or(|old| !same_routing(old, new_routing))
            {
                "New destinations"
            } else {
                "Sends output to"
            };
            append_delivery_routing(&mut note, heading, new_routing);
        }
        None => {
            append_stored_delivery_routing(
                &mut note,
                "Sends output to",
                &existing.delivery_routing,
            );
        }
    }
    if !needs.is_empty() {
        note.push_str(&format!(
            "\n\nRuns need: {}.",
            needs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(UpdateSchedulePlan {
        schedule_id,
        before_work_digest,
        request,
        needs,
        identity,
        note,
    })
}

#[async_trait]
impl VersionReview for ScheduleTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        let state = gateway_state(SCHEDULE_TOOL, ctx)?;
        match params.get("action").and_then(Value::as_str) {
            Some("create") => {
                let session_id = parse_uuid(SCHEDULE_TOOL, "session", ctx.session_id())?;
                let plan = resolve_create_plan(state, params, session_id).await?;
                Ok(Some(ReviewedVersion::new(&plan.identity, plan.note)))
            }
            Some("update") => {
                let plan = resolve_update_plan(state, params).await?;
                Ok(Some(ReviewedVersion::new(&plan.identity, plan.note)))
            }
            Some(action @ ("run_now" | "resume" | "remove" | "pause")) => {
                let plan = resolve_existing_action_plan(state, action, params).await?;
                Ok(Some(ReviewedVersion::new(&plan.identity, plan.note)))
            }
            Some("stop_script") => {
                let plan = resolve_stop_script_plan(state, params).await?;
                Ok(Some(ReviewedVersion::new(&plan.identity, plan.note)))
            }
            Some("send_again") => {
                let plan = resolve_send_again_plan(state, params).await?;
                Ok(Some(ReviewedVersion::new(&plan.identity, plan.note)))
            }
            _ => Ok(None),
        }
    }
}

#[async_trait]
impl Tool for ScheduleTool {
    fn effect(&self, params: &Value) -> swage_tool::session_policy::CallEffect {
        use swage_tool::session_policy::CallEffect;
        if matches!(
            params.get("action").and_then(Value::as_str),
            Some("list" | "runs")
        ) {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    fn name(&self) -> &str {
        SCHEDULE_TOOL
    }

    fn description(&self) -> &str {
        "Create and manage standing schedules — recurring or one-off background work the \
         gateway runs on its own clock, whether or not this conversation is still open. Set \
         `action` to create, list, update, pause, resume, remove, run_now, stop_script, \
         send_again or runs.\n\n\
         You choose where each run executes with `session` (required on create). Almost always \
         set it to `fresh`: every run gets its own new session, opened with just the task and the \
         previous run's outcome — a clean, minimal context each time, not the entire history of \
         the conversation that set it up. Do not reach for a running session to carry a repeating \
         job; a fresh schedule is how repeating work stays isolated and cheap. Set `session` to \
         `continuation` only when the job genuinely must build on one specific ongoing thread. To \
         make THIS session resume once after a wait, use `wake_me_later` instead — that is a \
         self-continuation, not a standing schedule.\n\n\
         Give the schedule a `script` whenever a cheap command can tell whether there is \
         anything to do, or can do the whole job. Each run starts with the script, and a model \
         is called only when the script leaves something for one. New mail, a changed page, a \
         failed job or a figure past its limit can be looked for this way every minute at no \
         model cost, and a reading or a listing the person wants as it stands needs no model at \
         all. People ask for the result and seldom mention a script, so see the chance yourself, \
         write the script, and tell them what it checks. Where telling takes judgement, use \
         `gate_model` instead, or after a script that rules out the runs with nothing new.\n\n\
         Creating a schedule writes a durable record attributed to you (the calling agent) and \
         starts the clock immediately; each run is recorded in the schedule's run history. \
         Removing one is permanent. Cron expressions are evaluated in UTC.\n\n\
         Nobody is there to answer while a run works. When creating or updating a schedule, \
         declare the administrator commands its agent will need in `administrator_commands` \
         and name anything else that may need approval in `runs_need`. Swage asks the person \
         once for all the runs. Explain what the runs need and why alongside Swage's own \
         question. If a run needs approval for something you left out, Swage asks then and \
         that part of the work waits for the answer."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "update", "pause", "resume", "remove", "run_now", "stop_script", "send_again", "runs"],
                    "description": "create: define a new schedule. list: return every schedule \
                                    with its status, next run time, and creator, and the \
                                    chats the person has linked to Swage. update: change an \
                                    existing schedule's task, timing, script, or gate (a gate may name files under the session's workspace to look at before deciding). pause: stop future \
                                    runs without deleting the schedule. resume: re-arm a paused \
                                    schedule from its stored timing. remove: delete a schedule \
                                    permanently. run_now: start one run at once, outside the \
                                    schedule's timing, and return that run once it is under way, \
                                    or skipped, stopped or failed, without waiting for it to end. Where the \
                                    schedule has a script, that is once the script has ended, \
                                    and the run shows its exit status and what it wrote; a \
                                    script still going after 10 seconds goes on, and `runs` \
                                    shows how it ended. \
                                    stop_script: stop the script the schedule is running now, \
                                    with everything the script started. That run ends there, \
                                    recorded as stopped by an agent: no agent is woken and \
                                    nothing is sent. What the script had already changed stays \
                                    changed. The schedule and its timing stay as they are, so \
                                    any later run starts the script again unless you pause or \
                                    change the schedule. Returns `status` (`stopped`), `schedule_id` \
                                    and `run_id`; refused when the schedule is running no \
                                    script, which may have just ended. send_again: send what the \
                                    run named by `run_id` kept to each destination it did not \
                                    reach, or only to the one `destination` names, without \
                                    running the agent or the script again, as run_now would. It \
                                    goes where that run was to send it, so a change made to \
                                    `routing` since then does not redirect it. Returns the run; \
                                    refused when nothing that run sent is still waiting to \
                                    arrive. Where a destination it sends to still cannot be \
                                    reached, the call fails with the reason. With no \
                                    `destination`, any other has been sent to all the same, and \
                                    another send_again goes only to what is left; one that may \
                                    have received it already is sent to again only once nothing \
                                    else is left. The run's `deliveries` mark with \
                                    `next_to_send` each one such a call would go to. runs: return the \
                                    schedule's recorded runs with their outcomes, and in each one's `deliveries` whether what it sent \
                                    reached each destination, with the `problem` where it did not."
                },
                "schedule_id": {
                    "type": "string",
                    "description": "The schedule's UUID, from a create result or a list entry. \
                                    Required for update, pause, resume, remove, run_now, \
                                    stop_script, send_again and runs; ignored otherwise."
                },
                "run_id": {
                    "type": "string",
                    "description": "The UUID of the run whose output to send again: a run's `id` \
                                    from `runs`, or `undelivered.run_id` on a schedule from \
                                    `list`, which is there while the latest run with anything to \
                                    send has not reached every destination. Required for send_again; ignored otherwise."
                },
                "destination": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "For send_again only, and ignored otherwise: the one \
                                    destination to send to. Where a schedule's runs send is set \
                                    in `routing`. Give the `position` of an entry in the run's \
                                    `deliveries` from `runs`, or in `undelivered.deliveries` on \
                                    a schedule from `list`. Read it from the entry and do not \
                                    count entries, because `list` leaves out destinations that \
                                    lack nothing and those no longer in `routing`. Name a \
                                    destination to try it whatever else is outstanding, for \
                                    example while another address keeps refusing. No other is \
                                    sent to, and the schedule is not changed. It is sent to even \
                                    where it may already have the message (`status` is \
                                    `uncertain`), so the message can arrive there twice. The \
                                    call succeeds or fails on this destination alone, and is \
                                    refused, with nothing sent, where the run has no such \
                                    destination or this one lacks nothing. Omit it to send to \
                                    every delivery marked `next_to_send`."
                },
                "message": {
                    "type": "string",
                    "description": "The task each run asks the agent to do, written as a \
                                    self-contained brief — the run's session will not have this \
                                    conversation's context. Required for create; on update, \
                                    replaces the existing task."
                },
                "timing": {
                    "type": "string",
                    "enum": ["once", "every", "cron"],
                    "description": "How the schedule fires. once: a single moment (set `at`). \
                                    every: a fixed interval (set `every`). cron: a cron pattern \
                                    (set `cron`). Required for create; on update, changing it \
                                    re-arms the schedule from now."
                },
                "at": {
                    "type": "string",
                    "description": "For timing=once: the RFC 3339 instant to fire at, as an \
                                    absolute UTC timestamp. A future instant fires then; an instant \
                                    already in the past is accepted and runs at the next tick — set \
                                    it in the past deliberately to run once, right away."
                },
                "every": {
                    "type": "string",
                    "description": "For timing=every: a recurrence of the form 'every N seconds', \
                                    'every N minutes', 'every N hours', or 'every N days' (the \
                                    literal word 'every' is required). The first run happens one \
                                    interval from now."
                },
                "cron": {
                    "type": "string",
                    "description": "For timing=cron: a cron expression evaluated in UTC. Fires at \
                                    every matching instant."
                },
                "session": {
                    "type": "string",
                    "enum": ["fresh", "continuation"],
                    "description": "Which session each run executes in, fixed at creation. fresh: \
                                    a new session in the selected topic, or the general scope, \
                                    for `agent_id`, opened with only \
                                    the task and the last run's outcome — the isolated, recommended \
                                    choice for recurring work. continuation: reuse the existing \
                                    `continuation_session_id`, running as whatever agent it \
                                    currently holds — pick this only when runs must build on one \
                                    specific thread. Required for create (there is no default); \
                                    cannot be changed after (remove and recreate to move a \
                                    schedule)."
                },
                "topic_id": {
                    "type": ["string", "null"],
                    "description": "For session=fresh: the UUID of the topic each new run's \
                                    session is created in. Omit it to use this conversation's \
                                    scope; set null for the general scope."
                },
                "agent_id": {
                    "type": "string",
                    "description": "For session=fresh: the id of the agent each new run executes \
                                    as. Fixed when the schedule is created; to change it, create \
                                    a new schedule with that agent."
                },
                "continuation_session_id": {
                    "type": "string",
                    "description": "For session=continuation: the UUID of the existing session \
                                    every run continues."
                },
                "administrator_commands": {
                    "type": "array",
                    "items": crate::tool::administrator::definition::parameters(),
                    "description": ADMINISTRATOR_COMMANDS_DESCRIPTION
                },
                "runs_need": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "For create and update, name what may need the person's yes \
                                    beyond the commands and logins in `administrator_commands`. \
                                    `administrator` asks for general administrator rights. \
                                    For specific commands use `administrator_commands` alone. \
                                    `unconfined`: running something outside Swage's \
                                    limits. `login:<name>`: a stored login, by the name the \
                                    person gave it. `folder:<absolute path>`: a folder to \
                                    change files in, or `folder.read:<absolute path>` to read \
                                    alone; private keys go by the folder they are in. \
                                    `site:<host>`: a site in the browser. \
                                    `service:<socket path>`: a service on this machine, \
                                    Docker's among them. \
                                    `tool:<name>`: a tool the person is asked about. Name only \
                                    what the runs will use. Where you cannot tell whether one \
                                    of those waits, name it: what needs no yes, or already has \
                                    one, is not asked about.\n\n\
                                    The result's `asked_for` lists what the person has just \
                                    been asked for, and is absent where nothing had to be \
                                    asked. The schedule is already running on its clock then, \
                                    and goes without those things until they say yes. The \
                                    schedule's `allowed` is what they have said yes to. It \
                                    stays when the instructions change, and Swage tells the \
                                    person so. On update, name here whatever the new \
                                    instructions need besides."
                },
                "gate_model": {
                    "type": "string",
                    "description": "Optional. A cheap model (a catalogue id or alias) that checks \
                                    before each clock-triggered run whether the work is actually \
                                    needed, skipping the run when nothing has changed. On create, \
                                    supplying it installs the gate; omit for no gate. On update it \
                                    takes effect only together with gate_action=set — gate_model \
                                    alone changes nothing."
                },
                "gate_criteria": {
                    "type": "string",
                    "description": "Optional, only meaningful with gate_model: a sentence telling \
                                    the gate what counts as work needed. Omitted, the gate judges \
                                    from the task and the previous outcome alone. A criterion \
                                    about a file or other workspace state needs that state \
                                    declared in gate_observe_files or printed by `script`: with \
                                    neither, the schedule is created with a gate_warnings flag, \
                                    and the gate skips such a criterion rather than guess."
                },
                "gate_observe_files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional, with gate_model: paths, relative to the session's \
                                    workspace, whose presence, size and opening lines the gate is \
                                    shown before it decides — what makes a criterion like 'only \
                                    when inbox/todo.txt is non-empty' decidable rather than \
                                    guessed. The schedule's session must have a trusted \
                                    workspace to read them from, or the gate is refused."
                },
                "gate_action": {
                    "type": "string",
                    "enum": ["set", "clear"],
                    "description": "For update only: set installs or replaces the gate from \
                                    gate_model/gate_criteria; clear removes any existing gate. \
                                    Omit to leave the gate unchanged."
                },
                "script": {
                    "type": "string",
                    "description": "Optional. Shell text, read by `sh`, that each run starts with, \
                                    before any gate or model. It runs as a shell command of the \
                                    run's own agent, in that agent's working folder and under its \
                                    permissions. A folder, a website, a local service or a stored \
                                    login (fetched with `swage-login`) that the script uses and \
                                    that agent was not given has to be named in `script_needs`. \
                                    Nobody is there to approve anything: whatever that agent would \
                                    have to ask for, and the person has not allowed this schedule, \
                                    fails the run, so also name anything that waits for the \
                                    person's yes in `runs_need`.\n\n\
                                    Exit status 0 says the check worked, whether or not it found \
                                    anything, and `script_then` says what follows. Any other \
                                    status, running out of time or being refused fails the run: no \
                                    model is called, and the failure is reported. So let a check \
                                    that broke end the script with a non-zero status, because a \
                                    hidden error looks like nothing to do; left to itself, `sh` \
                                    gives only the status of the last command, or of the last one \
                                    in a pipe. And end with 0 when nothing was found: `grep`, for \
                                    one, exits 1 when it matches nothing.\n\n\
                                    Standard output is what is passed on; standard error is \
                                    kept with the run, and when the script fails its opening is \
                                    quoted in the message sent to `routing`. A woken agent is given all of the output, \
                                    and a gate its first 2,000 characters, so print what they need \
                                    and no more. To remember something between runs, such as the \
                                    last item seen, keep it in a file in the working folder. With \
                                    session=fresh and no workspace, that folder is the schedule's \
                                    own and lasts between runs, but the woken agent works in a \
                                    different one, so print what a file holds and not its relative \
                                    path.\n\n\
                                    Try a new script out with run_now, which makes a real run: it \
                                    wakes the agent or delivers where the script leads to that. On \
                                    update, this replaces the script's text, and any script \
                                    parameter you omit keeps its present value."
                },
                "script_then": {
                    "type": "string",
                    "enum": ["wake_agent", "deliver_output"],
                    "description": "What follows a script that exits 0. wake_agent, the default: \
                                    the agent is given `message` and what the script printed, so \
                                    write `message` as the work to do with that output. A script \
                                    that finds nothing to do prints {\"wakeAgent\": false} as its \
                                    last line, with nothing else in it, and the run ends with no \
                                    model called. Otherwise the run continues even when nothing \
                                    was printed, but a gate can still skip it before the agent wakes. \
                                    deliver_output: the script is the whole job. What it printed \
                                    goes to `routing` as it stands, with no model called, and \
                                    printing nothing sends nothing, as does ending with the \
                                    line {\"wakeAgent\": false}. `message` is then only the \
                                    schedule's name to the person. deliver_output cannot be \
                                    combined with a gate: to change a gated schedule to it, send \
                                    gate_action=clear in the same update."
                },
                "script_timeout_secs": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "maximum": wire::MAX_SCRIPT_TIMEOUT_SECS,
                    "description": "How long the script may run, in whole seconds, before it is \
                                    stopped and the run fails. If never set, it is the agent's \
                                    usual limit for a shell command; on update, null goes back \
                                    to that limit."
                },
                "script_needs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "What the script uses that the run's agent was not given, each \
                                    thing by its name, as in a call's `needs`. The runs are held to \
                                    your limits as well as that agent's, so name too what that agent \
                                    has and you were not given.\n\
                                    - `folder:<path>`: write in a folder and everything inside it. \
                                    `folder.read:<path>`: only read there. The path is absolute or \
                                    starts with `~/`, and the folder has to exist before the run.\n\
                                    - `site:<host>`: a website, by its host name alone.\n\
                                    - `service:<path>`: a local service, by the path of its socket or \
                                    of a folder of sockets.\n\
                                    - `login:<name>`: a stored login that the script fetches with \
                                    `swage-login`, by the name the person gave it (matching \
                                    `runs_need`).\n\
                                    - `unconfined`: run the script outside Swage's sandbox, where it \
                                    cannot work inside it.\n\
                                    The names stay with the schedule, and each run settles them \
                                    before the script starts, as that agent's own call would. Nobody \
                                    is there to say yes: anything named here that waits for the \
                                    person's yes — such as `unconfined`, a private folder holding \
                                    keys, or a login that asks before use — still needs their \
                                    approval for the schedule (for instance by also naming it in \
                                    `runs_need`). Where something still waits for a yes, or cannot \
                                    be had at all, none of the script runs, and the run fails and \
                                    says which. Name only what the script uses: the folder it is in, \
                                    and not a wider one.\n\n\
                                    On update, a list replaces the names the schedule has, an empty \
                                    list removes them, and leaving this out keeps them."
                },
                "remove_script": {
                    "type": "boolean",
                    "description": "For update only: true removes the schedule's script, so that \
                                    each run goes straight to the gate, if there is one, and the \
                                    agent. Any other script parameter in the same call is ignored."
                },
                "routing": {
                    "type": "object",
                    "description": "Where each completed run's output should go. Use channel for \
                                    a chat, local_storage to retain output locally, or webhook to \
                                    send it to an HTTPS endpoint. The action `list` returns the \
                                    chats the person has linked under `linked_chats`, and the \
                                    `target` of each can be given as a destination as it stands, \
                                    so look there before asking the person for a chat id. One \
                                    whose integration is dev_dm or dev_thread is for development, \
                                    and nothing sent to it reaches anybody. Schedules have no \
                                    originating channel, so deliver_to_origin defaults to false. \
                                    home_target names one primary destination; explicit_targets \
                                    is an object whose freely chosen labels name additional \
                                    destinations; store_local_output also retains a local copy. On \
                                    create, omit routing for the existing local-only default. On \
                                    update, omit it to leave delivery unchanged.",
                    "properties": {
                        "deliver_to_origin": {
                            "type": "boolean",
                            "description": "Whether to deliver back to the initiating channel. \
                                            Optional and defaults to false for schedules because \
                                            their runs have no channel origin."
                        },
                        "home_target": nullable_delivery_target_schema(),
                        "explicit_targets": {
                            "type": "object",
                            "description": "Additional destinations that should each receive the \
                                            completed output, keyed by any short unique label. The \
                                            labels identify entries only and are not persisted.",
                            "additionalProperties": delivery_target_schema()
                        },
                        "store_local_output": {
                            "type": "boolean",
                            "description": "Also retain each completed output in local storage."
                        }
                    },
                    "additionalProperties": false
                }
            },
            "required": ["action"]
        })
    }

    /// The schedule service lives in the gateway process; run there rather than
    /// in the sandbox child, which has no gateway state.
    fn requires_device_execution(&self) -> bool {
        true
    }

    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        if params["action"] == "update" {
            crate::schedule::validate_schedule_agent_update(params.get("agent_id").is_some())
                .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        }
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let state = gateway_state(SCHEDULE_TOOL, ctx)?;
        let action = required_str(SCHEDULE_TOOL, &params, "action")?;
        let session_id = parse_uuid(SCHEDULE_TOOL, "session", ctx.session_id())?;
        let asked_in = AskedIn {
            session_id,
            asker: Asker::of_tool(ctx),
        };
        let reviewed = ctx.reviewed_version();
        match action {
            "create" => {
                let limits = limits_of(SCHEDULE_TOOL, ctx).await?;
                let turn_id = ctx.turn_id();
                self.create(
                    state,
                    &params,
                    ctx.agent_id(),
                    asked_in,
                    limits,
                    turn_id,
                    reviewed.as_deref(),
                )
                .await
            }
            "list" => self.list(state).await,
            "update" => {
                let limits = limits_of(SCHEDULE_TOOL, ctx).await?;
                let turn_id = ctx.turn_id();
                self.update(
                    state,
                    &params,
                    ctx.agent_id(),
                    asked_in,
                    limits,
                    turn_id,
                    reviewed.as_deref(),
                )
                .await
            }
            "pause" => {
                self.pause(state, &params, session_id, reviewed.as_deref())
                    .await
            }
            "resume" => {
                let limits = limits_of(SCHEDULE_TOOL, ctx).await?;
                self.resume(state, &params, asked_in, limits, reviewed.as_deref())
                    .await
            }
            "remove" => {
                self.remove(state, &params, session_id, reviewed.as_deref())
                    .await
            }
            "run_now" => {
                let caller = AgentCaller::from_tool(SCHEDULE_TOOL, ctx)?;
                self.run_now(state, &params, caller, reviewed.as_deref())
                    .await
            }
            "stop_script" => {
                let caller = AgentCaller::from_tool(SCHEDULE_TOOL, ctx)?;
                self.stop_script(state, &params, caller, reviewed.as_deref())
                    .await
            }
            "send_again" => {
                let caller = AgentCaller::from_tool(SCHEDULE_TOOL, ctx)?;
                self.send_again(state, &params, caller, reviewed.as_deref())
                    .await
            }
            "runs" => self.runs(state, &params).await,
            other => Err(invalid(
                SCHEDULE_TOOL,
                format!(
                    "unknown action '{other}': use create, list, update, pause, resume, remove, \
                     run_now, stop_script, send_again, or runs"
                ),
            )),
        }
    }
}

/// The limits the calling agent hands on with a schedule's runs.
async fn limits_of(tool: &'static str, ctx: &dyn ToolContext) -> Result<Limits, ToolError> {
    Ok(AgentCaller::from_tool(tool, ctx)?.limits().await)
}

impl ScheduleTool {
    async fn create(
        &self,
        state: &AppState,
        params: &Value,
        agent_id: &str,
        asked_in: AskedIn,
        limits: Limits,
        turn_id: Option<Uuid>,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let plan = resolve_create_plan(state, params, asked_in.session_id).await?;
        if let Some(reviewed) = reviewed
            && swage_core::canonical_json_hash(&plan.identity) != reviewed
        {
            return Err(invalid(
                SCHEDULE_TOOL,
                "this schedule changed while waiting for your answer, so nothing was saved. \
                 Review it again before retrying.",
            ));
        }
        let creator = ScheduleCreator::Agent {
            agent_id: agent_id.to_owned(),
        };
        let schedule = crate::schedule::create_schedule_change(
            state,
            plan.request,
            creator,
            SCHEDULE_TOOL,
            Some(asked_in),
            limits,
        )
        .await
        .map_err(|error| map_change_error(SCHEDULE_TOOL, error))?;
        asked_about(
            state,
            params,
            agent_id,
            asked_in.session_id,
            turn_id,
            schedule,
            &plan.needs,
        )
        .await
    }

    async fn list(&self, state: &AppState) -> Result<Value, ToolError> {
        let response = crate::schedule::list_schedules(state)
            .await
            .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        let linked = crate::onboarding::list_channel_links(state)
            .await
            .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        // As a `channel` destination names it, so that one can be copied into
        // a schedule's routing as it stands.
        let linked_chats: Vec<Value> = linked
            .links
            .into_iter()
            .map(|link| {
                json!({
                    "target": {
                        "kind": "channel",
                        "integration": link.integration,
                        "account": link.account,
                        "conversation": link.conversation,
                    },
                    "topic_id": link.topic_id,
                    "agent_id": link.agent_id,
                    "linked_at": link.linked_at,
                })
            })
            .collect();
        Ok(json!({ "schedules": response.schedules, "linked_chats": linked_chats }))
    }

    async fn update(
        &self,
        state: &AppState,
        params: &Value,
        agent_id: &str,
        asked_in: AskedIn,
        limits: Limits,
        turn_id: Option<Uuid>,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let plan = resolve_update_plan(state, params).await?;
        if let Some(reviewed) = reviewed
            && swage_core::canonical_json_hash(&plan.identity) != reviewed
        {
            return Err(invalid(
                SCHEDULE_TOOL,
                "this schedule changed while waiting for your answer, so nothing was saved. \
                 Review the schedule again before retrying.",
            ));
        }
        let expected_work = reviewed.map(|_| plan.before_work_digest.clone());
        let schedule = crate::schedule::update_schedule_change_expecting(
            state,
            plan.schedule_id,
            plan.request,
            SCHEDULE_TOOL,
            Some(asked_in),
            limits,
            expected_work,
        )
        .await
        .map_err(|error| map_change_error(SCHEDULE_TOOL, error))?;
        asked_about(
            state,
            params,
            agent_id,
            asked_in.session_id,
            turn_id,
            schedule,
            &plan.needs,
        )
        .await
    }

    async fn remove(
        &self,
        state: &AppState,
        params: &Value,
        session_id: Uuid,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let expected_work = if let Some(reviewed) = reviewed {
            let plan = resolve_existing_action_plan(state, "remove", params).await?;
            if swage_core::canonical_json_hash(&plan.identity) != reviewed {
                return Err(invalid(
                    SCHEDULE_TOOL,
                    "this schedule changed while waiting for your answer, so nothing was done. \
                     Review the schedule again before retrying.",
                ));
            }
            Some(plan.work_digest)
        } else {
            None
        };
        let schedule_id = schedule_id(params)?;
        let removed = crate::schedule::delete_schedule_change_expecting(
            state,
            schedule_id,
            SCHEDULE_TOOL,
            Some(session_id),
            expected_work,
        )
        .await
        .map_err(|error| map_change_error(SCHEDULE_TOOL, error))?;
        if !removed {
            return Err(invalid(
                SCHEDULE_TOOL,
                format!("no schedule with id {schedule_id}"),
            ));
        }
        Ok(json!({ "removed": true, "schedule_id": schedule_id }))
    }

    async fn pause(
        &self,
        state: &AppState,
        params: &Value,
        session_id: Uuid,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let expected_work = if let Some(reviewed) = reviewed {
            let plan = resolve_existing_action_plan(state, "pause", params).await?;
            if swage_core::canonical_json_hash(&plan.identity) != reviewed {
                return Err(invalid(
                    SCHEDULE_TOOL,
                    "this schedule changed while waiting for your answer, so nothing was done. \
                     Review the schedule again before retrying.",
                ));
            }
            Some(plan.work_digest)
        } else {
            None
        };
        let schedule_id = schedule_id(params)?;
        let schedule = crate::schedule::pause_schedule_change_expecting(
            state,
            schedule_id,
            SCHEDULE_TOOL,
            Some(session_id),
            expected_work,
        )
        .await
        .map_err(|error| map_change_error(SCHEDULE_TOOL, error))?;
        Ok(json!({ "schedule": schedule }))
    }

    async fn resume(
        &self,
        state: &AppState,
        params: &Value,
        asked_in: AskedIn,
        limits: Limits,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let expected_work = if let Some(reviewed) = reviewed {
            let plan = resolve_existing_action_plan(state, "resume", params).await?;
            if swage_core::canonical_json_hash(&plan.identity) != reviewed {
                return Err(invalid(
                    SCHEDULE_TOOL,
                    "this schedule changed while waiting for your answer, so nothing was done. \
                     Review the schedule again before retrying.",
                ));
            }
            Some(plan.work_digest)
        } else {
            None
        };
        let schedule_id = schedule_id(params)?;
        let schedule = crate::schedule::resume_schedule_change_expecting(
            state,
            schedule_id,
            SCHEDULE_TOOL,
            Some(asked_in),
            limits,
            expected_work,
        )
        .await
        .map_err(|error| map_change_error(SCHEDULE_TOOL, error))?;
        Ok(json!({ "schedule": schedule }))
    }
}

impl ScheduleTool {
    /// Start one run now, outside the schedule's timing, as the Schedules
    /// page's Run now does, and answer for that run: under way, waiting
    /// behind a busy session, or come to nothing and why. A run under way
    /// goes on apart from this call, which may be over long before it is;
    /// its outcome is in the schedule's runs. A script can run for an hour,
    /// so the call waits for one only as long as [`RUN_NOW_WAIT`]: the
    /// conversation it is made in takes no message until it answers, one
    /// asking for the script to be stopped included.
    async fn run_now(
        &self,
        state: &AppState,
        params: &Value,
        caller: AgentCaller,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let expected_work = if let Some(reviewed) = reviewed {
            let plan = resolve_existing_action_plan(state, "run_now", params).await?;
            if swage_core::canonical_json_hash(&plan.identity) != reviewed {
                return Err(invalid(
                    SCHEDULE_TOOL,
                    "this schedule changed while waiting for your answer, so nothing was done. \
                     Review the schedule again before retrying.",
                ));
            }
            Some(plan.work_digest)
        } else {
            None
        };
        let schedule_id = schedule_id(params)?;
        let found = state
            .storage
            .get_schedule(schedule_id)
            .await
            .map_err(|error| map_service_error(SCHEDULE_TOOL, error.into()))?;
        if found.is_none() {
            return Err(invalid(
                SCHEDULE_TOOL,
                format!("no schedule with id {schedule_id}"),
            ));
        }
        let run = async {
            crate::schedule::fire_now_expecting(
                state,
                schedule_id,
                caller.into(),
                expected_work.as_ref(),
            )
            .await?
            .begun_within(state, RUN_NOW_WAIT)
            .await
        }
        .await
        .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        let status = match run.state {
            wire::ScheduleRunState::Pending => match &run.script {
                _ if run.session_id.is_some() => "waiting for the session's current turn to end",
                Some(script) if script.result.is_none() => "running its script",
                _ => "getting ready to start",
            },
            wire::ScheduleRunState::Running => "started",
            wire::ScheduleRunState::Completed | wire::ScheduleRunState::CompletedEmpty => {
                "finished"
            }
            wire::ScheduleRunState::Failed => "failed",
            wire::ScheduleRunState::Stopped => "stopped",
            wire::ScheduleRunState::Skipped => "skipped",
        };
        Ok(json!({ "status": status, "schedule_id": schedule_id, "run": run }))
    }

    /// Stop the script a schedule is running, as the Schedules page does, and
    /// leave the schedule as it is.
    async fn stop_script(
        &self,
        state: &AppState,
        params: &Value,
        caller: AgentCaller,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let expected_run = if let Some(reviewed) = reviewed {
            let plan = resolve_stop_script_plan(state, params).await?;
            if swage_core::canonical_json_hash(&plan.identity) != reviewed {
                return Err(invalid(
                    SCHEDULE_TOOL,
                    "this schedule's running script changed while waiting for your answer, so \
                     nothing was stopped. Review the active run before retrying.",
                ));
            }
            Some(plan.run_id)
        } else {
            None
        };
        let schedule_id = schedule_id(params)?;
        let run =
            crate::schedule::stop_script_expecting(state, schedule_id, expected_run, caller.into())
                .await
                .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        Ok(json!({ "status": "stopped", "schedule_id": schedule_id, "run_id": run.id }))
    }

    /// Send again what a run could not send, as the Schedules page's Send
    /// again does.
    async fn send_again(
        &self,
        state: &AppState,
        params: &Value,
        caller: AgentCaller,
        reviewed: Option<&str>,
    ) -> Result<Value, ToolError> {
        let (schedule_id, run_id, destination, expected) = if let Some(reviewed) = reviewed {
            let plan = resolve_send_again_plan(state, params).await?;
            if swage_core::canonical_json_hash(&plan.identity) != reviewed {
                return Err(invalid(
                    SCHEDULE_TOOL,
                    "the deliveries for this run changed while waiting for your answer, so \
                     nothing was sent again. Review the run's deliveries before retrying.",
                ));
            }
            (
                plan.schedule_id,
                plan.run_id,
                plan.destination,
                Some(plan.expected),
            )
        } else {
            let (schedule_id, run_id, destination) = parse_send_again_params(params)?;
            (schedule_id, run_id, destination, None)
        };
        let run = crate::schedule::send_run_again(
            state,
            schedule_id,
            run_id,
            wire::SendRunAgainRequest {
                destination,
                expected,
            },
            caller.into(),
        )
        .await
        .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        Ok(json!({ "status": "sent", "schedule_id": schedule_id, "run": run }))
    }

    /// The schedule's recorded runs in the order they ran, as the Schedules
    /// page lists them.
    async fn runs(&self, state: &AppState, params: &Value) -> Result<Value, ToolError> {
        let schedule_id = schedule_id(params)?;
        let runs = crate::schedule::list_schedule_runs(state, schedule_id)
            .await
            .map_err(|error| map_service_error(SCHEDULE_TOOL, error))?;
        Ok(json!(runs))
    }
}

fn schedule_id(params: &Value) -> Result<Uuid, ToolError> {
    parse_uuid(
        SCHEDULE_TOOL,
        "schedule_id",
        required_str(SCHEDULE_TOOL, params, "schedule_id")?,
    )
}

/// Resolve the declarations before saving the schedule. A command's login
/// belongs to that command alone, so it needs no separate login grant.
async fn runs_need(state: &AppState, params: &Value) -> Result<Vec<Resource>, ToolError> {
    let mut needs = named_needs(params)?;
    if let Some(commands) = params.get("administrator_commands") {
        let commands = commands.as_array().ok_or_else(|| {
            invalid(
                SCHEDULE_TOOL,
                "'administrator_commands' is a list of commands",
            )
        })?;
        for command in commands {
            needs.push(crate::tool::administrator::declaration(state, command).await?);
        }
    }
    Ok(needs)
}

fn named_needs(params: &Value) -> Result<Vec<Resource>, ToolError> {
    let Some(names) = params.get("runs_need") else {
        return Ok(Vec::new());
    };
    serde_json::from_value::<Vec<String>>(names.clone())
        .map_err(|_| invalid(SCHEDULE_TOOL, "'runs_need' is a list of names"))?
        .iter()
        .map(|name| {
            name.parse()
                .map_err(|error: UnreadableName| invalid(SCHEDULE_TOOL, error.to_string()))
        })
        .collect()
}

/// The result of a call that made or changed `schedule`, once the person has
/// been asked for what of `needs` waits for their yes.
async fn asked_about(
    state: &AppState,
    params: &Value,
    agent_id: &str,
    session_id: Uuid,
    turn_id: Option<Uuid>,
    schedule: wire::Schedule,
    needs: &[Resource],
) -> Result<Value, ToolError> {
    let asked = async {
        let stored = state
            .storage
            .get_schedule(schedule.id)
            .await?
            .ok_or_else(|| GatewayError::ValidationError("the schedule is gone".into()))?;
        Box::pin(crate::question::for_schedule::ask(
            state,
            session_id,
            agent_id,
            turn_id,
            &stored,
            needs,
            (SCHEDULE_TOOL.to_owned(), params.clone()),
        ))
        .await
    }
    .await
    .map_err(|error| {
        map_change_error(
            SCHEDULE_TOOL,
            crate::schedule::ScheduleChangeError::Applied(error),
        )
    })?;
    let mut result = json!({ "schedule": schedule });
    if !asked.is_empty() {
        result["asked_for"] = asked.iter().map(ToString::to_string).collect();
    }
    Ok(result)
}

/// Assemble a schedule spec from the flat timing parameters, checking that the
/// value matching the chosen `timing` is present.
fn build_spec(params: &Value) -> Result<wire::ScheduleSpec, ToolError> {
    let timing = required_str(SCHEDULE_TOOL, params, "timing")?;
    match timing {
        "once" => Ok(wire::ScheduleSpec::OneShot {
            at: required_str(SCHEDULE_TOOL, params, "at")?.to_owned(),
        }),
        "every" => Ok(wire::ScheduleSpec::Interval {
            every: required_str(SCHEDULE_TOOL, params, "every")?.to_owned(),
        }),
        "cron" => Ok(wire::ScheduleSpec::Cron {
            cron: required_str(SCHEDULE_TOOL, params, "cron")?.to_owned(),
        }),
        other => Err(invalid(
            SCHEDULE_TOOL,
            format!("unknown timing '{other}': use once, every, or cron"),
        )),
    }
}

/// Assemble a session policy from the flat session parameters.
async fn build_session(
    storage: &dyn Storage,
    topic_store: &dyn TopicStore,
    params: &Value,
    calling_session_id: Uuid,
) -> Result<wire::SessionPolicy, ToolError> {
    let session = required_str(SCHEDULE_TOOL, params, "session")?;
    match session {
        "fresh" => {
            let explicit_topic_id = match params.get("topic_id") {
                None => None,
                Some(Value::Null) => return Ok(wire::SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: required_str(SCHEDULE_TOOL, params, "agent_id")?.to_owned(),
                }),
                Some(Value::String(value)) if value.trim().is_empty() => None,
                Some(Value::String(value)) => Some(parse_uuid(SCHEDULE_TOOL, "topic_id", value)
                    .map_err(|_| {
                        invalid(
                            SCHEDULE_TOOL,
                            format!(
                                "'topic_id' must be a UUID when provided, got '{value}'; omit it to use this conversation's topic"
                            ),
                        )
                    })?),
                Some(_) => {
                    return Err(invalid(
                        SCHEDULE_TOOL,
                        "'topic_id' must be a UUID string when provided; omit it to use this conversation's topic",
                    ));
                }
            };
            let topic_id = match explicit_topic_id {
                Some(topic_id) => topic_id,
                None => {
                    storage
                        .get_session(calling_session_id)
                        .await
                        .map_err(|error| ToolError::ExecutionFailed {
                            name: SCHEDULE_TOOL.to_owned(),
                            message: format!("failed to resolve the calling session: {error}"),
                        })?
                        .ok_or_else(|| {
                            invalid(
                                SCHEDULE_TOOL,
                                format!("calling session '{calling_session_id}' was not found"),
                            )
                        })?
                        .topic_id
                }
            };
            let general_id = topic_store
                .general_scope()
                .await
                .map_err(|error| ToolError::ExecutionFailed {
                    name: SCHEDULE_TOOL.to_owned(),
                    message: format!("failed to resolve the general scope: {error}"),
                })?
                .id;
            Ok(wire::SessionPolicy::Fresh {
                topic_id: (topic_id != general_id).then_some(topic_id),
                agent_id: required_str(SCHEDULE_TOOL, params, "agent_id")?.to_owned(),
            })
        }
        "continuation" => Ok(wire::SessionPolicy::Continuation {
            session_id: parse_uuid(
                SCHEDULE_TOOL,
                "continuation_session_id",
                required_str(SCHEDULE_TOOL, params, "continuation_session_id")?,
            )?,
        }),
        other => Err(invalid(
            SCHEDULE_TOOL,
            format!("unknown session '{other}': use fresh or continuation"),
        )),
    }
}

/// Build the optional gate for creation: present only when a gate model was given.
fn build_gate(params: &Value) -> Result<Option<wire::GateConfig>, ToolError> {
    match params.get("gate_model").and_then(Value::as_str) {
        Some(model) if !model.trim().is_empty() => Ok(Some(wire::GateConfig {
            model: model.to_owned(),
            criteria: params
                .get("gate_criteria")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned),
            observations: match params.get("gate_observe_files") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(paths)) => paths
                    .iter()
                    .map(|path| {
                        path.as_str()
                            .map(|path| wire::GateObservation::File {
                                path: path.trim().to_owned(),
                            })
                            .ok_or_else(|| {
                                invalid(SCHEDULE_TOOL, "gate_observe_files holds paths as strings")
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(invalid(
                        SCHEDULE_TOOL,
                        "gate_observe_files is an array of workspace-relative paths",
                    ));
                }
            },
        })),
        _ => Ok(None),
    }
}

/// Read a schedule's script from its flat parameters. `existing` is the
/// script an update changes, which stands for whatever is not given; a new
/// script defaults to `wake_agent`. A null is a parameter not
/// given, save for the time limit, where it is the limit left unset.
fn build_script(
    params: &Value,
    existing: Option<wire::ScheduleScript>,
) -> Result<Option<wire::ScheduleScript>, ToolError> {
    let given = |key: &str| params.get(key).filter(|value| !value.is_null());
    let command = given("script")
        .map(|command| {
            command
                .as_str()
                .filter(|command| !command.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| invalid(SCHEDULE_TOOL, "'script' is the script's text"))
        })
        .transpose()?;
    let then = given("script_then")
        .map(|then| {
            serde_json::from_value::<wire::ScriptFollowUp>(then.clone()).map_err(|_| {
                invalid(
                    SCHEDULE_TOOL,
                    format!("unknown script_then {then}: use wake_agent or deliver_output"),
                )
            })
        })
        .transpose()?;
    let timeout_secs = given("script_timeout_secs")
        .map(|seconds| {
            seconds.as_u64().ok_or_else(|| {
                invalid(
                    SCHEDULE_TOOL,
                    "'script_timeout_secs' is a whole number of seconds",
                )
            })
        })
        .transpose()?;
    let usual_limit = params
        .get("script_timeout_secs")
        .is_some_and(Value::is_null);
    let needs = given("script_needs")
        .map(|needs| {
            serde_json::from_value::<Vec<String>>(needs.clone())
                .map_err(|_| invalid(SCHEDULE_TOOL, "'script_needs' is a list of names"))
        })
        .transpose()?;
    if command.is_none()
        && then.is_none()
        && timeout_secs.is_none()
        && needs.is_none()
        && !(usual_limit && existing.is_some())
    {
        return Ok(None);
    }
    let Some(command) = command.or_else(|| existing.as_ref().map(|script| script.command.clone()))
    else {
        return Err(invalid(
            SCHEDULE_TOOL,
            "script_then, script_timeout_secs and script_needs say how a script runs, and the \
             schedule has none: give one as 'script'",
        ));
    };
    Ok(Some(wire::ScheduleScript {
        command,
        then: then
            .or(existing.as_ref().map(|script| script.then))
            .unwrap_or(wire::ScriptFollowUp::WakeAgent),
        timeout_secs: timeout_secs.or_else(|| {
            existing
                .as_ref()
                .filter(|_| !usual_limit)
                .and_then(|script| script.timeout_secs)
        }),
        needs: needs
            .or(existing.map(|script| script.needs))
            .unwrap_or_default(),
    }))
}

/// Build the script change for an update: none where no script parameter is
/// given.
async fn build_script_update(
    state: &AppState,
    params: &Value,
    schedule_id: Uuid,
) -> Result<Option<wire::ScheduleScriptUpdate>, ToolError> {
    if params.get("remove_script").and_then(Value::as_bool) == Some(true) {
        return Ok(Some(wire::ScheduleScriptUpdate::Clear));
    }
    let existing = state
        .storage
        .get_schedule(schedule_id)
        .await
        .map_err(|error| map_service_error(SCHEDULE_TOOL, error.into()))?
        .and_then(|schedule| schedule.script);
    Ok(build_script(params, existing)?.map(wire::ScheduleScriptUpdate::Set))
}

/// Build the gate change for an update from `gate_action`: absent leaves the
/// gate untouched, `set` installs one from gate_model/gate_criteria, `clear`
/// removes it.
fn build_gate_update(params: &Value) -> Result<Option<wire::ScheduleGateUpdate>, ToolError> {
    match params.get("gate_action").and_then(Value::as_str) {
        None => Ok(None),
        Some("clear") => Ok(Some(wire::ScheduleGateUpdate::Clear)),
        Some("set") => {
            let gate = build_gate(params)?.ok_or_else(|| {
                invalid(
                    SCHEDULE_TOOL,
                    "gate_action=set needs a gate_model to install",
                )
            })?;
            Ok(Some(wire::ScheduleGateUpdate::Set(gate)))
        }
        Some(other) => Err(invalid(
            SCHEDULE_TOOL,
            format!("unknown gate_action '{other}': use set or clear"),
        )),
    }
}

/// Parse the shared delivery-routing wire shape when supplied. Absence has
/// action-specific meaning in the schedule service: create uses its local-only
/// default, while update preserves the existing route.
fn build_routing(params: &Value) -> Result<Option<DeliveryRoutingRequest>, ToolError> {
    params
        .get("routing")
        .cloned()
        .map(|mut routing| {
            let object = routing.as_object_mut().ok_or_else(|| {
                invalid(SCHEDULE_TOOL, "'routing' must be a delivery route object")
            })?;
            object
                .entry("deliver_to_origin")
                .or_insert(Value::Bool(false));
            if let Some(explicit_targets) = object.get_mut("explicit_targets") {
                let targets = explicit_targets
                    .as_object()
                    .ok_or_else(|| {
                        invalid(
                            SCHEDULE_TOOL,
                            "'routing.explicit_targets' must be an object keyed by label",
                        )
                    })?
                    .values()
                    .cloned()
                    .collect();
                *explicit_targets = Value::Array(targets);
            }
            serde_json::from_value(routing).map_err(|error| {
                invalid(
                    SCHEDULE_TOOL,
                    format!("'routing' must be a valid delivery route: {error}"),
                )
            })
        })
        .transpose()
}

// ---------------------------------------------------------------------------
// WakeMeLaterTool
// ---------------------------------------------------------------------------

pub struct WakeMeLaterTool;

const WAKE_TOOL: &str = "wake_me_later";

#[async_trait]
impl Tool for WakeMeLaterTool {
    fn name(&self) -> &str {
        WAKE_TOOL
    }

    fn description(&self) -> &str {
        "Pause and resume THIS session once, after a delay. The conversation continues from \
         where it is now, with your `message` delivered as the next turn when the wait elapses — \
         a note to your future self for when there is nothing to do until then (waiting out a \
         cooldown, checking back after a build, following up later).\n\n\
         This is a one-off self-continuation, not a standing job: it fires once, in this same \
         session, keeping the current context. For work that should repeat, or that belongs in \
         its own clean session rather than piled onto this conversation, use `schedule` instead. \
         Reaching for this to run a recurring background task is the wrong tool — it would keep \
         appending to this ever-growing session.\n\n\
         Setting a wake starts the clock immediately and records a one-off schedule attributed \
         to you."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "delay": {
                    "type": "string",
                    "description": "How long to wait before resuming, as an amount and a unit: \
                                    'N seconds', 'N minutes', 'N hours', or 'N days'. Measured from \
                                    now."
                },
                "message": {
                    "type": "string",
                    "description": "The turn delivered to this session when the wait elapses — \
                                    what you want to be prompted with on waking, e.g. the thing to \
                                    check or continue."
                }
            },
            "required": ["delay", "message"]
        })
    }

    /// Needs the live gateway state and the current session id, so run on the host.
    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let state = gateway_state(WAKE_TOOL, ctx)?;
        let delay = parse_delay(WAKE_TOOL, required_str(WAKE_TOOL, &params, "delay")?)?;
        let message = required_str(WAKE_TOOL, &params, "message")?.to_owned();
        let session_id = parse_uuid(WAKE_TOOL, "session", ctx.session_id())?;
        let limits = limits_of(WAKE_TOOL, ctx).await?;

        let wake_at = Utc::now() + delay;
        // A self-wake is a one-shot that continues this very session — the one
        // case where reusing the current conversation is exactly right.
        let request = wire::CreateScheduleRequest {
            message,
            spec: wire::ScheduleSpec::OneShot {
                at: wake_at.to_rfc3339(),
            },
            session: wire::SessionPolicy::Continuation { session_id },
            routing: None,
            gate: None,
            script: None,
        };
        let creator = ScheduleCreator::Agent {
            agent_id: ctx.agent_id().to_owned(),
        };
        let schedule = crate::schedule::create_schedule_change(
            state,
            request,
            creator,
            WAKE_TOOL,
            Some(AskedIn {
                session_id,
                asker: Asker::of_tool(ctx),
            }),
            limits,
        )
        .await
        .map_err(|error| map_change_error(WAKE_TOOL, error))?;
        Ok(json!({
            "schedule_id": schedule.id,
            "wake_at": wake_at.to_rfc3339(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    use swage_storage::{AuditStore, NewSession, SessionStore, SqliteStorage, TopicStore};

    #[test]
    fn a_scripts_parameters_are_read_and_an_update_keeps_what_it_does_not_name() {
        let script = build_script(
            &json!({ "script": "./check.sh", "script_needs": ["folder:~/notes"] }),
            None,
        )
        .unwrap()
        .expect("a script");
        assert_eq!(
            script,
            wire::ScheduleScript {
                command: "./check.sh".into(),
                then: wire::ScriptFollowUp::WakeAgent,
                timeout_secs: None,
                needs: vec!["folder:~/notes".into()],
            }
        );

        let changed = build_script(
            &json!({ "script_then": "deliver_output", "script_timeout_secs": 20 }),
            Some(script.clone()),
        )
        .unwrap()
        .expect("a changed script");
        assert_eq!(
            changed,
            wire::ScheduleScript {
                command: "./check.sh".into(),
                then: wire::ScriptFollowUp::DeliverOutput,
                timeout_secs: Some(20),
                needs: vec!["folder:~/notes".into()],
            }
        );

        assert_eq!(
            build_script(
                &json!({ "script_timeout_secs": null }),
                Some(changed.clone())
            )
            .unwrap(),
            Some(wire::ScheduleScript {
                timeout_secs: None,
                ..changed
            }),
            "a null time limit goes back to the usual one"
        );
        assert_eq!(
            build_script(&json!({ "script_timeout_secs": null }), None).unwrap(),
            None,
            "and gives a schedule no script"
        );
        assert_eq!(
            build_script(&json!({ "script": null }), Some(script)).unwrap(),
            None,
            "any other null is a parameter not given"
        );
        for refused in [
            json!({ "script": "  " }),
            json!({ "script": 7 }),
            json!({ "script": "true", "script_then": "both" }),
            json!({ "script": "true", "script_timeout_secs": -1 }),
            json!({ "script": "true", "script_needs": "folder:~/notes" }),
            json!({ "script_then": "deliver_output" }),
        ] {
            build_script(&refused, None).expect_err(&refused.to_string());
        }
    }

    #[test]
    fn an_agent_is_told_of_every_setting_a_script_takes() {
        let schema = ScheduleTool.parameters();
        for name in [
            "script",
            "script_then",
            "script_timeout_secs",
            "script_needs",
        ] {
            let described = schema["properties"][name]["description"].as_str();
            assert!(described.is_some_and(|text| !text.is_empty()), "{name}");
        }
        assert_eq!(
            schema["properties"]["script_needs"]["items"]["type"],
            "string"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedule_change_reports_failure_if_its_response_cannot_be_built() {
        use swage_protocol::client::conversation::ToolExecution;
        use swage_storage::{NewSchedule, ScheduleKind, ScheduleStatus, ScheduleStore};

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let schedule_id = Uuid::new_v4();
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        storage
            .create_schedule(NewSchedule {
                id: schedule_id,
                message: "Work".into(),
                status: ScheduleStatus::Active,
                kind: ScheduleKind::Interval,
                expression: "every 1 hour".into(),
                session_policy: wire::SessionPolicy::Fresh {
                    topic_id: Some(topic.id),
                    agent_id: "gateway".into(),
                },
                creator: ScheduleCreator::Agent {
                    agent_id: "gateway".into(),
                },
                delivery_routing: json!("invalid stored delivery routing"),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let error = ScheduleTool
            .pause(
                &state,
                &json!({"schedule_id": schedule_id}),
                session.id,
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            storage
                .get_schedule(schedule_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            ScheduleStatus::Paused
        );
        assert_eq!(error.execution(), ToolExecution::failed());
        let message = swage_agent::agent::format_tool_error_for_model(&error);
        assert!(
            message.contains("The schedule change was applied"),
            "{message}"
        );
        assert!(
            message.contains("invalid stored delivery routing"),
            "{message}"
        );
    }

    fn caller_in(session_id: Uuid) -> AgentCaller {
        AgentCaller {
            tool: SCHEDULE_TOOL,
            session_id,
            agent_id: "gateway".into(),
            turn_id: None,
            access: None,
            reply_control: None,
        }
    }

    /// Run now, as the Schedules page offers it: the call returns once the
    /// run is started, and the run is then among the schedule's runs.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_now_starts_a_run_the_schedules_runs_then_show() {
        use swage_storage::{NewSchedule, ScheduleKind, ScheduleStatus, ScheduleStore};
        use swage_tool::session_policy::CallEffect;

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.unwrap();
        let session_id = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let schedule_id = Uuid::new_v4();
        storage
            .create_schedule(NewSchedule {
                id: schedule_id,
                message: "Work".into(),
                status: ScheduleStatus::Paused,
                kind: ScheduleKind::Interval,
                expression: "every 1 hour".into(),
                session_policy: wire::SessionPolicy::Fresh {
                    topic_id: Some(topic.id),
                    agent_id: "gateway".into(),
                },
                creator: ScheduleCreator::Agent {
                    agent_id: "gateway".into(),
                },
                delivery_routing: json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();

        assert_eq!(
            ScheduleTool.effect(&json!({"action": "runs"})),
            CallEffect::Observe
        );
        assert_eq!(
            ScheduleTool.effect(&json!({"action": "run_now"})),
            CallEffect::Act
        );
        let missing = ScheduleTool
            .run_now(
                &state,
                &json!({"schedule_id": Uuid::new_v4()}),
                caller_in(session_id),
                None,
            )
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("no schedule"), "{missing}");

        // The provider has no reply to give, so the run fails once its turn
        // is at work.
        let answer = ScheduleTool
            .run_now(
                &state,
                &json!({"schedule_id": schedule_id}),
                caller_in(session_id),
                None,
            )
            .await
            .expect("the run starts");
        assert_eq!(answer["status"], "started", "{answer}");
        let runs = ScheduleTool
            .runs(&state, &json!({"schedule_id": schedule_id}))
            .await
            .expect("the schedule's runs");
        assert_eq!(runs["runs"][0]["trigger"], "agent", "{runs}");
        assert_eq!(runs["runs"][0]["id"], answer["run"]["id"]);
        let records = storage.list_audit_events().await.unwrap();
        let record = records
            .iter()
            .find(|event| event.event_kind == crate::stand_in::EVENT_KIND)
            .expect("the run is recorded as the agent's doing");
        assert_eq!(record.entity_id, answer["run"]["id"]);
        assert_eq!(record.metadata["agent_session_id"], json!(session_id));
    }

    /// What a run could not send is sent from its record, for the run named.
    #[tokio::test(flavor = "multi_thread")]
    async fn send_again_sends_what_the_named_run_could_not() {
        use swage_storage::{
            DeliveryStore, NewSchedule, NewScheduleDeliveries, NewScheduleRun, ScheduleKind,
            ScheduleRunState, ScheduleRunTrigger, ScheduleRunUpdate, ScheduleStatus, ScheduleStore,
        };
        use swage_tool::session_policy::CallEffect;

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.unwrap();
        let session_id = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let schedule_id = Uuid::new_v4();
        storage
            .create_schedule(NewSchedule {
                id: schedule_id,
                message: "Work".into(),
                status: ScheduleStatus::Paused,
                kind: ScheduleKind::Interval,
                expression: "every 1 hour".into(),
                session_policy: wire::SessionPolicy::Continuation { session_id },
                creator: ScheduleCreator::User,
                delivery_routing: json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run_id = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule_id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap()
            .id;
        storage
            .update_schedule_run(
                run_id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Failed),
                    output_text: Some("All done.".into()),
                    error_message: Some("It was not sent.".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .begin_schedule_deliveries(NewScheduleDeliveries {
                run_id,
                session_id: None,
                turn_id: None,
                targets: vec![
                    json!({ "kind": "webhook", "url": "http://127.0.0.1:1/" }),
                    json!({ "kind": "local_storage" }),
                ],
                content: "All done.".into(),
                is_output: true,
            })
            .await
            .unwrap();
        let send_again = async |params: Value| {
            ScheduleTool
                .send_again(&state, &params, caller_in(session_id), None)
                .await
        };

        assert_eq!(
            ScheduleTool.effect(&json!({"action": "send_again"})),
            CallEffect::Act
        );
        let unnamed = send_again(json!({"schedule_id": schedule_id}))
            .await
            .unwrap_err();
        assert!(unnamed.to_string().contains("run_id"), "{unnamed}");

        let to = |destination: Value| json!({"schedule_id": schedule_id, "run_id": run_id, "destination": destination});
        for not_one_of_them in [json!(2), json!("local_storage")] {
            send_again(to(not_one_of_them))
                .await
                .expect_err("the run has no such destination");
        }
        let answer = send_again(to(json!(1))).await.expect("it is sent there");
        assert_eq!(answer["status"], "sent", "{answer}");
        let deliveries = &answer["run"]["deliveries"];
        assert_eq!(deliveries[1]["status"], "sent", "{answer}");
        assert_eq!(deliveries[0]["status"], "waiting", "{answer}");
        assert_eq!(deliveries[0]["next_to_send"], true, "{answer}");
        send_again(to(json!(1)))
            .await
            .expect_err("that destination lacks nothing");

        send_again(to(Value::Null))
            .await
            .expect_err("nothing answers at the address that is left");
        let runs = ScheduleTool
            .runs(&state, &json!({"schedule_id": schedule_id}))
            .await
            .unwrap();
        assert_eq!(
            runs["runs"][0]["deliveries"][0]["status"], "failed",
            "{runs}"
        );
    }

    /// A run that never begins is answered as what became of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn run_now_answers_for_a_run_that_is_skipped_or_fails_to_start() {
        use swage_storage::{
            NewSchedule, NewScheduleRun, ScheduleKind, ScheduleRunTrigger, ScheduleStatus,
            ScheduleStore,
        };

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let topic = storage.general_scope().await.unwrap();
        let session_id = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap()
            .id;
        let schedule = async |gate| {
            let id = Uuid::new_v4();
            storage
                .create_schedule(NewSchedule {
                    id,
                    message: "Work".into(),
                    status: ScheduleStatus::Paused,
                    kind: ScheduleKind::Interval,
                    expression: "every 1 hour".into(),
                    session_policy: wire::SessionPolicy::Continuation { session_id },
                    creator: ScheduleCreator::User,
                    delivery_routing: json!({}),
                    gate,
                    script: None,
                    next_run_at: None,
                    last_run_at: None,
                    limits_handed_on: None,
                })
                .await
                .unwrap();
            id
        };
        let run_now = async |schedule_id: Uuid| {
            ScheduleTool
                .run_now(
                    &state,
                    &json!({"schedule_id": schedule_id}),
                    caller_in(session_id),
                    None,
                )
                .await
                .expect("an answer for the run")
        };

        let held = schedule(None).await;
        storage
            .create_schedule_run(NewScheduleRun::pending(
                held,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        let skipped = run_now(held).await;
        assert_eq!(skipped["status"], "skipped", "{skipped}");
        assert_eq!(skipped["run"]["skip_reason"], "overlap", "{skipped}");

        let gated = schedule(Some(wire::GateConfig {
            model: "no-such-model".into(),
            criteria: None,
            observations: Vec::new(),
        }))
        .await;
        let failed = run_now(gated).await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert!(failed["run"]["error_message"].is_string(), "{failed}");
    }

    #[test]
    fn parse_delay_accepts_units() {
        assert_eq!(
            parse_delay(WAKE_TOOL, "30 minutes").unwrap(),
            Duration::minutes(30)
        );
        assert_eq!(
            parse_delay(WAKE_TOOL, "2 hours").unwrap(),
            Duration::hours(2)
        );
        assert_eq!(parse_delay(WAKE_TOOL, "1 day").unwrap(), Duration::days(1));
    }

    #[test]
    fn parse_delay_rejects_malformed() {
        assert!(parse_delay(WAKE_TOOL, "soon").is_err());
        assert!(parse_delay(WAKE_TOOL, "-5 minutes").is_err());
        assert!(parse_delay(WAKE_TOOL, "5 fortnights").is_err());
        assert!(parse_delay(WAKE_TOOL, "every 5 minutes").is_err());
    }

    #[test]
    fn build_spec_requires_matching_field() {
        let params = json!({"timing": "once", "at": "2027-01-01T00:00:00Z"});
        assert!(matches!(
            build_spec(&params).unwrap(),
            wire::ScheduleSpec::OneShot { .. }
        ));
        // timing=every without `every` is a validation error.
        assert!(build_spec(&json!({"timing": "every"})).is_err());
    }

    #[test]
    fn build_gate_update_reads_action() {
        assert!(build_gate_update(&json!({})).unwrap().is_none());
        assert!(matches!(
            build_gate_update(&json!({"gate_action": "clear"})).unwrap(),
            Some(wire::ScheduleGateUpdate::Clear)
        ));
        // set without a model is rejected.
        assert!(build_gate_update(&json!({"gate_action": "set"})).is_err());
        assert!(matches!(
            build_gate_update(&json!({"gate_action": "set", "gate_model": "small"})).unwrap(),
            Some(wire::ScheduleGateUpdate::Set(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_session_defaults_to_the_calling_sessions_topic() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "assistant".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        let policy = build_session(
            storage.as_ref(),
            storage.as_ref(),
            &json!({"session": "fresh", "agent_id": "assistant"}),
            session.id,
        )
        .await
        .unwrap();

        assert_eq!(
            policy,
            wire::SessionPolicy::Fresh {
                topic_id: None,
                agent_id: "assistant".into(),
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_session_preserves_an_explicit_topic_without_resolving_the_caller() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let explicit_topic_id = Uuid::new_v4();

        let policy = build_session(
            storage.as_ref(),
            storage.as_ref(),
            &json!({
                "session": "fresh",
                "topic_id": explicit_topic_id,
                "agent_id": "assistant"
            }),
            Uuid::new_v4(),
        )
        .await
        .unwrap();

        assert!(matches!(
            policy,
            wire::SessionPolicy::Fresh { topic_id, .. } if topic_id == Some(explicit_topic_id)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_session_rejects_a_missing_calling_session_when_topic_is_omitted() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());

        let error = build_session(
            storage.as_ref(),
            storage.as_ref(),
            &json!({"session": "fresh", "agent_id": "assistant"}),
            Uuid::new_v4(),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, ToolError::InvalidParameters { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_session_rejects_an_invalid_explicit_topic() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());

        let error = build_session(
            storage.as_ref(),
            storage.as_ref(),
            &json!({
                "session": "fresh",
                "topic_id": "not-a-uuid",
                "agent_id": "assistant"
            }),
            Uuid::new_v4(),
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            ToolError::InvalidParameters { message, .. }
                if message.contains("omit it to use this conversation's topic")
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fresh_session_null_targets_general_and_blank_inherits_the_calling_topic() {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage
            .create(swage_storage::NewTopic {
                name: "Calling topic".into(),
                slug: "calling-topic".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(NewSession {
                agent_id: "assistant".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();

        for (topic_id, expected_topic_id) in [
            (Value::Null, None),
            (Value::String("  ".into()), Some(topic.id)),
        ] {
            let policy = build_session(
                storage.as_ref(),
                storage.as_ref(),
                &json!({
                    "session": "fresh",
                    "topic_id": topic_id,
                    "agent_id": "assistant"
                }),
                session.id,
            )
            .await
            .unwrap();

            assert!(matches!(
                policy,
                wire::SessionPolicy::Fresh { topic_id, .. } if topic_id == expected_topic_id
            ));
        }
    }
}
