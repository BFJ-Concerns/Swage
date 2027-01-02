//! Tool registry — registration, lookup, and schema generation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;
use swage_core::{ToolDefinition, ToolError};
use swage_protocol::client::conversation::ToolInvocation;

use crate::tool::{Audience, Tool};

/// The tools a turn offers, and which of their parameters resolve
/// a `secret://` reference.
///
/// A reference is resolved at the host boundary only for a parameter a tool
/// declares through [`Tool::device_secret_keys`]; every other parameter of
/// every other tool receives the reference as literal text. The model is
/// told exactly this, so the standing text and the executor's behaviour come
/// from one declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfferedTools {
    /// The offered tools by wire name, including any listed for discovery.
    pub names: BTreeSet<String>,
    /// Independent grants by wire name. A grant may still bear the name
    /// of a retired tool. Use `names` for the list of tools to call.
    pub grants: BTreeMap<String, BTreeSet<String>>,
    /// By tool name, the parameters whose values are resolved when they are a
    /// secret reference; only tools declaring at least one appear.
    pub secret_reference_parameters: BTreeMap<String, Vec<String>>,
}

impl OfferedTools {
    /// Whether the turn offers the named tool.
    pub fn is_offered(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// Whether this tool offers the work identified by a canonical grant
    /// name. A sibling operation may be the only reason the tool is listed.
    pub fn offers_grant(&self, name: &str, key: &str) -> bool {
        self.grants.get(name).is_some_and(|keys| keys.contains(key))
    }
}

/// Built-in tool names that cannot be overridden by user-registered tools.
///
/// These names are reserved for Swage's built-in tool implementations.
/// Attempting to register a custom tool under any of these names returns an error.
/// The tool of each configuration resource is reserved by its registration
/// ([`crate::configuration::RESOURCES`]) and is not repeated here.
const PROTECTED_NAMES: &[&str] = &[
    "skill_activate",
    "tool_search",
    "tool_help",
    "tool_call",
    "memory_read",
    "memory_write",
    "memory_save",
    "memory_edit",
    "memory_delete",
    "shell",
    crate::permission::READ_ONLY_SHELL,
    crate::permission::LISTING_SHELL,
    "file_edit",
    "file_read",
    "file_write",
    // Names of tools that are gone, which rules written with them still use.
    "file_search",
    "file_list",
    "web_search",
    "url_fetch",
    "browser_navigate",
    "browser_snapshot",
    "browser_act",
    "browser_hand_over",
    "python_execute",
    "workspace",
    "delegate",
    "wake_me_later",
    "model_list",
    "login",
    "ask_person",
    "plugin_package",
];

/// Every reserved name: the built-in tools above and each configuration
/// resource's tool.
fn protected_names() -> impl Iterator<Item = &'static str> {
    PROTECTED_NAMES
        .iter()
        .copied()
        .chain(
            crate::configuration::RESOURCES
                .iter()
                .map(|resource| resource.kind()),
        )
        .chain(crate::operation::reserved())
}

/// Whether `name` is a built-in tool's: reserved on every host, whether or
/// not that host registers the tool, so no other tool can take it.
pub fn is_built_in_name(name: &str) -> bool {
    protected_names().any(|protected| protected == name)
}

/// A way to name a call whose own definition need not be on the request.
/// Keep the description, schema and decoder together. There is deliberately
/// no Tool implementation, permission, or execution path for this name.
pub struct CallRoute {
    pub definition: ToolDefinition,
    pub decode: fn(&Value) -> Result<ToolInvocation, ToolError>,
}

/// Registry of tools available for dispatch.
///
/// Maintains a protected namespace of built-in tool names that cannot be
/// overridden, and an open set of user-registered tools addressable by name.
///
/// The registry is not thread-safe by design — build it at startup, then share
/// it behind an `Arc<RwLock<ToolRegistry>>` if concurrent access is needed.
#[derive(Clone)]
pub struct ToolRegistry {
    route: Option<Arc<CallRoute>>,
    /// User-registered tools, keyed by tool name.
    tools: HashMap<String, Arc<dyn Tool>>,
    /// Fast membership check for protected built-in names.
    protected: HashSet<&'static str>,
    /// Tools the model is not told of, which run where they are named.
    unlisted: BTreeSet<String>,
    /// The tools that cannot work here, and why.
    idle: HashMap<String, String>,
}

impl ToolRegistry {
    /// Create an empty registry with the protected namespace pre-loaded.
    pub fn new() -> Self {
        Self {
            route: None,
            tools: HashMap::new(),
            protected: protected_names().collect(),
            unlisted: BTreeSet::new(),
            idle: HashMap::new(),
        }
    }

    /// Install on the scoped registry before deriving the nested registries.
    /// A plugin or a built-in with this name must never be intercepted.
    pub fn set_call_route(&mut self, route: CallRoute) -> Result<(), ToolError> {
        let name = &route.definition.name;
        if name.is_empty()
            || self.route.is_some()
            || (self.is_protected(name) && name != "tool_call")
            || self.tools.contains_key(name)
        {
            return Err(ToolError::InvalidParameters {
                name: name.clone(),
                message: "a call route needs a distinct, unused name".into(),
            });
        }
        self.route = Some(Arc::new(route));
        Ok(())
    }

    pub fn call_route(&self) -> Option<&ToolDefinition> {
        self.route.as_ref().map(|route| &route.definition)
    }

    /// Resolve at ingress, before even a caller-specific restriction or a
    /// started record. A direct call passes unchanged. Only dispatch can
    /// authorise the resulting call, including one named without a search.
    pub fn resolve_call(
        &self,
        name: &str,
        arguments: &Value,
    ) -> Result<Option<ToolInvocation>, ToolError> {
        let Some(route) = self
            .route
            .as_ref()
            .filter(|route| route.definition.name == name)
        else {
            return Ok(None);
        };
        let target = (route.decode)(arguments)?;
        if target.tool.is_empty() || target.tool == name {
            return Err(ToolError::InvalidParameters {
                name: name.into(),
                message: "the call needs the name of a tool".into(),
            });
        }
        Ok(Some(target))
    }

    /// Leave `names` out of what the model is told of. A grant of one stands:
    /// a call of it runs, and naming it as something needed lists it.
    pub fn leave_unlisted(&mut self, names: impl IntoIterator<Item = String>) {
        self.unlisted.extend(names);
    }

    /// Whether the model is told of the tool `name` where it is granted.
    pub fn is_listed(&self, name: &str) -> bool {
        !self.unlisted.contains(name)
    }

    /// The registry without the tools that cannot work here
    /// (`Tool::cannot_work_here`), for a session whose tools run here. Where
    /// they run on another machine, that one says what works on it.
    pub fn working_here(&self) -> Self {
        let idle: HashMap<_, _> = self
            .tools
            .iter()
            .filter_map(|(name, tool)| Some((name.clone(), tool.cannot_work_here()?)))
            .collect();
        let names: Vec<_> = idle.keys().cloned().collect();
        Self {
            idle,
            ..self.withholding(&names)
        }
    }

    /// The tool a call names, or why it cannot be called.
    pub fn called(&self, name: &str) -> Result<Arc<dyn Tool>, ToolError> {
        self.get(name).ok_or_else(|| {
            let name = name.to_owned();
            match self.idle.get(&name) {
                Some(reason) => ToolError::ExecutionFailed {
                    name,
                    message: reason.clone(),
                }
                .before_execution(),
                None => ToolError::NotFound { name },
            }
        })
    }

    /// The registry as one agent sees it in one session: every tool except
    /// those a different platform agent holds (`Tool::platform_holder`) and
    /// those that do not serve whom the session works for (`Tool::serves`).
    pub fn for_agent(&self, agent_id: &str, audience: Audience) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|(_, tool)| {
                    tool.platform_holder()
                        .is_none_or(|holder| holder == agent_id)
                        && tool.serves(audience)
                })
                .map(|(name, tool)| (name.clone(), Arc::clone(tool)))
                .collect(),
            route: self.route.clone(),
            protected: self.protected.clone(),
            unlisted: self.unlisted.clone(),
            idle: self.idle.clone(),
        }
    }

    /// The registry without the named tools: what a scope that does not
    /// enable them sees. A name not registered is simply absent.
    pub fn withholding(&self, names: &[String]) -> Self {
        Self {
            tools: self
                .tools
                .iter()
                .filter(|(name, _)| !names.iter().any(|withheld| withheld == *name))
                .map(|(name, tool)| (name.clone(), Arc::clone(tool)))
                .collect(),
            route: self.route.clone(),
            protected: self.protected.clone(),
            unlisted: self.unlisted.clone(),
            idle: self.idle.clone(),
        }
    }

    fn name_in_use(&self, name: &str) -> bool {
        self.tools.contains_key(name) || self.call_route().is_some_and(|route| route.name == name)
    }

    /// Register a tool by its declared name.
    ///
    /// Returns `ToolError::InvalidParameters` when:
    /// - The tool's name collides with a protected built-in name.
    /// - A tool with the same name has already been registered.
    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), ToolError> {
        let name = tool.name();

        if self.protected.contains(name) {
            return Err(ToolError::InvalidParameters {
                name: name.to_owned(),
                message: format!("'{name}' is a protected built-in name and cannot be overridden"),
            });
        }

        if self.name_in_use(name) {
            return Err(ToolError::InvalidParameters {
                name: name.to_owned(),
                message: format!("a tool named '{name}' is already registered"),
            });
        }

        self.tools.insert(name.to_owned(), tool);
        Ok(())
    }

    /// Register a built-in tool, bypassing the protected namespace check.
    ///
    /// Used at startup to register the platform's own built-in tools under their
    /// protected names. User-defined tools should use [`register`] which
    /// enforces the namespace.
    pub fn register_builtin(&mut self, tool: Arc<dyn Tool>) -> Result<(), ToolError> {
        let name = tool.name();

        if self.name_in_use(name) {
            return Err(ToolError::InvalidParameters {
                name: name.to_owned(),
                message: format!("a tool named '{name}' is already registered"),
            });
        }

        self.tools.insert(name.to_owned(), tool);
        Ok(())
    }

    /// Look up a registered tool by exact name.
    ///
    /// Whether `name` is a built-in tool's: reserved on every host, whether
    /// or not this host registered the tool.
    pub fn is_protected(&self, name: &str) -> bool {
        self.protected.contains(name)
    }

    /// Returns `None` for unknown names. Built-ins registered through
    /// [`register_builtin`](Self::register_builtin) live in the same map and
    /// are returned here like any other tool.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Whether one answer about this grant covers all its calls. Several
    /// tools can share a grant and its name need not be callable itself.
    /// A missing tool might still be registered later with its own review.
    pub fn reviewed_as_a_whole(&self, grant: &str) -> bool {
        let mut found = false;
        for (name, tool) in &self.tools {
            if !crate::operation::of_tool(name).any(|key| key == grant) {
                continue;
            }
            found = true;
            let by_action = match crate::operation::operations(name) {
                Some(ops) => ops
                    .iter()
                    .any(|op| op.grant.name == grant && op.action.is_some()),
                None => crate::approval_subject::asked_about_by_action(tool.as_ref()),
            };
            if by_action || tool.version_review().is_some() {
                return false;
            }
        }
        found
    }

    /// Keep the grants that made each tool visible, before any selection
    /// of definitions to send. `offers_grant` takes the wire name and the
    /// canonical grant name, in that order. The host filter applies to
    /// the whole tool.
    pub fn offered(
        &self,
        offers_grant: impl Fn(&str, &str) -> bool,
        advertise: impl Fn(&dyn Tool) -> bool,
    ) -> OfferedTools {
        let mut offered = OfferedTools::default();
        for (name, tool) in &self.tools {
            let grants: BTreeSet<_> = crate::operation::of_tool(name)
                .filter(|key| offers_grant(name, key))
                .map(str::to_owned)
                .collect();
            if grants.is_empty() || !advertise(tool.as_ref()) {
                continue;
            }
            offered.names.insert(name.clone());
            offered.grants.insert(name.clone(), grants);
            let keys = tool.device_secret_keys();
            if !keys.is_empty() {
                offered.secret_reference_parameters.insert(
                    name.clone(),
                    keys.iter().map(|key| (*key).to_owned()).collect(),
                );
            }
        }
        offered
    }

    /// Return all registered tool names in sorted order.
    ///
    /// Includes built-ins registered through
    /// [`register_builtin`](Self::register_builtin).
    pub fn list(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.tools.keys().map(String::as_str).collect();
        // Sorted for deterministic output, which helps tests and schema diffing.
        names.sort_unstable();
        names
    }

    /// Produce schema descriptors for all registered tools.
    ///
    /// Each entry is a JSON object with `name`, `description`, and `parameters`
    /// (the tool's JSON Schema). This is the format expected by providers in
    /// `ToolCompletionRequest.tool_definitions`.
    pub fn generate_schemas(&self) -> Vec<serde_json::Value> {
        // Delegate sorting to list() to avoid duplicating the sort+collect logic.
        self.list()
            .into_iter()
            .map(|name| {
                let tool = &self.tools[name];
                serde_json::json!({
                    "name": tool.name(),
                    "description": tool.description(),
                    "parameters": tool.parameters(),
                })
            })
            .collect()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use swage_core::ToolError;

    use crate::context::ToolContext;

    // -------------------------------------------------------------------------
    // Test double
    // -------------------------------------------------------------------------

    struct NamedTool {
        name: &'static str,
        description: &'static str,
    }

    impl NamedTool {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                description: "A test tool.",
            }
        }

        fn with_description(name: &'static str, description: &'static str) -> Self {
            Self { name, description }
        }
    }

    /// A tool one platform agent holds.
    struct HeldTool;

    #[async_trait]
    impl Tool for HeldTool {
        fn name(&self) -> &str {
            "held_by_curator"
        }

        fn description(&self) -> &str {
            "Held."
        }

        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        fn platform_holder(&self) -> Option<&'static str> {
            Some("memory-curator")
        }

        async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(json!({}))
        }
    }

    #[test]
    fn a_platform_held_tool_is_offered_only_to_its_holder() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool::new("open_tool")))
            .unwrap();
        registry.register(Arc::new(HeldTool)).unwrap();

        let curator = registry.for_agent("memory-curator", Audience::Other);
        assert!(curator.get("held_by_curator").is_some());
        assert!(curator.get("open_tool").is_some());

        let other = registry.for_agent("gateway", Audience::Person);
        assert!(
            other.get("held_by_curator").is_none(),
            "no other agent sees a held tool, before any permission is consulted"
        );
        assert!(other.get("open_tool").is_some());
        assert_eq!(other.list().len(), 1);
    }

    /// A tool that serves only a conversation a person opened.
    struct PersonConversationTool;

    #[async_trait]
    impl Tool for PersonConversationTool {
        fn name(&self) -> &str {
            "for_the_person"
        }

        fn description(&self) -> &str {
            "For the person."
        }

        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        fn serves(&self, audience: Audience) -> bool {
            audience == Audience::Person
        }

        async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(json!({}))
        }
    }

    #[test]
    fn a_person_conversation_tool_is_offered_only_where_a_person_is_talking() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool::new("open_tool")))
            .unwrap();
        registry.register(Arc::new(PersonConversationTool)).unwrap();

        let conversation = registry.for_agent("gateway", Audience::Person);
        assert!(conversation.get("for_the_person").is_some());

        for audience in [Audience::Schedule, Audience::Other] {
            let elsewhere = registry.for_agent("gateway", audience);
            assert!(
                elsewhere.get("for_the_person").is_none(),
                "a session nobody opened to talk in never sees it, before any permission"
            );
            assert!(elsewhere.get("open_tool").is_some());
        }
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            self.description
        }

        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }

        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(json!(null))
        }
    }

    fn arc(name: &'static str) -> Arc<dyn Tool> {
        Arc::new(NamedTool::new(name))
    }

    // -------------------------------------------------------------------------
    // Registration
    // -------------------------------------------------------------------------

    #[test]
    fn withholding_removes_the_named_tools_and_nothing_else() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool::new("probe_a")))
            .unwrap();
        registry
            .register(Arc::new(NamedTool::new("probe_b")))
            .unwrap();
        let narrowed = registry.withholding(&["probe_a".to_owned(), "absent".to_owned()]);
        assert!(
            narrowed.get("probe_a").is_none(),
            "a withheld tool is absent"
        );
        assert!(narrowed.get("probe_b").is_some(), "an unnamed tool stays");
        assert!(
            registry.get("probe_a").is_some(),
            "the original registry is untouched"
        );
    }

    #[test]
    fn register_and_get_tool_by_name() {
        let mut registry = ToolRegistry::new();
        registry.register(arc("calculator")).unwrap();

        let tool = registry.get("calculator").expect("tool should be found");
        assert_eq!(tool.name(), "calculator");
    }

    #[test]
    fn get_unknown_name_returns_none() {
        let registry = ToolRegistry::new();
        assert!(registry.get("nonexistent").is_none());
    }

    #[test]
    fn duplicate_registration_returns_error() {
        let mut registry = ToolRegistry::new();
        registry.register(arc("my_tool")).unwrap();

        let err = registry.register(arc("my_tool")).unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { ref name, .. } if name == "my_tool"));
        assert!(err.to_string().contains("already registered"));
    }

    #[test]
    fn all_protected_names_reject_registration() {
        let mut registry = ToolRegistry::new();
        for name in protected_names() {
            let err = registry.register(arc(name)).unwrap_err();
            assert!(
                matches!(err, ToolError::InvalidParameters { .. }),
                "expected InvalidParameters for protected name '{name}', got {err:?}"
            );
            assert!(
                err.to_string().contains("protected"),
                "error message should mention 'protected' for name '{name}'"
            );
        }
    }

    // -------------------------------------------------------------------------
    // Listing
    // -------------------------------------------------------------------------

    #[test]
    fn list_returns_all_registered_names_sorted() {
        let mut registry = ToolRegistry::new();
        registry.register(arc("zebra")).unwrap();
        registry.register(arc("alpha")).unwrap();
        registry.register(arc("middle")).unwrap();

        let names = registry.list();
        assert_eq!(names, vec!["alpha", "middle", "zebra"]);
    }

    #[test]
    fn list_on_empty_registry_returns_empty_vec() {
        let registry = ToolRegistry::new();
        assert!(registry.list().is_empty());
    }

    // -------------------------------------------------------------------------
    // Schema generation
    // -------------------------------------------------------------------------

    #[test]
    fn generate_schemas_contains_name_description_parameters() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool::with_description(
                "echo",
                "Repeats input.",
            )))
            .unwrap();

        let schemas = registry.generate_schemas();
        assert_eq!(schemas.len(), 1);

        let schema = &schemas[0];
        assert_eq!(schema["name"], "echo");
        assert_eq!(schema["description"], "Repeats input.");
        assert!(schema["parameters"].is_object());
    }

    #[test]
    fn generate_schemas_sorted_by_name() {
        let mut registry = ToolRegistry::new();
        registry.register(arc("zzz")).unwrap();
        registry.register(arc("aaa")).unwrap();

        let schemas = registry.generate_schemas();
        assert_eq!(schemas[0]["name"], "aaa");
        assert_eq!(schemas[1]["name"], "zzz");
    }

    #[test]
    fn generate_schemas_on_empty_registry_returns_empty() {
        let registry = ToolRegistry::new();
        assert!(registry.generate_schemas().is_empty());
    }

    // -------------------------------------------------------------------------
    // Protected namespace does not appear in list or schemas
    // -------------------------------------------------------------------------

    #[test]
    fn protected_names_are_not_in_list() {
        let registry = ToolRegistry::new();
        for name in registry.list() {
            assert!(
                !is_built_in_name(name),
                "protected name '{name}' should not appear in list()"
            );
        }
    }

    // -------------------------------------------------------------------------
    // Multiple tools
    // -------------------------------------------------------------------------

    #[test]
    fn multiple_tools_register_and_retrieve_correctly() {
        let mut registry = ToolRegistry::new();
        registry.register(arc("tool_a")).unwrap();
        registry.register(arc("tool_b")).unwrap();
        registry.register(arc("tool_c")).unwrap();

        assert!(registry.get("tool_a").is_some());
        assert!(registry.get("tool_b").is_some());
        assert!(registry.get("tool_c").is_some());
        assert_eq!(registry.list().len(), 3);
    }
}
