//! The tool of a configuration resource, made from the routes its screen
//! calls.
//!
//! Whatever a person changes on a screen, the screen changes by calling a
//! route in the client manifest (`swage_protocol::client::routes`). A
//! resource's tool offers an allowed agent those same routes as its
//! operations. The same handler serves both, so an agent can read and
//! change a setting a route gains without a new tool.
//!
//! # Adding to it
//!
//! - **A setting on a route a resource already calls** needs nothing here.
//!   The tool tells the model each operation's body from the route's own
//!   request type.
//! - **A route** joins its resource by its `operation_id`, in the
//!   resource's file. A route the manifest lacks goes into the manifest
//!   first, beside its handler. `catalogue`'s tests refuse a route that
//!   changes something and belongs to no resource.
//! - **A read under a method other than GET** is declared in the
//!   manifest's `READS_UNDER_ANOTHER_METHOD`. [`reads`] uses the resulting
//!   effect for the tool, the catalogue and eligibility for view arguments.
//! - **A request that suits a screen and not an agent**, as a save of a whole
//!   document does, gains a sibling route that makes the same change in a
//!   shape an agent can call, beside it and served by the same service, and
//!   the sibling joins the resource (`change_settings` beside
//!   `save_settings`, a merge patch over the saved document).
//! - **A different reading of the same answer** belongs in [`reading`].
//!   Keep the route and its request intact. A change can return a large
//!   document too. Point onwards to a read of the changed item, never to
//!   another call of the change.
//! - **A resource** is a kind registered in `swage_tool::configuration`, a
//!   file here holding its [`ResourceRoutes`] (`turn_graph` is the one to
//!   copy), and a line in [`catalogue::RESOURCES`]. It is granted,
//!   refused and asked about by that kind, like any tool.
//! - **A resource through which an agent stands in for the person** in a
//!   session that is not its own, as by sending it a message, is
//!   added as any resource is and held to more besides:
//!   [`crate::stand_in`] says what, and `conversation_turn` is the one to
//!   copy.
//! - **A change no route makes**, as of a preference a browser keeps for
//!   itself, is given a route first, with its body in `swage-protocol`
//!   like any other, and then joins a resource. Whatever carries the
//!   change on from the handler, to a page showing the conversation for
//!   one, belongs to the route, so a tool here still only calls it.
//!
//! # What each part settles
//!
//! - **Reach.** [`route_call`] sends the operation to the route's handler
//!   through `crate::server::agent_router`, the table the network router is
//!   built from. The tool holds no logic of the resource's. Where a route's
//!   request changes, the route changes or gains a sibling. A reading
//!   only shapes the answer after the handler and masking have run.
//! - **The grant.** The tool's name is the resource's kind, so a grant
//!   names the resource in `allow`, `deny` or `require_approval`, and
//!   dispatch refuses an agent without it before the tool runs. A change
//!   that could loosen what holds an agent is kept from none: the
//!   resource's `limits` or `admits` says which of its changes wait for the
//!   person's yes. A person asked to
//!   approve a call is asked about its one operation, and an answer they
//!   have remembered covers that operation alone.
//! - **The record.** The request carries the calling session
//!   (`crate::config_change::AgentCaller`), and the handler records the
//!   change under it through `crate::config_change::RouteCaller`: the
//!   record a person's change gets, attributed to the session and the tool.
//! - **Reading.** A resource's reading routes are operations of the same
//!   tool, so the agent reads what stands with the call the screen reads it
//!   with, and `explain` returns what an operation takes without running
//!   it.
//!
//! The text the model reads is in three places: the resource's own
//! account of itself in its file, the account of how any resource's tool is
//! called in [`definition`], and each operation's line, which is its
//! reading's summary where it has one, otherwise its route's `summary`.

mod catalogue;
mod channel;
mod conversation;
mod conversation_turn;
mod definition;
mod own_work;
mod pending_question;
mod reading;
#[cfg(test)]
mod recorded_acts_tests;
mod recovery_export;
mod remembered_answer;
mod route_call;
mod secret;
mod settings;
mod skill;
mod surface;
#[cfg(test)]
mod tests;
mod topic;
mod turn_graph;
mod workflow;
mod workflow_question;

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value};
use swage_core::ToolError;
use swage_protocol::client::routes::{Effect, Route, routes};
use swage_tool::{
    configuration::ConfigurationResource,
    context::ToolContext,
    session_policy::CallEffect,
    tool::{AboutOtherTools, Tool, ToolDisplayHints},
};

pub(crate) use own_work::refuse_own_work;

use self::reading::{Answer, Operation, Presentation, Reading};
use crate::config_change::AgentCaller;

/// One resource as its tool presents it: the kind it is granted by, its own
/// account of itself for the model, and the routes its screen calls.
pub(crate) struct ResourceRoutes {
    pub(crate) resource: ConfigurationResource,
    /// What the resource is, when its tool applies and where another tool
    /// takes over, and what its changes do that the model would not guess.
    /// It opens the tool's description, ahead of the shared account of how
    /// the tool is called and the list of operations.
    pub(crate) about: &'static str,
    /// The stretches of `about` that are only about other tools
    /// ([`Tool::about_other_tools`]).
    pub(crate) about_other_tools: &'static [AboutOtherTools],
    /// The `operation_id` of each manifest route the resource's screen
    /// calls, readings included.
    pub(crate) operations: &'static [&'static str],
    /// The operations among them that widen what a later turn may reach, as
    /// attaching a folder to a topic does. Each waits for the person's yes,
    /// whether or not this turn is sandboxed or anybody attends it
    /// ([`CallEffect::Admit`]).
    pub(crate) admits: &'static [&'static str],
    /// Whether the call, of the operation named, changes what holds agents:
    /// it then waits for the person's yes, by itself each time, except under
    /// No limits, where they are told of the change afterwards
    /// (`Tool::changes_limits`).
    pub(crate) limits: fn(&str, &Value) -> bool,
}

/// The tool for one resource.
pub struct ResourceTool {
    kind: &'static str,
    description: String,
    about_other_tools: &'static [AboutOtherTools],
    parameters: Value,
    operations: Vec<Operation>,
    admits: &'static [&'static str],
    limits: fn(&str, &Value) -> bool,
}

/// The argument naming which operation a call runs.
const OPERATION: &str = "operation";

/// One call's arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    operation: String,
    #[serde(default)]
    explain: bool,
    #[serde(default)]
    path: Map<String, Value>,
    #[serde(default)]
    query: Map<String, Value>,
    body: Option<Value>,
}

/// The original surface routes remain callable by saved programs.
/// Only the three tools that now own their operations are registered.
pub(super) fn legacy_surface() -> Arc<ResourceTool> {
    static TOOL: std::sync::LazyLock<Arc<ResourceTool>> =
        std::sync::LazyLock::new(|| Arc::new(ResourceTool::new(&surface::SURFACE, &routes())));
    Arc::clone(&TOOL)
}

/// The resources still registered under their own names.
pub fn resource_tools() -> Vec<Arc<dyn Tool>> {
    let manifest = routes();
    catalogue::RESOURCES
        .iter()
        .filter(|resource| resource.resource != surface::SURFACE.resource)
        .map(|resource| Arc::new(ResourceTool::new(resource, &manifest)) as Arc<dyn Tool>)
        .collect()
}

pub(super) fn workflow_route(name: &str) -> Option<Arc<dyn Tool>> {
    static ROUTES: std::sync::LazyLock<[Arc<dyn Tool>; 2]> = std::sync::LazyLock::new(|| {
        let manifest = routes();
        [&workflow::WORKFLOW, &workflow_question::WORKFLOW_QUESTION]
            .map(|resource| Arc::new(ResourceTool::new(resource, &manifest)) as Arc<dyn Tool>)
    });
    ROUTES.iter().find(|tool| tool.name() == name).cloned()
}

impl ResourceTool {
    fn new(resource: &ResourceRoutes, manifest: &[Route]) -> Self {
        Self::with_readings(resource, manifest, reading::READINGS)
    }

    fn with_readings(
        resource: &ResourceRoutes,
        manifest: &[Route],
        readings: &'static [Reading],
    ) -> Self {
        let operations: Vec<_> = resource
            .operations
            .iter()
            .map(|id| {
                manifest
                    .iter()
                    .find(|route| route.operation_id == *id)
                    .unwrap_or_else(|| panic!("{id} is not a route in the client manifest"))
                    .clone()
            })
            .map(|route| Operation::new(route, readings))
            .collect();
        Self {
            kind: resource.resource.kind(),
            description: definition::description(resource.about, &operations),
            about_other_tools: resource.about_other_tools,
            parameters: definition::parameters(&operations),
            operations,
            admits: resource.admits,
            limits: resource.limits,
        }
    }

    fn operation(&self, id: &str) -> Option<&Operation> {
        self.operations
            .iter()
            .find(|op| op.route.operation_id == id)
    }
}

fn lookup(tool: &str, operation: &str) -> Option<(&'static ResourceRoutes, Operation)> {
    let resource = catalogue::RESOURCES.iter().find(|resource| {
        resource.resource.kind() == tool && resource.operations.contains(&operation)
    })?;
    let route = routes()
        .into_iter()
        .find(|route| route.operation_id == operation)?;
    Some((resource, Operation::new(route, reading::READINGS)))
}

/// Use the same resource and route as the full definition, retaining
/// only the references to other tools the caller was allowed to see.
pub(crate) fn operation_definition(
    tool: &str,
    operation: &str,
    visible: &Value,
) -> Option<(String, Value)> {
    let (resource, op) = lookup(tool, operation)?;
    let mut about = resource.about.to_owned();
    for stretch in resource.about_other_tools {
        if !visible.as_str()?.contains(stretch.text) {
            about = about.replacen(stretch.text, "", 1);
        }
    }
    Some((
        definition::description(&about, std::slice::from_ref(&op)),
        definition::operation_parameters(&op),
    ))
}

pub(crate) fn operation_summary(tool: &str, operation: &str) -> Option<&'static str> {
    Some(lookup(tool, operation)?.1.summary())
}

/// A person approves what the route does, whatever the agent reads back.
pub(crate) fn approval_summary(tool: &str, operation: &str) -> Option<&'static str> {
    Some(lookup(tool, operation)?.1.route.summary)
}

/// Why a call that would give a topic's agents a folder is refused before the
/// person is asked about it: the path it names leads to another
/// ([`crate::service::refusal_of_a_link`]).
pub(crate) fn refusal_of_a_linked_folder(tool: &str, params: &Value) -> Option<String> {
    let gives_a_folder = tool == topic::TOPIC.resource.kind()
        && params["explain"] != true
        && params[OPERATION]
            .as_str()
            .is_some_and(|operation| topic::GIVE_A_FOLDER.contains(&operation));
    gives_a_folder
        .then(|| params["body"]["path"].as_str())
        .flatten()
        .and_then(crate::service::refusal_of_a_link)
}

/// Whether an operation only reads: it returns what is stored and changes
/// nothing, as the manifest declares its effect. Listing the machine's
/// folders changes nothing either, but what it returns is outside the
/// session's own folders, so a session that asks before changes asks.
fn reads(route: &Route) -> bool {
    route.effect() == Effect::Reads && route.operation_id != "list_directories"
}

#[async_trait]
impl Tool for ResourceTool {
    fn name(&self) -> &str {
        self.kind
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn describe_with_grants(
        &self,
        _: &[&swage_tool::operation::Operation],
        held: &dyn Fn(&str) -> bool,
    ) -> Option<(String, Value)> {
        // Keep the old topic routes callable, with their original schemas for
        // approval and replay. Only agent_definition advertises the choice.
        if self.kind == topic::TOPIC.resource.kind() {
            let offered: Vec<_> = self
                .operations
                .iter()
                .filter(|op| !topic::AGENT_ROUTES.contains(&op.route.operation_id))
                .cloned()
                .collect();
            return Some((
                definition::description(topic::TOPIC.about, &offered),
                definition::parameters(&offered),
            ));
        }
        // An agent allowed to read only the terminal account has
        // workflow_inspect, but cannot see questions through it.
        if self.kind == "pending_question"
            && !["workflow_run_status", "workflow", "workflow_hold"]
                .into_iter()
                .any(held)
        {
            let stretch = self
                .about_other_tools
                .iter()
                .find(|s| s.tools.contains(&"workflow_inspect"))?;
            return Some((
                self.description.replacen(stretch.text, "", 1),
                self.parameters(),
            ));
        }
        None
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        self.about_other_tools
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn effect(&self, params: &Value) -> CallEffect {
        let operation = params[OPERATION].as_str();
        let reading = operation
            .and_then(|id| self.operation(id))
            .is_some_and(|op| reads(&op.route));
        if params["explain"] == true {
            CallEffect::Observe
        } else if operation.is_some_and(|id| self.admits.contains(&id)) {
            CallEffect::Admit
        } else if reading {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    fn changes_limits(&self, params: &Value) -> bool {
        params["explain"] != true
            && params[OPERATION]
                .as_str()
                .is_some_and(|operation| (self.limits)(operation, params))
    }

    fn display_hints(&self) -> ToolDisplayHints {
        ToolDisplayHints {
            summary_param: Some(OPERATION),
        }
    }

    fn approval_action_argument(&self) -> Option<&str> {
        Some(OPERATION)
    }

    async fn approval_note(&self, params: &Value, context: &dyn ToolContext) -> Option<String> {
        if self.kind != workflow_question::WORKFLOW_QUESTION.resource.kind() {
            return None;
        }
        let state =
            super::require_gateway_state(context, self.kind, "This tool needs a gateway session.")
                .ok()?;
        workflow_question::what_is_answered(state, params).await
    }

    async fn execute(
        &self,
        mut params: Value,
        context: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        let invalid = |message: String| super::invalid_configuration_call(self.kind, message);
        let change = (self.changes_limits(&params) && super::tools_question::no_limits(context))
            .then(|| params.clone());
        let view = params.as_object_mut().and_then(|args| args.remove("view"));
        let call: Call =
            serde_json::from_value(params).map_err(|error| invalid(error.to_string()))?;
        let op = self.operation(&call.operation).ok_or_else(|| {
            invalid(format!(
                "`{}` is not one of this tool's operations.",
                call.operation
            ))
        })?;
        if let Some(view) = &view {
            let schema = op
                .view()
                .ok_or_else(|| invalid(format!("`{}` takes no `view`.", call.operation)))?;
            swage_tool::validation::validate_tool_schema(self.kind, &schema, view)
                .map_err(ToolError::before_execution)?;
        }
        if call.explain {
            return Ok(definition::explanation(op));
        }
        let request = route_call::request(&op.route, &call.path, &call.query, call.body.as_ref())
            .map_err(invalid)?;
        let state =
            super::require_gateway_state(context, self.kind, "This tool needs a gateway session.")?;
        let caller = AgentCaller::from_tool(self.kind, context)?;
        let (value, provenance) =
            route_call::send(self.kind, state, caller.clone(), request).await?;
        if let Some(params) = change {
            let notice =
                crate::question::wording::call_words(state, caller.session_id, self.kind, &params)
                    .await;
            super::tools_question::tell(state, context, Some(notice)).await;
        }
        let Some(reading) = op.reading else {
            return Ok(value);
        };
        let answer = Answer {
            value,
            provenance,
            caller: &caller,
            context,
        };
        match reading.present {
            Presentation::Read(reader) => reader
                .read(answer, &call, view.as_ref())
                .await
                .map_err(ToolError::after_execution),
            Presentation::Change(receipt) => Ok(receipt.changed(answer).await),
        }
    }
}
