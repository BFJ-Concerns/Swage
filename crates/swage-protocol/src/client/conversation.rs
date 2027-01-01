//! Conversation HTTP request and response bodies.

use crate::client::permission::PermissionPreset;
use crate::client::settings::Effort;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Pending,
    Processing,
    Completed,
    Refused,
    Incomplete,
    Failed,
    Interrupted,
    Cancelled,
    AwaitingApproval,
    Delegating,
}

/// What the dispatcher established about a call, independently of its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Succeeded,
    Failed,
    Refused,
    Rejected,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionStage {
    NotStarted,
    Started,
    Finished,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolCompletion {
    NotRun,
    Confirmed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ToolExecution {
    pub outcome: ToolOutcome,
    pub stage: ToolExecutionStage,
    pub completion: ToolCompletion,
}

impl ToolExecution {
    pub const fn succeeded() -> Self {
        Self {
            outcome: ToolOutcome::Succeeded,
            stage: ToolExecutionStage::Finished,
            completion: ToolCompletion::Confirmed,
        }
    }
    pub const fn failed() -> Self {
        Self {
            outcome: ToolOutcome::Failed,
            ..Self::succeeded()
        }
    }
    pub const fn refused() -> Self {
        Self {
            outcome: ToolOutcome::Refused,
            stage: ToolExecutionStage::NotStarted,
            completion: ToolCompletion::NotRun,
        }
    }
    pub const fn cancelled(started: bool) -> Self {
        Self {
            outcome: ToolOutcome::Cancelled,
            stage: if started {
                ToolExecutionStage::Started
            } else {
                ToolExecutionStage::NotStarted
            },
            completion: if started {
                ToolCompletion::Unknown
            } else {
                ToolCompletion::NotRun
            },
        }
    }
}

/// A tool call by its content: the tool named and the arguments given.
///
/// It carries no call ID. A call is identified by the ID the model raised it
/// under, which stays the call's own through every rewrite and approval, so
/// an invocation is always read beside the record or event holding that ID.
///
/// A carrier of a call — its stored record, its view, the event that ends it
/// — holds one in a field named `admitted_as`: the invocation the dispatcher
/// handed to execution in place of the raised call, where a hook replaced
/// the call's tool or arguments and the replacement passed every gate. The
/// field is absent where the call was handed over as raised, where nothing
/// was handed over, and where the call was refused after it was handed over
/// (a location it then asked for was refused or left unanswered, so it ran
/// nothing). Read beside the call's [`ToolExecution`], the record tells
/// apart a replacement that ran (its stage started, finished or unknown),
/// one handed over and stopped before its execution began (stage
/// `not_started`, the field still present), and a call that ran nothing
/// because it was refused (outcome `refused`, the field absent). The
/// arguments are the ones the gates checked, before any secret they refer
/// to is resolved, and a carrier masks them as it masks the raised call's
/// arguments; nothing bounds the size of either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ToolInvocation {
    pub tool: String,
    #[ts(type = "unknown")]
    pub arguments: Value,
}

/// Request body for the conversation and topic-session creation endpoints.
///
/// Every field is optional and the body itself may be omitted: an absent
/// `agent_id` selects the installation's configured default agent, and an absent
/// `selected_model_id` leaves the session's model unselected. A named
/// `agent_id` must be `"gateway"` or an agent definition visible to the
/// target topic; the gateway rejects anything else with a validation error.
///
/// An absent `permission_preset` starts the session under the one its topic,
/// or the install, gives, and so does an absent `ask_before_changes`, save
/// that a preset named without it starts the session with nothing waiting. An
/// agent may name nothing freer than the conversation it calls from.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct CreateConversationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub selected_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<Effort>,
    /// How freely the session's agent runs, from its first turn. From the
    /// least free: `workspace`, `takes_what_it_needs`,
    /// `unrestricted_but_asks`, `unrestricted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub permission_preset: Option<PermissionPreset>,
    /// Whether each change the session's agent would make waits for the
    /// person's yes, from its first turn. A turn nobody attends leaves the
    /// question with the person and goes on without the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub ask_before_changes: Option<bool>,
    /// Whether the person has confirmed a `permission_preset` that a switch
    /// would ask them to confirm. Without it the session starts under its
    /// topic's or the install's, and the change waits on the question a
    /// switch asks. An agent leaves it out: it can name no preset that the
    /// person would have to confirm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub permission_preset_confirmed: bool,
}

/// Request body for `PUT /api/conversations/{id}/model`: the model the
/// conversation's turns run on from its next turn, by a key or an alias the
/// conversation's catalogue offers.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SetConversationModelRequest {
    pub model: String,
}

/// The model a conversation's next turn runs on, by its catalogue key.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationModelResponse {
    pub model: String,
}

/// Request body for `PUT /api/conversations/{id}/effort`: the effort the
/// conversation's turns ask for from its next turn on. `null` leaves each
/// turn to its model's default effort.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct SetConversationEffortRequest {
    pub effort: Option<Effort>,
}

/// The effort a conversation's next turn asks for, as it now stands.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationEffortResponse {
    /// The chosen effort; absent, each turn takes its model's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<Effort>,
}

/// A folder Swage made for a conversation's agent to keep files in, left on
/// the disk when the conversation was deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct KeptFolder {
    pub path: String,
    /// Why it was kept, in words for the person.
    pub because: String,
}

/// A schedule deleted with the conversation or the topic it ran in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DeletedSchedule {
    pub id: Uuid,
    /// The message the schedule sent on each run.
    pub message: String,
}

/// What deleting a conversation did besides removing it and its messages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationDeletionResponse {
    /// Whether work was running in the conversation, such as a reply being
    /// written or a tool call, and was stopped.
    pub stopped_work: bool,
    /// The folders Swage made for the conversation's agent to keep files in
    /// that were removed with it, each by its path. A folder the person
    /// attached is never one of them.
    pub folders_removed: Vec<String>,
    /// Those of its folders left on the disk, because something else uses
    /// them.
    pub folders_kept: Vec<KeptFolder>,
    /// The schedules that ran in the conversation and were deleted with it.
    pub schedules_deleted: Vec<DeletedSchedule>,
    /// What an agent had changed of the models, the voice or a provider and
    /// nobody is left to answer for, where it could not be put back: a
    /// sentence each, saying what stays, why, and where to change it.
    pub changes_kept: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationResponse {
    pub id: Uuid,
    /// The topic the session runs under; absent for a session started
    /// without one, which runs in the general scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<Uuid>,
    /// The agent definition the session runs under.
    pub agent_id: String,
    /// The display name resolved in the session's topic scope.
    pub agent_display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_model_id: Option<String>,
    /// How much the session asks before it acts.
    pub permission_preset: super::permission::PermissionPreset,
    /// Whether what the session's agent would change waits for the person's
    /// yes.
    pub ask_before_changes: bool,
    /// The effort chosen for the session, which its turns ask for; absent,
    /// each turn takes its model's default effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<Effort>,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationSummary {
    pub id: Uuid,
    /// The agent definition the session runs under.
    pub agent_id: String,
    /// What the agent is called, a workflow's worker with no agent of its
    /// own included.
    pub agent_display_name: String,
    /// The workflow run this session is a worker of, when it is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_worker: Option<SessionWorkflowWorker>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_model_id: Option<String>,
    /// A previous release's model choice that could not be matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unmatched_model_choice: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub message_preview: Option<String>,
    /// The first non-empty message the person sent, for labelling the conversation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening_message: Option<String>,
    pub has_interrupted_turn: bool,
    pub latest_turn_state: Option<TurnState>,
}

/// The model a helper keeps until a message explicitly chooses one from
/// its own catalogue. Its key may mean something else in that catalogue.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct InheritedModel {
    pub key: String,
    pub name: String,
    pub effort_choices: super::settings::EffortChoices,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// A detached helper currently running for a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ActiveHelperView {
    pub delegate_message_id: Uuid,
    pub child_session_id: Uuid,
    pub child_thread_id: Uuid,
    pub child_turn_id: Uuid,
    pub target_agent_id: String,
    pub target_agent_display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_name: Option<String>,
    pub task_preview: String,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationDetail {
    pub id: Uuid,
    /// The topic the session runs under; absent for a session in the
    /// general scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<Uuid>,
    /// The agent definition the session runs under.
    pub agent_id: String,
    /// The display name resolved in the session's topic scope.
    pub agent_display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_model: Option<InheritedModel>,
    /// A previous release's model choice that could not be matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unmatched_model_choice: Option<String>,
    /// How much the session asks before it acts.
    pub permission_preset: super::permission::PermissionPreset,
    /// Whether what the session's agent would change waits for the person's
    /// yes.
    pub ask_before_changes: bool,
    /// The effort chosen for the conversation, which its next turn asks
    /// for; absent, each turn takes its model's default effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub effort: Option<Effort>,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    /// The thread the conversation started on. `messages` are its messages;
    /// a branch's messages are read from `GET /api/threads/{id}`.
    pub root_thread_id: Uuid,
    /// The thread with the most recent activity, among the root and the
    /// branches not abandoned: where a view that was told no thread opens
    /// the conversation. It is the root where nothing newer was said, made
    /// or run on a branch.
    pub most_recent_thread_id: Uuid,
    pub messages: Vec<MessageView>,
    /// Summaries written on the main thread, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub compactions: Vec<ConversationCompaction>,
    /// Messages accepted while a turn was running, waiting in delivery order
    /// to be the next turn's input. Empty when nothing waits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub queued: Vec<QueuedMessageView>,
    /// The client ids of messages sent on a socket that the gateway had read
    /// and not finished taking in as this was read: one that neither
    /// `messages` nor `queued` shows yet may still come to be there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub arriving: Vec<Uuid>,
    /// The view that held the conversation's socket as this was read, by the
    /// name it gave itself. What it has sent may not have been read yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub view: Option<Uuid>,
    /// Detached helpers currently running for this conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub active_helpers: Vec<ActiveHelperView>,
}

/// A message held behind a running turn: not yet a message of the
/// conversation, but shown to every open view until the next turn takes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct QueuedMessageView {
    /// This message goes first after stopping the named turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt_turn_id: Option<Uuid>,
    /// The turn this input should reach if it makes another request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_turn_id: Option<Uuid>,
    /// Identifies the client's optimistic send, when supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<Uuid>,
    pub id: Uuid,
    pub thread_id: Uuid,
    pub origin: MessageOrigin,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub attachments: Vec<super::turn::MessageAttachment>,
    pub queued_at: DateTime<Utc>,
}

/// A branch: a sibling thread that carries its parent's messages up to the
/// message it was branched from, then diverges.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationBranchResponse {
    pub child_thread_id: Uuid,
    pub parent_thread_id: Uuid,
    pub branched_from_message_id: Uuid,
    /// The opening of the message the branch was taken from, so a person
    /// can tell branches apart; absent when that message no longer exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branched_from_preview: Option<String>,
    /// The branch thread's state (`idle`, `processing`, `interrupted`,
    /// `completed`, `abandoned`).
    pub state: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationBranchListResponse {
    pub branches: Vec<ConversationBranchResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct CreateConversationBranchRequest {
    pub thread_id: Uuid,
    /// The message to branch at. The branch copies the thread up to it, itself
    /// included, and goes on separately; the thread it came from is unchanged.
    pub from_message_id: Uuid,
    /// True ends the copied history immediately before that message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationThreadDetail {
    pub id: Uuid,
    pub session_id: Uuid,
    pub agent_id: String,
    pub state: String,
    pub messages: Vec<MessageView>,
    /// Summaries written on this thread, in order. Absent from a part of it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub compactions: Vec<ConversationCompaction>,
    /// The session queue at the same instant as this thread's messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub queued: Vec<QueuedMessageView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<ConversationBranchResponse>,
}

/// What was written when the model needed room to carry on.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationCompaction {
    /// Numbered from one within this thread.
    pub sequence: usize,
    /// The turn and upcoming request when the summary was written.
    pub turn_id: Uuid,
    pub round: usize,
    pub reason: String,
    /// Only the part newly summarised.
    pub summary: String,
    /// The joint account as it stood then, once there were several summaries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ToolCallView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admitted_as: Option<ToolInvocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub execution: Option<ToolExecution>,
    pub call_id: String,
    pub tool: String,
    #[ts(type = "unknown")]
    pub arguments: Value,
    #[ts(optional, type = "unknown")]
    pub result: Option<Value>,
    pub status: Option<String>,
    #[ts(optional, type = "number | null")]
    pub duration_ms: Option<u64>,
    /// Whether later turns receive only a preview of this result. Absent when
    /// there is no completed, recognised model replay to account for.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub model_replay_truncated: Option<bool>,
    pub truncated: bool,
    #[ts(optional, type = "number | null")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    /// One-line headline for the call, derived from the tool's declared
    /// display hints. Omitted when the tool declares none — renderers then
    /// use their generic fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// One piece of a message as it is drawn, in arrival order.
///
/// A message's parts are in the order they happened, which is the order a
/// view saw them arrive while the turn ran ([`super::websocket`]): a
/// passage the model wrote, the calls it then made, the passage that
/// followed them. Between them the parts hold the message's whole text and
/// every call it carries, each once:
///
/// - The text parts, joined in order, are the message's `content`. No text
///   part is empty, so a message without text has none.
/// - A call made by another call (`parent_call_id`) follows the call that
///   made it.
///
/// The record does not always hold where a reply's text fell among its
/// calls. Such a reply carries its calls first and then its whole text as
/// one part. A message that is not a reply was written before any call it
/// carries, so its text comes first.
///
/// A new kind of thing a message shows in its place is a new variant.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum MessagePart {
    /// A passage of the message's text.
    Text { text: String },
    /// Readable reasoning supplied by the provider. Never part of `content`.
    Reasoning { text: String },
    /// The skills loaded into the turn's opening context.
    SkillsLoaded { names: Vec<String> },
    /// A tool call the message carries.
    ToolCall { call: Box<ToolCallView> },
}

/// Who put a message into the conversation. `role` is what the model is
/// shown; the origin is the authorship fact a person reads — only a `User`
/// message was typed by them, whatever role carries it to the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageOrigin {
    /// A person typed it, at any client (the web UI, a channel, the API).
    User,
    /// The model's reply.
    Assistant,
    /// A tool's result, recorded as its own row.
    Tool,
    /// The delegation machinery: a brief handed to a child, or a child's
    /// completion notice delivered to its parent.
    Delegation,
    /// A schedule's run: a fresh run's opening or a continuation's brief.
    Schedule,
    /// A workflow script's prompt to a worker.
    Workflow,
    /// A notice the platform itself attached to the conversation.
    Platform,
}

impl MessageOrigin {
    /// The stored and wire spelling: the serde name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Delegation => "delegation",
            Self::Schedule => "schedule",
            Self::Workflow => "workflow",
            Self::Platform => "platform",
        }
    }

    /// Every spelling, for storage's column constraint.
    pub const ALL: [MessageOrigin; 7] = [
        Self::User,
        Self::Assistant,
        Self::Tool,
        Self::Delegation,
        Self::Schedule,
        Self::Workflow,
        Self::Platform,
    ];
}

impl std::fmt::Display for MessageOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MessageOrigin {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|origin| origin.as_str() == s)
            .ok_or_else(|| format!("unknown message origin '{s}'"))
    }
}

/// The cause to show in the conversation and the route to open in
/// Settings. The full diagnostic remains in the failure message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProviderFailure {
    /// True only when the key was unavailable or the provider refused it.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub key_failure: bool,
    /// A plugin stopped the request or its reply.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub stopped_by_plugin: bool,
    pub provider_id: Option<String>,
    pub model: String,
    pub cause: String,
}

impl ProviderFailure {
    /// Apply the same masking as the full diagnostic to each displayed field.
    pub fn mask(&mut self, mut mask: impl FnMut(&mut String)) {
        if let Some(id) = &mut self.provider_id {
            mask(id);
        }
        mask(&mut self.model);
        mask(&mut self.cause);
    }
}

/// How a helper's answer entered its parent's conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HelperResultDelivery {
    DuringTurn,
    StartedTurn,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct MessageView {
    /// Present only when a receipt or queued input establishes how the result arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_result: Option<HelperResultDelivery>,
    /// The turn the person tried to steer. A different turn took a late correction from the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_turn_id: Option<Uuid>,
    /// The run a workflow notice links to, even if its starting call never returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<Uuid>,
    /// The message's own identity — what a branch is taken from.
    pub id: Uuid,
    /// The recorded message number within its thread.
    pub position: i32,
    /// Identifies the originating submission when the client supplied an ID.
    /// A branch copy retains this value and has its own message ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<Uuid>,
    pub thread_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Uuid>,
    pub role: String,
    /// Who authored it — what the author label is keyed on.
    pub origin: MessageOrigin,
    /// The message's whole text.
    pub content: String,
    /// Text to resubmit when repeating a person-authored input whose
    /// recorded content was rewritten on admission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_content: Option<String>,
    /// A correction sent to this program without confirmation that its model read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_sent_to: Option<String>,
    /// Content parts recorded beside the text when the message was
    /// submitted; absent for text-only messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub attachments: Vec<super::turn::MessageAttachment>,
    pub timestamp: DateTime<Utc>,
    pub turn_state: Option<TurnState>,
    /// The message as it is drawn: its text and the tool calls it carries,
    /// in the order they happened.
    pub parts: Vec<MessagePart>,
    /// Why the message's turn ended without a reply, as the person was told
    /// live; carried on the message that holds the turn's account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_failure: Option<ProviderFailure>,
    /// Why the turn's message was refused before it reached the agent, in
    /// the words of the hook or plugin that refused it, where that is how
    /// the turn failed. The full diagnostic remains in the failure message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused_because: Option<String>,
    /// The reasons of failed steps whose caller asked for them to be
    /// reported. Each site falls back as it does for any failure; where that
    /// fallback is to fail, the turn fails too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub step_failure_notices: Vec<String>,
}

impl MessageView {
    /// The tool calls the message carries, in the order of its parts.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCallView> {
        self.parts.iter().filter_map(|part| match part {
            MessagePart::ToolCall { call } => Some(call.as_ref()),
            MessagePart::Text { .. }
            | MessagePart::Reasoning { .. }
            | MessagePart::SkillsLoaded { .. } => None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationListResponse {
    pub conversations: Vec<ConversationSummary>,
}

/// What opened a session. A direct session is one a person opened; the
/// other kinds are automation, and the recent-sessions list groups them
/// beneath their source instead of listing them at the top level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum SessionOrigin {
    Direct,
    ScheduleRun {
        schedule_id: Uuid,
    },
    WorkflowWorker {
        run_id: Uuid,
    },
    Delegation {
        parent_session_id: Uuid,
    },
    /// The platform's memory curator opened it, to curate the named
    /// conversation or (naming none) to apply an instruction from Settings.
    MemoryCuration {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attended_session_id: Option<Uuid>,
    },
}

/// The workflow run a session works for, and what the run has it do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SessionWorkflowWorker {
    pub run_id: Uuid,
    pub run_name: String,
    /// What the run was started with, in a line. Absent where it was started
    /// with nothing.
    pub run_given: Option<String>,
    /// What the workflow calls the piece of work the session is doing, or
    /// did last. Absent where the workflow gave it no name.
    pub label: Option<String>,
}

/// One session as the recent-sessions list shows it.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RecentSession {
    pub id: Uuid,
    /// Absent for a session in the general scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<Uuid>,
    /// The topic's display name, including the current name of the default topic.
    pub topic_name: String,
    pub agent_id: String,
    /// What the agent is called, a workflow's worker with no agent of its
    /// own included.
    pub agent_display_name: String,
    pub origin: SessionOrigin,
    /// The workflow run this session is a worker of, when it is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_worker: Option<SessionWorkflowWorker>,
    pub created_at: DateTime<Utc>,
    /// When the latest user or assistant message landed — the list's order.
    pub last_activity: DateTime<Utc>,
    pub message_preview: Option<String>,
    /// The first non-empty message the person sent, for naming the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening_message: Option<String>,
    pub has_interrupted_turn: bool,
    pub latest_turn_state: Option<TurnState>,
    /// A turn is executing on the session right now.
    pub has_running_turn: bool,
    /// The running turn is held on a request only the person can answer.
    pub awaiting_approval: bool,
    /// Set while the inactivity sweep has the session hidden from the
    /// recent list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
}

/// What a recent-sessions entry is: the thing its automated sessions hang
/// beneath.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(optional_fields = nullable)]
pub enum RecentSessionsSource {
    /// A conversation a person opened.
    Conversation { session: Box<RecentSession> },
    /// A schedule whose runs opened sessions; `message` is the schedule's
    /// standing instruction.
    Schedule { id: Uuid, message: String },
    /// A workflow run started outside any conversation (the operator API);
    /// `label` is its script name or task when it has one, and `given` what
    /// it was started with, in a line, which tells two runs of one script
    /// apart.
    WorkflowRun {
        id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        given: Option<String>,
    },
}

/// One entry in the recent-sessions list: a source and the automated
/// sessions beneath it, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RecentSessionsEntry {
    pub source: RecentSessionsSource,
    /// The latest activity across the source and everything beneath it —
    /// the list's order.
    pub last_activity: DateTime<Utc>,
    pub automated: Vec<RecentSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RecentSessionsResponse {
    pub entries: Vec<RecentSessionsEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationSearchQuery {
    pub text: String,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ThreadQuery {
    pub around_message_id: Option<Uuid>,
    pub around_call_id: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationMatch {
    /// The session list's alternative label when there are no typed opening words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opening_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub session_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<Uuid>,
    pub archived: bool,
    pub thread_id: Uuid,
    pub message_id: Uuid,
    pub timestamp: DateTime<Utc>,
    pub speaker: MessageOrigin,
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub excerpt: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationSearchResponse {
    pub matches: Vec<ConversationMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Filters for the recent-sessions list across topics.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct RecentSessionsQuery {
    pub topic_id: Option<Uuid>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub archived: bool,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The reply a turn records when it wrote a passage, made a call, and
    /// wrote another: the same passages and call, in the same order, that a
    /// view drew from the turn's frames as it ran.
    #[test]
    fn a_recorded_reply_carries_its_text_and_calls_in_the_order_they_happened() {
        let recorded = json!({
            "id": "5b1f0a57-0f6f-4a4e-9a54-2f0f1f0c3d11",
            "position": 2,
            "thread_id": "a3c1d5e7-9b2f-4c68-8e0a-7d4f6b1c2e95",
            "turn_id": "0d6f2c1e-58a3-4e0b-9d57-6a1c2b7e9f40",
            "role": "assistant",
            "origin": "assistant",
            "content": "First passage, before any call. Second passage, after it.",
            "timestamp": "2026-12-11T09:30:00Z",
            "turn_state": "completed",
            "parts": [
                {"type": "text", "text": "First passage, before any call. "},
                {
                    "type": "tool_call",
                    "call": {
                        "call_id": "call-1",
                        "tool": "file_list",
                        "arguments": {"path": "."},
                        "result": {"entries": ["README.md"]},
                        "status": "success",
                        "duration_ms": 12,
                        "truncated": false,
                        "total_bytes": null
                    }
                },
                {"type": "text", "text": "Second passage, after it."}
            ]
        });
        let message: MessageView =
            serde_json::from_value(recorded.clone()).expect("the recorded reply parses");

        assert_eq!(serde_json::to_value(&message).unwrap(), recorded);
        let text: String = message
            .parts
            .iter()
            .filter_map(|part| match part {
                MessagePart::Text { text } => Some(text.as_str()),
                MessagePart::ToolCall { .. }
                | MessagePart::Reasoning { .. }
                | MessagePart::SkillsLoaded { .. } => None,
            })
            .collect();
        assert_eq!(text, message.content, "the text parts are the content");
        let calls: Vec<&str> = message
            .tool_calls()
            .map(|call| call.call_id.as_str())
            .collect();
        assert_eq!(calls, ["call-1"]);
    }
}
