use std::{collections::BTreeMap, sync::Arc};

use serde_json::{Value, json};
use swage_config::ResolvedConfig;
use swage_context::{
    element::ContextElement,
    report::AssemblyOutput,
    succession::{self, SuccessionError},
    tokeniser::TiktokenTokeniser,
};
use swage_core::{ChatMessage, CompletionRequest, Role};
use swage_plugin::InvocationContext;
use swage_protocol::client::{
    context::SuccessionCall,
    turn_graph::{RemovedStep, StepFiller, SuccessionAccount, TurnSlot},
};
use swage_protocol::plugin::isolate::{CompletionRole, PluginCompletionRequest, SuccessionSummary};
use swage_provider::{
    LlmProvider,
    attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution},
};
use swage_storage::NewAuditEvent;
use uuid::Uuid;

use super::{
    DiagnosisProviders, SessionSummaryInstructions, SuccessionSite, Summariser, diagnosis_models,
    diagnosis_stage_provider, recent_degradation, run_summary_workflow, succeed_over_threshold,
    summary_text,
};
use crate::plugin::slot::{slot_for_plugin, slot_variant};
use crate::state::AppState;
use crate::turn_graph::{
    ActiveGraph,
    execution::{SlotExecutor, SlotOutcome, StepInvocation},
};

pub(in crate::turn) struct SuccessionTurn<'a> {
    pub state: &'a AppState,
    pub graph: &'a ActiveGraph,
    pub config: &'a ResolvedConfig,
    pub context: &'a InvocationContext,
    pub topic_id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub diagnosis_thread: Option<Uuid>,
    pub focus: Option<&'a str>,
    pub variables: &'a BTreeMap<String, String>,
    pub tokeniser: &'a TiktokenTokeniser,
}

pub(in crate::turn) async fn apply_succession(
    turn: SuccessionTurn<'_>,
    elements: Vec<Box<dyn ContextElement>>,
    output: AssemblyOutput,
    assemble: impl FnMut(&[Box<dyn ContextElement>]) -> AssemblyOutput,
) -> (AssemblyOutput, SuccessionAccount) {
    let Some(step) = turn.graph.graph.live_step(TurnSlot::Succession) else {
        return (
            output,
            SuccessionAccount::Removed {
                removed: RemovedStep,
            },
        );
    };
    let filler = step.filler.clone();
    let provider = crate::startup::conversation_completion_provider(turn.state, turn.config).await;
    let (mut summariser, fallback) = Box::pin(crate::turn::summariser_for(
        turn.state,
        &turn.config.experimentation,
        &filler,
        turn.context,
        Some(turn.topic_id),
        turn.session_id,
        Some(turn.turn_id),
    ))
    .await;
    summariser.use_provider(turn.state, &provider);
    let summariser_name = summariser.describe();
    let mut shadows = Vec::new();
    let mut degradation = None;
    if let Some(thread_id) = turn.diagnosis_thread {
        degradation = recent_degradation(turn.state.storage.as_ref(), thread_id).await;
        shadows = Box::pin(crate::turn::succession_shadows(
            turn.state,
            &turn.graph.graph,
            turn.config,
            turn.session_id,
            turn.turn_id,
            turn.context,
            Some(turn.topic_id),
        ))
        .await;
        for shadow in &mut shadows {
            shadow.summariser.use_provider(turn.state, &provider);
        }
    }
    let diagnosis_models = diagnosis_models(turn.config);
    let mut reader = Arc::clone(&provider);
    let mut synthesis = Arc::clone(&provider);
    if degradation.is_some() {
        let entries = diagnosis_models.as_ref().ok();
        reader = diagnosis_stage_provider(
            turn.state,
            turn.config,
            entries.and_then(|models| models.reader_entry.as_deref()),
            &provider,
        )
        .await;
        synthesis = diagnosis_stage_provider(
            turn.state,
            turn.config,
            entries.and_then(|models| models.synthesis_entry.as_deref()),
            &provider,
        )
        .await;
    }
    let instructions = SessionSummaryInstructions {
        state: turn.state,
        config: &turn.config.experimentation,
        session_id: turn.session_id,
        turn_id: turn.turn_id,
    };
    let site = SuccessionSite {
        provider: provider.as_ref(),
        diagnosis_providers: DiagnosisProviders {
            reader: reader.as_ref(),
            synthesis: synthesis.as_ref(),
        },
        threshold: &crate::turn::compaction_threshold(turn.config),
        model: Some(turn.config.default_model_id()).filter(|model| !model.is_empty()),
        model_key: Some(turn.config.models.default.as_str()).filter(|key| !key.is_empty()),
        focus: turn.focus,
        variables: turn.variables,
        tokeniser: turn.tokeniser,
        degradation,
        diagnosis_models,
        summariser,
        graph_visit: Some(SummaryVisit {
            turn: &turn,
            provider: &provider,
            fallback: fallback.as_deref(),
        }),
        shadows,
        summary_instructions: &instructions,
    };
    let output = Box::pin(COMPLETION_ATTRIBUTION.scope(
        CompletionAttribution {
            session_id: turn.session_id,
            turn_id: Some(turn.turn_id),
        },
        succeed_over_threshold(site, elements, output, assemble),
    ))
    .await;
    let served = crate::turn::succession_ran(&output.report.compaction_applied)
        .then(|| summariser_name.clone());
    let summary_failed = output.report.compaction_applied.iter().any(|record| {
        record.requested_strategy == swage_context::succession::THRESHOLD_STRATEGY
            && record.failure_reason.is_some()
            && record
                .calls
                .iter()
                .any(|call| call.stage == swage_protocol::client::context::SuccessionStage::Summary)
    });
    (
        output,
        SuccessionAccount::Configured {
            filler,
            summariser: summariser_name,
            served,
            fallback,
            summary_failed,
        },
    )
}

pub(super) struct SummaryVisit<'a> {
    turn: &'a SuccessionTurn<'a>,
    provider: &'a Arc<dyn LlmProvider>,
    fallback: Option<&'a str>,
}

impl SummaryVisit<'_> {
    fn catalogue_key(&self) -> Option<&str> {
        let key = self.turn.config.models.default.as_str();
        (!key.is_empty()).then_some(key)
    }

    pub(super) async fn run(
        &self,
        body: &Summariser,
        request: CompletionRequest,
        calls: &mut Vec<SuccessionCall>,
    ) -> Result<String, SuccessionError> {
        let mut executor = SummaryExecutor {
            visit: self,
            body,
            model: request.model.clone(),
            calls,
        };
        match self.turn.graph.execute_slot(&mut executor, request).await? {
            SlotOutcome::Served(summary) => Ok(summary),
            SlotOutcome::Removed(_) => Err(SuccessionError::Summariser(
                "the captured graph has no succession step".into(),
            )),
        }
    }

    async fn record_step(
        &self,
        call: StepInvocation<'_>,
        implementation: Option<&str>,
        fallback: Option<&str>,
        result: Result<Value, &SuccessionError>,
    ) {
        let turn = self.turn;
        let outcome = if result.is_ok() {
            "completed"
        } else {
            "failed"
        };
        let mut metadata = json!({
            "turn_id": turn.turn_id,
            "revision": call.graph_revision,
            "step": call.step,
            "implementation": implementation,
            "fallback": fallback,
            "outcome": outcome,
            "failure": result.as_ref().err().map(ToString::to_string),
            "result": result.ok(),
        });
        match crate::turn::registered_secret_values(&turn.state.secret_manager).await {
            Ok(values) => {
                swage_core::secret_masking::mask_json_strings(&mut metadata, &values);
            }
            Err(_) => {
                metadata["fallback"] = Value::Null;
                metadata["failure"] = Value::Null;
                metadata["result"] = Value::Null;
            }
        }
        if let Err(error) = turn
            .state
            .storage
            .create_audit_event(NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: Some(turn.session_id),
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
}

struct SummaryExecutor<'a> {
    visit: &'a SummaryVisit<'a>,
    body: &'a Summariser,
    model: Option<String>,
    calls: &'a mut Vec<SuccessionCall>,
}

impl SummaryExecutor<'_> {
    async fn transform<T>(
        &mut self,
        call: StepInvocation<'_>,
        input: Value,
        decode: impl FnOnce(Value) -> Result<T, SuccessionError>,
        account: impl FnOnce(&T) -> Value,
    ) -> Result<T, SuccessionError> {
        let turn = self.visit.turn;
        let mut implementation = None;
        let mut fallback = None;
        let value = match &call.step.filler {
            StepFiller::Plugin { name } => {
                let draw = slot_variant(
                    turn.state,
                    &turn.config.experimentation,
                    call.step.function_name(),
                    name,
                    turn.session_id,
                    Some(turn.turn_id),
                    Some(turn.topic_id),
                )
                .await;
                fallback = draw.refusal;
                match slot_for_plugin(turn.state, &draw.name, turn.context, Some(turn.topic_id)) {
                    Ok(mut slot) => {
                        implementation = Some(format!("plugin {}", slot.plugin));
                        slot.use_provider(turn.state, self.visit.provider);
                        slot.transform_summary(
                            call.step.function_name(),
                            &input,
                            self.model.clone(),
                            self.calls,
                        )
                        .await
                    }
                    Err(reason) => Err(SuccessionError::Summariser(reason)),
                }
            }
            StepFiller::Workflow { name } => {
                implementation = Some(format!("workflow {name}"));
                run_summary_workflow(
                    turn.state,
                    name,
                    input,
                    Some(turn.session_id),
                    Some(turn.topic_id),
                    self.visit.catalogue_key(),
                )
                .await
            }
            StepFiller::Builtin => Err(SuccessionError::Summariser(
                "there is no built-in succession transform".into(),
            )),
        };
        let result = value.and_then(decode).map_err(|error| {
            SuccessionError::Summariser(format!("step '{}': {error}", call.step.id))
        });
        self.visit
            .record_step(
                call,
                implementation.as_deref(),
                fallback.as_deref(),
                result.as_ref().map(account),
            )
            .await;
        result
    }
}

#[async_trait::async_trait]
impl SlotExecutor for SummaryExecutor<'_> {
    const SLOT: TurnSlot = TurnSlot::Succession;
    type Input = CompletionRequest;
    type Output = String;
    type Error = SuccessionError;

    async fn before(
        &mut self,
        call: StepInvocation<'_>,
        mut input: Self::Input,
    ) -> Result<Self::Input, Self::Error> {
        let mut value = succession::summary_request_record(&input);
        let input_model = match &call.step.filler {
            StepFiller::Workflow { .. } => self.visit.catalogue_key().map(str::to_owned),
            _ => input.model.clone(),
        };
        value["model"] = json!(input_model);
        self.transform(
            call,
            value,
            |value| {
                let output: PluginCompletionRequest = serde_json::from_value(value)
                    .map_err(|error| SuccessionError::Summariser(error.to_string()))?;
                if output.messages.is_empty() {
                    return Err(SuccessionError::Summariser(
                        "the step returned no messages".into(),
                    ));
                }
                // The transform supplies messages. The turn retains its selected
                // provider route and generation limits.
                if output.model != input_model
                    || output.max_tokens != input.max_tokens
                    || output.temperature != input.temperature
                {
                    return Err(SuccessionError::Summariser(
                        "the step changed the turn's model or generation limits".into(),
                    ));
                }
                input.messages = output
                    .messages
                    .into_iter()
                    .map(|message| {
                        let role = match message.role {
                            CompletionRole::System => Role::System,
                            CompletionRole::User => Role::User,
                            CompletionRole::Assistant => Role::Assistant,
                        };
                        ChatMessage::new(role, message.content)
                    })
                    .collect();
                Ok(input)
            },
            succession::summary_request_record,
        )
        .await
    }

    async fn body(
        &mut self,
        call: StepInvocation<'_>,
        input: Self::Input,
    ) -> Result<Self::Output, Self::Error> {
        let result = self
            .body
            .complete(
                input,
                self.visit.catalogue_key(),
                self.visit.provider.as_ref(),
                self.calls,
            )
            .await;
        self.visit
            .record_step(
                call,
                Some(&self.body.describe()),
                self.visit.fallback,
                result.as_ref().map(|summary| json!({ "summary": summary })),
            )
            .await;
        result
    }

    async fn after(
        &mut self,
        call: StepInvocation<'_>,
        output: Self::Output,
    ) -> Result<Self::Output, Self::Error> {
        self.transform(
            call,
            json!(SuccessionSummary { summary: output }),
            summary_text,
            |summary| json!({ "summary": summary }),
        )
        .await
    }
}

#[cfg(test)]
mod tests;
