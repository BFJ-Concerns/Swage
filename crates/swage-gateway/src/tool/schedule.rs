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
use swage_protocol::client::delivery::DeliveryRoutingRequest;
use swage_protocol::client::resource::{Resource, UnreadableName};
use swage_protocol::client::schedule as wire;
use swage_storage::{ScheduleCreator, Storage, TopicStore};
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

pub(crate) const SCHEDULE_TOOL: &str = swage_tool::configuration::SCHEDULE.kind();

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
        "Create and manage standing schedules: recurring or one-off work the gateway does \
         on its own clock, whether or not this conversation is still open. To have this \
         conversation itself resume once after a wait, use `wake_me_later`.\n\n\
         Give a schedule `fresh` sessions unless its runs must build on one particular \
         thread. A fresh one opens with only the task and the last run's outcome, which \
         keeps repeating work cheap and apart from this conversation.\n\n\
         Give it a `script` whenever a cheap command can tell whether there is anything to \
         do, or can do the whole job. New mail, a changed page, a failed job or a figure \
         past its limit can be looked for every minute with no model called, and a reading \
         or a listing the person wants as it stands needs none at all. People ask for the \
         result and seldom mention a script, so see the chance yourself, write the script, \
         and tell them what it checks. Where telling takes judgement, use `gate_model`, \
         alone or after a script that rules out the runs with nothing new.\n\n\
         Nobody is there to answer while a run works. When creating or updating a schedule, \
         declare the administrator commands its agent will need in `administrator_commands` \
         and name anything else that may need approval in `runs_need`. Swage asks the person \
         once for all the runs. Explain what the runs need and why alongside Swage's own \
         question. If a run needs approval for something you left out, Swage asks then and \
         that part of the work waits for the answer.\n\n\
         A schedule's clock starts as soon as it is created. Removing one is permanent."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "update", "pause", "resume", "remove", "run_now", "stop_script", "send_again", "runs"],
                    "description": "`create` needs `message`, `timing` and `session`. `list` gives \
                        every schedule with its status, next run and creator, and the chats linked \
                        to Swage. Every other action needs `schedule_id`. `update` changes what it \
                        is given. `pause` stops future runs, and `resume` starts them again from \
                        the stored timing. `remove` deletes. `run_now` starts one run outside the \
                        timing and returns it once it is under way, or, with a script, once the \
                        script has ended or 10 seconds have passed, with its exit status and what \
                        it wrote. `runs` gives the recorded runs with their outcomes, and in \
                        `deliveries` whether each destination was reached. `stop_script` stops the \
                        script now running and ends that run, with no agent woken and nothing \
                        sent; what it changed stays changed, and later runs start it again. \
                        `send_again` sends what the run `run_id` kept to each destination it did \
                        not reach, running nothing again. It goes where that run was to send it, \
                        whatever `routing` says since."
                },
                "schedule_id": {
                    "type": "string",
                    "description": "The schedule's `id`, from `list` or the result of `create`."
                },
                "run_id": {
                    "type": "string",
                    "description": "For `send_again`: the run's `id` from `runs`, or `undelivered.run_id` on a schedule in `list`."
                },
                "destination": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "For `send_again`: the one destination to send to, by the \
                        `position` its entry gives in the run's `deliveries`, or in \
                        `undelivered.deliveries` in `list`. Read the number and do not count \
                        entries, since some are left out. It is sent to even where it may already \
                        have the message (`status` `uncertain`), which can then arrive twice. \
                        Leave it out to send to every delivery marked `next_to_send`, which takes \
                        in an uncertain one only once nothing else is left."
                },
                "message": {
                    "type": "string",
                    "description": "The task each run does, as a self-contained brief, since a fresh session has nothing of this conversation."
                },
                "timing": {
                    "type": "string",
                    "enum": ["once", "every", "cron"],
                    "description": "`once`, at `at`; `every`, at the interval in `every`; or \
                        `cron`, by the pattern in `cron`. Changing it on `update` starts the \
                        schedule afresh from now."
                },
                "at": {
                    "type": "string",
                    "description": "For `once`: an RFC 3339 instant in UTC. One already past runs at once."
                },
                "every": {
                    "type": "string",
                    "description": "For `every`: `every N seconds`, `every N minutes`, `every N hours` or `every N days`. The first run is one interval from now."
                },
                "cron": {
                    "type": "string",
                    "description": "For `cron`: a cron expression, read in UTC."
                },
                "session": {
                    "type": "string",
                    "enum": ["fresh", "continuation"],
                    "description": "Where each run works, fixed once created. `fresh`: a new \
                        session for `agent_id` in `topic_id`. `continuation`: the existing session \
                        `continuation_session_id`, as whatever agent it then has."
                },
                "topic_id": {
                    "type": ["string", "null"],
                    "description": "For `fresh`: the topic each run's session is created in. Leave it out for this conversation's scope, or give null for the general scope."
                },
                "agent_id": {
                    "type": "string",
                    "description": "For `fresh`: the id of the agent each run works as, fixed once created."
                },
                "continuation_session_id": {
                    "type": "string",
                    "description": "For `continuation`: the id of the session every run continues."
                },
                "administrator_commands": {
                    "type": "array",
                    "items": crate::tool::administrator::definition::parameters(),
                    "description": ADMINISTRATOR_COMMANDS_DESCRIPTION
                },
                "runs_need": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "For `create` and `update`, name what may need the person's yes \
                        beyond the commands and logins in `administrator_commands`.\n\
                        - `administrator`: general administrator rights. For specific \
                        commands use `administrator_commands` alone.\n\
                        - `unconfined`: running something outside Swage's limits.\n\
                        - `login:<name>`: a stored login.\n\
                        - `folder:<absolute path>`: a folder to change files in, or \
                        `folder.read:<absolute path>` to read alone. Private keys go by the folder \
                        they are in.\n\
                        - `site:<host>`: a site in the browser.\n\
                        - `service:<socket path>`: a service on this machine, such as Docker's.\n\
                        - `tool:<name>`: a tool the person is asked about.\n\
                        Name only what the runs will use. Where you cannot tell whether a thing \
                        waits, name it: nothing is asked about that needs no yes or already has \
                        one.\n\n\
                        `asked_for` in the result is what the person has just been asked for, and \
                        the schedule runs without it until they say yes. `allowed` is what they \
                        have said yes to, which stays when the instructions change, so on `update` \
                        name what the new ones need besides."
                },
                "gate_model": {
                    "type": "string",
                    "description": "A cheap model, by catalogue id or alias, that checks before \
                        each timed run whether there is work to do, and skips the run where there \
                        is none. On `update` it takes effect only with `gate_action` `set`."
                },
                "gate_criteria": {
                    "type": "string",
                    "description": "With `gate_model`: a sentence saying what counts as work to \
                        do. Left out, the gate judges from the task and the last outcome. It can \
                        judge a file or anything else in the workspace only from what `script` \
                        prints or `gate_observe_files` shows it. It passes over a criterion it \
                        cannot judge, and `gate_warnings` in the result says so."
                },
                "gate_observe_files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "With `gate_model`: files, by their paths in the session's \
                        workspace, whose presence, size and opening lines the gate is shown. The \
                        session needs a trusted workspace, or the gate is refused."
                },
                "gate_action": {
                    "type": "string",
                    "enum": ["set", "clear"],
                    "description": "For `update`: `set` puts in the gate that `gate_model` and `gate_criteria` describe, and `clear` takes the gate out."
                },
                "script": {
                    "type": "string",
                    "description": "Shell text for `sh` that each run starts with, before any gate \
                        or model, as a shell command of the run's own agent, in its working folder \
                        and under its permissions. Name in `script_needs` anything it uses that \
                        the agent was not given.\n\n\
                        Exit status 0 says that the check worked, whether or not it found \
                        anything, and `script_then` says what follows. Any other status, a \
                        time-out or a refusal fails the run, which is reported with no model \
                        called. A hidden error looks like nothing to do, and `sh` gives only the \
                        status of its last command, so have a check that broke end the script with \
                        another status. End with 0 where nothing was found: `grep` exits 1 when it \
                        matches nothing.\n\n\
                        Standard output is what is passed on, all of it to the agent and its first \
                        2,000 characters to a gate, so print what they need and no more. Standard \
                        error is kept with the run, and its opening is quoted in the message about \
                        a failure. Keep what has to last between runs, such as the last item seen, \
                        in a file in the working folder. With `fresh` and no workspace the woken \
                        agent works in another folder, so print what a file holds and not its \
                        path.\n\n\
                        Try a new script with `run_now`, which is a real run and wakes the agent \
                        or delivers as any other."
                },
                "script_then": {
                    "type": "string",
                    "enum": ["wake_agent", "deliver_output"],
                    "description": "What follows a script that exits 0. `wake_agent`, the default, \
                        gives the agent `message` and what the script printed, even where that is \
                        nothing, so write `message` as the work to do with that output. \
                        `deliver_output` sends what it printed to `routing` as it stands, with no \
                        model called, and sends nothing where it printed nothing. `message` is \
                        then only the schedule's name to the person, and there can be no gate, so \
                        clear one in the same `update`. With either, a script whose last line is \
                        {\"wakeAgent\": false}, alone on it, ends the run there."
                },
                "script_timeout_secs": {
                    "type": ["integer", "null"],
                    "minimum": 1,
                    "maximum": wire::MAX_SCRIPT_TIMEOUT_SECS,
                    "description": "Whole seconds the script may run before it is stopped and the \
                        run fails. Left unset, or set back with null, it is the agent's usual \
                        limit for a shell command."
                },
                "script_needs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "What the script uses that the run's agent, or you, were not \
                        given, by these names of `runs_need`: `folder:`, `folder.read:`, `site:`, \
                        `service:`, `login:` and `unconfined`. A folder's path can also start with `~/`, and \
                        the folder has to exist before the run. A service can be named by a folder \
                        of sockets.\n\n\
                        Each run settles them before the script starts. Where one cannot be had, \
                        or waits for a yes the person has not given this schedule, none of the \
                        script runs, and the run fails and says which. So name what may wait in \
                        `runs_need` too. Name only what the script uses: the folder it is in, and \
                        not a wider one. On `update` the list replaces the one there."
                },
                "remove_script": {
                    "type": "boolean",
                    "description": "For `update`: true removes the script, so that each run goes \
                        straight to the gate, if there is one, and the agent. Any other script \
                        parameter in the call is ignored."
                },
                "routing": {
                    "type": "object",
                    "description": "Where each run's output goes: to `home_target`, to each of \
                        `explicit_targets`, and with `store_local_output` to a copy kept here. A \
                        target is a chat (`channel`), `local_storage` or an HTTPS `webhook`. \
                        `list` gives the chats the person has linked in `linked_chats`, whose \
                        `target` can be used as it stands, so look there before asking for a chat \
                        id. Nothing sent to the integrations `dev_dm` and `dev_thread` reaches \
                        anybody. Left out on `create`, output is kept here alone; left out on \
                        `update`, it goes where it went.",
                    "properties": {
                        "deliver_to_origin": {
                            "type": "boolean",
                            "description": "Leave this out: a schedule's runs come from no channel."
                        },
                        "home_target": nullable_delivery_target_schema(),
                        "explicit_targets": {
                            "type": "object",
                            "description": "Further targets, each under any short label.",
                            "additionalProperties": delivery_target_schema()
                        },
                        "store_local_output": {
                            "type": "boolean",
                            "description": "True also keeps each run's output here."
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
        match action {
            "create" => {
                let limits = limits_of(SCHEDULE_TOOL, ctx).await?;
                let turn_id = ctx.turn_id();
                self.create(state, &params, ctx.agent_id(), asked_in, limits, turn_id)
                    .await
            }
            "list" => self.list(state).await,
            "update" => {
                let limits = limits_of(SCHEDULE_TOOL, ctx).await?;
                let turn_id = ctx.turn_id();
                self.update(state, &params, ctx.agent_id(), asked_in, limits, turn_id)
                    .await
            }
            "pause" => self.pause(state, &params, session_id).await,
            "resume" => {
                let limits = limits_of(SCHEDULE_TOOL, ctx).await?;
                self.resume(state, &params, asked_in, limits).await
            }
            "remove" => self.remove(state, &params, session_id).await,
            "run_now" => {
                let caller = AgentCaller::from_tool(SCHEDULE_TOOL, ctx)?;
                self.run_now(state, &params, caller).await
            }
            "stop_script" => {
                let caller = AgentCaller::from_tool(SCHEDULE_TOOL, ctx)?;
                self.stop_script(state, &params, caller).await
            }
            "send_again" => {
                let caller = AgentCaller::from_tool(SCHEDULE_TOOL, ctx)?;
                self.send_again(state, &params, caller).await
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

/// Keep just the arguments the chosen action takes in the tool's schema.
pub(crate) fn select_action(schema: &mut Value, action: &str) {
    let fields = schema["properties"]
        .as_object_mut()
        .expect("declared properties");
    fields.retain(|name, _| match name.as_str() {
        "action" => true,
        "schedule_id" => !matches!(action, "list" | "create"),
        "run_id" | "destination" => action == "send_again",
        "session" | "topic_id" | "agent_id" | "continuation_session_id" => action == "create",
        "gate_action" | "remove_script" => action == "update",
        _ => matches!(action, "create" | "update"),
    });
    schema["required"] = match action {
        "create" => json!(["action", "message", "timing", "session"]),
        "list" => json!(["action"]),
        "send_again" => json!(["action", "schedule_id", "run_id"]),
        _ => json!(["action", "schedule_id"]),
    };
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
    ) -> Result<Value, ToolError> {
        let message = required_str(SCHEDULE_TOOL, params, "message")?.to_owned();
        let spec = build_spec(params)?;
        let session = build_session(
            state.storage.as_ref(),
            state.topic_store.as_ref(),
            params,
            asked_in.session_id,
        )
        .await?;
        let gate = build_gate(params)?;
        let routing = build_routing(params)?;
        let needs = runs_need(state, params).await?;

        let request = wire::CreateScheduleRequest {
            message,
            spec,
            session,
            routing,
            gate,
            script: build_script(params, None)?,
        };
        let creator = ScheduleCreator::Agent {
            agent_id: agent_id.to_owned(),
        };
        let schedule = crate::schedule::create_schedule_change(
            state,
            request,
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
            &needs,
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
    ) -> Result<Value, ToolError> {
        let schedule_id = parse_uuid(
            SCHEDULE_TOOL,
            "schedule_id",
            required_str(SCHEDULE_TOOL, params, "schedule_id")?,
        )?;
        // A spec is optional on update — only rebuild one when a timing was given.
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
        // A partial script inherits fields from this reading. It is the
        // revision the whole edit must still match at the write.
        let existing = state
            .storage
            .get_schedule(schedule_id)
            .await
            .map_err(|error| map_service_error(SCHEDULE_TOOL, error.into()))?
            .ok_or_else(|| invalid(SCHEDULE_TOOL, format!("schedule {schedule_id} not found")))?;
        let script = build_script_update(params, existing.script)?;

        let changed_agent = params
            .get("agent_id")
            .map(|_| required_str(SCHEDULE_TOOL, params, "agent_id").map(str::to_owned))
            .transpose()?;
        let request = wire::UpdateScheduleRequest {
            agent_id: changed_agent,
            message,
            spec,
            routing,
            expected_routing: None,
            expected_updated_at: Some(existing.updated_at),
            gate,
            script,
        };
        let schedule = crate::schedule::update_schedule_change(
            state,
            schedule_id,
            request,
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
            &needs,
        )
        .await
    }

    async fn remove(
        &self,
        state: &AppState,
        params: &Value,
        session_id: Uuid,
    ) -> Result<Value, ToolError> {
        let schedule_id = schedule_id(params)?;
        let removed = crate::schedule::delete_schedule_change(
            state,
            schedule_id,
            SCHEDULE_TOOL,
            Some(session_id),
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
    ) -> Result<Value, ToolError> {
        let schedule_id = schedule_id(params)?;
        let schedule = crate::schedule::pause_schedule_change(
            state,
            schedule_id,
            SCHEDULE_TOOL,
            Some(session_id),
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
    ) -> Result<Value, ToolError> {
        let schedule_id = schedule_id(params)?;
        let schedule = crate::schedule::resume_schedule_change(
            state,
            schedule_id,
            SCHEDULE_TOOL,
            Some(asked_in),
            limits,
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
    ) -> Result<Value, ToolError> {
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
            crate::schedule::fire_now(state, schedule_id, caller.into())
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
    ) -> Result<Value, ToolError> {
        let schedule_id = schedule_id(params)?;
        let run = crate::schedule::stop_script(state, schedule_id, caller.into())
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
    ) -> Result<Value, ToolError> {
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
        let run = crate::schedule::send_run_again(
            state,
            schedule_id,
            run_id,
            wire::SendRunAgainRequest {
                destination,
                ..Default::default()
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
fn build_script_update(
    params: &Value,
    existing: Option<wire::ScheduleScript>,
) -> Result<Option<wire::ScheduleScriptUpdate>, ToolError> {
    if params.get("remove_script").and_then(Value::as_bool) == Some(true) {
        return Ok(Some(wire::ScheduleScriptUpdate::Clear));
    }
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
            .pause(&state, &json!({"schedule_id": schedule_id}), session.id)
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
                .send_again(&state, &params, caller_in(session_id))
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
