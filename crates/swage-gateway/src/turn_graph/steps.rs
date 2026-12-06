//! Added steps at a kernel site: a plugin or saved workflow that receives the
//! site's value as JSON before or after the body and returns it transformed.
//! Each visit is recorded as a `turn_graph_step` audit event under the
//! captured revision, whichever site it ran at.
//!
//! A transform's output goes on to a tool, a model or another step, so its
//! host withholds the secrets a filler may read: a value it returns cannot
//! carry a credential out.

use std::sync::Arc;

use serde_json::{Value, json};
use swage_config::model::ExperimentationConfig;
use swage_plugin::InvocationContext;
use swage_protocol::client::turn_graph::StepFiller;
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

    /// Run `call`'s filler over `input`, decode what it returned and record
    /// the visit. A failed filler, or a value `decode` refuses, is the
    /// step's failure.
    pub(crate) async fn transform<T>(
        &self,
        call: StepInvocation<'_>,
        input: Value,
        decode: impl FnOnce(Value) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut implementation = None;
        let mut fallback = None;
        let given = input.clone();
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
                        slot.transform(call.step.function_name(), &input).await
                    }
                    Err(reason) => Err(reason),
                }
            }
            StepFiller::Workflow { name } => {
                implementation = Some(format!("workflow {name}"));
                Box::pin(crate::workflow::run_saved_workflow_for_slot(
                    self.state.clone(),
                    name,
                    input,
                    std::time::Duration::from_secs(120),
                    Some(self.session_id),
                    Some(self.topic_id),
                    self.model_key.clone(),
                ))
                .await
            }
            StepFiller::Builtin => Err("the kernel has no added step of its own".into()),
        };
        let mut recorded = None;
        let result = value.and_then(|value| {
            recorded = Some(value.clone());
            decode(value)
        });
        let result = result.map_err(|error| format!("step '{}': {error}", call.step.id));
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
                Err(error) => Err(error.clone()),
            },
        )
        .await;
        result
    }
}
