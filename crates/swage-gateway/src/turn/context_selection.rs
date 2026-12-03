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

use crate::plugin::slot::{PluginSlot, slot_for_plugin, slot_variant};
use std::collections::BTreeMap;
use swage_config::{ResolvedConfig, model::ContextConfig};
use swage_context::report::AssemblyOutput;
use swage_plugin::runtime::InvocationContext;
use swage_protocol::client::turn_graph::{ContextProgramAccount, StepFiller, TurnSlot};
use swage_provider::attribution::{COMPLETION_ATTRIBUTION, CompletionAttribution};

/// A turn's context program selection, retained when succession reassembles
/// the context. Its account describes the assembly the turn will use.
pub(super) struct ContextProgram {
    plugin: Option<PluginSlot>,
    selection_fallback: Option<String>,
    attribution: CompletionAttribution,
    pub(super) account: ContextProgramAccount,
}

impl ContextProgram {
    pub(super) async fn select(
        state: &AppState,
        config: &ResolvedConfig,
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
                    &config.experimentation,
                    TurnSlot::ContextProgram.as_str(),
                    name,
                    attribution.session_id,
                    attribution.turn_id,
                    Some(topic_id),
                )
                .await;
                match slot_for_plugin(state, &draw.name, context, Some(topic_id)) {
                    Ok(slot) => (Some(slot), draw.refusal),
                    Err(reason) => (None, Some(super::after_reason(draw.refusal, reason))),
                }
            }
            _ => (None, None),
        };
        Self {
            plugin,
            selection_fallback,
            attribution,
            account: ContextProgramAccount {
                filler,
                served: "builtin".into(),
                fallback: None,
            },
        }
    }

    pub(super) fn assemble(
        &mut self,
        elements: &[Box<dyn ContextElement>],
        variables: &BTreeMap<String, String>,
        tokeniser: &TiktokenTokeniser,
        assembly_name: &str,
        config: &ContextConfig,
        kernel: impl Fn() -> AssemblyOutput,
    ) -> AssemblyOutput {
        self.account.served = "builtin".into();
        self.account.fallback.clone_from(&self.selection_fallback);
        let Some(slot) = &self.plugin else {
            return kernel();
        };
        match COMPLETION_ATTRIBUTION.sync_scope(self.attribution, || {
            slot.context_program(
                elements,
                variables,
                tokeniser,
                assembly_name,
                config,
                &kernel,
            )
        }) {
            Ok(output) => {
                self.account.served = format!("plugin {}", slot.plugin);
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
    })
}

pub(super) fn execute_context_assembly(
    assembly_name: &str,
    config: &swage_config::ResolvedConfig,
    elements: &[Box<dyn ContextElement>],
    tokeniser: &TiktokenTokeniser,
    swage_root: Option<&Path>,
    scope: &ScopeLocation,
    agent_id: &str,
    variables: &std::collections::BTreeMap<String, String>,
) -> swage_context::report::AssemblyOutput {
    let assembly_name = assembly_name.trim();
    if is_default_context_assembly(assembly_name) {
        return swage_context::assembly::default_assembly_with_variables(
            elements,
            &config.runtime.context,
            tokeniser,
            variables,
        );
    }

    let search_levels = swage_root
        .map(|root| configuration_hierarchy(root, scope, Some(agent_id)))
        .unwrap_or_default();
    let level_refs: Vec<(swage_config::HierarchyLevel, &Path)> = search_levels
        .iter()
        .map(|(level, path)| (level.clone(), path.as_path()))
        .collect();
    let source_path = swage_context::js_assembly::resolve_js_assembly(assembly_name, &level_refs);
    swage_context::js_assembly::assemble_named(
        assembly_name,
        source_path.as_deref(),
        elements,
        &config.runtime.context,
        tokeniser,
        variables,
    )
}
