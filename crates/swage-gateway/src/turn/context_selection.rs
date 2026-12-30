//! Choosing and running the context assembly a turn is served by.
//!
//! Placed here because it has one responsibility a reader can hold without
//! the coordinator: which assembly and which working-norms scaffold serve
//! this turn — each an experiment location whose decision lands in the audit
//! trail — and running the chosen assembly over the built elements. The
//! ordinary turn and the delegated turn select through this one seam.

use super::{
    AppState, ContextElement, GatewayError, Path, ScopeLocation, TiktokenTokeniser, Uuid,
    configuration_hierarchy, is_default_context_assembly,
};

use crate::plugin::slot::{PluginSlot, slot_for_draw, slot_variant};
use crate::turn_graph::ActiveGraph;
use crate::turn_graph::execution::StepInvocation;
use crate::turn_graph::steps::{StepRunner, StepTurn};
use std::collections::BTreeMap;
use std::sync::Arc;
use swage_config::ResolvedConfig;
use swage_context::report::AssemblyOutput;
use swage_context::tokeniser::Tokeniser;
use swage_plugin::runtime::InvocationContext;
use swage_protocol::client::turn_graph::{
    ContextProgramAccount, StepFiller, StepPosition, TurnSlot,
};
use swage_provider::attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution};

/// Settings for both the initial assembly and each assembly of a successor.
pub(super) struct AssemblySettings<'a> {
    pub config: &'a ResolvedConfig,
    pub name: &'a str,
    pub variables: &'a BTreeMap<String, String>,
    pub tokeniser: &'a TiktokenTokeniser,
    pub swage_root: &'a Path,
    pub scope: &'a ScopeLocation,
    pub agent_id: &'a str,
}

use swage_context::context_program::{AcceptedElements, accept_input, program_input};
use swage_protocol::plugin::ContextProgramInput;

/// A visit borrows the elements for as long as its graph steps run. The same
/// assembler serves the first pass and any successor under the captured turn.
#[async_trait::async_trait]
pub(super) trait TurnAssembler: Send {
    async fn assemble(
        &mut self,
        elements: &[Box<dyn ContextElement>],
    ) -> Result<AssemblyOutput, String>;

    /// Whether every element it is given is in what it assembles, so that
    /// none can be left out by an author's choice.
    fn carries_every_element(&self) -> bool;
}

/// A turn's context program selection, retained when succession reassembles
/// the context. Its account describes the assembly the turn will use.
pub(super) struct ContextProgram<'a> {
    settings: AssemblySettings<'a>,
    plugin: Option<PluginSlot>,
    selection_fallback: Option<String>,
    attribution: CompletionAttribution,
    steps: Option<ProgramSteps>,
    pub(super) account: ContextProgramAccount,
}

/// The captured revision's steps around context assembly: those before it
/// hand the program its elements, and the last after it hands on the
/// messages the model call receives.
struct ProgramSteps {
    graph: Arc<ActiveGraph>,
    runner: StepRunner,
}

impl<'a> ContextProgram<'a> {
    pub(super) async fn select(
        state: &AppState,
        settings: AssemblySettings<'a>,
        graph: &crate::turn_graph::ActiveGraph,
        context: &InvocationContext,
        topic_id: Uuid,
        attribution: CompletionAttribution,
    ) -> Self {
        let filler = graph.graph.filler_for(TurnSlot::ContextProgram);
        let (plugin, selection_fallback) = match &filler {
            StepFiller::Plugin { name } => {
                let draw = slot_variant(
                    state,
                    &settings.config.experimentation,
                    TurnSlot::ContextProgram.as_str(),
                    name,
                    attribution.session_id,
                    attribution.turn_id,
                    Some(topic_id),
                )
                .await;
                match slot_for_draw(state, &draw, context, Some(topic_id), Some("Swage’s own"))
                    .await
                {
                    Ok(slot) => (Some(slot), draw.refusal),
                    Err(reason) => (None, Some(super::after_reason(draw.refusal, reason))),
                }
            }
            _ => (None, None),
        };
        Self {
            settings,
            plugin,
            selection_fallback,
            attribution,
            steps: None,
            account: ContextProgramAccount {
                filler,
                served: "builtin".into(),
                fallback: None,
            },
        }
    }
}

impl ContextProgram<'_> {
    /// Bind this program to `turn`: its plugin completes on the turn's own
    /// provider and model, a delegated agent's included, under the turn's
    /// Stop; and `graph`'s steps before and after context assembly run on
    /// every assembly it makes, the first and each successor's.
    pub(super) fn serving(
        mut self,
        state: &AppState,
        graph: &Arc<ActiveGraph>,
        turn: &StepTurn<'_>,
    ) -> Self {
        let runner = StepRunner::for_turn(state, TurnSlot::ContextProgram.as_str(), turn);
        if let Some(slot) = &mut self.plugin {
            slot.use_provider(state, turn.provider);
            slot.serve_turn(&runner.serving);
        }
        let serves = |position| {
            graph
                .graph
                .steps_at(TurnSlot::ContextProgram, position)
                .next()
                .is_some()
        };
        if serves(StepPosition::Before) || serves(StepPosition::After) {
            self.steps = Some(ProgramSteps {
                graph: Arc::clone(graph),
                runner,
            });
        }
        self
    }

    /// Each after step receives the assembled messages as a
    /// `ContextProgramOutput` and returns the messages to send. By default a
    /// step that fails, or answers messages a provider would refuse, leaves
    /// the messages as they were; the record says why. A failure the reply
    /// depends on (`stop`) ends assembly with the step's reason instead.
    async fn run_after_steps(&self, mut output: AssemblyOutput) -> Result<AssemblyOutput, String> {
        let Some(after) = &self.steps else {
            return Ok(output);
        };
        for step in after
            .graph
            .graph
            .steps_at(TurnSlot::ContextProgram, StepPosition::After)
        {
            let input = serde_json::to_value(swage_protocol::plugin::ContextProgramOutput {
                messages: output
                    .messages
                    .iter()
                    .map(|message| serde_json::to_value(message).expect("message"))
                    .collect(),
                report: None,
            })
            .expect("context output");
            let call = StepInvocation {
                graph_revision: after.graph.revision,
                step,
            };
            let edited = after
                .runner
                .transform(call, None, input, |value| {
                    let composed: swage_protocol::plugin::ContextProgramOutput =
                        serde_json::from_value(value).map_err(|error| error.to_string())?;
                    let messages = composed
                        .messages
                        .iter()
                        .enumerate()
                        .map(|(index, message)| {
                            swage_core::step_message_value(message)
                                .map_err(|reason| format!("message {index} {reason}"))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    if messages.is_empty() {
                        return Err("the step returned no messages".into());
                    }
                    if let Some(incomplete) = swage_core::incomplete_tool_round(&messages) {
                        return Err(format!(
                            "a provider would refuse the messages: {incomplete}"
                        ));
                    }
                    Ok(messages)
                })
                .await;
            if let Some(reason) = after.runner.stopped() {
                return Err(reason.to_owned());
            }
            match edited {
                Ok(messages) => output.messages = messages,
                Err(error) => {
                    tracing::warn!(%error, "a step after context assembly failed; its input is sent");
                }
            }
        }
        let report = &mut output.report;
        report.total_tokens = self.settings.tokeniser.count_messages(&output.messages);
        report.budget_remaining = report
            .budget
            .map(|budget| budget as isize - report.total_tokens as isize);
        Ok(output)
    }
}

#[async_trait::async_trait]
impl TurnAssembler for ContextProgram<'_> {
    async fn assemble(
        &mut self,
        elements: &[Box<dyn ContextElement>],
    ) -> Result<AssemblyOutput, String> {
        let edited = self.run_before_steps(elements).await?;

        let output = if let Some(edited) = edited {
            let mut output = self.assemble_body(&edited.elements).await;
            output.report.declared_omissions.extend(edited.left_out);
            output
        } else {
            self.assemble_body(elements).await
        };
        self.run_after_steps(output).await
    }

    fn carries_every_element(&self) -> bool {
        self.plugin.is_none()
            && is_default_context_assembly(self.settings.name.trim())
            && self.steps.as_ref().is_none_or(|steps| {
                [StepPosition::Before, StepPosition::After]
                    .into_iter()
                    .all(|position| {
                        steps
                            .graph
                            .graph
                            .steps_at(TurnSlot::ContextProgram, position)
                            .next()
                            .is_none()
                    })
            })
    }
}

impl ContextProgram<'_> {
    /// Each step before context assembly receives the assembly's elements as
    /// a `ContextProgramInput` and returns the elements the program
    /// composes. By default a step that fails, or returns what the check
    /// refuses, leaves the elements as it received them; a failure the reply
    /// depends on (`stop`) ends assembly with the step's reason instead.
    /// `None` when no step ran, so the program composes the turn's own
    /// elements.
    async fn run_before_steps(
        &self,
        elements: &[Box<dyn ContextElement>],
    ) -> Result<Option<AcceptedElements>, String> {
        let Some(steps) = &self.steps else {
            return Ok(None);
        };
        let settings = &self.settings;
        let mut accepted: Option<AcceptedElements> = None;
        for step in steps
            .graph
            .graph
            .steps_at(TurnSlot::ContextProgram, StepPosition::Before)
        {
            let held = accepted
                .as_ref()
                .map_or(elements, |accepted| accepted.elements.as_slice());
            // The check compares the return with this very value: a message
            // takes a fresh identity each time an element is read, so a
            // second making of it would never compare equal.
            let given = program_input(
                held,
                settings.variables,
                settings.tokeniser,
                settings.name,
                settings.config.runtime.context.budget,
            );
            let input = serde_json::to_value(&given).expect("a context program input");
            let call = StepInvocation {
                graph_revision: steps.graph.revision,
                step,
            };
            let returned = steps
                .runner
                .transform(call, None, input, |value| {
                    let returned: ContextProgramInput =
                        serde_json::from_value(value).map_err(|error| error.to_string())?;
                    accept_input(held, &given, returned, settings.tokeniser, &step.id)
                })
                .await;
            if let Some(reason) = steps.runner.stopped() {
                return Err(reason.to_owned());
            }
            match returned {
                Ok(mut returned) => {
                    if let Some(earlier) = accepted.take() {
                        let mut left_out = earlier.left_out;
                        left_out.append(&mut returned.left_out);
                        returned.left_out = left_out;
                    }
                    accepted = Some(returned);
                }
                Err(error) => {
                    tracing::warn!(%error, "a step before context assembly failed; the elements stand");
                }
            }
        }
        Ok(accepted)
    }
}

impl ContextProgram<'_> {
    async fn assemble_body(&mut self, elements: &[Box<dyn ContextElement>]) -> AssemblyOutput {
        let settings = &self.settings;
        let kernel = || settings.assemble_builtin(elements);
        self.account.served = "builtin".into();
        self.account.fallback.clone_from(&self.selection_fallback);
        let Some(slot) = &self.plugin else {
            return kernel();
        };
        match COMPLETION_ATTRIBUTION
            .scope(
                self.attribution,
                slot.context_program(
                    elements,
                    settings.variables,
                    settings.tokeniser,
                    settings.name,
                    &settings.config.runtime.context,
                    &kernel,
                ),
            )
            .await
        {
            Ok(output) => {
                self.account.served = slot.served_as();
                output
            }
            Err(error) => {
                tracing::warn!(%error, "the context-program plugin failed; the kernel's assembly serves");
                self.account.fallback =
                    Some(super::after_reason(self.account.fallback.take(), error));
                kernel()
            }
        }
    }
}

pub(super) struct ContextChoices {
    pub(super) assembly_name: String,
    pub(super) working_norms_scaffold: swage_context::working_norms::WorkingNormsScaffold,
    pub(super) material_quoting: crate::material::MaterialQuoting,
    pub(super) opening: super::opening::OpeningPolicy,
    pub(super) offer: super::discovery::Policy,
}

const WORKING_NORMS_AUTHORED_V1: &str = "authored-v1";
pub(super) const WORKING_NORMS_FAMILY_FALLBACK: &str = "family-fallback";

pub(super) async fn select_context_assembly(
    state: &AppState,
    config: &swage_config::ResolvedConfig,
    session_id: Uuid,
    turn_id: Uuid,
    call_override: Option<&str>,
) -> Result<ContextChoices, GatewayError> {
    if let Some(call_override) = call_override {
        swage_core::validate_context_assembly_name(call_override)
            .map_err(GatewayError::ConfigError)?;
    }
    // The assembly name is an experiment location: when variants are
    // registered for it, its first use draws which serves this session
    // (honouring the kill switch and forced pins), and that decision —
    // including "experimentation is off" — lands in the audit trail. The
    // report and every model-facing surface stay function-named; the audit
    // record is the only place the variant id appears.
    let configured_assembly = call_override
        .unwrap_or(&config.runtime.context.assembly)
        .trim()
        .to_owned();
    let assembly_variants = config
        .runtime
        .context
        .alternatives
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let decision = crate::experimentation::select_session_variant(
        state,
        &config.experimentation,
        crate::experimentation::LOCATION_CONTEXT_ASSEMBLY,
        &assembly_variants,
        &configured_assembly,
        session_id,
        Some(turn_id),
    )
    .await
    .map_err(|error| GatewayError::ConfigError(error.to_string()))?;

    // The working-norms text is its own experiment location, drawn beside
    // the assembly choice. The exact-model native scaffold is the default;
    // the established family text remains a registered alternative.
    let working_norms_scaffold = crate::experimentation::select_session_value(
        state,
        &config.experimentation,
        crate::experimentation::LOCATION_WORKING_NORMS,
        &[
            (
                WORKING_NORMS_AUTHORED_V1,
                swage_context::working_norms::WorkingNormsScaffold::Native,
            ),
            (
                WORKING_NORMS_FAMILY_FALLBACK,
                swage_context::working_norms::WorkingNormsScaffold::FamilyFallback,
            ),
        ],
        session_id,
        Some(turn_id),
    )
    .await
    .map_err(|error| GatewayError::ConfigError(error.to_string()))?;

    // How much reference material the turn quotes whole is its own
    // location. The authored limits are the only variant registered.
    let authored_quoting = crate::material::MaterialQuoting::AUTHORED;
    let material_quoting = crate::experimentation::select_session_value(
        state,
        &config.experimentation,
        crate::experimentation::LOCATION_MATERIAL_QUOTING,
        &[(authored_quoting.variant, authored_quoting)],
        session_id,
        Some(turn_id),
    )
    .await
    .map_err(|error| GatewayError::ConfigError(error.to_string()))?;

    Ok(ContextChoices {
        assembly_name: decision.variant,
        working_norms_scaffold,
        material_quoting,
        offer: super::discovery::select_policy(state, &config.experimentation, session_id, turn_id)
            .await
            .map_err(|error| GatewayError::ConfigError(error.to_string()))?,
        opening: super::opening::select_policy(state, &config.experimentation, session_id, turn_id)
            .await
            .map_err(|error| GatewayError::ConfigError(error.to_string()))?,
    })
}

impl AssemblySettings<'_> {
    fn assemble_builtin(&self, elements: &[Box<dyn ContextElement>]) -> AssemblyOutput {
        let assembly_name = self.name.trim();
        if is_default_context_assembly(assembly_name) {
            return swage_context::assembly::default_assembly_with_variables(
                elements,
                &self.config.runtime.context,
                self.tokeniser,
                self.variables,
            );
        }

        let search_levels =
            configuration_hierarchy(self.swage_root, self.scope, Some(self.agent_id));
        let level_refs: Vec<(swage_config::HierarchyLevel, &Path)> = search_levels
            .iter()
            .map(|(level, path)| (level.clone(), path.as_path()))
            .collect();
        let source_path =
            swage_context::js_assembly::resolve_js_assembly(assembly_name, &level_refs);
        swage_context::js_assembly::assemble_named(
            assembly_name,
            source_path.as_deref(),
            elements,
            &self.config.runtime.context,
            self.tokeniser,
            self.variables,
        )
    }
}

#[cfg(test)]
mod program_step_tests;
#[cfg(test)]
mod variant_tests;
