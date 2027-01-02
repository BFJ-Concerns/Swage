//! Inputs, context and host calls for an isolate plugin.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::PluginCallContext;
use crate::client::plugin::PluginSettingValue;
use crate::provider::message::{ProviderMessage, Role};
use crate::provider::{FinishReason, ToolCall, ToolResult};

pub type PluginSettings = BTreeMap<String, BTreeMap<String, PluginSettingValue>>;

/// Second argument to each handler. Provider translations get the settings
/// snapshot without the fields of a session call.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(untagged)]
pub enum PluginHandlerContext {
    Session {
        #[serde(flatten)]
        call: PluginCallContext,
        settings: PluginSettings,
    },
    Provider {
        settings: PluginSettings,
    },
}

/// The stored assistant reply and the optional text submitted with its control.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ReplyControlInput {
    pub message_id: Uuid,
    pub content: String,
    pub text: Option<String>,
}

/// What a control's handler returns when its action finishes: plain-text
/// feedback for the person, and whether to start a fresh reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct ReplyControlResult {
    pub message: String,
    /// Ask for a fresh reply to the request the reply answered, on a new
    /// branch, as "Ask again" does. Absent leaves the conversation as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub fresh_reply: Option<FreshReply>,
}

/// A fresh reply a control's handler asks for. The reply's turn hands
/// `data` to the plugin's own hooks, slots and steps, beside the control
/// and what the person typed in its text field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FreshReply {
    /// Any JSON value; absent is null.
    #[serde(default)]
    #[ts(type = "unknown")]
    pub data: serde_json::Value,
    /// How this reply handles failures of named added steps in its graph.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub on_step_failure:
        std::collections::BTreeMap<String, crate::client::turn_graph::StepFailureAction>,
}

/// The roles a message written as text takes: in a request to
/// `swage.complete`, and in what a step or a context program returns. A tool
/// result is never written as text, since it answers a call by the call's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum TextRole {
    System,
    User,
    Assistant,
}

impl From<TextRole> for Role {
    fn from(role: TextRole) -> Self {
        match role {
            TextRole::System => Self::System,
            TextRole::User => Self::User,
            TextRole::Assistant => Self::Assistant,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct PluginCompletionMessage {
    pub role: TextRole,
    pub content: String,
}

/// Request for a plain model completion. Omitted or null generation
/// options use the session provider's defaults.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PluginCompletionRequest {
    pub messages: Vec<PluginCompletionMessage>,
    /// Catalogue key or unique alias. Omit to use the conversation's model.
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    /// How hard the model is to think, as near as it can: `off` asks for no
    /// thinking, or the least of a model that can't stop.
    pub effort: Option<crate::client::settings::Effort>,
}

/// A reply to `swage.complete`. Null token counts denote unreported usage.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PluginCompletionReply {
    pub content: String,
    pub model: String,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cost: Option<f64>,
    pub finish_reason: FinishReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_stop_reason: Option<String>,
}

/// Request for one agent turn, made by a slot's handler with
/// `swage.runTurn`.
///
/// The turn runs in the session the slot was invoked for, as that session's
/// agent: the handler names no session, model or tool, and the turn holds
/// exactly the tools the agent's definition grants. It is recorded as any
/// turn of the session is, its tool calls checked under the session's grants
/// and approvals.
///
/// An invocation runs one turn: a second request is refused. So is a turn
/// that would call back into the plugin asking for it, such as one a hook of
/// the same plugin is attached to, since an isolate serves one call at a
/// time. A turn that has started is never run again: a handler that fails
/// after its turn fails its step, and nothing reruns the turn in its place.
/// A site with no session for a turn to run in refuses the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct PluginTurnRequest {
    /// What the agent is sent: the turn's input, read as a message that
    /// arrives in the session.
    pub message: String,
    /// The instructions the agent works under for this turn, in place of the
    /// ones its definition holds. Omitted or null, the turn runs under the
    /// definition's own, as the host selects and records them.
    pub instructions: Option<String>,
}

/// One tool call an agent turn made, as the host recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct PluginTurnToolCall {
    pub name: String,
    /// The arguments as the agent gave them.
    #[ts(type = "unknown")]
    pub arguments: serde_json::Value,
    /// Whether the tool ran and reported success. A call that was refused,
    /// rejected or failed is listed with `false`.
    pub succeeded: bool,
}

/// A reply to `swage.runTurn`: the turn as the host recorded it. The handler
/// builds its slot's output from this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct PluginTurnReply {
    /// The session the turn ran in.
    pub session_id: Uuid,
    pub turn_id: Uuid,
    /// The agent's closing reply.
    pub reply: String,
    /// Every tool call the turn made, in the order they were made.
    pub tool_calls: Vec<PluginTurnToolCall>,
}

/// One message of a context a step or a context program hands on.
///
/// An assistant message may carry `supplied_reasoning`, in either shape:
/// reasoning the plugin wrote or another model call produced, which the
/// model is sent as reasoning that led to the message, in its provider's own
/// form, where it accepts supplied reasoning (`swage.model()` says whether
/// it does). Where it does not, the reasoning is left out and the turn's
/// record says why. A message that also carries the model's own `reasoning`
/// cannot take supplied reasoning: clear `reasoning` to supply it in its
/// place.
///
/// A user message may carry `delivered: true`, in either shape: it is
/// material delivered to the agent, such as a delegated agent's result or
/// a notice, and not someone's message to it. A message the step received
/// carries the mark where the host holds it, and keeps it when handed back
/// as it came. A step marks a user message it writes that nobody sent the
/// agent, such as reference material it placed in the conversation, and
/// leaves a request unmarked. When the conversation is cut down to fit,
/// it opens on an unmarked user message, kept ahead of the latest messages
/// where the cut falls after it, and on a marked one only where no user
/// message is unmarked; a summary keeps such a message as the request it
/// serves. The mark is refused on a message under another role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    untagged,
    expecting = "a message in the conversation's own shape, or text as { role, content }"
)]
pub enum StepMessage {
    /// A message in the conversation's own shape: one the step received,
    /// handed back as it came or changed within that shape, such as a tool
    /// result with its text shortened. A message that carries a tool call
    /// or a tool result always takes this shape.
    Whole(ProviderMessage),
    /// Text the step wrote, under the role `system`, `user` or `assistant`.
    /// The host makes it a message of the conversation, and a later step
    /// receives it whole.
    Text {
        role: TextRole,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        supplied_reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "crate::provider::message::is_false")]
        #[ts(optional, as = "Option<_>")]
        delivered: bool,
    },
}

/// What `swage.model()` answers: the model the session's turns are served
/// by, what is known of how it takes reasoning, and whether it reads images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SessionModel {
    /// The catalogue entry, by the name Settings lists it under.
    pub model: String,
    /// Whether the model takes reasoning supplied on an assistant message
    /// (`supplied_reasoning`), sent in its provider's own form.
    pub accepts_supplied_reasoning: ModelAnswer,
    /// Whether the provider drops reasoning from replies before the latest
    /// user message, so that the model no longer sees it on later requests.
    pub drops_earlier_reasoning: ModelAnswer,
    /// Whether the model reads images. One that reads none is never sent an
    /// image: an image attachment is refused at intake, and a tool result's
    /// images reach it only as the text naming where each is saved.
    pub reads_images: ModelAnswer,
    /// Whether the model takes tools. One that takes none is offered no
    /// tools, and its turns run without them.
    pub supports_tools: ModelAnswer,
}

pub use crate::client::settings::ModelAnswer;

/// The messages one round of a turn is about to send the model: what a step
/// before the model call receives, and what it returns for the round to
/// send.
///
/// The turn goes on from the messages returned: the next round is sent them
/// again, followed by this round's reply and the results of its tool calls.
/// What the turn stores is not the step's to change: its tool calls, their
/// results and its reply are kept as they happened, and later turns are
/// assembled from that record. The model, its limits and the tools it is
/// offered are the turn's own and are not passed. A step that fails leaves
/// the messages as it received them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ModelRequest {
    /// In the order they are sent, and never empty. A tool call and its
    /// result stay together: a call returned has its result after it, and a
    /// result returned has its call before it.
    pub messages: Vec<StepMessage>,
}

/// The model's reply for one round of a turn, whole: what a step after the
/// model call receives, and what it returns for the turn to go on with.
///
/// The person is shown `text` as the step returns it, and it is what the
/// record keeps and what later rounds and turns read back as the model's
/// words. Nothing of the round reaches the person before the step has
/// returned. A step that fails leaves the reply as it received it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ModelReply {
    pub text: String,
    /// The calls the reply asks for, none of them run yet. The host runs the
    /// calls returned, each checked under the session's grants and approvals
    /// as if the model had raised it, so a step may drop a call, rewrite one
    /// or add one. Each `call_id` is unique in the reply; a call kept from
    /// the model keeps its id. Where the list arrives empty because nothing
    /// would run a call after this step, it returns empty.
    pub tool_calls: Vec<crate::provider::ToolCall>,
    /// Why the model stopped, as the provider reported it. Returned
    /// unchanged: a reply cut short at `length` or `content_filter` ends
    /// its turn incomplete whatever the step returns.
    pub finish_reason: FinishReason,
}

/// Notes returned by a succession filler or passed between its after steps.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct SuccessionSummary {
    pub summary: String,
}

/// The reach a request asks for beyond the session's grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestedReach {
    /// A filesystem location outside the session's granted locations.
    Location {
        path: String,
        /// `read` or `write`, as the tool reported it.
        access: crate::client::question::LocationAccess,
    },
    /// A network host a sandboxed command asked to reach that no standing
    /// list allows.
    NetworkHost { host: String, port: u16 },
}

impl RequestedReach {
    /// The reach in a few words for an audit summary: `read /srv/data`,
    /// `connect example.org:443`.
    pub fn summary(&self) -> String {
        match self {
            RequestedReach::Location { path, access } => format!("{access} {path}"),
            RequestedReach::NetworkHost { host, port } => format!("connect {host}:{port}"),
        }
    }
}

/// Everything the judge is given about one request.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct JudgeRequest {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub agent_id: String,
    pub tool_name: String,
    /// The call's arguments as the model sent them.
    #[ts(type = "unknown")]
    pub arguments: serde_json::Value,
    /// The agent's stated reason for the request, when it gave one.
    pub justification: Option<String>,
    /// The task the turn was given — a person's, a schedule's or a
    /// delegating agent's own words, as the turn's record holds them — the
    /// one thing the judge reads that this agent did not write, which is why
    /// it says what the request is for and never that it is permitted;
    /// `None` when the record has none.
    pub task: Option<String>,
    pub reach: RequestedReach,
}

/// A decision on this request alone. An attended file request goes to
/// the person when the plugin is unsure.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct JudgeReply {
    pub decision: JudgeDecision,
    pub confident: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum JudgeDecision {
    Allow,
    Refuse,
}

/// What a curation pass starts from, handed to each step before the pass
/// and to the slot's body. The host composes the brief from an attended
/// conversation or an operator instruction.
///
/// The body runs the pass as one turn of the curator, which reads the brief
/// as its message (`swage.runTurn`), and returns a [`CuratorOutput`]. The
/// curator's definition supplies the turn's tools, and its instructions
/// unless the body names its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CuratorInput {
    pub brief: String,
}

/// A curation pass as it ended: what the slot's body returns, and what each
/// step after the pass receives and returns. Only `reply` is the body's or a
/// step's to write. The session, turn and ordered page references must match
/// the host's record of the pass, so the body takes them from the turn it
/// ran and a step returns them as given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CuratorOutput {
    pub curator_session_id: Uuid,
    pub turn_id: Uuid,
    pub reply: String,
    /// The `reference` argument of each `memory_write` call of the pass's
    /// turn that succeeded, in call order.
    pub entries_written: Vec<String>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PluginIsolateSurface {
    handler_context: PluginHandlerContext,
    reply_control_input: ReplyControlInput,
    reply_control_result: ReplyControlResult,
    /// Argument to swage.readSecret(name), the name declared in plugin.toml.
    read_secret_request: String,
    /// Successful result of swage.readSecret, delivered as text to this isolate.
    read_secret_reply: String,
    completion_request: PluginCompletionRequest,
    completion_reply: PluginCompletionReply,
    /// Successful result of `swage.model()`.
    session_model: SessionModel,
    /// Passed to the context program, and to and from each step before it.
    context_program_input: super::ContextProgramInput,
    /// Returned by the context program, and passed to and returned by each
    /// step after it.
    context_program_output: super::ContextProgramOutput,
    /// Argument to swage.runTurn, under the `run_turn` grant.
    turn_request: PluginTurnRequest,
    turn_reply: PluginTurnReply,
    /// Passed to and returned by each step before the model call.
    model_call_input: ModelRequest,
    /// Passed to and returned by each step after the model call.
    model_call_output: ModelReply,
    succession_summary: SuccessionSummary,
    /// A rewrite keeps the provider's call_id. The host checks the final
    /// name and arguments under the serving session's grants and approvals.
    tool_dispatch_input: ToolCall,
    /// The result returned to the model. The host retains the call identity,
    /// execution status and audit record when an after step edits the text.
    tool_dispatch_output: ToolResult,
    judge_request: JudgeRequest,
    judge_reply: JudgeReply,
    curator_input: CuratorInput,
    curator_output: CuratorOutput,
}
