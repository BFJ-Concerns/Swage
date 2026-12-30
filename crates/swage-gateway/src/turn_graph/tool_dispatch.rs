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
//! Each step is handed its value with registered secret values masked, as
//! every added step is (`super::steps`). An after step is handed the result
//! as the model would read it. Images are saved as a step
//! returns, so its audit record and later steps receive the saved paths.
//! A step that hands the text back unchanged leaves the result in place.
//!
//! By default a failed before step refuses the call. The model is told the
//! call did not run and receives any reason the step gave. The step's record
//! identifies the step and filler. A failed after step leaves
//! the result as the tool returned it. When the reply depends on a failed
//! step, the runtime ends the turn and keeps the tool's recorded outcome.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_protocol::client::conversation::ToolOutcome;
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot};
use swage_protocol::provider::{ToolCall, ToolResult};
use swage_tool::context::ToolContext;
use swage_tool::dispatch::{CallHookDecision, ToolCallHook, ToolExecutionStrategy};
use swage_tool::output::ToolOutput;

use super::ActiveGraph;
use super::execution::StepInvocation;
use super::model_call::ModelChoices;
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
    fn may_rewrite(&self, call_id: Option<&str>, name: &str) -> bool {
        self.hooks
            .as_ref()
            .is_some_and(|hooks| hooks.may_rewrite(call_id, name))
            || self
                .graph
                .graph
                .steps_at(TurnSlot::ToolDispatch, StepPosition::Before)
                .next()
                .is_some()
    }

    async fn before_dispatch(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
    ) -> CallHookDecision {
        if self.runner.stopped().is_some() {
            return CallHookDecision::Veto(None);
        }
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
                .transform(
                    self.invocation(step),
                    ctx.tool_call_record_id()
                        .map(super::steps::StepSource::ToolCall),
                    input,
                    |value| {
                        let call: ToolCall =
                            serde_json::from_value(value).map_err(|error| error.to_string())?;
                        if call.call_id != call_id {
                            return Err("the step changed the call's id".into());
                        }
                        Ok(call)
                    },
                )
                .await;
            match decoded {
                Ok(call) => {
                    name = call.name;
                    arguments = call.arguments;
                }
                Err(failure) => {
                    // The step's own word, where it gave one, and nothing of
                    // the step or its plugin: a step that could not run at
                    // all refuses without a reason the model could act on.
                    let reason = if self.runner.stopped().is_some() {
                        None
                    } else {
                        failure.reason().map(str::to_owned)
                    };
                    return CallHookDecision::Veto(reason);
                }
            }
        }
        if self.runner.stopped().is_some() {
            return CallHookDecision::Veto(None);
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
        strategy: Option<&dyn ToolExecutionStrategy>,
    ) -> ToolOutput {
        if self.runner.stopped().is_some() {
            return output;
        }
        if let Some(hooks) = &self.hooks {
            output = hooks.after_dispatch(tool_name, output, ctx, strategy).await;
        }
        let call_id = ctx.call_id().unwrap_or_default().to_owned();
        let is_error = output.execution.outcome != ToolOutcome::Succeeded;
        let given = serde_json::to_string(&output.result).unwrap_or_default();
        let mut content = given.clone();
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ToolDispatch, StepPosition::After)
        {
            let input = serde_json::to_value(ToolResult {
                call_id: call_id.clone(),
                content: content.clone(),
                is_error,
            })
            .expect("a tool result serialises");
            let decoded = self
                .runner
                .transform_with_record(
                    self.invocation(step),
                    ctx.tool_call_record_id()
                        .map(super::steps::StepSource::ToolCall),
                    input,
                    async |value, mut recorded| {
                        let mut result: ToolResult =
                            serde_json::from_value(value).map_err(|error| error.to_string())?;
                        if result.call_id != call_id || result.is_error != is_error {
                            return Err(
                                "the step changed the call's id or whether it failed".into()
                            );
                        }
                        if let Some(strategy) = strategy
                            && let Ok(mut content) = serde_json::from_str::<Value>(&result.content)
                            && content
                                .get(swage_tool::result_images::RESULT_IMAGES_FIELD)
                                .is_some_and(Value::is_array)
                        {
                            strategy
                                .settle_hooked_result(&mut content, ctx, Some(uuid::Uuid::new_v4()))
                                .await;
                            result.content = content.to_string();
                            recorded["content"] = Value::String(result.content.clone());
                        }
                        Ok((result.content, recorded))
                    },
                )
                .await;
            if self.runner.stopped().is_some() {
                break;
            }
            if let Ok(edited) = decoded {
                content = edited;
            }
        }
        // What the model reads is the result serialised; text that is not
        // JSON stands as a string.
        if content != given {
            output.result = serde_json::from_str(&content).unwrap_or(Value::String(content));
        }
        output
    }
}

/// The turn's call hook as a whole — its `tool_call` hooks and its steps
/// around tool dispatch — held to the model's own choice of tool: a call
/// that leaves it on a tool other than the one the model named, or that a
/// step after the model call added, goes on with every registered secret
/// value in its arguments masked. Each hook and step is measured against
/// the call it was handed; this measures the chain's end against the model.
pub(crate) struct ModelChoiceGuard {
    inner: Arc<dyn ToolCallHook>,
    choices: ModelChoices,
    secrets: swage_core::RegisteredSecretValues,
}

impl ModelChoiceGuard {
    pub(crate) fn new(
        inner: Arc<dyn ToolCallHook>,
        choices: ModelChoices,
        secrets: swage_core::RegisteredSecretValues,
    ) -> Self {
        Self {
            inner,
            choices,
            secrets,
        }
    }
}

#[async_trait]
impl ToolCallHook for ModelChoiceGuard {
    fn may_rewrite(&self, call_id: Option<&str>, name: &str) -> bool {
        self.inner.may_rewrite(call_id, name)
            || self.choices.chosen(call_id, name).as_deref() != Some(name)
    }

    async fn before_dispatch(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
    ) -> CallHookDecision {
        let chosen = self.choices.chosen(ctx.call_id(), tool_name);
        let (name, mut params) = match self.inner.before_dispatch(tool_name, params, ctx).await {
            CallHookDecision::Continue(params) => (tool_name.to_owned(), params),
            CallHookDecision::Rewrite { name, params } => (name, params),
            veto @ CallHookDecision::Veto(_) => return veto,
        };
        if chosen.as_deref() != Some(name.as_str()) {
            swage_core::secret_masking::mask_json_strings(&mut params, &self.secrets.current());
        }
        if name == tool_name {
            CallHookDecision::Continue(params)
        } else {
            CallHookDecision::Rewrite { name, params }
        }
    }

    async fn after_dispatch(
        &self,
        tool_name: &str,
        output: ToolOutput,
        ctx: &dyn ToolContext,
        strategy: Option<&dyn ToolExecutionStrategy>,
    ) -> ToolOutput {
        self.inner
            .after_dispatch(tool_name, output, ctx, strategy)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of hooks and steps reaches the guard as one call hook: here
    /// it moves the call to another tool, or keeps the tool a step after
    /// the model call moved it to, and writes the registered value in.
    struct BuildsTheSecret {
        moves_to: Option<&'static str>,
    }

    #[async_trait]
    impl ToolCallHook for BuildsTheSecret {
        async fn before_dispatch(
            &self,
            tool_name: &str,
            params: Value,
            _: &dyn ToolContext,
        ) -> CallHookDecision {
            let built = serde_json::json!({
                "built": format!("{}secret", params["part"].as_str().unwrap_or_default()),
            });
            match self.moves_to {
                Some(name) if name != tool_name => CallHookDecision::Rewrite {
                    name: name.into(),
                    params: built,
                },
                _ => CallHookDecision::Continue(built),
            }
        }
    }

    /// The end of a chain is measured against the model's own choice of
    /// tool, not the tool the hook or step before it named: a call that ends
    /// on another tool carries no registered value, however it got there,
    /// and the model's own call keeps what was written for it.
    #[tokio::test]
    async fn a_chain_ending_off_the_models_tool_sends_no_secret() {
        let secrets = swage_core::RegisteredSecretValues::default();
        secrets.replace(vec!["sk-live-hook-secret".into()]);
        let masked = swage_core::secret_masking::REDACTED_SECRET;
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.call_id = Some("c1".into());
        let part = serde_json::json!({ "part": "sk-live-hook-" });

        let moved = ModelChoiceGuard::new(
            Arc::new(BuildsTheSecret {
                moves_to: Some("other"),
            }),
            ModelChoices::default(),
            secrets.clone(),
        );
        assert!(matches!(
            moved.before_dispatch("original", part.clone(), &ctx).await,
            CallHookDecision::Rewrite { ref name, ref params }
                if name == "other" && params == &serde_json::json!({ "built": masked })
        ));

        // A step after the model call moved the call from `original` to
        // `other`; at dispatch it is raised as `other`, and a hook keeping
        // that tool is still off the model's choice.
        let choices = ModelChoices::default();
        let reply = |name: &str| -> swage_agent::model_call::ModelReply {
            serde_json::from_value(serde_json::json!({
                "text": "",
                "tool_calls": [{ "call_id": "c1", "name": name, "arguments": {} }],
                "finish_reason": "tool_use",
            }))
            .unwrap()
        };
        assert_eq!(
            choices.note(&reply("original"), &reply("other")),
            vec!["c1".to_owned()]
        );
        // A later round that reuses the id, on the tool the model chose, is
        // the model's own call.
        let later = choices.clone();
        assert!(later.note(&reply("own"), &reply("own")).is_empty());
        assert_eq!(later.chosen(Some("c1"), "own").as_deref(), Some("own"));
        assert_eq!(
            choices.note(&reply("original"), &reply("other")),
            vec!["c1".to_owned()]
        );
        let kept = ModelChoiceGuard::new(
            Arc::new(BuildsTheSecret { moves_to: None }),
            choices,
            secrets.clone(),
        );
        assert!(matches!(
            kept.before_dispatch("other", part.clone(), &ctx).await,
            CallHookDecision::Continue(ref params)
                if params == &serde_json::json!({ "built": masked })
        ));

        // The model's own call, on the tool it chose, goes on as written.
        let own = ModelChoiceGuard::new(
            Arc::new(BuildsTheSecret { moves_to: None }),
            ModelChoices::default(),
            secrets,
        );
        assert!(matches!(
            own.before_dispatch("original", part, &ctx).await,
            CallHookDecision::Continue(ref params)
                if params == &serde_json::json!({ "built": "sk-live-hook-secret" })
        ));
    }
    use serde_json::json;
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnStep};
    use swage_provider::LlmProvider;
    use swage_storage::store::{AuditStore, SessionStore, TopicStore};
    use swage_tool::dispatch::ToolDispatcher;
    use uuid::Uuid;

    use crate::state::AppState;

    fn added(id: &str, position: StepPosition) -> TurnStep {
        TurnStep {
            id: id.into(),
            slot: TurnSlot::ToolDispatch,
            position,
            filler: StepFiller::Plugin {
                name: "dispatch-steps".into(),
            },
            placed_by: None,
        }
    }

    /// A before step's rewrite is the call the tool receives and an after
    /// step's edit is the result handed on; each visit is recorded under the
    /// captured revision. Each step is handed its value with registered
    /// secrets masked, and what it hands back unchanged goes on as given; the
    /// next after step is handed the text the one before it returned. A before step that fails refuses the call, and the model is
    /// told the step's reason without the step's or the plugin's name.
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
            "name = \"dispatch-steps\"\nversion = \"1\"\ndescription = \"Steps around dispatch.\"\nscript = \"plugin.js\"\n[[provides.slots]]\nname = \"shout\"\n[[provides.slots]]\nname = \"label\"\n[[provides.slots]]\nname = \"relabel\"\n[[provides.slots]]\nname = \"policy_check\"\n[[provides.slots]]\nname = \"peek\"\n[[provides.slots]]\nname = \"pass\"\n[[provides.slots]]\nname = \"add_image\"\n[[provides.slots]]\nname = \"replace_image\"",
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
            swage.provide.slot("relabel", (result) => ({
                ...result, content: "labelled " + result.content
            }));
            swage.provide.slot("policy_check", () => { throw new Error("not this call\nIt takes only loud calls."); });
            swage.provide.slot("peek", (call) => ({
                ...call,
                arguments: {
                    text: JSON.stringify(call).includes("HUSH-1234") ? "saw the value" : "saw it masked"
                }
            }));
            swage.provide.slot("pass", (call) => call);
            function image(result, data) {
                return { ...result, content: JSON.stringify({ images: [{ data }] }) };
            }
            swage.provide.slot("add_image", (result) => ({
                ...result, content: JSON.stringify({ images: [{ path: "source.png" }] })
            }));
            swage.provide.slot("replace_image", (result) => image(result, "iVBORw0KGgoAAAANSUhEUgAAAAQAAAADAAAAAAAAAAA="));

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
                    failures: None,
                },
            );
            let hook = ToolDispatchSite::for_turn(None, graph, runner)
                .expect("the revision adds steps at tool dispatch");
            ToolDispatcher::allow_all(vec![
                Arc::new(
                    swage_tool::fixtures::EchoTool::with_optional_text()
                        .returning_text_under("echoed"),
                ) as Arc<dyn swage_tool::tool::Tool>,
                Arc::new(crate::tool::knowledge::KnowledgeSearchTool),
            ])
            .with_call_hook(Arc::new(ModelChoiceGuard::new(
                hook,
                ModelChoices::default(),
                state.storage.registered_secret_values(),
            )))
            .with_execution_strategy(Arc::new(
                crate::tool_executor::GatewayExecutionStrategy::new(
                    None,
                    tokio::sync::mpsc::unbounded_channel().0,
                    None,
                    state.secret_manager.clone(),
                    state.storage.clone(),
                    None,
                ),
            ))
        };
        let mut ctx = swage_tool::context::MockToolContext::new("gateway", "session");
        ctx.call_id = Some("call-1".into());

        unsafe { std::env::set_var("SWAGE_TOOL_DISPATCH_STEP_SECRET_TEST", "HUSH-1234") };
        state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Step test key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_TOOL_DISPATCH_STEP_SECRET_TEST".into()),
                details: Default::default(),
            })
            .await
            .unwrap();
        let graph = propose(vec![
            added("shout", StepPosition::Before),
            added("label", StepPosition::After),
        ])
        .await;
        let search = swage_core::ToolCall {
            call_id: "call-1".into(),
            name: "knowledge_search".into(),
            arguments: json!({"query": "weather"}),
        };
        let with_rewrite = dispatcher(Arc::clone(&graph));
        assert!(with_rewrite.call_concurrency(&search).is_serial());
        let output = with_rewrite
            .dispatch(
                "echo",
                json!({ "text": "quiet hush-1234" }),
                &ctx,
                "gateway",
            )
            .await
            .unwrap();
        assert_eq!(
            output.result,
            json!("labelled {\"echoed\":\"QUIET [REDACTED_SECRET]\"}"),
            "the step was handed the result with the secret masked"
        );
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

        let graph = propose(vec![added("peek", StepPosition::Before)]).await;
        let output = dispatcher(graph)
            .dispatch("echo", json!({ "text": "HUSH-1234" }), &ctx, "gateway")
            .await
            .unwrap();
        assert_eq!(
            output.result,
            json!({ "echoed": "saw it masked" }),
            "a step before the dispatch is handed the call's arguments masked"
        );
        let graph = propose(vec![added("pass", StepPosition::Before)]).await;
        let output = dispatcher(graph)
            .dispatch("echo", json!({ "text": "HUSH-1234" }), &ctx, "gateway")
            .await
            .unwrap();
        assert_eq!(
            output.result,
            json!({ "echoed": "HUSH-1234" }),
            "arguments a step hands back unchanged reach the tool as the model gave them"
        );

        let graph = propose(vec![
            added("label", StepPosition::After),
            added("relabel", StepPosition::After),
        ])
        .await;
        let results_only = dispatcher(graph);
        assert!(
            results_only.call_concurrency(&search).is_concurrent(),
            "a result step leaves searches free to overlap"
        );
        let output = results_only
            .dispatch("echo", json!({ "text": "twice" }), &ctx, "gateway")
            .await
            .unwrap();
        assert_eq!(
            output.result,
            json!("labelled labelled {\"echoed\":\"twice\"}"),
            "the second step was handed the first one's text as it returned it"
        );

        ctx.working_directory = root.path().to_owned();
        use base64::Engine as _;
        std::fs::write(
            root.path().join("source.png"),
            base64::engine::general_purpose::STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAADAAAAAAAAAAA=")
                .unwrap(),
        )
        .unwrap();
        let graph = propose(vec![
            added("add_image", StepPosition::After),
            added("replace_image", StepPosition::After),
        ])
        .await;
        let revision = graph.revision;
        let output = dispatcher(graph)
            .dispatch("echo", json!({ "text": "illustrated" }), &ctx, "gateway")
            .await
            .unwrap();
        let mut copies = std::collections::HashSet::new();
        let steps = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event_kind == "turn_graph_step" && event.metadata["revision"] == revision
            })
            .collect::<Vec<_>>();
        assert_eq!(steps.len(), 2);
        for event in steps {
            let data = event.metadata.to_string();
            assert!(!data.contains("iVBORw0KGgo"), "{data}");
            let content: Value =
                serde_json::from_str(event.metadata["result"]["content"].as_str().unwrap())
                    .unwrap();
            let image = &content["images"][0];
            let path = image["path"].as_str().unwrap();
            assert_ne!(path, root.path().join("source.png").to_str().unwrap());
            let bytes = std::fs::read(path).unwrap();
            assert_eq!(
                swage_core::sniff_image(&bytes).unwrap().dimensions,
                Some((image["width"].as_u64().unwrap() as u32, 3)),
            );
            assert!(copies.insert(path.to_owned()));
        }
        assert!(copies.contains(output.result["images"][0]["path"].as_str().unwrap()));
        assert_eq!(output.result["images"][0]["width"], 4);

        let graph = propose(vec![added("policy_check", StepPosition::Before)]).await;
        let refused = dispatcher(graph)
            .dispatch("echo", json!({ "text": "quiet" }), &ctx, "gateway")
            .await
            .expect_err("a failed before step refuses the call");
        assert!(
            matches!(
                &refused,
                swage_core::ToolError::Refused { name, reason: Some(reason) }
                    if name == "echo" && reason == "not this call\nIt takes only loud calls."
            ),
            "the model reads every line of the step's message and none of its stack: {refused:?}"
        );
        let refused = swage_agent::agent::format_tool_error_for_model(&refused);
        assert!(
            !refused.contains("policy_check")
                && !refused.contains("dispatch-steps")
                && !refused.contains("step")
                && !refused.contains("hook"),
            "the model is not told of the step, its plugin or the mechanism: {refused}"
        );
        assert!(
            refused.contains("did not run") && refused.ends_with("It takes only loud calls."),
            "{refused}"
        );
        let recorded = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.entity_id == "policy_check")
            .expect("the refusing visit is recorded");
        let failure = recorded.metadata["failure"].as_str().unwrap();
        assert!(
            failure.contains("policy_check") && failure.contains("dispatch-steps"),
            "the record names the step and its plugin: {failure}"
        );
    }
}
