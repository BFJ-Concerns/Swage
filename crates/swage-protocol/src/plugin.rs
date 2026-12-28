//! The contract a brokered plugin process speaks with the gateway.
//!
//! A plugin whose manifest declares a `[process]` runs as a process of its
//! own: the gateway starts it on a session's first call to one of the
//! plugin's tools, keeps one per session, and stops it when the session
//! closes, after the idle period the manifest declares, or when the gateway
//! stops. The gateway connects the process over the Unix socket named by
//! [`PLUGIN_SOCKET_ENV`], and the two sides exchange one JSON object per
//! line. The process answers the tool calls the gateway sends and reaches
//! the platform only by asking the gateway: a host call carries the same
//! name and payload the plugin isolate's door takes, and is answered under
//! the same grants.

pub mod isolate;
pub mod provider;
pub mod provider_call;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;
use uuid::Uuid;

/// Pure context operations available through the `context` host grant.
/// A named assembly is the one selected by the turn, never a path supplied
/// by the plugin. Messages use the conversation's lossless JSON shape.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextOperation {
    CountMessages {
        #[ts(type = "unknown[]")]
        messages: Vec<Value>,
    },
    CompactHistory {
        #[ts(type = "unknown[]")]
        messages: Vec<Value>,
        budget: usize,
    },
    NamedAssembly,
}

/// The result of compacting history through the context host function.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ContextCompactionOutput {
    #[ts(type = "unknown[]")]
    pub messages: Vec<Value>,
    pub record: crate::client::context::CompactionRecord,
}

/// One element of a turn's context: what the context program composes from,
/// and what a step before it keeps, changes, leaves out or writes.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ContextProgramElement {
    /// No two elements share a name. An element a step writes takes a name
    /// of lowercase letters, digits and hyphens that no built-in element
    /// has.
    pub name: String,
    /// Where the built-in assembly places the element: higher first. A step
    /// may change it.
    pub priority: i32,
    /// The element before its session values were filled in, for reading. A
    /// step returns it as given or leaves it out, and what it changes is
    /// `rendered_messages`.
    #[serde(default)]
    #[ts(optional, type = "unknown[]")]
    pub messages: Vec<Value>,
    /// The element's messages as the model would be shown them. A step
    /// returns each in the shape it was given, changed or not, or as text
    /// it wrote under `system`, `user` or `assistant`
    /// (`{ role, content }`). A tool call returns with its result and a
    /// result with its call. Each is read as a `StepMessage`, one at a
    /// time, so that a refusal names the message.
    #[schemars(with = "Vec<isolate::StepMessage>")]
    #[ts(as = "Vec<isolate::StepMessage>")]
    pub rendered_messages: Vec<Value>,
    /// The host's account of the element as given. It is not read back from
    /// a step: the report of the assembly describes what the step returned.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub report: crate::client::context::ElementReport,
}

/// The input of the context program, and the value a step before it
/// receives and returns.
///
/// A step returns the elements the context program is to compose: it may
/// leave an element out, change one's messages or priority, reorder them
/// and write new ones. The session values, the assembly name and the budget
/// are settled before the step and return as given. The step is visited on
/// every assembly a turn makes, a successor's included, each time with that
/// assembly's own elements. A step that fails, or returns a value that
/// breaks these rules, leaves the elements as it received them.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ContextProgramInput {
    /// At least one element holds a message.
    pub elements: Vec<ContextProgramElement>,
    pub variables: std::collections::BTreeMap<String, String>,
    pub assembly_name: String,
    pub budget: Option<usize>,
}

/// A context program's composition and optional account of that composition.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ContextProgramOutput {
    /// The messages the model is sent, in order, each read as a
    /// `StepMessage` under the rules of an element's `rendered_messages`.
    #[schemars(with = "Vec<isolate::StepMessage>")]
    #[ts(as = "Vec<isolate::StepMessage>")]
    pub messages: Vec<Value>,
    #[serde(default)]
    pub report: Option<crate::client::context::AssemblyReport>,
}

/// The environment variable that names the socket the process connects to.
pub const PLUGIN_SOCKET_ENV: &str = "SWAGE_PLUGIN_SOCKET";

/// The selected branch at the start of the turn a plugin serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ConversationPosition {
    /// Earlier assistant replies retained on the branch.
    pub prior_assistant_replies: u32,
    /// Earlier retained turns whose recorded history compaction removed messages.
    pub prior_compacted_turns: u32,
}

/// Where a tool call comes from, as the plugin's handler sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields = nullable)]
pub struct PluginCallContext {
    pub session_id: String,
    pub agent_id: String,
    pub call_id: Option<String>,
    pub working_directory: String,
    /// The stored branch position, present for conversation calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub conversation_position: Option<ConversationPosition>,
    /// Present only on this plugin's hooks, slots and steps in a reply one of
    /// its own reply controls started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reply_request: Option<Box<ReplyControlRequest>>,
}

impl PluginCallContext {
    /// The context as `plugin` is handed it: a reply control's request goes
    /// to the plugin whose control made it and to no other.
    pub fn for_plugin(&self, plugin: &str) -> Self {
        let mut context = self.clone();
        context
            .reply_request
            .take_if(|request| request.plugin != plugin);
        context
    }
}

/// Where a tool call comes from, as a plugin's tool process is told it. A
/// process serves tools alone, never a reply's hooks, slots or steps, so it
/// is never handed a reply control's request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "camelCase")]
#[ts(optional_fields = nullable)]
pub struct PluginProcessCallContext {
    pub session_id: String,
    pub agent_id: String,
    pub call_id: Option<String>,
    pub working_directory: String,
    /// The stored branch position, present for conversation calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub conversation_position: Option<ConversationPosition>,
}

impl From<&PluginCallContext> for PluginProcessCallContext {
    fn from(context: &PluginCallContext) -> Self {
        Self {
            session_id: context.session_id.clone(),
            agent_id: context.agent_id.clone(),
            call_id: context.call_id.clone(),
            working_directory: context.working_directory.clone(),
            conversation_position: context.conversation_position,
        }
    }
}

/// What a plugin's reply control asked of the reply it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ReplyControlRequest {
    /// The plugin whose control started the reply, which is always the
    /// plugin reading it.
    pub plugin: String,
    /// The control's name, as the plugin declares it.
    pub control: String,
    /// The assistant reply the control was used on.
    pub reply: Uuid,
    /// What the person typed in the control's text field, if anything.
    pub text: Option<String>,
    /// What the control's handler handed on with `fresh_reply`; null when it
    /// handed nothing.
    #[ts(type = "unknown")]
    pub data: Value,
}

/// Why the gateway is stopping the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginProcessStopReason {
    /// The session the process served has closed.
    SessionClosed,
    /// Nothing called the process for the manifest's idle period.
    Idle,
    /// The gateway is stopping.
    GatewayStopping,
    /// A newer revision of the plugin was installed.
    Superseded,
    /// The plugin was removed from the installation.
    Removed,
    /// The session's turns now place processes under another boundary — a
    /// sandbox switched on or off, or a different filesystem policy — so
    /// the process is started again under the new one.
    BoundaryChanged,
}

/// A host call's refusal or failure, by name and message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginHostCallError {
    pub name: String,
    pub message: String,
}

/// The gateway's answer to a host call: a value, or an error by name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PluginHostReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "unknown")]
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PluginHostCallError>,
}

/// What the gateway sends the process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginProcessRequest {
    /// Run a tool the plugin provides; the process answers with a `result`
    /// or a `failure` carrying the same `id`.
    Invoke {
        id: String,
        tool: String,
        #[ts(type = "unknown")]
        params: Value,
        context: PluginProcessCallContext,
    },
    /// The answer to a host call the process made, by the call's `id`.
    Reply { id: String, reply: PluginHostReply },
    /// The process is being stopped and has the gateway's grace period to
    /// exit on its own; after it the process is signalled, and killed a
    /// moment later if it ignores that.
    Stop { reason: PluginProcessStopReason },
}

/// What the process sends the gateway.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginProcessMessage {
    /// The process's first message: the tools it serves. A tool the
    /// manifest declares that is missing here fails the start.
    Ready { tools: Vec<String> },
    /// The invocation `id` succeeded with `value`.
    Result {
        id: String,
        #[ts(type = "unknown")]
        #[schemars(with = "ToolResultValue")]
        value: Value,
    },
    /// The invocation `id` failed.
    Failure {
        id: String,
        name: String,
        message: String,
    },
    /// A host call made while serving `invocation`: `name` and `payload`
    /// as the plugin isolate's door takes them (`callTool` with
    /// `{ "name", "arguments" }`, `log` with a string, `progress` with a
    /// string saying what the call has done so far). The gateway
    /// answers with a `reply` carrying the same `id`.
    Call {
        id: String,
        invocation: String,
        name: String,
        #[ts(type = "unknown")]
        payload: Value,
    },
}

/// An image a tool returns with its result, listed in the result's
/// `images`. The gateway saves a copy of each when the call returns, and the
/// entry then names that copy, with its media type and size; an image it
/// cannot take is marked `not_attached` with why, and the call still stands.
/// An image is a PNG, JPEG, GIF or WebP, judged by its own bytes, of at most
/// 5 MiB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(untagged)]
pub enum ReturnedImage {
    /// An image the tool holds in memory.
    Data {
        /// The image's bytes, base64-encoded.
        data: String,
        /// The image's media type, where the tool states it; the gateway
        /// reads the type from the bytes either way.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
    },
    /// An image the tool saved as a file, read once when the call returns
    /// with the call's own file access: relative to the call's working
    /// directory, or absolute within a place the call may read.
    Path { path: String },
}

/// What a tool returns: any JSON value. A result that is an object may list
/// the images it returns under `images`; its other fields are the tool's own.
pub struct ToolResultValue;

impl JsonSchema for ToolResultValue {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ToolResultValue".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let images = generator.subschema_for::<Vec<ReturnedImage>>();
        schemars::json_schema!({
            "description": "What a tool returns: any JSON value. A result that is an object may list the images it returns under `images`; its other fields are the tool's own.",
            "properties": { "images": images },
        })
    }
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PluginProcessSurface {
    request: PluginProcessRequest,
    message: PluginProcessMessage,
    context_operation: ContextOperation,
    context_compaction_output: ContextCompactionOutput,
    context_program_input: ContextProgramInput,
    context_program_output: ContextProgramOutput,
}
