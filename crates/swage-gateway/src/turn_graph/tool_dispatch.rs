//! The tool-dispatch site's added steps. A before step receives the model's
//! call as a [`ToolCall`] and returns the call to make; the dispatcher's
//! gates then check that call as if the model had raised it, so a step
//! cannot reach past the session's grants or approvals. An after step
//! receives what a tool that ran returned as a [`ToolResult`] and returns
//! the text the model reads.
//!
//! The body is the dispatcher's own gates and execution. An approval can
//! suspend the call between them, and the approved run resumes in
//! `dispatch_approved`, so the steps ride the dispatcher's call hook rather
//! than one `ActiveGraph::execute_slot` visit.
//!
//! A failed before step refuses the call with its reason. A failed after
//! step leaves the result as the tool returned it: the tool has run, and
//! nothing can be retried in its place. Both are recorded.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_protocol::client::conversation::ToolOutcome;
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot};
use swage_protocol::provider::{ToolCall, ToolResult};
use swage_tool::context::ToolContext;
use swage_tool::dispatch::{CallHookDecision, ToolCallHook};
use swage_tool::output::ToolOutput;

use super::ActiveGraph;
use super::execution::StepInvocation;
use super::steps::StepRunner;

/// The turn's `tool_call` hooks, then the captured revision's before steps,
/// over each call; its after steps over each result.
pub(crate) struct ToolDispatchSite {
    hooks: Option<Arc<dyn ToolCallHook>>,
    graph: Arc<ActiveGraph>,
    runner: StepRunner,
}

impl ToolDispatchSite {
    /// The dispatcher's call hook for a turn: `None` when the turn has no
    /// hooks at `tool_call` and its revision adds no tool-dispatch steps.
    pub(crate) fn for_turn(
        hooks: Option<Arc<dyn ToolCallHook>>,
        graph: Arc<ActiveGraph>,
        runner: StepRunner,
    ) -> Option<Arc<dyn ToolCallHook>> {
        let has_steps =
            graph.graph.steps.iter().any(|step| {
                step.slot == TurnSlot::ToolDispatch && step.position != StepPosition::Body
            });
        if !has_steps {
            return hooks;
        }
        Some(Arc::new(Self {
            hooks,
            graph,
            runner,
        }))
    }

    fn invocation<'a>(
        &'a self,
        step: &'a swage_protocol::client::turn_graph::TurnStep,
    ) -> StepInvocation<'a> {
        StepInvocation {
            graph_revision: self.graph.revision,
            step,
        }
    }
}

#[async_trait]
impl ToolCallHook for ToolDispatchSite {
    async fn before_dispatch(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
    ) -> CallHookDecision {
        let (mut name, mut arguments) = match &self.hooks {
            Some(hooks) => match hooks.before_dispatch(tool_name, params, ctx).await {
                CallHookDecision::Continue(params) => (tool_name.to_owned(), params),
                CallHookDecision::Rewrite { name, params } => (name, params),
                veto @ CallHookDecision::Veto(_) => return veto,
            },
            None => (tool_name.to_owned(), params),
        };
        let call_id = ctx.call_id().unwrap_or_default().to_owned();
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ToolDispatch, StepPosition::Before)
        {
            let input = ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            };
            let input = serde_json::to_value(&input).expect("a tool call serialises");
            let decoded = self
                .runner
                .transform(self.invocation(step), input, |value| {
                    let call: ToolCall =
                        serde_json::from_value(value).map_err(|error| error.to_string())?;
                    if call.call_id != call_id {
                        return Err("the step changed the call's id".into());
                    }
                    Ok(call)
                })
                .await;
            match decoded {
                Ok(call) => {
                    name = call.name;
                    arguments = call.arguments;
                }
                Err(reason) => {
                    return CallHookDecision::Veto(format!(
                        "the call did not run because {reason}"
                    ));
                }
            }
        }
        if name == tool_name {
            CallHookDecision::Continue(arguments)
        } else {
            CallHookDecision::Rewrite {
                name,
                params: arguments,
            }
        }
    }

    async fn after_dispatch(
        &self,
        tool_name: &str,
        mut output: ToolOutput,
        ctx: &dyn ToolContext,
    ) -> ToolOutput {
        if let Some(hooks) = &self.hooks {
            output = hooks.after_dispatch(tool_name, output, ctx).await;
        }
        let call_id = ctx.call_id().unwrap_or_default().to_owned();
        let is_error = output.execution.outcome != ToolOutcome::Succeeded;
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ToolDispatch, StepPosition::After)
        {
            let content = serde_json::to_string(&output.result).unwrap_or_default();
            let input = serde_json::to_value(ToolResult {
                call_id: call_id.clone(),
                content: content.clone(),
                is_error,
            })
            .expect("a tool result serialises");
            let decoded = self
                .runner
                .transform(self.invocation(step), input, |value| {
                    let result: ToolResult =
                        serde_json::from_value(value).map_err(|error| error.to_string())?;
                    if result.call_id != call_id || result.is_error != is_error {
                        return Err("the step changed the call's id or whether it failed".into());
                    }
                    Ok(result.content)
                })
                .await;
            // What the model reads is the result serialised; text that is
            // not JSON stands as a string.
            if let Ok(edited) = decoded
                && edited != content
            {
                output.result = serde_json::from_str(&edited).unwrap_or(Value::String(edited));
            }
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnStep};
    use swage_provider::LlmProvider;
    use swage_storage::store::{AuditStore, SessionStore, TopicStore};
    use swage_tool::dispatch::ToolDispatcher;
    use uuid::Uuid;

    use crate::state::AppState;

    struct Echo;

    #[async_trait]
    impl swage_tool::tool::Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echo the text back."
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object", "properties": { "text": { "type": "string" } } })
        }
        async fn execute(
            &self,
            arguments: Value,
            _: &dyn ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            Ok(json!({ "echoed": arguments["text"] }))
        }
    }

    fn added(id: &str, position: StepPosition) -> TurnStep {
        TurnStep {
            id: id.into(),
            slot: TurnSlot::ToolDispatch,
            position,
            filler: StepFiller::Plugin {
                name: "dispatch-steps".into(),
            },
        }
    }

    /// A before step's rewrite is the call the tool receives and an after
    /// step's edit is the result handed on; each visit is recorded under the
    /// captured revision. A before step that fails refuses the call.
    #[tokio::test(flavor = "multi_thread")]
    async fn steps_around_tool_dispatch_rewrite_the_call_and_edit_its_result() {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> =
            Arc::new(crate::test_support::MockProvider::new(Vec::new()));
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            provider.clone(),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_owned(),
        );
        let plugin = root.path().join("dispatch-steps");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.toml"),
            "name = \"dispatch-steps\"\nversion = \"1\"\ndescription = \"Steps around dispatch.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"shout\"\n[[provides.slots]]\nname = \"label\"\n[[provides.slots]]\nname = \"refuse\"",
        )
        .unwrap();
        std::fs::write(
            plugin.join("plugin.js"),
            r#"
            swage.provide.slot("shout", (call) => ({
                ...call, arguments: { text: call.arguments.text.toUpperCase() }
            }));
            swage.provide.slot("label", (result) => ({
                ...result, content: "labelled " + result.content
            }));
            swage.provide.slot("refuse", () => { throw new Error("not this call"); });
            "#,
        )
        .unwrap();
        state.plugins.install(&plugin, &[], None).await.unwrap();
        state
            .plugins
            .set_enablement("dispatch-steps", None, true, None)
            .await
            .unwrap();

        let propose = |steps: Vec<TurnStep>| {
            let state = state.clone();
            async move {
                let mut graph = TurnGraph::shipped();
                for step in &mut graph.steps {
                    step.filler = StepFiller::Builtin;
                }
                let at = graph
                    .steps
                    .iter()
                    .position(|step| step.slot == TurnSlot::ToolDispatch)
                    .unwrap();
                let body = graph.steps.remove(at);
                let (before, after): (Vec<_>, Vec<_>) = steps
                    .into_iter()
                    .partition(|step| step.position == StepPosition::Before);
                let site: Vec<_> = before.into_iter().chain([body]).chain(after).collect();
                graph.steps.splice(at..at, site);
                let revision = state.turn_graph.propose(graph, None).await.unwrap();
                assert_eq!(
                    revision.activation,
                    RevisionActivation::Active,
                    "{:?}",
                    revision.failure
                );
                state.turn_graph.active()
            }
        };
        let config = state.active_config();
        let context =
            crate::plugin::slot::slot_context(Some(session.id), &session.agent_id, root.path());
        let turn_id = Uuid::new_v4();
        let dispatcher = |graph: Arc<ActiveGraph>| {
            let runner = StepRunner::for_turn(
                &state,
                "tool_dispatch",
                &crate::turn_graph::steps::StepTurn {
                    config: &config,
                    context: &context,
                    topic_id: topic.id,
                    session_id: session.id,
                    turn_id,
                    graph_revision: graph.revision,
                    provider: &provider,
                    stop: None,
                },
            );
            let hook = ToolDispatchSite::for_turn(None, graph, runner)
                .expect("the revision adds steps at tool dispatch");
            ToolDispatcher::allow_all(vec![Arc::new(Echo) as Arc<dyn swage_tool::tool::Tool>])
                .with_call_hook(hook)
        };
        let mut ctx = swage_tool::context::MockToolContext::new("gateway", "session");
        ctx.call_id = Some("call-1".into());

        let graph = propose(vec![
            added("shout", StepPosition::Before),
            added("label", StepPosition::After),
        ])
        .await;
        let output = dispatcher(Arc::clone(&graph))
            .dispatch("echo", json!({ "text": "quiet" }), &ctx, "gateway")
            .await
            .unwrap();
        assert_eq!(output.result, json!("labelled {\"echoed\":\"QUIET\"}"));
        let steps = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "turn_graph_step")
            .collect::<Vec<_>>();
        assert_eq!(steps.len(), 2, "{steps:?}");
        for event in &steps {
            assert_eq!(event.metadata["revision"], graph.revision);
            assert_eq!(event.metadata["site"], "tool_dispatch");
            assert_eq!(event.metadata["turn_id"], json!(turn_id));
            assert_eq!(event.metadata["outcome"], "completed");
        }

        let graph = propose(vec![added("refuse", StepPosition::Before)]).await;
        let refused = dispatcher(graph)
            .dispatch("echo", json!({ "text": "quiet" }), &ctx, "gateway")
            .await
            .expect_err("a failed before step refuses the call");
        assert!(refused.to_string().contains("not this call"), "{refused}");
    }
}
