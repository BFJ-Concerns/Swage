use std::{collections::BTreeMap, sync::Arc};

use serde_json::{Value, json};
use swage_agent::compaction::{CompactionSummariser, SummaryAnswer};
use swage_config::{ResolvedConfig, model::ExperimentationConfig};
use swage_context::{
    element::ContextElement,
    report::AssemblyOutput,
    succession::{self, SuccessionError},
    tokeniser::TiktokenTokeniser,
};
use swage_core::{ChatMessage, CompletionRequest};
use swage_plugin::InvocationContext;
use swage_protocol::client::{
    context::SuccessionCall,
    turn_graph::{RemovedStep, StepFiller, SuccessionAccount, TurnSlot},
};
use swage_protocol::plugin::isolate::{PluginCompletionRequest, SuccessionSummary};
use swage_provider::{
    LlmProvider,
    attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    DiagnosisProviders, SessionSummaryInstructions, SuccessionSite, Summariser, diagnosis_models,
    diagnosis_stage_provider, recent_degradation, succeed_over_threshold, summary_text,
};
use crate::plugin::slot::{ServingTurn, slot_for_draw, slot_variant};
use crate::state::AppState;
use crate::turn_graph::{
    ActiveGraph,
    execution::{SlotExecutor, SlotOutcome, StepInvocation},
    steps::{StepFailure, StepFailurePolicy, StepRecord},
};

pub(in crate::turn) struct SuccessionTurn<'a> {
    pub state: &'a AppState,
    pub graph: &'a Arc<ActiveGraph>,
    pub config: &'a ResolvedConfig,
    pub context: &'a InvocationContext,
    pub topic_id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub diagnosis_thread: Option<Uuid>,
    pub focus: Option<&'a str>,
    pub variables: &'a BTreeMap<String, String>,
    pub tokeniser: &'a TiktokenTokeniser,
    /// The turn's Stop: it ends a visit to the step where it stands.
    pub stop: Option<&'a crate::plugin::invocation::TurnStop>,
    pub failures: Option<&'a Arc<StepFailurePolicy>>,
}

/// What the succession site leaves the turn: the assembly it runs on, the
/// account of what served the step, and, while the captured revision carries
/// the step, the summariser the agent runtime writes a compaction summary
/// through, so that a successor still over the threshold is compacted by the
/// same step, recorded under the same revision. A revision without the step
/// leaves the runtime its own summary.
pub(in crate::turn) struct SuccessionOutcome {
    pub output: AssemblyOutput,
    pub account: SuccessionAccount,
    pub compaction_summariser: Option<Arc<dyn CompactionSummariser>>,
}

pub(in crate::turn) async fn apply_succession(
    turn: SuccessionTurn<'_>,
    elements: Vec<Box<dyn ContextElement>>,
    output: AssemblyOutput,
    assembler: &mut dyn crate::turn::context_selection::TurnAssembler,
) -> Result<SuccessionOutcome, swage_agent::AgentError> {
    // The session provider and each diagnosis stage may need a check
    // before it can serve a call. Include resolution in the turn.
    Box::pin(COMPLETION_ATTRIBUTION.scope(
        CompletionAttribution {
            session_id: turn.session_id,
            turn_id: Some(turn.turn_id),
        },
        attributed_succession(turn, elements, output, assembler),
    ))
    .await
}

async fn attributed_succession(
    turn: SuccessionTurn<'_>,
    elements: Vec<Box<dyn ContextElement>>,
    output: AssemblyOutput,
    assembler: &mut dyn crate::turn::context_selection::TurnAssembler,
) -> Result<SuccessionOutcome, swage_agent::AgentError> {
    let Some(step) = turn.graph.graph.live_step(TurnSlot::Succession) else {
        return Ok(SuccessionOutcome {
            output,
            account: SuccessionAccount::Removed {
                removed: RemovedStep,
            },
            compaction_summariser: None,
        });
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
    let serving = ServingTurn {
        turn_id: turn.turn_id,
        topic_id: turn.topic_id,
        graph_revision: turn.graph.revision,
        config: Arc::new(turn.config.clone()),
        stop: turn.stop.cloned(),
    };
    summariser.use_provider(turn.state, &provider);
    summariser.serve_turn(&serving);
    let summariser_name = summariser.served_as();
    let mut shadows = Vec::new();
    let mut degradation = None;
    if let Some(thread_id) = turn.diagnosis_thread {
        if turn.config.runtime.context.diagnose_failures {
            degradation = recent_degradation(turn.state.storage.as_ref(), thread_id).await;
        }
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
            shadow.summariser.serve_turn(&serving);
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
    let model_key = Some(turn.config.models.default.as_str()).filter(|key| !key.is_empty());
    let visit = SummaryVisit {
        state: turn.state.clone(),
        graph: Arc::clone(turn.graph),
        experimentation: turn.config.experimentation.clone(),
        context: turn.context.clone(),
        topic_id: turn.topic_id,
        session_id: turn.session_id,
        turn_id: turn.turn_id,
        provider: Arc::clone(&provider),
        summariser: summariser.clone(),
        fallback: fallback.clone(),
        model_key: model_key.map(str::to_owned),
        site: SummarySite::Succession,
        failures: turn.failures.cloned(),
        serving,
    };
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
        model_key,
        focus: turn.focus,
        variables: turn.variables,
        tokeniser: turn.tokeniser,
        degradation,
        diagnosis_models,
        summariser,
        graph_visit: Some(&visit),
        shadows,
        summary_instructions: &instructions,
    };
    let output = Box::pin(succeed_over_threshold(site, elements, output, assembler)).await;
    if output
        .as_ref()
        .map_or(true, |output| !output.report.compaction_applied.is_empty())
    {
        visit.compacting(false).await;
    }
    let output = output?;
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
    Ok(SuccessionOutcome {
        output,
        account: SuccessionAccount::Configured {
            filler,
            summariser: summariser_name,
            served,
            fallback,
            summary_failed,
        },
        compaction_summariser: Some(Arc::new(SummaryVisit {
            site: SummarySite::Compaction,
            ..visit
        })),
    })
}

/// Which of the turn's summaries a visit to the succession step writes: the
/// successor's, or the agent runtime's when a context is still over the
/// threshold as the model is about to receive it.
#[derive(Clone, Copy)]
enum SummarySite {
    Succession,
    Compaction,
}

impl SummarySite {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succession => "succession",
            Self::Compaction => "compaction",
        }
    }
}

/// One turn's visits to its captured succession step: the revision, the
/// filler drawn for the body and what the step's records are kept under.
/// Owned, so the agent runtime can hold it for the turn.
pub(super) struct SummaryVisit {
    state: AppState,
    graph: Arc<ActiveGraph>,
    experimentation: ExperimentationConfig,
    context: InvocationContext,
    topic_id: Uuid,
    session_id: Uuid,
    turn_id: Uuid,
    provider: Arc<dyn LlmProvider>,
    summariser: Summariser,
    fallback: Option<String>,
    /// The session's catalogue entry, which a workflow filler's agents inherit.
    model_key: Option<String>,
    site: SummarySite,
    failures: Option<Arc<StepFailurePolicy>>,
    serving: ServingTurn,
}

impl SummaryVisit {
    pub(super) fn stop(&self) -> Option<&CancellationToken> {
        self.serving.cancellation()
    }

    pub(super) async fn compacting(&self, active: bool) {
        self.state
            .send_to_session(
                self.session_id,
                &swage_protocol::client::websocket::ServerEvent::ContextCompaction {
                    active,
                    began_ms_ago: None,
                },
            )
            .await;
    }

    pub(super) async fn run(
        &self,
        request: CompletionRequest,
        calls: &mut Vec<SuccessionCall>,
    ) -> Result<String, SuccessionError> {
        let mut executor = SummaryExecutor {
            visit: self,
            model: request.model.clone(),
            calls,
        };
        // Stop ends the visit where it stands: a provider call is dropped, a
        // plugin's host calls are interrupted and a saved run is cancelled.
        let outcome = swage_agent::compaction::while_active(
            self.stop(),
            self.graph.execute_slot(&mut executor, request),
        )
        .await
        .ok_or(SuccessionError::Stopped)??;
        match outcome {
            SlotOutcome::Served(summary) => Ok(summary),
            SlotOutcome::Removed(_) => Err(SuccessionError::Summariser(
                "the captured graph has no succession step".into(),
            )),
        }
    }

    /// `key_failed` where the step failed for a provider's key. That ends the
    /// turn under its own name, so what the graph has a failed step do is
    /// left out.
    async fn record_step(
        &self,
        call: StepInvocation<'_>,
        implementation: Option<&str>,
        fallback: Option<&str>,
        location: Option<&str>,
        input: &Value,
        result: Result<Value, StepFailure>,
        key_failed: bool,
    ) {
        let _ = crate::turn_graph::steps::record_step(
            &self.state,
            call,
            StepRecord {
                source: None,
                session_id: self.session_id,
                turn_id: self.turn_id,
                site: self.site.as_str(),
                implementation,
                fallback,
                location,
                input: Some(input),
                failures: self.failures.as_deref().filter(|_| !key_failed),
                cancellation: self.serving.cancellation(),
            },
            result,
        )
        .await;
    }
}

#[async_trait::async_trait]
impl CompactionSummariser for SummaryVisit {
    fn required_step_failure(&self) -> Option<&str> {
        self.failures
            .as_deref()
            .and_then(StepFailurePolicy::stopped)
    }

    async fn summarise(
        &self,
        request: CompletionRequest,
    ) -> Result<SummaryAnswer, swage_core::ProviderError> {
        let mut calls = Vec::new();
        let summary = COMPLETION_ATTRIBUTION
            .scope(
                CompletionAttribution {
                    session_id: self.session_id,
                    turn_id: Some(self.turn_id),
                },
                self.run(request, &mut calls),
            )
            .await;
        let summary = match summary {
            Err(SuccessionError::Provider(error)) if error.is_key_failure() => return Err(error),
            result => result.map_err(|error| error.to_string()),
        };
        Ok(SummaryAnswer { summary, calls })
    }
}

struct SummaryExecutor<'a> {
    visit: &'a SummaryVisit,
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
        let visit = self.visit;
        let mut implementation = None;
        let mut fallback = None;
        let mut location = None;
        let secrets = crate::turn_graph::steps::StepSecrets::mask(&visit.state, input);
        let given = secrets.masked().clone();
        let input = given.clone();
        let mut key_failure = None;
        let value = match &call.step.filler {
            StepFiller::Plugin { name } => {
                let draw = slot_variant(
                    &visit.state,
                    &visit.experimentation,
                    call.step.function_name(),
                    name,
                    visit.session_id,
                    Some(visit.turn_id),
                    Some(visit.topic_id),
                )
                .await;
                fallback.clone_from(&draw.refusal);
                match slot_for_draw(
                    &visit.state,
                    &draw,
                    &visit.context,
                    Some(visit.topic_id),
                    None,
                )
                .await
                {
                    Ok(mut slot) => {
                        implementation = Some(format!("plugin {}", slot.plugin));
                        location = slot.stands_at().map(str::to_owned);
                        slot.use_provider(&visit.state, &visit.provider);
                        slot.serve_turn(&visit.serving);
                        slot.transform_summary(
                            call.step.function_name(),
                            &input,
                            self.model.clone(),
                            self.calls,
                        )
                        .await
                        .map_err(|failure| {
                            key_failure = failure.key_failure().cloned();
                            StepFailure::from(failure)
                        })
                    }
                    Err(reason) => Err(StepFailure::host(reason)),
                }
            }
            StepFiller::Workflow { name } => {
                implementation = Some(format!("workflow {name}"));
                Box::pin(crate::workflow::run_saved_workflow_for_slot(
                    visit.state.clone(),
                    name,
                    input,
                    std::time::Duration::from_secs(120),
                    Some(visit.session_id),
                    Some(visit.turn_id),
                    Some(visit.topic_id),
                    visit.model_key.clone(),
                    Some(&call.step.id),
                    visit.serving.cancellation(),
                ))
                .await
            }
            StepFiller::Builtin => Err(StepFailure::host(
                "there is no built-in succession transform",
            )),
        };
        let result = value
            .map(|value| secrets.restore(value))
            .and_then(|value| {
                decode(value).map_err(|error| {
                    let reason = match &error {
                        SuccessionError::Summariser(reason) => reason.clone(),
                        other => other.to_string(),
                    };
                    StepFailure::told(error.to_string(), reason)
                })
            })
            .map_err(|error| error.for_step(&call.step.id));
        self.visit
            .record_step(
                call,
                implementation.as_deref(),
                fallback.as_deref(),
                location.as_deref(),
                &given,
                result.as_ref().map(account).map_err(Clone::clone),
                key_failure.is_some(),
            )
            .await;
        result.map_err(|error| match key_failure {
            Some(refused) => SuccessionError::Provider(refused),
            None => SuccessionError::Summariser(error.to_string()),
        })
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
        let input_model = self.visit.model_key.clone();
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
                    .map(|message| ChatMessage::new(message.role.into(), message.content))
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
        let visit = self.visit;
        let given = succession::summary_request_record(&input);
        let result = visit
            .summariser
            .complete(
                input,
                visit.model_key.as_deref(),
                visit.provider.as_ref(),
                self.calls,
            )
            .await;
        visit
            .record_step(
                call,
                Some(&visit.summariser.describe()),
                visit.fallback.as_deref(),
                None,
                &given,
                result
                    .as_ref()
                    .map(|summary| json!({ "summary": summary }))
                    .map_err(|error| StepFailure::host(error.to_string())),
                matches!(&result, Err(SuccessionError::Provider(error)) if error.is_key_failure()),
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
