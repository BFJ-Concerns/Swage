//! One visit to a slot in the revision captured at the start of a turn.
//! The coordinator decides when it reaches the site (including repeated
//! visits such as reassembly). It keeps grants, approval and effect audit
//! in the Rust host through which every implementation acts.
//!
//! Plugins and saved workflows take the same value at a given position.
//! Before steps receive and return the input. After steps receive and return
//! the output. The body maps between them.
//!
//! | Site | Input | Output |
//! | --- | --- | --- |
//! | Context program | [`ContextProgramInput`](swage_protocol::plugin::ContextProgramInput) | [`ContextProgramOutput`](swage_protocol::plugin::ContextProgramOutput) |
//! | Tool dispatch | [`ToolCall`](swage_protocol::provider::ToolCall) | [`ToolResult`](swage_protocol::provider::ToolResult) |
//! | Curator | [`CuratorInput`](swage_protocol::plugin::isolate::CuratorInput) | [`CuratorOutput`](swage_protocol::plugin::isolate::CuratorOutput) |
//!
//! Succession's `SummaryVisit` shows how a site binds plugin calls and saved
//! runs to the serving turn, interrupts a visit on Stop and records each step
//! under the captured revision. Tool dispatch keeps the provider's call ID
//! through rewrites and gates the resulting call. An after step can edit the
//! reply text. Tool status and the curator's page references come from the
//! host's execution record. A failure after an effect starts cannot retry
//! that effect through a fallback.
//!
//! A body whose work is an agent turn asks the host to run it
//! ([`PluginHost::run_turn`](swage_plugin::PluginHost::run_turn), under the
//! `run_turn` grant) and builds the site's output from the turn the host
//! recorded. The shipped curator, `shipped/plugins/memory-curator`, is the
//! example: it maps a `PluginTurnReply` to a `CuratorOutput`.

use async_trait::async_trait;
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot, TurnStep};

use super::ActiveGraph;

/// Identifies the declaration in the turn record. Plugin admission supplies
/// the installed revision and invocation identity together with its handler.
#[derive(Clone, Copy)]
pub struct StepInvocation<'a> {
    pub graph_revision: u32,
    pub step: &'a TurnStep,
}

/// A kernel site's typed input and output, and the adapters that can serve it.
/// For a plugin, draw at `call.step.function_name()` with [`slot_variant`]
/// and bind that package with [`slot_for_plugin`]. The selected handle
/// owns invocation admission.
/// A workflow runs through `workflow::run_saved_workflow_for_slot`. The adapter
/// checks the returned value against its site's type and records what
/// served, including any fallback. Proposed effects still go through the
/// host's grants, approvals and audit after any rewrite.
///
/// [`slot_variant`]: crate::plugin::slot::slot_variant
/// [`slot_for_plugin`]: crate::plugin::slot::slot_for_plugin
#[async_trait]
pub trait SlotExecutor {
    const SLOT: TurnSlot;
    type Input: Send;
    type Output: Send;
    type Error;

    async fn before(
        &mut self,
        call: StepInvocation<'_>,
        input: Self::Input,
    ) -> Result<Self::Input, Self::Error>;

    async fn body(
        &mut self,
        call: StepInvocation<'_>,
        input: Self::Input,
    ) -> Result<Self::Output, Self::Error>;

    async fn after(
        &mut self,
        call: StepInvocation<'_>,
        output: Self::Output,
    ) -> Result<Self::Output, Self::Error>;
}

/// A removed slot leaves its input with the caller. Its filler and adjacent
/// steps make no calls. For the curator this skips the pass, leaving the
/// conversation cursor and memory pages where they were.
pub enum SlotOutcome<I, O> {
    Removed(I),
    Served(O),
}

impl ActiveGraph {
    /// This revision without the step `id`: what a turn working for that
    /// step's own run serves under, so the step never starts itself again.
    pub fn without_step(&self, id: &str) -> Self {
        let mut graph = self.graph.clone();
        graph.steps.retain(|step| step.id != id);
        Self {
            revision: self.revision,
            graph,
        }
    }

    /// Run the site's declared steps in order. An error stops this visit at
    /// the step that failed. The caller owns the turn's failure policy.
    pub async fn execute_slot<E: SlotExecutor + Send>(
        &self,
        executor: &mut E,
        mut input: E::Input,
    ) -> Result<SlotOutcome<E::Input, E::Output>, E::Error> {
        let Some(body) = self.graph.live_step(E::SLOT) else {
            return Ok(SlotOutcome::Removed(input));
        };
        let invocation = |step| StepInvocation {
            graph_revision: self.revision,
            step,
        };
        for step in self.graph.steps_at(E::SLOT, StepPosition::Before) {
            input = executor.before(invocation(step), input).await?;
        }
        let mut output = executor.body(invocation(body), input).await?;
        for step in self.graph.steps_at(E::SLOT, StepPosition::After) {
            output = executor.after(invocation(step), output).await?;
        }
        Ok(SlotOutcome::Served(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::turn_graph::{StepFiller, TurnGraph};

    /// Stand-ins for three handlers. Different input and output types make
    /// it observable which value the kernel handed to each one.
    struct Summary;

    #[async_trait]
    impl SlotExecutor for Summary {
        const SLOT: TurnSlot = TurnSlot::Succession;
        type Input = Vec<String>;
        type Output = String;
        type Error = &'static str;

        async fn before(
            &mut self,
            call: StepInvocation<'_>,
            mut lines: Vec<String>,
        ) -> Result<Vec<String>, Self::Error> {
            assert_eq!(call.graph_revision, 7);
            assert_eq!(call.step.function_name(), "omit_blanks");
            lines.retain(|line| !line.is_empty());
            Ok(lines)
        }

        async fn body(
            &mut self,
            call: StepInvocation<'_>,
            lines: Vec<String>,
        ) -> Result<String, Self::Error> {
            assert_eq!(call.graph_revision, 7);
            assert_eq!(call.step.function_name(), "succession");
            assert!(matches!(&call.step.filler, StepFiller::Workflow { name } if name == "digest"));
            Ok(lines.join(" · "))
        }

        async fn after(
            &mut self,
            call: StepInvocation<'_>,
            summary: String,
        ) -> Result<String, Self::Error> {
            assert_eq!(call.graph_revision, 7);
            assert_eq!(call.step.function_name(), "title_digest");
            Ok(format!("Notes: {summary}"))
        }
    }

    #[tokio::test]
    async fn a_visit_transforms_input_then_output_and_a_removed_slot_returns_its_input() {
        let mut graph = TurnGraph::shipped();
        let succession = graph
            .steps
            .iter()
            .position(|step| step.slot == TurnSlot::Succession)
            .unwrap();
        let steps: Vec<TurnStep> = serde_json::from_str(r#"[
            {"id":"omit_blanks","slot":"succession","position":"before","filler":{"kind":"plugin","name":"notes"}},
            {"id":"write_digest","slot":"succession","filler":{"kind":"workflow","name":"digest"}},
            {"id":"title_digest","slot":"succession","position":"after","filler":{"kind":"plugin","name":"notes"}}
        ]"#).unwrap();
        graph.steps.splice(succession..=succession, steps);
        let serving = ActiveGraph { revision: 7, graph };
        let lines = vec!["first".to_owned(), String::new(), "second".to_owned()];
        let outcome = serving
            .execute_slot(&mut Summary, lines.clone())
            .await
            .unwrap();
        assert!(matches!(outcome, SlotOutcome::Served(text) if text == "Notes: first · second"));

        let mut graph = serving.graph;
        graph.steps.retain(|step| step.slot != TurnSlot::Succession);
        let next = ActiveGraph { revision: 8, graph };
        let outcome = next
            .execute_slot(&mut Summary, lines.clone())
            .await
            .unwrap();
        assert!(matches!(outcome, SlotOutcome::Removed(input) if input == lines));
    }
}
