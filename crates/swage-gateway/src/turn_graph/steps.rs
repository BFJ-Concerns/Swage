//! Added steps at a kernel site: a plugin or saved workflow that receives the
//! site's value as JSON before or after the body and returns it transformed.
//! Each visit is recorded as a `turn_graph_step` audit event under the
//! captured revision, whichever site it ran at.
//!
//! A step runs under its plugin's own grants, so it may read a secret its
//! serving revision is granted. What it returns goes on to a tool, a model
//! or another step, so a step that read one may not change which tool calls
//! run, and the record of every visit masks registered secret values.
//!
//! A step is handed a site's value with each registered secret value masked,
//! as the person and the record see it, whatever the site ([`StepSecrets`]).
//! What the step hands back unchanged is the site's own value: a part of its
//! return equal to the masked part it was handed goes on unmasked, so masking
//! changes nothing a step left alone.

use std::sync::Arc;

use serde_json::{Value, json};
use swage_config::model::ExperimentationConfig;
use swage_plugin::InvocationContext;
use swage_protocol::client::turn_graph::{StepFiller, StepPosition};
use swage_provider::LlmProvider;
use swage_storage::NewAuditEvent;
use uuid::Uuid;

use super::execution::StepInvocation;
use crate::plugin::slot::{ServingTurn, slot_for_plugin, slot_variant};
use crate::state::AppState;

/// What one step's record says beside its invocation.
pub(crate) struct StepRecord<'a> {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    /// The kernel site the step ran at, as its slot names it.
    pub site: &'a str,
    pub implementation: Option<&'a str>,
    pub fallback: Option<&'a str>,
    /// The value the step was given, where the record keeps it beside what
    /// the step returned.
    pub input: Option<&'a Value>,
}

/// Record one visit to a step. Registered secret values are masked in what
/// the record keeps; when they cannot be read, the step's values are left
/// out rather than kept unmasked.
pub(crate) async fn record_step(
    state: &AppState,
    call: StepInvocation<'_>,
    record: StepRecord<'_>,
    result: Result<Value, String>,
) {
    let outcome = if result.is_ok() {
        "completed"
    } else {
        "failed"
    };
    let (result, failure) = match result {
        Ok(value) => (Some(value), None),
        Err(failure) => (None, Some(failure)),
    };
    let mut metadata = json!({
        "turn_id": record.turn_id,
        "input": record.input,
        "site": record.site,
        "revision": call.graph_revision,
        "step": call.step,
        "implementation": record.implementation,
        "fallback": record.fallback,
        "outcome": outcome,
        "failure": failure,
        "result": result,
    });
    match crate::turn::registered_secret_values(&state.secret_manager).await {
        Ok(values) => {
            swage_core::secret_masking::mask_json_strings(&mut metadata, &values);
        }
        Err(_) => {
            metadata["input"] = Value::Null;
            metadata["fallback"] = Value::Null;
            metadata["failure"] = Value::Null;
            metadata["result"] = Value::Null;
        }
    }
    if let Err(error) = state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: Some(record.session_id),
            entity_kind: "turn_graph".into(),
            entity_id: call.step.id.clone(),
            event_kind: "turn_graph_step".into(),
            summary: format!("Turn graph step {outcome}"),
            metadata,
        })
        .await
    {
        tracing::warn!(%error, "could not record turn graph step");
    }
}

/// Why a step failed: the whole account its record keeps, and, where the
/// failure is the step's own word on the value it was given (a plugin's
/// thrown error, a return the site refused), that word alone. A site that
/// tells the model why a step stopped something says the word and never the
/// account, which names the step and its filler.
#[derive(Debug, Clone)]
pub(crate) struct StepFailure {
    recorded: String,
    told: Option<String>,
}

impl StepFailure {
    /// A failure of the machinery around the step, which says nothing the
    /// model can act on.
    pub(crate) fn host(recorded: impl Into<String>) -> Self {
        Self {
            recorded: recorded.into(),
            told: None,
        }
    }

    /// A failure in the step's own words, kept under `recorded`.
    pub(crate) fn told(recorded: impl Into<String>, told: impl Into<String>) -> Self {
        Self {
            recorded: recorded.into(),
            told: Some(told.into()),
        }
    }

    /// The step's own word on why it failed, where it gave one.
    pub(crate) fn reason(&self) -> Option<&str> {
        self.told.as_deref()
    }

    fn for_step(self, step: &str) -> Self {
        Self {
            recorded: format!("step '{step}': {}", self.recorded),
            told: self.told,
        }
    }
}

impl std::fmt::Display for StepFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.recorded)
    }
}

/// A site's value as a step is handed it, each registered secret value
/// masked, beside the value itself, to which [`Self::restore`] returns what
/// the step left alone.
pub(crate) struct StepSecrets {
    original: Value,
    masked: Value,
}

impl StepSecrets {
    pub(crate) fn mask(state: &AppState, original: Value) -> Self {
        let mut masked = original.clone();
        let secrets = state.storage.registered_secret_values().current();
        swage_core::secret_masking::mask_json_strings(&mut masked, &secrets);
        Self { original, masked }
    }

    /// What the step is handed.
    pub(crate) fn masked(&self) -> &Value {
        &self.masked
    }

    /// `returned` with each part the step handed back as it was given put
    /// back as the site's own.
    pub(crate) fn restore(&self, returned: Value) -> Value {
        restore_unchanged(returned, &self.masked, &self.original)
    }
}

/// `returned` with each part equal to the same part of `masked` replaced by
/// that part of `original`: an object's fields by name and an array's
/// items by position, so a step that changes one field of a call's
/// arguments leaves the others as the model gave them.
fn restore_unchanged(returned: Value, masked: &Value, original: &Value) -> Value {
    if &returned == masked {
        return original.clone();
    }
    match (returned, masked, original) {
        (Value::Object(returned), Value::Object(masked), Value::Object(original)) => returned
            .into_iter()
            .map(|(key, value)| {
                let value = match (masked.get(&key), original.get(&key)) {
                    (Some(masked), Some(original)) => restore_unchanged(value, masked, original),
                    _ => value,
                };
                (key, value)
            })
            .collect(),
        (Value::Array(returned), Value::Array(masked), Value::Array(original)) => returned
            .into_iter()
            .enumerate()
            .map(|(at, value)| match (masked.get(at), original.get(at)) {
                (Some(masked), Some(original)) => restore_unchanged(value, masked, original),
                _ => value,
            })
            .collect(),
        (returned, _, _) => returned,
    }
}

/// Whether a step's `returned` value changes which tool calls run: the call
/// a step before a dispatch hands on, or the calls a step after the model
/// call leaves in its reply. A step that read a secret may not, as a
/// `tool_call` hook that read one may not rewrite the call, so a secret
/// cannot be carried into a tool's arguments.
fn chooses_tool_call(site: &str, position: StepPosition, given: &Value, returned: &Value) -> bool {
    match (site, position) {
        ("tool_dispatch", StepPosition::Before) => returned != given,
        ("model_call", StepPosition::After) => {
            returned.get("tool_calls") != given.get("tool_calls")
        }
        _ => false,
    }
}

/// The serving turn's added steps at one site: who fills them and the turn
/// they are bound to.
#[derive(Clone)]
pub(crate) struct StepRunner {
    pub state: AppState,
    pub site: &'static str,
    pub experimentation: ExperimentationConfig,
    pub context: InvocationContext,
    pub topic_id: Uuid,
    pub session_id: Uuid,
    pub provider: Arc<dyn LlmProvider>,
    pub serving: ServingTurn,
    /// The session's catalogue entry, which a workflow filler's agents
    /// inherit.
    pub model_key: Option<String>,
}

/// The serving turn a site's steps are bound to.
pub(crate) struct StepTurn<'a> {
    pub config: &'a swage_config::ResolvedConfig,
    pub context: &'a InvocationContext,
    pub topic_id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub graph_revision: u32,
    pub provider: &'a Arc<dyn LlmProvider>,
    pub stop: Option<&'a tokio_util::sync::CancellationToken>,
}

impl StepRunner {
    pub(crate) fn for_turn(state: &AppState, site: &'static str, turn: &StepTurn<'_>) -> Self {
        Self {
            state: state.clone(),
            site,
            experimentation: turn.config.experimentation.clone(),
            context: turn.context.clone(),
            topic_id: turn.topic_id,
            session_id: turn.session_id,
            provider: Arc::clone(turn.provider),
            serving: ServingTurn {
                turn_id: turn.turn_id,
                topic_id: turn.topic_id,
                graph_revision: turn.graph_revision,
                default_model: Some(turn.config.default_model_id().to_owned())
                    .filter(|model| !model.is_empty()),
                stop: turn.stop.cloned(),
            },
            model_key: Some(turn.config.models.default.clone()).filter(|key| !key.is_empty()),
        }
    }

    /// Run `call`'s filler over `input`, masked ([`StepSecrets`]), decode
    /// what it returned with what it left alone restored, and record the
    /// visit. A failed filler, or a value `decode` refuses, is the
    /// step's failure; what `decode` refuses with is told as the step's own
    /// word.
    pub(crate) async fn transform<T>(
        &self,
        call: StepInvocation<'_>,
        input: Value,
        decode: impl FnOnce(Value) -> Result<T, String>,
    ) -> Result<T, StepFailure> {
        let mut implementation = None;
        let mut fallback = None;
        let secrets = StepSecrets::mask(&self.state, input);
        let given = secrets.masked().clone();
        let input = given.clone();
        let value = match &call.step.filler {
            StepFiller::Plugin { name } => {
                let draw = slot_variant(
                    &self.state,
                    &self.experimentation,
                    call.step.function_name(),
                    name,
                    self.session_id,
                    Some(self.serving.turn_id),
                    Some(self.topic_id),
                )
                .await;
                fallback = draw.refusal;
                match slot_for_plugin(&self.state, &draw.name, &self.context, Some(self.topic_id)) {
                    Ok(mut slot) => {
                        implementation = Some(format!("plugin {}", slot.plugin));
                        slot.use_provider(&self.state, &self.provider);
                        slot.serve_turn(&self.serving);
                        slot.transform(call.step.function_name(), &input)
                            .await
                            .and_then(|returned| {
                                if returned.read_secret
                                    && chooses_tool_call(
                                        self.site,
                                        call.step.position,
                                        &given,
                                        &returned.value,
                                    )
                                {
                                    let reason = "a step that reads a secret cannot change \
                                                  which tool calls run";
                                    Err(StepFailure::told(reason, reason))
                                } else {
                                    Ok(returned.value)
                                }
                            })
                    }
                    Err(reason) => Err(StepFailure::host(reason)),
                }
            }
            StepFiller::Workflow { name } => {
                implementation = Some(format!("workflow {name}"));
                let run = Box::pin(crate::workflow::run_saved_workflow_for_slot(
                    self.state.clone(),
                    name,
                    input,
                    std::time::Duration::from_secs(120),
                    Some(self.session_id),
                    Some(self.topic_id),
                    self.model_key.clone(),
                    Some(&call.step.id),
                ));
                // Stopping the turn drops the wait, which cancels the run.
                match &self.serving.stop {
                    Some(stop) => tokio::select! {
                        result = run => result,
                        () = stop.cancelled() => Err(StepFailure::host("the turn was stopped")),
                    },
                    None => run.await,
                }
            }
            StepFiller::Builtin => {
                Err(StepFailure::host("the kernel has no added step of its own"))
            }
        };
        let mut recorded = None;
        let result = value.and_then(|value| {
            recorded = Some(value.clone());
            decode(secrets.restore(value))
                .map_err(|refusal| StepFailure::told(refusal.clone(), refusal))
        });
        let result = result.map_err(|failure| failure.for_step(&call.step.id));
        record_step(
            &self.state,
            call,
            StepRecord {
                session_id: self.session_id,
                turn_id: self.serving.turn_id,
                site: self.site,
                implementation: implementation.as_deref(),
                fallback: fallback.as_deref(),
                input: Some(&given),
            },
            match &result {
                Ok(_) => Ok(recorded.unwrap_or(Value::Null)),
                Err(failure) => Err(failure.to_string()),
            },
        )
        .await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a step hands back as it was given is the site's own; what it
    /// changed is the step's: a call kept whole, one field of a call's
    /// arguments, and an item added.
    #[test]
    fn what_a_step_left_alone_goes_on_as_the_site_gave_it() {
        let original = json!({
            "text": "the key is HUSH",
            "tool_calls": [
                { "call_id": "a", "arguments": { "key": "HUSH" } },
                { "call_id": "b", "arguments": { "key": "HUSH", "path": "x" } }
            ]
        });
        let masked = json!({
            "text": "the key is [REDACTED_SECRET]",
            "tool_calls": [
                { "call_id": "a", "arguments": { "key": "[REDACTED_SECRET]" } },
                { "call_id": "b", "arguments": { "key": "[REDACTED_SECRET]", "path": "x" } }
            ]
        });
        assert_eq!(
            restore_unchanged(masked.clone(), &masked, &original),
            original
        );

        let returned = json!({
            "text": "edited",
            "tool_calls": [
                { "call_id": "a", "arguments": { "key": "[REDACTED_SECRET]" } },
                { "call_id": "b", "arguments": { "key": "[REDACTED_SECRET]", "path": "y" } },
                { "call_id": "c", "arguments": { "path": "z" } }
            ]
        });
        assert_eq!(
            restore_unchanged(returned, &masked, &original),
            json!({
                "text": "edited",
                "tool_calls": [
                    { "call_id": "a", "arguments": { "key": "HUSH" } },
                    { "call_id": "b", "arguments": { "key": "HUSH", "path": "y" } },
                    { "call_id": "c", "arguments": { "path": "z" } }
                ]
            })
        );
    }

    /// Only a step that chooses a tool call is held to it: the call a step
    /// before a dispatch hands on and the calls a reply keeps. Text, results
    /// and the messages a model call is sent are not tool calls.
    #[test]
    fn a_step_chooses_a_tool_call_only_where_it_changes_one() {
        let call = json!({ "call_id": "a", "name": "read", "arguments": {} });
        let rewritten = json!({ "call_id": "a", "name": "read", "arguments": { "path": "x" } });
        assert!(!chooses_tool_call(
            "tool_dispatch",
            StepPosition::Before,
            &call,
            &call
        ));
        assert!(chooses_tool_call(
            "tool_dispatch",
            StepPosition::Before,
            &call,
            &rewritten
        ));

        let reply =
            json!({ "text": "Reading.", "tool_calls": [call], "finish_reason": "tool_use" });
        let edited_text =
            json!({ "text": "Reading it.", "tool_calls": [call], "finish_reason": "tool_use" });
        let dropped = json!({ "text": "Reading.", "tool_calls": [], "finish_reason": "tool_use" });
        assert!(!chooses_tool_call(
            "model_call",
            StepPosition::After,
            &reply,
            &edited_text
        ));
        assert!(chooses_tool_call(
            "model_call",
            StepPosition::After,
            &reply,
            &dropped
        ));

        let result = json!({ "call_id": "a", "content": "text", "is_error": false });
        let edited = json!({ "call_id": "a", "content": "edited", "is_error": false });
        assert!(!chooses_tool_call(
            "tool_dispatch",
            StepPosition::After,
            &result,
            &edited
        ));
        let messages = json!({ "messages": [] });
        let more = json!({ "messages": [{ "role": "user", "content": "x" }] });
        assert!(!chooses_tool_call(
            "model_call",
            StepPosition::Before,
            &messages,
            &more
        ));
        assert!(!chooses_tool_call(
            "context_program",
            StepPosition::After,
            &messages,
            &more
        ));
    }
}
