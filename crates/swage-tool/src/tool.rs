//! Tool trait — the contract for all tool implementations.

use async_trait::async_trait;
use serde_json::Value;
use swage_core::{ToolDefinition, ToolError};

use crate::context::ToolContext;

/// The contract every tool must satisfy.
///
/// Tools are Send + Sync so they can be held in a shared registry and invoked
/// from async workers. The framework calls `execute` after permission checks,
/// rate limiting, and schema validation; tools receive already-validated params.
///
/// # Implementing a tool
///
/// ```rust,ignore
/// use async_trait::async_trait;
/// use serde_json::{Value, json};
/// use swage_core::ToolError;
/// use swage_tool::{context::ToolContext, tool::Tool};
///
/// struct EchoTool;
///
/// #[async_trait]
/// impl Tool for EchoTool {
///     fn name(&self) -> &str { "echo" }
///     fn description(&self) -> &str { "Returns the input unchanged." }
///     fn parameters(&self) -> Value {
///         json!({"type": "object", "properties": {"text": {"type": "string"}}})
///     }
///     async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
///         Ok(params)
///     }
/// }
/// ```
/// Declarative rendering hints a tool carries about its own calls.
///
/// Renderers consume these instead of keeping per-tool-name heuristics: a
/// new tool that declares hints renders sensibly on every surface without
/// any renderer growing a matching branch, and a tool that declares none
/// gets each surface's generic fallback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolDisplayHints {
    /// The parameter whose value is the call's one-line headline — the
    /// command for a shell tool, the path for a file tool, the query for a
    /// search tool. The framework reads it from the call's arguments at
    /// execution time; a missing or non-scalar value falls back to the
    /// generic rendering rather than erroring.
    /// A leading slash selects a nested value using JSON Pointer syntax.
    pub summary_param: Option<&'static str>,
}

/// Derive the one-line display summary for a call from its tool's hints and
/// the call's arguments. `None` means "no hint applies" — renderers fall
/// back to their generic rendering, never to a per-tool branch.
pub fn display_summary(hints: &ToolDisplayHints, arguments: &Value) -> Option<String> {
    let param = hints.summary_param?;
    let value = if param.starts_with('/') {
        arguments.pointer(param)?
    } else {
        arguments.get(param)?
    };
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Where a call would hand a secret ([`Tool::secret_destination`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretDestination {
    /// The site's origin: scheme, host and any port of its own, as
    /// `url::Origin::ascii_serialization` writes it.
    pub site: String,
    /// The address of the page the value goes into, as a person is shown it.
    pub address: String,
}

/// A stretch of a tool's description that is only about other tools, such as
/// which of them a neighbouring job belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AboutOtherTools {
    /// Every tool it is about. It goes where one of them is not listed, so
    /// what holds for each by itself takes a stretch for each.
    pub tools: &'static [&'static str],
    /// The stretch as the description holds it, with the space or
    /// punctuation that goes when it does.
    pub text: &'static str,
}

#[async_trait]
pub trait Tool: Send + Sync {
    /// Unique name used to look up this tool in the registry.
    fn name(&self) -> &str;

    /// Human-readable description shown to the model.
    fn description(&self) -> &str;

    /// Whether this session can use this part of a joined tool if granted.
    /// Controls the offer only. Execution checks the target afresh.
    fn offers_grant(&self, _key: &str) -> bool {
        true
    }

    /// For a joined tool ([`crate::operation`]), build both description
    /// and parameter schema for just these operations. Without a projection
    /// a joined tool is left out. Other tools use their ordinary definition.
    fn describe_operations(
        &self,
        _operations: &[&crate::operation::Operation],
    ) -> Option<(String, Value)> {
        None
    }

    /// A definition that can also refer to other operations this caller
    /// has. Most joined tools describe only their own operations.
    fn describe_with_grants(
        &self,
        operations: &[&crate::operation::Operation],
        _held: &dyn Fn(&str) -> bool,
    ) -> Option<(String, Value)> {
        self.describe_operations(operations)
    }

    /// The stretches of [`description`](Self::description) that serve a model
    /// nothing where it has none of the tools they are about. A request that
    /// lists none of those tools leaves the stretch out.
    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[]
    }

    /// Top-level result fields containing calls to continue this tool's work.
    /// Dispatch may replace each call with a [stand-in](Self::stands_in_for)
    /// or omit it. Leave fields carrying someone else's data undeclared.
    ///
    /// A tool that pages two streams independently would return
    /// `&["stdout_follow_up", "stderr_follow_up"]` even when only one was cut.
    fn continuation_fields(&self) -> &[&str] {
        &[]
    }

    /// The arguments with which this tool does what a call of `tool` with
    /// `arguments` would, if it can. A result that names the call to make next
    /// names this one to an agent that has this tool and not that.
    fn stands_in_for(&self, _tool: &str, _arguments: &Value) -> Option<Value> {
        None
    }

    /// The call's arguments in the form this tool reads them in: `params`
    /// without whatever the call's action never reads. The dispatcher calls
    /// this once, after any hook rewrite and before every check, and what it
    /// returns is what `effect`, the permission review, an approval
    /// question, the schema, `validate_call` and `execute` are given; the
    /// call's record keeps the arguments as raised beside it. The default
    /// discards only what `ignored_arguments` declares for the action.
    /// An override only discards, leaves what it
    /// does not recognise for the schema to refuse, and is a pure function
    /// of `params` with no I/O: `crate::normalisation` has the whole
    /// contract and the helper for a tool whose argument names an action.
    fn normalise_call(&self, params: Value) -> Value {
        crate::normalisation::without_ignored_arguments(params, "action", self.ignored_arguments())
    }

    /// Arguments an action never reads, shared by normalisation and help.
    fn ignored_arguments(&self) -> &[crate::normalisation::IgnoredArguments] {
        &[]
    }

    /// What is known about every invocation before its arguments arrive.
    /// A tool that can change anything must wait for its arguments.
    fn fixed_effect(&self) -> crate::session_policy::CallEffect {
        crate::session_policy::CallEffect::Act
    }

    /// What this invocation can do outside the conversation. Classify the
    /// final arguments, after any hook rewrite and `normalise_call`.
    /// Arbitrary code is an action.
    fn effect(&self, _params: &Value) -> crate::session_policy::CallEffect {
        self.fixed_effect()
    }

    /// Whether every invocation of this tool can overlap neighbouring calls
    /// before its arguments arrive. Defaults to `Concurrent` when
    /// `fixed_effect()` is `Observe`, and `Serial` otherwise. Override to
    /// `Serial` for an observation that mutates shared session state (such as
    /// the browser's current page), or to `Concurrent` for a tool whose calls
    /// always stand on their own.
    fn fixed_concurrency(&self) -> crate::session_policy::CallConcurrency {
        if self.fixed_effect() == crate::session_policy::CallEffect::Observe {
            crate::session_policy::CallConcurrency::Concurrent
        } else {
            crate::session_policy::CallConcurrency::Serial
        }
    }

    /// Whether this invocation can overlap neighbouring calls in the same
    /// reply, independent of approval policy ([`Self::effect`]). Defaults to
    /// `Concurrent` when `fixed_concurrency()` is `Concurrent` or when a
    /// mixed-effect tool's resolved `effect(params)` is `Observe`; otherwise
    /// returns `fixed_concurrency()`.
    fn concurrency(&self, params: &Value) -> crate::session_policy::CallConcurrency {
        match self.fixed_concurrency() {
            crate::session_policy::CallConcurrency::Concurrent => {
                crate::session_policy::CallConcurrency::Concurrent
            }
            crate::session_policy::CallConcurrency::Scoped(key) => {
                crate::session_policy::CallConcurrency::Scoped(key)
            }
            crate::session_policy::CallConcurrency::Serial => {
                if self.fixed_effect() != crate::session_policy::CallEffect::Observe
                    && self.effect(params) == crate::session_policy::CallEffect::Observe
                {
                    crate::session_policy::CallConcurrency::Concurrent
                } else {
                    crate::session_policy::CallConcurrency::Serial
                }
            }
        }
    }

    /// Rendering hints for this tool's calls. Defaults to none — override
    /// where one argument is the call's natural headline.
    fn display_hints(&self) -> ToolDisplayHints {
        ToolDisplayHints::default()
    }

    /// JSON Schema object describing the parameters this tool accepts.
    fn parameters(&self) -> Value;

    /// Parameter keys whose values may be secret references.
    ///
    /// The gateway resolves these references at the host boundary before
    /// execution. Tools that opt in here can receive injected raw secrets
    /// without exposing them to the model or sandbox IPC by default. A tool
    /// that names any key here says where the value goes in
    /// [`Self::secret_destination`].
    fn device_secret_keys(&self) -> &[&str] {
        &[]
    }

    /// The site a call with `params` would hand a secret to, for a tool that
    /// takes secrets by reference ([`Self::device_secret_keys`]). A secret is
    /// resolved for that site alone: the gateway refuses one whose scope does
    /// not cover it, names the site where a person is asked about the call,
    /// and gives the tool the site with the value, so the tool hands the
    /// value to nowhere else. It is asked for only when a parameter holds a
    /// reference, before the call is reviewed and again before it runs, and
    /// changes nothing. The default names no site, and then no reference in
    /// the call is resolved.
    async fn secret_destination(
        &self,
        _params: &Value,
        _ctx: &dyn ToolContext,
    ) -> Result<SecretDestination, ToolError> {
        Err(ToolError::ExecutionFailed {
            name: self.name().to_owned(),
            message: "this tool does not say where a secret would go, so none was used".into(),
        }
        .before_execution())
    }

    /// Whether the tool must execute in the gateway process instead of the
    /// sandbox child.
    ///
    /// Tools should opt in when they need gateway-only state, host networking,
    /// or typed errors that the sandbox IPC layer cannot preserve.
    fn requires_device_execution(&self) -> bool {
        false
    }

    /// The one platform agent that may hold this tool, by agent id — `None`
    /// for a tool any agent may be granted. A held tool is withheld from
    /// every other agent before permissions are consulted, so no grant, not
    /// even a wildcard, offers it elsewhere.
    fn platform_holder(&self) -> Option<&'static str> {
        None
    }

    /// Whether the tool is offered only in a conversation a person opened:
    /// never to a delegated child, a workflow worker, a scheduled run or a
    /// platform agent's session, whatever those are granted. Like a held
    /// tool it is withheld before permissions are consulted, so a wildcard
    /// a child inherits from its parent does not carry it. For a tool
    /// whose work rests on the person's own words reaching the session.
    fn person_conversation_only(&self) -> bool {
        false
    }

    /// Why the tool cannot do its work here as Swage is set up now, for want
    /// of a program or a service it goes through. One that cannot is offered
    /// to nobody, and a call of it is refused with this.
    fn cannot_work_here(&self) -> Option<String> {
        None
    }

    /// A tool with preparation before its work can take responsibility for
    /// calling [`ToolContext::mark_execution_started`] itself. This applies
    /// only to direct execution. A separate worker owns its own handover.
    fn reports_execution_start(&self) -> bool {
        false
    }

    /// Whether this tool's output carries material produced elsewhere — such as
    /// a delegated helper's answer — that must be wrapped in the
    /// delivered-material frame before reaching the model.
    fn returns_delivered_material(&self, _result: &Value) -> bool {
        false
    }

    /// Classify a structured response whose transport succeeded.
    fn execution_outcome(
        &self,
        _result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        swage_protocol::client::conversation::ToolExecution::succeeded()
    }

    /// Check arguments before any work. An error here records a refusal
    /// without execution. Implementations must perform no I/O in this hook.
    fn validate_call(&self, _params: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    /// The argument that names what a call does, for a tool whose actions a
    /// person is asked about one at a time: an answer allowing one action
    /// then allows a repeat of that action and no other. `None`, the
    /// default, is a tool asked about as a whole, where one answer allows
    /// every call. The declaration is all a tool writes;
    /// `crate::approval_subject` has the contract and makes the subject of
    /// each call's question from it. The name is borrowed from the tool, so
    /// a tool built from a declaration read at run time returns the name
    /// that declaration holds.
    fn approval_action_argument(&self) -> Option<&str> {
        None
    }

    /// Whether this call would change what holds an agent: how freely a
    /// conversation runs, which tools an agent may use, or what waits for the
    /// person's yes. Where calls are reviewed, this one needs a yes of
    /// its own. Under No limits the person hears what changed afterwards.
    fn changes_limits(&self, _params: &Value) -> bool {
        false
    }

    /// Supply the version and note together for calls whose effect depends
    /// on what the tool inspects. Declaring this keeps a whole-tool answer
    /// from lifting the review before the call is known.
    fn version_review(&self) -> Option<&dyn crate::approval_subject::VersionReview> {
        None
    }

    /// What a person asked to allow this call needs to know beyond its
    /// arguments: what the call would act on, as the tool finds it now. The
    /// approval question shows it beneath its own line; `None`, the
    /// default, leaves the arguments to speak for themselves. It is asked
    /// for only when a call is held for approval, before the call runs, so
    /// it must change nothing. A tool that cannot describe the call returns
    /// `None` rather than an error: the call's own run reports the problem.
    async fn approval_note(&self, _params: &Value, _ctx: &dyn ToolContext) -> Option<String> {
        None
    }

    /// Execute the tool with already-validated parameters.
    ///
    /// Returns the raw output `Value`; the framework wraps it into a
    /// `ToolOutput` (measuring wall-clock time, running leak detection, etc.).
    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError>;

    /// Build a `ToolDefinition` from this tool's metadata.
    ///
    /// Convenience for registering tools with the provider layer. The
    /// `input_schema` field maps directly to `parameters()`.
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name().to_owned(),
            description: self.description().to_owned(),
            input_schema: self.parameters(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use swage_core::ToolError;

    use crate::context::MockToolContext;

    /// Minimal tool used as a test double.
    struct AddTool;

    #[async_trait]
    impl Tool for AddTool {
        fn name(&self) -> &str {
            "add"
        }

        fn description(&self) -> &str {
            "Adds two numbers."
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "a": { "type": "number" },
                    "b": { "type": "number" }
                },
                "required": ["a", "b"]
            })
        }

        async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
            let a = params["a"]
                .as_f64()
                .ok_or_else(|| ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message: "a must be a number".to_owned(),
                })?;
            let b = params["b"]
                .as_f64()
                .ok_or_else(|| ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message: "b must be a number".to_owned(),
                })?;
            Ok(json!(a + b))
        }
    }

    /// Tool that always returns an error — verifies ToolError variants flow through.
    struct BrokenTool;

    #[async_trait]
    impl Tool for BrokenTool {
        fn name(&self) -> &str {
            "broken"
        }

        fn description(&self) -> &str {
            "Always fails."
        }

        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Err(ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: "intentional failure".to_owned(),
            })
        }
    }

    #[tokio::test]
    async fn tool_executes_with_mock_context() {
        let tool = AddTool;
        let ctx = MockToolContext::new("agent-1", "sess-1");
        let result = tool.execute(json!({"a": 3, "b": 4}), &ctx).await;
        assert_eq!(result.unwrap(), json!(7.0));
    }

    #[tokio::test]
    async fn tool_receives_context_identity() {
        // Implement a tool that reads the agent_id from context.
        struct IdentityTool;

        #[async_trait]
        impl Tool for IdentityTool {
            fn name(&self) -> &str {
                "identity"
            }

            fn description(&self) -> &str {
                "Returns the calling agent's ID."
            }

            fn parameters(&self) -> Value {
                json!({"type": "object", "properties": {}})
            }

            async fn execute(
                &self,
                _params: Value,
                ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                Ok(json!(ctx.agent_id()))
            }
        }

        let tool = IdentityTool;
        let ctx = MockToolContext::new("agent-xyz", "sess-abc");
        let result = tool.execute(json!({}), &ctx).await.unwrap();
        assert_eq!(result, json!("agent-xyz"));
    }

    #[tokio::test]
    async fn tool_returns_tool_error_on_failure() {
        let tool = BrokenTool;
        let ctx = MockToolContext::new("agent-1", "sess-1");
        let err = tool.execute(json!({}), &ctx).await.unwrap_err();

        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
        assert!(err.to_string().contains("broken"));
    }

    #[test]
    fn tool_definition_built_from_metadata() {
        let tool = AddTool;
        let def = tool.definition();

        assert_eq!(def.name, "add");
        assert_eq!(def.description, "Adds two numbers.");
        assert_eq!(def.input_schema["type"], "object");
        assert!(def.input_schema["properties"]["a"].is_object());
    }

    #[test]
    fn display_hints_default_to_none_and_summary_reads_the_named_param() {
        assert_eq!(AddTool.display_hints(), ToolDisplayHints::default());
        assert_eq!(
            display_summary(&ToolDisplayHints::default(), &json!({"a": 1})),
            None
        );

        let hints = ToolDisplayHints {
            summary_param: Some("command"),
        };
        assert_eq!(
            display_summary(&hints, &json!({"command": "ls -la"})).as_deref(),
            Some("ls -la")
        );
        // Missing or non-scalar values fall back to the generic rendering.
        assert_eq!(display_summary(&hints, &json!({"other": true})), None);
        assert_eq!(display_summary(&hints, &json!({"command": ["ls"]})), None);
    }

    #[test]
    fn headline_paths_select_nested_values_and_escape_keys() {
        let args = json!({"changes": [{"path": "notes/a.txt"}], "a/b": {"~key": "escaped"}});
        for (path, expected) in [
            ("/changes/0/path", Some("notes/a.txt")),
            ("/a~1b/~0key", Some("escaped")),
            ("/changes/1/path", None),
            ("/changes", None),
        ] {
            assert_eq!(
                display_summary(
                    &ToolDisplayHints {
                        summary_param: Some(path)
                    },
                    &args
                )
                .as_deref(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn tool_invalid_params_returns_error() {
        let tool = AddTool;
        let ctx = MockToolContext::new("agent-1", "sess-1");
        // Pass string where number expected
        let err = tool
            .execute(json!({"a": "not-a-number", "b": 1}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { .. }));
    }
}
