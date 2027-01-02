use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use swage_core::{Role, StorageError};
pub use swage_protocol::client::conversation::MessageOrigin;
use swage_protocol::client::question::{
    AlsoOpens, AnswerScope, OnceDuration, QuestionOwner, QuestionPlace, QuestionSubject,
    RememberedAnswer,
};
pub use swage_protocol::client::surface::ModuleDelivery;
use uuid::Uuid;

/// One durable string value scoped to a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionVariable {
    pub session_id: Uuid,
    pub name: String,
    pub value: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One compaction of a conversation, in the order it was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationStretch {
    pub thread_id: Uuid,
    /// One-based within the thread.
    pub sequence: usize,
    /// The turn and request before which the summary was written.
    pub turn_id: Uuid,
    pub round: usize,
    /// Message ids and the first top-level tool call record id of each
    /// summarised round, in conversation order.
    pub covered: Vec<Uuid>,
    pub summary: String,
    /// The account up to this stretch, once written, from the second on.
    pub account: Option<String>,
    pub reason: String,
}

impl ConversationStretch {
    pub fn mask(&mut self, secrets: &swage_core::RegisteredSecretValues) {
        secrets.mask(&mut self.summary);
        secrets.mask_option(&mut self.account);
        secrets.mask(&mut self.reason);
    }
}

/// Persisted context snapshot metadata for topic-scoped listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextSnapshotRecord {
    pub turn_id: Uuid,
    pub session_id: Uuid,
    pub topic_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub report_json: String,
}

/// Turn lifecycle state.
///
/// State transitions are consumer-driven — the storage layer records whatever
/// state the consumer sets without enforcing a state machine. Enforcement is the
/// responsibility of the agent runtime (swage-agent).
///
/// Lifecycle: Pending (created) → Processing (LLM call started), potentially
/// suspended in AwaitingApproval or Delegating, then terminal (Completed /
/// Refused / Incomplete / Failed / Interrupted).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    /// Turn created; LLM call not yet started.
    Pending,
    /// LLM call in progress.
    Processing,
    /// Turn finished successfully.
    Completed,
    /// The provider explicitly refused the request.
    Refused,
    /// The provider stopped at its output limit, preserving partial work.
    Incomplete,
    /// Turn ended with an error.
    Failed,
    /// Turn was stopped by cancellation.
    Cancelled,
    /// Turn was interrupted without a cancellation decision.
    Interrupted,
    /// A branch retains a prefix of the turn without its execution outcome.
    BranchPrefix,
    /// Turn is suspended, waiting for human review of a tool call or
    /// hook-triggered approval request.
    ///
    /// State transitions:
    ///   Processing → AwaitingApproval (approval gate suspends the turn)
    ///   AwaitingApproval → Processing  (approved or rejected — turn resumes)
    ///   AwaitingApproval → Interrupted (timeout with interrupt policy)
    ///
    /// Stored as "awaiting_approval" in the SQLite text column — no ALTER TABLE
    /// needed to introduce this state.
    AwaitingApproval,

    /// Turn is suspended while a tool-as-delegation is in progress.
    ///
    /// The parent agent's turn pauses while the delegate agent executes. On
    /// completion the turn transitions back to Processing. On gateway restart,
    /// turns in this state are transitioned to Interrupted (the in-flight
    /// delegation was lost).
    ///
    /// State transitions:
    ///   Processing → Delegating     (delegate tool invoked)
    ///   Delegating → Processing     (delegation completed — turn resumes)
    ///   Delegating → Interrupted    (gateway restart recovery)
    Delegating,
}

impl TurnState {
    /// Whether no more work may run as part of this turn.
    pub const fn is_terminal(&self) -> bool {
        match self {
            Self::Completed
            | Self::Refused
            | Self::Incomplete
            | Self::Failed
            | Self::Interrupted
            | Self::Cancelled
            | Self::BranchPrefix => true,
            Self::Pending | Self::Processing | Self::AwaitingApproval | Self::Delegating => false,
        }
    }
}

impl std::fmt::Display for TurnState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            TurnState::Pending => "pending",
            TurnState::Processing => "processing",
            TurnState::Completed => "completed",
            TurnState::Refused => "refused",
            TurnState::Incomplete => "incomplete",
            TurnState::Failed => "failed",
            TurnState::Interrupted => "interrupted",
            TurnState::BranchPrefix => "branch_prefix",
            TurnState::Cancelled => "cancelled",
            TurnState::AwaitingApproval => "awaiting_approval",
            TurnState::Delegating => "delegating",
        };
        write!(f, "{s}")
    }
}

impl FromStr for TurnState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(TurnState::Pending),
            "processing" => Ok(TurnState::Processing),
            "completed" => Ok(TurnState::Completed),
            "refused" => Ok(TurnState::Refused),
            "incomplete" => Ok(TurnState::Incomplete),
            "failed" => Ok(TurnState::Failed),
            "interrupted" => Ok(TurnState::Interrupted),
            "branch_prefix" => Ok(TurnState::BranchPrefix),
            "cancelled" => Ok(TurnState::Cancelled),
            "awaiting_approval" => Ok(TurnState::AwaitingApproval),
            "delegating" => Ok(TurnState::Delegating),
            other => Err(format!("unknown turn state: {other}")),
        }
    }
}

/// Filesystem-safe identifier for a topic directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TopicSlug(String);

impl TopicSlug {
    pub fn new(value: impl Into<String>) -> Result<Self, String> {
        let value = value.into();
        if value.is_empty()
            || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            || !value.chars().any(|c| c.is_ascii_alphanumeric())
        {
            return Err(
                "topic slug must contain ASCII letters or digits and may only use hyphens"
                    .to_string(),
            );
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TopicSlug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::ops::Deref for TopicSlug {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for TopicSlug {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<std::path::Path> for TopicSlug {
    fn as_ref(&self) -> &std::path::Path {
        std::path::Path::new(self.as_str())
    }
}

impl FromStr for TopicSlug {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl From<&str> for TopicSlug {
    fn from(value: &str) -> Self {
        Self::new(value).expect("topic slug literals must be valid")
    }
}

impl From<String> for TopicSlug {
    fn from(value: String) -> Self {
        Self::new(value).expect("topic slug strings must be valid")
    }
}

impl PartialEq<&str> for TopicSlug {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// A scope sessions belong to: a topic the user chose, or the general scope.
///
/// Every session has exactly one. A topic groups conversations and supplies
/// memory, attached workspaces and a configuration layer; the **general
/// scope** is the one row with `is_general` set — the scope of every session
/// started without a topic. It owns general memory and the general knowledge
/// base like any topic, but it is never listed or chosen as a topic, has no
/// scope-level configuration layer, and lives at `~/.swage/general/` rather
/// than under `topics/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Topic {
    pub id: Uuid,
    pub name: String,
    /// Short operator-authored summary shown in topic pickers and previews.
    pub description: String,
    /// True for the single general scope. Structural identity, never
    /// presentation: the general scope is not a topic the user can pick.
    pub is_general: bool,
    /// Filesystem-safe identifier used for a topic's directory under
    /// `~/.swage/topics/{slug}/`; the general scope's slug is `general`.
    pub slug: TopicSlug,
    /// Operator-chosen labels. The surface library's entries carrying one
    /// of them are listed first for the topic's sessions; they grant nothing
    /// and add nothing on their own.
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Topic {
    /// The seeded scope has a lower-case storage name until renamed.
    pub fn display_name(&self) -> &str {
        if self.is_general && self.name == "general" {
            "General"
        } else {
            &self.name
        }
    }

    /// Where this scope keeps its files and which configuration layers apply.
    pub fn location(&self) -> swage_core::ScopeLocation {
        if self.is_general {
            swage_core::ScopeLocation::General
        } else {
            swage_core::ScopeLocation::topic(self.slug.as_str())
        }
    }

    /// The topic id a client sees: `None` for the general scope, which is
    /// projected as the absence of a topic.
    pub fn client_topic_id(&self) -> Option<Uuid> {
        (!self.is_general).then_some(self.id)
    }
}

/// External resource attached to a topic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceAttachment {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub label: String,
    pub path: String,
    pub canonical_path: String,
    pub is_missing: bool,
    pub is_default: bool,
    pub permissions: Vec<String>,
    pub is_trusted: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// How a session came to exist: opened by a person, or spawned by automation
/// on behalf of a source. The origin is fixed at creation and is what the
/// recent-sessions list groups by — an automated session sits beneath the
/// conversation or schedule that caused it rather than beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionOrigin {
    /// A person opened it: the web UI, the CLI, or an external
    /// channel conversation.
    Direct,
    /// A schedule's run opened it (the run itself links back through
    /// `schedule_runs.session_id`).
    ScheduleRun { schedule_id: Uuid },
    /// A workflow run opened it as a worker.
    WorkflowWorker { run_id: Uuid },
    /// A turn in another session delegated to it.
    Delegation { parent_session_id: Uuid },
    /// The platform's memory curator opened it: to curate the named attended
    /// conversation, or to apply the operator's instruction from Settings
    /// when it names none.
    MemoryCuration { attended_session_id: Option<Uuid> },
}

impl SessionOrigin {
    /// The stored discriminant.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::ScheduleRun { .. } => "schedule_run",
            Self::WorkflowWorker { .. } => "workflow_worker",
            Self::Delegation { .. } => "delegation",
            Self::MemoryCuration { .. } => "memory_curation",
        }
    }

    /// The stored source identifier: the schedule, the workflow run, or the
    /// parent session. Absent for a direct session.
    pub fn source_id(&self) -> Option<Uuid> {
        match self {
            Self::Direct => None,
            Self::ScheduleRun { schedule_id } => Some(*schedule_id),
            Self::WorkflowWorker { run_id } => Some(*run_id),
            Self::Delegation { parent_session_id } => Some(*parent_session_id),
            Self::MemoryCuration {
                attended_session_id,
            } => *attended_session_id,
        }
    }

    /// Rebuild an origin from its stored columns. A kind that names a source
    /// but carries none is a corrupt row and is reported as such.
    pub fn from_columns(kind: &str, source_id: Option<Uuid>) -> Result<Self, String> {
        match (kind, source_id) {
            ("direct", _) => Ok(Self::Direct),
            ("schedule_run", Some(schedule_id)) => Ok(Self::ScheduleRun { schedule_id }),
            ("workflow_worker", Some(run_id)) => Ok(Self::WorkflowWorker { run_id }),
            ("delegation", Some(parent_session_id)) => Ok(Self::Delegation { parent_session_id }),
            ("memory_curation", attended_session_id) => Ok(Self::MemoryCuration {
                attended_session_id,
            }),
            (kind, None) => Err(format!("session origin '{kind}' has no source id")),
            (kind, Some(_)) => Err(format!("unknown session origin '{kind}'")),
        }
    }
}

/// A session (conversation) within a scope, owned by a single agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub topic_id: Uuid,
    /// The agent that owns this session. Used to scope queries in multi-agent
    /// deployments so each agent sees only its own sessions.
    pub agent_id: String,
    /// What opened the session. See [`SessionOrigin`].
    pub origin: SessionOrigin,
    pub dispatch_bounds: SessionDispatchBounds,
    /// The selection the delegated child was created with, where it made one.
    pub delegated_selection: Option<crate::DelegatedSelection>,
    /// Host-managed opaque metadata associated with the session.
    ///
    /// This stays outside prompt and WebSocket transport surfaces unless a
    /// caller explicitly reads it through storage or a higher-level API.
    pub metadata: Option<serde_json::Value>,
    /// Optional configured model key selected for this conversation.
    pub selected_model_id: Option<String>,
    /// Original selection set aside during release carry.
    pub unmatched_model_choice: Option<String>,
    pub active_workspace_attachment_id: Option<Uuid>,
    /// Set when the inactivity sweep hid the session from the recent list.
    /// Archiving is visibility only: nothing about the session's threads,
    /// surfaces or queued continuations changes, and the next turn on the
    /// session clears it.
    pub archived_at: Option<DateTime<Utc>>,
    /// The permission preset the session runs under, kept when it is first
    /// resolved from its scope's default and when the person switches it.
    /// `None` until then.
    pub permission_preset: Option<swage_protocol::client::permission::PermissionPreset>,
    /// Whether what the session's agent would change waits for the person's
    /// yes. Kept with the preset, and says nothing while there is none.
    pub ask_before_changes: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Session {
    /// How the session runs, once its preset has been settled.
    pub fn permission_choice(
        &self,
    ) -> Option<swage_protocol::client::permission::PermissionChoice> {
        self.permission_preset.map(
            |preset| swage_protocol::client::permission::PermissionChoice {
                preset,
                ask_before_changes: self.ask_before_changes,
            },
        )
    }
}

/// Dispatch authority stored with the session so each turn can resolve its
/// current grants against every ancestor and the worker's own task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionDispatchBounds {
    /// Dispatching agents and tasks, ordered from outermost to innermost.
    pub agent_ids: Vec<String>,
    pub task_definition_ids: Vec<String>,
    pub task_definition_id: Option<String>,
    /// An explicitly empty list allows no tools. None adds no tool bound.
    pub tools: Option<Vec<String>>,
}

impl SessionDispatchBounds {
    /// Inherit the full lineage and tool limit, including the new dispatcher.
    pub fn for_child(&self, dispatcher_id: &str) -> Self {
        let mut inherited = self.clone();
        inherited.agent_ids.push(dispatcher_id.to_owned());
        if let Some(task_id) = inherited.task_definition_id.take() {
            inherited.task_definition_ids.push(task_id);
        }
        inherited
    }
}

/// Runtime records written atomically when a session opens.
#[derive(Debug, Clone, Default)]
pub struct SessionRuntime {
    pub dispatch_bounds: SessionDispatchBounds,
    pub delegated_selection: Option<crate::DelegatedSelection>,
}

/// A session as the recent-sessions list reads it: the row plus the
/// activity the list orders by and previews.
#[derive(Debug, Clone)]
pub struct SessionActivity {
    pub session: Session,
    /// When the latest user or assistant message landed, or the session's
    /// creation when it has none. Tool and system messages do not count: a
    /// session is as recent as the last thing a person or the agent said.
    pub last_activity: DateTime<Utc>,
    /// The latest user or assistant message's text.
    pub latest_message: Option<String>,
    /// The first non-empty message the person sent.
    pub opening_message: Option<String>,
    pub has_interrupted_turn: bool,
    /// The newest turn across every thread in the session.
    pub latest_turn: Option<SessionTurnActivity>,
    /// The newest turn in flight: pending, processing, delegating or
    /// awaiting approval.
    pub active_turn: Option<SessionTurnActivity>,
    /// Any turn is in flight. A turn created and not yet begun counts: it
    /// is live work, as the store's one-in-flight rule treats it.
    pub has_processing_turn: bool,
}

/// The turn facts needed to describe a session's current activity.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTurnActivity {
    pub id: Uuid,
    pub state: TurnState,
}

/// Which sessions the recent-sessions listing returns.
#[derive(Debug, Clone, Default)]
pub struct SessionListing {
    /// Restrict to one scope's sessions. `None` lists every scope — the
    /// topics and the general scope alike.
    pub topic_id: Option<Uuid>,
    /// List the archived sessions instead of the live ones unless
    /// `include_archived` is set.
    pub archived: bool,
    /// Include live and archived sessions together. Used by lists whose
    /// visibility is independent of the recent list's archive view.
    pub include_archived: bool,
}

/// A persisted non-local device registration. `capabilities` are what the
/// device last advertised when it connected.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRegistration {
    pub device_id: String,
    pub label: Option<String>,
    pub kind: String,
    pub shared_token: String,
    pub workspace_root: String,
    pub workspace_roots: Vec<String>,
    pub capabilities: Vec<String>,
    pub registered_at: DateTime<Utc>,
}

/// An unredeemed channel link code, persisted until redemption or expiry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelLinkCode {
    pub code: String,
    pub integration: String,
    pub topic_id: Option<Uuid>,
    pub agent_id: Option<String>,
    pub home_target: Option<serde_json::Value>,
    pub expires_at: DateTime<Utc>,
}

/// A durable onboarding link for an external communication channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelLink {
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub topic_id: Uuid,
    pub agent_id: String,
    pub session_id: Option<Uuid>,
    pub home_target: Option<serde_json::Value>,
    pub linked_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A durable record of a resolved outbound delivery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub id: Uuid,
    /// The session that produced a delivery. Absent when a schedule never
    /// reached a session and records why it made no delivery.
    pub session_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub target: serde_json::Value,
    pub content: String,
    pub status: String,
    pub error: Option<String>,
    pub delivered_at: DateTime<Utc>,
}

/// What one destination of a schedule's run has received so far.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleDelivery {
    pub run_id: Uuid,
    /// The destination's place in the order the run sends in.
    pub position: u32,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub target: serde_json::Value,
    pub content: String,
    /// How many bytes from the start of `content` are known to have arrived.
    pub received_bytes: usize,
    pub status: RunDeliveryStatus,
    pub error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

impl ScheduleDelivery {
    /// Whether it is certain that some of the message has yet to arrive.
    pub fn is_unsent(&self) -> bool {
        matches!(
            self.status,
            RunDeliveryStatus::Waiting | RunDeliveryStatus::Failed
        )
    }
}

/// What a schedule's run is about to send, and where.
#[derive(Debug, Clone)]
pub struct NewScheduleDeliveries {
    pub run_id: Uuid,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub targets: Vec<serde_json::Value>,
    /// Positions whose destination was withdrawn from the schedule before this
    /// run finished, with the explanation shown on the run instead of sending.
    pub withdrawn: Vec<(u32, String)>,
    pub content: String,
    /// Whether `content` is what the run's work produced, which the run then
    /// keeps, and not word that it went wrong.
    pub is_output: bool,
}

/// Durable inbound channel message state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelInboundMessageState {
    Pending,
    Presented,
    Discarded,
}

/// Decision recorded for a durable inbound link command once processed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingLinkCommandOutcome {
    Linked,
    Invalid,
}

impl std::fmt::Display for PendingLinkCommandOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Linked => "linked",
            Self::Invalid => "invalid",
        })
    }
}

impl std::str::FromStr for PendingLinkCommandOutcome {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "linked" => Ok(Self::Linked),
            "invalid" => Ok(Self::Invalid),
            other => Err(format!("unknown pending link command outcome: {other}")),
        }
    }
}

/// Inbound channel link command captured atomically with the poll cursor.
/// Holds only the SHA-384 hex digest of the code, never the code itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPendingChannelLinkCommand {
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub external_id: String,
    pub code_digest: String,
}

/// Durable inbound channel link command awaiting redemption or its reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChannelLinkCommand {
    pub id: Uuid,
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub external_id: String,
    pub code_digest: Option<String>,
    pub outcome: Option<PendingLinkCommandOutcome>,
    pub sending: bool,
    pub received_at: DateTime<Utc>,
}

impl std::fmt::Display for ChannelInboundMessageState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Pending => "pending",
            Self::Presented => "presented",
            Self::Discarded => "discarded",
        })
    }
}

impl std::str::FromStr for ChannelInboundMessageState {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pending" => Ok(Self::Pending),
            "presented" => Ok(Self::Presented),
            "discarded" => Ok(Self::Discarded),
            other => Err(format!("unknown channel inbound state: {other}")),
        }
    }
}

/// One durable inbound channel message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelInboundMessage {
    pub id: Uuid,
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub external_id: String,
    pub sender: String,
    pub content: String,
    pub state: ChannelInboundMessageState,
    pub discard_reason: Option<String>,
    pub turn_id: Option<Uuid>,
    pub received_at: DateTime<Utc>,
    pub presented_at: Option<DateTime<Utc>>,
    /// Platform-reported send time (for example Telegram's `message.date`),
    /// when available.
    #[serde(default)]
    pub sent_at: Option<DateTime<Utc>>,
    /// Platform-reported message sequence ID (for example Telegram's
    /// `message_id`), when available.
    #[serde(default)]
    pub external_message_id: Option<i64>,
    /// The message this one replies to, in the same chat.
    #[serde(default)]
    pub reply_to_message_id: Option<i64>,
    /// The channel identified the quoted original as an agent question.
    /// Its conversation can disappear before the inbox drains.
    #[serde(default)]
    pub reply_to_agent_question: bool,
    /// The code of the question that the quoted original, a notice of
    /// Swage's own, asks for an answer to again.
    #[serde(default)]
    pub reply_to_question_code: Option<String>,
}

/// A pending channel origin that has messages ready to drain.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PendingChannelOrigin {
    pub integration: String,
    pub account: String,
    pub conversation: String,
}

/// Where a decision came from, including the inbox entry to consume
/// when the transport queues incoming messages.
#[derive(Debug, Clone)]
pub struct ChatAnswerSource {
    pub chat: PendingChannelOrigin,
    pub inbox_id: Option<Uuid>,
}

/// Input for inserting a durable inbound channel message.
#[derive(Debug, Clone, Default)]
pub struct NewChannelInboundMessage {
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub external_id: String,
    pub sender: String,
    pub content: String,
    pub sent_at: Option<DateTime<Utc>>,
    pub external_message_id: Option<i64>,
    pub reply_to_message_id: Option<i64>,
    /// The channel identified the quoted original as an agent question.
    /// Its conversation can disappear before the inbox drains.
    pub reply_to_agent_question: bool,
    /// The code of the question that the quoted original, a notice of
    /// Swage's own, asks for an answer to again.
    pub reply_to_question_code: Option<String>,
}

/// Whether delivery of a question to a linked chat was confirmed or left
/// uncertain (for example after a timeout, redirect or partial chunk failure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatDeliveryStatus {
    Delivered,
    Uncertain,
}

impl ChatDeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::Uncertain => "uncertain",
        }
    }

    pub fn from_column(value: &str) -> Self {
        match value {
            "uncertain" => Self::Uncertain,
            _ => Self::Delivered,
        }
    }
}

/// A recorded question delivery to a linked chat.
#[derive(Debug, Clone)]
pub struct ChatQuestionDelivery {
    pub question: ApprovalRequest,
    pub chat_code: Option<u64>,
    /// When sending this question to the chat started (preserved across
    /// multipart completion so replies sent between parts are still seen as
    /// overlapping this delivery).
    pub started_at: DateTime<Utc>,
    /// When delivery finished (or started, for an in-flight/uncertain send).
    pub sent_at: DateTime<Utc>,
    pub status: ChatDeliveryStatus,
    /// Every confirmed part in send order. Other messages in the chat can
    /// fall between the first and last parts.
    pub external_message_ids: Vec<i64>,
    /// Whether this question was answered from this linked chat.
    pub answered_here: bool,
}

/// A durable audit-trail event for operator inspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: String,
    pub session_id: Option<Uuid>,
    pub entity_kind: String,
    pub entity_id: String,
    pub event_kind: String,
    pub summary: String,
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

/// Where a page of the audit record ended: the last event's time and id,
/// so the next page resumes after that exact event even when several share
/// a timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditCursor {
    pub created_at: DateTime<Utc>,
    pub id: String,
}

/// A read of the audit record: every filter is optional and they combine,
/// the page is newest first, `before` is the cursor the previous page
/// handed back, and `limit` bounds the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEventFilter {
    /// Events filed under this session.
    pub session_id: Option<Uuid>,
    /// Events this session has any part in: filed under it, about the
    /// conversation itself or something of its own, or done elsewhere by an
    /// agent calling from it.
    pub involving_session: Option<Uuid>,
    /// Events whose metadata names this turn as theirs (`turn_id`).
    pub turn_id: Option<Uuid>,
    pub entity_kind: Option<String>,
    pub entity_id: Option<String>,
    /// Literal, case-sensitive prefix, for every location in a namespace.
    pub entity_id_prefix: Option<String>,
    pub event_kind: Option<String>,
    /// Restrict the page to these kinds, in their joint order. Empty matches all.
    pub event_kinds: Vec<&'static str>,
    pub before: Option<AuditCursor>,
    pub limit: usize,
}

impl Default for AuditEventFilter {
    fn default() -> Self {
        Self {
            session_id: None,
            involving_session: None,
            turn_id: None,
            entity_kind: None,
            entity_id: None,
            entity_id_prefix: None,
            event_kind: None,
            event_kinds: Vec::new(),
            before: None,
            limit: 100,
        }
    }
}

/// A centrally managed secret or credential reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretRecord {
    pub id: Uuid,
    pub name: String,
    pub material_kind: String,
    pub owner_kind: String,
    pub backend_kind: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub reference: String,
    pub external_reference: Option<String>,
    pub metadata: serde_json::Value,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub details: LoginDetails,
    /// How often it has been marked to wait for the person's yes. What a run
    /// was given under an earlier count ended with the mark.
    pub times_marked: u32,
    /// When it was found to have reached its end, which it does once.
    pub ended_at: Option<DateTime<Utc>>,
    /// When the value was last read to be used.
    pub last_used_at: Option<DateTime<Utc>>,
}

pub use swage_protocol::hosting::{KeptUntil, LoginDetails, LoginRequest, LoginRequestState};

/// Whether a creation is an answer, can meet a request by name, or must
/// leave every waiting question alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginAnswer {
    Requested(Uuid),
    ByName,
    Separate,
}

impl NewSecretRecord {
    pub fn would_answer(&self, request: &LoginRequest) -> bool {
        request.state == LoginRequestState::Waiting
            && request.is_served_by(
                &self.name,
                &self.material_kind,
                (&self.scope_kind, self.scope_id.as_deref()),
            )
            && self
                .details
                .agents
                .as_ref()
                .is_none_or(|agents| agents.contains(&request.agent_id))
    }
}

/// Input for recording a login an agent asks the person to store.
#[derive(Debug, Clone)]
pub struct NewLoginRequest {
    pub session_id: Uuid,
    pub turn_id: Option<Uuid>,
    pub agent_id: String,
    pub name: String,
    pub purpose: String,
    pub material_kind: String,
    pub username: Option<String>,
    pub site: Option<String>,
    /// The schedules whose run is asking.
    pub schedule_ids: Vec<Uuid>,
    /// The authorised delivery routing captured for each schedule when the
    /// request was recorded, carried across waits, edits, and restarts.
    pub schedule_routing: Vec<ResumedScheduleRouting>,
}

impl NewLoginRequest {
    /// Whether it asks for something else than `earlier`, a request under the
    /// same name. An agent that leaves out the user name has not changed it.
    pub fn puts_right(&self, earlier: &LoginRequest) -> bool {
        self.material_kind != earlier.material_kind
            || self.site != earlier.site
            || (self.username.is_some() && self.username != earlier.username)
    }
}

/// The owner of a secret whose value is an agent's: an agent gave it, or had
/// it generated and it was shown to no one. It is the only kind an agent may
/// grant to a plugin.
pub const AGENT_OWNER: &str = "agent";

/// The owner a secret of [`AGENT_OWNER`]'s has once anyone other than an
/// agent gives it a value.
pub const PERSON_OWNER: &str = "operator";

/// Who a change to a secret or a grant is recorded as made by.
#[derive(Debug, Clone, Copy)]
pub struct SecretChangeMaker<'a> {
    /// The surface the change came through.
    pub source: &'a str,
    /// The session that made it, where one did.
    pub session_id: Option<Uuid>,
    /// Whether an agent made it, which decides what it may do and whose the
    /// secret is afterwards.
    pub by_agent: bool,
}

/// What a rotation leaves a secret with.
#[derive(Debug, Clone)]
pub struct SecretRotation {
    /// The new value; the stored one is kept where there is none.
    pub value: Option<String>,
    /// Whether the value was replaced in a store of the person's own, which
    /// this store reads it from and holds none of.
    pub value_replaced_elsewhere: bool,
    pub external_reference: Option<String>,
    pub metadata: serde_json::Value,
}

/// Input for creating a new secret record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSecretRecord {
    pub id: Uuid,
    pub name: String,
    pub material_kind: String,
    pub owner_kind: String,
    pub backend_kind: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub external_reference: Option<String>,
    pub metadata: serde_json::Value,
    pub value: Option<String>,
    pub details: LoginDetails,
}

/// Attachment scope for user-supplied material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentScopeKind {
    Session,
    Topic,
}

impl std::fmt::Display for AttachmentScopeKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            AttachmentScopeKind::Session => "session",
            AttachmentScopeKind::Topic => "topic",
        };
        write!(f, "{s}")
    }
}

impl FromStr for AttachmentScopeKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "session" => Ok(AttachmentScopeKind::Session),
            "topic" => Ok(AttachmentScopeKind::Topic),
            other => Err(format!("unknown attachment scope: {other}")),
        }
    }
}

/// Stable attachment kind used by ingestion and capability gating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Document,
    Image,
}

impl std::fmt::Display for AttachmentKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            AttachmentKind::Document => "document",
            AttachmentKind::Image => "image",
        };
        write!(f, "{s}")
    }
}

impl FromStr for AttachmentKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "document" => Ok(AttachmentKind::Document),
            "image" => Ok(AttachmentKind::Image),
            other => Err(format!("unknown attachment kind: {other}")),
        }
    }
}

/// Attachment ingestion lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentStatus {
    Pending,
    Ready,
    Failed,
}

impl std::fmt::Display for AttachmentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            AttachmentStatus::Pending => "pending",
            AttachmentStatus::Ready => "ready",
            AttachmentStatus::Failed => "failed",
        };
        write!(f, "{s}")
    }
}

impl FromStr for AttachmentStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(AttachmentStatus::Pending),
            "ready" => Ok(AttachmentStatus::Ready),
            "failed" => Ok(AttachmentStatus::Failed),
            other => Err(format!("unknown attachment status: {other}")),
        }
    }
}

/// A durable attachment for session or topic context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: Uuid,
    pub scope_kind: AttachmentScopeKind,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub kind: AttachmentKind,
    pub status: AttachmentStatus,
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub byte_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewAttachment {
    pub id: Uuid,
    pub scope_kind: AttachmentScopeKind,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub kind: AttachmentKind,
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Background-job kind. Currently used for attachment ingestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobKind {
    AttachmentIngestion,
}

impl std::fmt::Display for BackgroundJobKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            BackgroundJobKind::AttachmentIngestion => "attachment_ingestion",
        };
        write!(f, "{s}")
    }
}

impl FromStr for BackgroundJobKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "attachment_ingestion" => Ok(BackgroundJobKind::AttachmentIngestion),
            other => Err(format!("unknown background job kind: {other}")),
        }
    }
}

/// Durable background-job lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobState {
    Queued,
    Running,
    Retried,
    Completed,
    Failed,
}

impl std::fmt::Display for BackgroundJobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            BackgroundJobState::Queued => "queued",
            BackgroundJobState::Running => "running",
            BackgroundJobState::Retried => "retried",
            BackgroundJobState::Completed => "completed",
            BackgroundJobState::Failed => "failed",
        };
        write!(f, "{s}")
    }
}

impl FromStr for BackgroundJobState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "queued" => Ok(BackgroundJobState::Queued),
            "running" => Ok(BackgroundJobState::Running),
            "retried" => Ok(BackgroundJobState::Retried),
            "completed" => Ok(BackgroundJobState::Completed),
            "failed" => Ok(BackgroundJobState::Failed),
            other => Err(format!("unknown background job state: {other}")),
        }
    }
}

/// A durable background job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundJob {
    pub id: Uuid,
    pub kind: BackgroundJobKind,
    pub state: BackgroundJobState,
    pub attachment_id: Option<Uuid>,
    pub payload: serde_json::Value,
    pub result: Option<serde_json::Value>,
    pub error_message: Option<String>,
    pub attempt_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct NewBackgroundJob {
    pub id: Uuid,
    pub kind: BackgroundJobKind,
    pub attachment_id: Option<Uuid>,
    pub payload: serde_json::Value,
}

/// Stable source for a managed material record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialSourceKind {
    Manual,
    AttachmentIngestion,
}

impl std::fmt::Display for MaterialSourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            MaterialSourceKind::Manual => "manual",
            MaterialSourceKind::AttachmentIngestion => "attachment_ingestion",
        };
        write!(f, "{s}")
    }
}

impl FromStr for MaterialSourceKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "manual" => Ok(MaterialSourceKind::Manual),
            "attachment_ingestion" => Ok(MaterialSourceKind::AttachmentIngestion),
            other => Err(format!("unknown material source kind: {other}")),
        }
    }
}

/// Durable lifecycle for managed materials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialStatus {
    Active,
    Archived,
}

impl std::fmt::Display for MaterialStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            MaterialStatus::Active => "active",
            MaterialStatus::Archived => "archived",
        };
        write!(f, "{s}")
    }
}

impl FromStr for MaterialStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(MaterialStatus::Active),
            "archived" => Ok(MaterialStatus::Archived),
            other => Err(format!("unknown material status: {other}")),
        }
    }
}

/// Canonical managed material derived from manual authoring or attachment ingestion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Material {
    pub id: Uuid,
    pub scope_kind: AttachmentScopeKind,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub source_kind: MaterialSourceKind,
    pub source_attachment_id: Option<Uuid>,
    pub status: MaterialStatus,
    pub title: String,
    pub relative_path: String,
    pub mime_type: String,
    pub content_text: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}

/// A material as a list of what is attached names it: which it is and what
/// it is called, without its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterialTitle {
    pub id: Uuid,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct NewMaterial {
    pub id: Uuid,
    pub scope_kind: AttachmentScopeKind,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub source_kind: MaterialSourceKind,
    pub source_attachment_id: Option<Uuid>,
    pub title: String,
    pub relative_path: String,
    pub mime_type: String,
    pub content_text: String,
}

/// Where a source observation came from: a URL, a local file, or both
/// (a local capture of remote content records both).
///
/// At least one of the two is always present — the schema enforces it, and
/// `NewSourceObservation` construction should too.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationOrigin {
    pub url: Option<String>,
    pub local_path: Option<String>,
}

/// One immutable capture of an external source in a topic's knowledge base.
///
/// Observations are the knowledge base's unit of storage and are never
/// mutated or deleted: a fresh capture of the same origin is a new row, and
/// curation reorganises through separate append-only assertions. The raw
/// body lives as a content-addressed file under the topic data root
/// (addressed by `body_sha256`); this row holds metadata only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceObservation {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub origin: ObservationOrigin,
    pub retrieved_at: DateTime<Utc>,
    /// Lowercase hex SHA-256 of the raw body — the body file's address.
    pub body_sha256: String,
    pub body_bytes: u64,
    pub media_type: String,
    /// Scope that created this observation, when it was first recorded.
    /// Every scoped capture is represented separately by `SourceCapture`.
    pub capture_scope: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Input for recording a new source observation.
#[derive(Debug, Clone)]
pub struct NewSourceObservation {
    pub topic_id: Uuid,
    pub origin: ObservationOrigin,
    pub retrieved_at: DateTime<Utc>,
    pub body_sha256: String,
    pub body_bytes: u64,
    pub media_type: String,
    /// Stable identity for the unit of work making this capture (a
    /// workflow's journalled agent call), or `None` for one-off captures.
    /// Re-recording the same origin under the same scope deduplicates to
    /// the first capture, so retried work cannot fork the evidence. Body
    /// identity still wins: a capture whose bytes match existing evidence
    /// returns that observation and records the current scope and origin as
    /// a separate capture act.
    pub capture_scope: Option<String>,
}

/// One scoped act of capturing source material, even when its body resolves
/// to an observation that already exists in the knowledge base.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceCapture {
    pub observation_id: Uuid,
    pub topic_id: Uuid,
    pub origin: ObservationOrigin,
    pub capture_scope: String,
    pub captured_at: DateTime<Utc>,
}

/// One versioned text extraction of an observation's raw body.
///
/// Versions are assigned by the store (per observation, ascending) and an
/// existing derivation is never mutated: re-extraction inserts the next
/// version, so a citation pinned to (observation, version, offsets) stays
/// valid across extractor upgrades.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionDerivation {
    pub id: Uuid,
    pub observation_id: Uuid,
    pub version: u32,
    pub extracted_text: String,
    /// What produced this text (e.g. "platform:html-to-text") — provenance
    /// for judging whether a better extraction is worth deriving, and the
    /// citability rule: text the model supplied is never citable.
    pub extractor: String,
    pub created_at: DateTime<Utc>,
}

/// The extractor label of text a model supplied rather than the platform
/// derived. Such a derivation is searchable but never citable: a citation
/// must land in text the platform produced from the retained bytes.
pub const AGENT_SUPPLIED_EXTRACTOR: &str = "agent-supplied";

impl ExtractionDerivation {
    /// Whether a quote may be located in this derivation.
    pub fn is_citable(&self) -> bool {
        self.extractor != AGENT_SUPPLIED_EXTRACTOR
    }
}

/// One full-text search hit over a topic's knowledge base.
///
/// Carries everything a citation needs: the observation, the derivation
/// version searched, and the matching passage. The offset is absent when a
/// lossy search transformation prevents the passage being located exactly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeSearchHit {
    pub citable: bool,
    pub observation_id: Uuid,
    pub derivation_version: u32,
    pub origin: ObservationOrigin,
    pub retrieved_at: DateTime<Utc>,
    /// The matching passage, exactly as it appears in the derivation text.
    pub snippet: String,
    /// Byte offset of `snippet` within the derivation's extracted text, when
    /// the search-produced passage can be located exactly.
    pub snippet_offset: Option<usize>,
}

/// An immutable citation pinned to one extraction derivation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeCitation {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub observation_id: Uuid,
    pub derivation_version: u32,
    /// Byte offset of `quoted_text` within the pinned derivation.
    pub start_offset: usize,
    pub end_offset: usize,
    pub quoted_text: String,
    pub created_at: DateTime<Utc>,
}

/// Model-supplied citation identity. Offsets are deliberately absent: the
/// store locates the exact quote in the pinned derivation.
#[derive(Debug, Clone)]
pub struct NewKnowledgeCitation {
    pub topic_id: Uuid,
    pub observation_id: Uuid,
    pub derivation_version: u32,
    pub quoted_text: String,
}

/// Immutable agent-authored orientation derived from whole observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrientationCard {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub title: String,
    pub content: String,
    pub authored_by: String,
    pub observation_ids: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewOrientationCard {
    pub topic_id: Uuid,
    pub title: String,
    pub content: String,
    pub authored_by: String,
    pub observation_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrientationCardLifecycleKind {
    Superseded,
    Retired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrientationCardLifecycle {
    pub id: Uuid,
    pub card_id: Uuid,
    pub kind: OrientationCardLifecycleKind,
    pub replacement_card_id: Option<Uuid>,
    pub actor: String,
    pub created_at: DateTime<Utc>,
}

/// The observation-level judgement recorded by a curation assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CurationAssertionKind {
    DuplicateOf,
    SupersededBy,
    Stale,
}

impl std::fmt::Display for CurationAssertionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::DuplicateOf => "duplicate-of",
            Self::SupersededBy => "superseded-by",
            Self::Stale => "stale",
        })
    }
}

impl std::str::FromStr for CurationAssertionKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "duplicate-of" => Ok(Self::DuplicateOf),
            "superseded-by" => Ok(Self::SupersededBy),
            "stale" => Ok(Self::Stale),
            other => Err(format!("unknown curation assertion kind: {other}")),
        }
    }
}

/// An immutable observation-level curation judgement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurationAssertion {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub observation_id: Uuid,
    pub kind: CurationAssertionKind,
    /// The preferred or replacement observation for relationship assertions.
    pub target_observation_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Input for appending an observation-level curation judgement.
#[derive(Debug, Clone)]
pub struct NewCurationAssertion {
    pub topic_id: Uuid,
    pub observation_id: Uuid,
    pub kind: CurationAssertionKind,
    pub target_observation_id: Option<Uuid>,
}

/// A durable agent definition — the bundle that gives a session its entire
/// character, selected at session start by agent id.
///
/// `topic_id` `None` is a global definition; a topic-scoped definition with
/// the same id shadows it within that topic. The permission overlay
/// intersects with the resolved config's grants and never expands them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDefinition {
    /// The stable agent id sessions carry (`sessions.agent_id`).
    pub id: String,
    pub topic_id: Option<Uuid>,
    pub display_name: String,
    pub description: String,
    /// The agent's own instructions, appended after operator instructions.
    pub instructions: String,
    /// Model preference, used when the session has no explicit selection.
    pub model_id: Option<String>,
    /// Optional tool-permission overlay (serialised `PermissionConfig`).
    pub tool_permissions: Option<serde_json::Value>,
    /// Skills this definition activates when they are available to the agent.
    pub skills: Vec<String>,
    /// JSON Schema enforced for every final response from this agent.
    pub output_schema: Option<serde_json::Value>,
    /// Definition-specific validation retry limit.
    pub output_max_retries: Option<u32>,
    /// The agent's work is light: a session another agent delegates to it
    /// runs on the Light work model where one is chosen and no model is
    /// named for it.
    pub light_work: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for creating or replacing an agent definition. Mutations travel as
/// recorded configuration changes, so the caller supplies whole definitions
/// rather than field patches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewAgentDefinition {
    pub id: String,
    pub topic_id: Option<Uuid>,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub model_id: Option<String>,
    pub tool_permissions: Option<serde_json::Value>,
    #[serde(default)]
    pub skills: Vec<String>,
    pub output_schema: Option<serde_json::Value>,
    pub output_max_retries: Option<u32>,
    #[serde(default)]
    pub light_work: bool,
}

/// A durable named work contract resolved when a child is dispatched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDefinition {
    pub id: String,
    pub instructions: String,
    pub model_id: Option<String>,
    pub tool_permissions: Option<serde_json::Value>,
    pub output_schema: Option<serde_json::Value>,
    pub output_max_retries: Option<u32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Whole replacement used by audited task-definition mutations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewTaskDefinition {
    pub id: String,
    pub instructions: String,
    pub model_id: Option<String>,
    pub tool_permissions: Option<serde_json::Value>,
    pub output_schema: Option<serde_json::Value>,
    pub output_max_retries: Option<u32>,
}

/// One provider call's use of its prompt cache: how much of its input a
/// cache served and wrote, and how the call fared with the cache it could
/// expect.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptCacheObservation {
    /// The call: the id of its `completion` audit event, or for a call a
    /// native harness made inside a turn, which has no such event, an id
    /// of its own.
    pub call_id: Uuid,
    pub observed_at: DateTime<Utc>,
    pub provider_id: String,
    /// Empty where an installed program told of the call and not of its
    /// model.
    pub model: String,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    /// Everything the call read, cached or not; `None` where the provider
    /// reported no usage.
    pub input_tokens: Option<u32>,
    pub cache_read_tokens: Option<u32>,
    pub cache_write_tokens: Option<u32>,
    pub cache_write_long_tokens: Option<u32>,
    /// What the model wrote, which with the counts above prices a call that
    /// has no other record. `None` where the provider did not say.
    pub output_tokens: Option<u32>,
    pub verdict: swage_protocol::hosting::PromptCacheVerdict,
    /// The part where the call's opening first differed, for `changed`.
    pub changed_at: Option<String>,
    /// How long after the cache it could read was last written or read it
    /// was sent.
    pub wait_ms: Option<u64>,
    /// The input of the earlier request it extended, which the cache could
    /// have served.
    pub expected_tokens: Option<u32>,
    /// The lifetime the cache it could read was written for, where the
    /// provider said.
    pub stated_lifetime_seconds: Option<u64>,
}

/// A session that also caused one completion. Look up these events by
/// `(session_id, event_kind)` alone. This kind always names a completion,
/// and filtering on `entity_kind` too can make SQLite scan every completion.
/// Union their `entity_id` values with direct `model_calls.event_id` values
/// before paging or summing. No other work of either session is shared.
pub const MODEL_CALL_CAUSE_EVENT: &str = "model_call_cause";

impl NewAuditEvent {
    /// Kept beside the completion in the same transaction. The first
    /// session already owns the completion and its single model_calls row.
    /// Both foreign keys cascade on deletion, so a surviving cause must
    /// take ownership before the owning session is deleted.
    #[must_use]
    pub fn model_call_cause(completion: Uuid, session: Uuid) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            session_id: Some(session),
            entity_kind: "completion".into(),
            entity_id: completion.to_string(),
            event_kind: MODEL_CALL_CAUSE_EVENT.into(),
            summary: "This conversation also caused the model call".into(),
            metadata: serde_json::json!({}),
        }
    }
}

/// A read of the model calls the record holds, newest first: those recorded
/// under any of `sessions`, or with `sessions` absent those recorded under
/// no session. `before` is the cursor the previous page handed back, and
/// `limit` bounds the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCallFilter {
    pub sessions: Option<Vec<Uuid>>,
    pub before: Option<AuditCursor>,
    pub limit: usize,
}

/// What a turn came to, once nothing more can be charged to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnCost {
    /// The sum of the charges that are known, in microcents; `None` where
    /// none is.
    pub known_microcents: Option<i64>,
    /// Whether every charge is known, so that the sum is the whole cost.
    pub complete: bool,
}

impl TurnCost {
    /// A cost known in full.
    #[must_use]
    pub fn whole(microcents: i64) -> Self {
        Self {
            known_microcents: Some(microcents),
            complete: true,
        }
    }

    #[must_use]
    pub fn total(self) -> Option<i64> {
        self.known_microcents.filter(|_| self.complete)
    }
}

/// What a list of model calls shows of one call, recorded beside the call's
/// `completion` event, which keeps what the call was sent and returned.
#[derive(Debug, Clone, PartialEq)]
pub struct NewModelCall {
    pub turn_id: Option<Uuid>,
    /// What the call was for, as whoever made it named it; absent where
    /// nobody did.
    pub purpose: Option<String>,
    pub model: String,
    pub outcome: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    /// Of the writes, those kept for the longer of the provider's two
    /// lifetimes.
    pub cache_write_long_tokens: Option<u64>,
    /// How the call fared with the prompt cache it could expect.
    pub cache_verdict: Option<swage_protocol::hosting::PromptCacheVerdict>,
    /// The cost the provider reported, in US dollars.
    pub cost_usd: Option<f64>,
    pub duration_ms: Option<u64>,
    /// Whether the call's request may have reached its endpoint. One that
    /// did not was not charged for.
    pub sent: bool,
}

/// One model call as a list shows it: what was recorded of it
/// ([`NewModelCall`]), with its `completion` event, when it ended and the
/// session it was recorded under.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCallRecord {
    /// The `completion` event's id.
    pub id: String,
    pub ended_at: DateTime<Utc>,
    pub session_id: Option<Uuid>,
    pub call: NewModelCall,
}

/// What every call a read covers came to, whichever page each is on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCallTotals {
    pub calls: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

/// A page of model calls with the totals of every call the read covers.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCallPage {
    pub calls: Vec<ModelCallRecord>,
    pub totals: ModelCallTotals,
}

/// The audit event kind recorded once for each turn that runs in a program
/// installed on the gateway's machine. Such a program sends its own
/// requests to its model, so the turn's model calls have no `completion`
/// event and are in no list of model calls; the event's metadata names the
/// program (`program`) and the provider it is configured as
/// (`provider_id`).
pub const INSTALLED_PROGRAM_TURN_EVENT: &str = "installed_program_turn";

/// The turns among some sessions' that ran in one installed program, and
/// what the program reported of the model calls it made in them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramTurnCalls {
    /// What a person knows the program by, where the turns' record says.
    pub program: Option<String>,
    /// The provider the program is configured as.
    pub provider_id: Option<String>,
    pub turns: u64,
    /// The model calls in those turns that the program reported the usage
    /// of.
    pub reported_calls: u64,
    /// What those calls read in all; absent where it reported none.
    pub input_tokens: Option<u64>,
    /// What the model wrote in the `output_turns` of the turns that hold a
    /// count of it for every call they reported; absent where none does.
    pub output_tokens: Option<u64>,
    pub output_turns: u64,
    /// Of the input, what the program reported its prompt cache served
    /// and wrote; absent where it said nothing of either.
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

/// A manually appended audit event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewAuditEvent {
    pub id: String,
    pub session_id: Option<Uuid>,
    pub entity_kind: String,
    pub entity_id: String,
    pub event_kind: String,
    pub summary: String,
    pub metadata: serde_json::Value,
}

impl NewAuditEvent {
    /// The question or the answer, without the login's value.
    pub fn login_request(request: &LoginRequest, stored_as: Option<&str>) -> Self {
        let what = match request.state {
            LoginRequestState::Waiting => "asked",
            state => state.as_str(),
        };
        Self {
            id: format!("login-request-{}", Uuid::new_v4()),
            session_id: Some(request.session_id),
            entity_kind: "login_request".into(),
            entity_id: request.id.to_string(),
            event_kind: format!("login_request_{what}"),
            summary: format!("login request {what}"),
            metadata: serde_json::json!({
                "name": request.name,
                "stored_as": stored_as,
                "purpose": request.purpose,
                "material_kind": request.material_kind,
                "site": request.site,
                "agent_id": request.agent_id,
                "turn_id": request.turn_id,
                "secret_id": request.secret_id,
            }),
        }
    }
}

/// The agent that did something, as the audit record of it names it.
///
/// The record of an act names its agent in its metadata, whichever session
/// the event is filed under, so that it is found from the agent's own
/// conversation as well as from what was acted on
/// ([`AuditEventFilter::involving_session`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActingAgent {
    pub agent_id: String,
    pub session_id: Uuid,
    pub turn_id: Option<Uuid>,
}

impl ActingAgent {
    /// Name the agent in `metadata`, an audit event's.
    pub fn name_in(&self, metadata: &mut serde_json::Value) {
        metadata["agent_id"] = self.agent_id.as_str().into();
        metadata["agent_session_id"] = self.session_id.to_string().into();
        metadata["agent_turn_id"] = serde_json::json!(self.turn_id);
    }
}

/// Name in `metadata`, an audit event's, the conversation something was done
/// to, so that the event is found from there whichever session it is filed
/// under ([`AuditEventFilter::involving_session`]).
pub fn name_acted_on(session_id: Uuid, metadata: &mut serde_json::Value) {
    metadata["acted_on_session_id"] = session_id.to_string().into();
}

/// How a turn was admitted, including retries and inbound rewrites.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundAudit {
    /// The original failed request this submission retries. Branches retain
    /// the execution id even when a copy has a different local turn id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<Uuid>,
    /// Final canonical input after `BeforeInbound` hook processing.
    pub canonical_input: String,
    /// Ordered hook names that returned `ContinueModified`.
    pub modified_by_hooks: Vec<String>,
    /// Original text for rewritten person-authored inputs, in their
    /// recorded order. An unchanged input needs no separate copy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submitted_inputs: Vec<Option<String>>,
}

/// A turn's execution isolation, recorded when its dispatcher settles:
/// sandboxed on the host, unsandboxed because the configuration switched the
/// sandbox off, or degraded for a stated reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnIsolation {
    Isolated,
    SandboxDisabled,
    Degraded { reason: String },
}

impl TurnIsolation {
    /// The stored kind column.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Isolated => "isolated",
            Self::SandboxDisabled => "sandbox_disabled",
            Self::Degraded { .. } => "degraded",
        }
    }

    /// The stored detail column: the reason for degraded isolation.
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Isolated | Self::SandboxDisabled => None,
            Self::Degraded { reason } => Some(reason),
        }
    }

    /// Rebuild from the two stored columns.
    pub fn from_columns(kind: &str, detail: Option<String>) -> Result<Self, String> {
        match (kind, detail) {
            ("isolated", _) => Ok(Self::Isolated),
            ("sandbox_disabled", _) => Ok(Self::SandboxDisabled),
            ("degraded", Some(reason)) => Ok(Self::Degraded { reason }),
            ("degraded", None) => Err(format!("turn isolation '{kind}' stored without its detail")),
            (other, _) => Err(format!("unknown turn isolation kind '{other}'")),
        }
    }
}

/// The conversation a maker's program keeps of a thread, by which the next
/// turn can go on with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramConversation {
    /// The program's own id for it.
    pub id: String,
    /// What the program was run with, which a turn going on with it must
    /// match.
    pub setup: String,
    /// The last turn the conversation holds.
    pub last_turn_id: Uuid,
    /// What was said in the thread before the conversation began, as the
    /// program was told it. The conversation itself does not hold it.
    pub said_before: String,
}

/// A single agent turn within a thread.
///
/// Turns belong to a thread (not directly to a session). Each turn captures
/// one round-trip with the LLM: the user's input, the model's response, and
/// the token counts for billing and context management.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    /// Added step failures reported while taking their site's fallback.
    pub step_failure_notices: Vec<String>,
    /// The executed turn this row was copied from, across any number of forks.
    pub branch_source_turn_id: Option<Uuid>,
    pub id: Uuid,
    /// The thread that owns this turn.
    pub thread_id: Uuid,
    /// The agent that executed this turn.
    pub agent_id: String,
    pub state: TurnState,
    /// The raw user input that started this turn, if captured.
    pub user_input: Option<String>,
    /// Recorded when an inbound hook rewrites the input or a person retries it.
    pub inbound_audit: Option<InboundAudit>,
    /// The model's final text response, once the turn completes.
    pub assistant_response: Option<String>,
    /// Prompt tokens consumed by the LLM call.
    pub input_tokens: Option<i64>,
    /// Completion tokens generated by the LLM call.
    pub output_tokens: Option<i64>,
    /// The turn's whole cost in microcents. `None` until it has settled, and
    /// where any call of the turn has no known price.
    pub cost_microcents: Option<i64>,
    /// What is known of the cost: the whole of it where that is known, and
    /// otherwise at least this. `None` where nothing is.
    pub known_cost_microcents: Option<i64>,
    /// Parsed, validated JSON from the agent's response when output schema
    /// validation succeeded. `None` when no schema is configured, or when
    /// validation failed after retry exhaustion.
    pub structured_output: Option<serde_json::Value>,
    /// References the delegating agent's turn for delegation chain tracking.
    /// `None` for direct (user-initiated) turns; `Some(parent_id)` for turns
    /// created by inter-agent delegation. Multi-hop chains (A → B → C) are
    /// traceable by following the parent references.
    pub parent_turn_id: Option<Uuid>,
    /// Prompt tokens spent by this turn's delegated children (transitively),
    /// accumulated as each child completes. A billing figure, deliberately
    /// separate from `input_tokens`: the children's tokens never occupied
    /// this turn's context window, so the context measure reads only the
    /// turn's own fields while billing sums own + delegated. `None` when no
    /// delegation has completed.
    pub delegated_input_tokens: Option<i64>,
    /// Completion tokens spent by this turn's delegated children
    /// (transitively); see `delegated_input_tokens`.
    pub delegated_output_tokens: Option<i64>,
    /// The execution boundary the turn ran inside, recorded when its
    /// dispatcher settled; `None` for a turn that never reached that point.
    pub execution_isolation: Option<TurnIsolation>,
    /// The explanation the person was shown when the turn ended without a
    /// reply; `None` for a turn that never failed with one.
    pub failure_message: Option<String>,
    /// A provider failure to show alongside its complete diagnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_failure: Option<swage_protocol::client::conversation::ProviderFailure>,
    /// How the turn was started and who continues it after a restart.
    pub attribution: TurnAttribution,
    /// A graceful shutdown interrupted this turn while it was delegating.
    pub resume_delegation: bool,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// A surface: an agent-run tab on a topic, assembled from module instances.
///
/// The database is authoritative for surface content; renderings are derived.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Surface {
    /// True when this surface was seeded without the origin scope's content.
    pub shape_only: bool,
    pub id: Uuid,
    /// The session this surface belongs to. A surface is the session's own:
    /// it opens with the session, stays with the session's record, and is
    /// shared with other sessions only by way of the library.
    pub session_id: Uuid,
    pub title: String,
    pub created_at: DateTime<Utc>,
    /// Advanced on every module mutation, so "has this surface moved?" is one
    /// column read.
    pub updated_at: DateTime<Utc>,
    /// The library entry this surface was seeded from, if any. Recorded
    /// origin, not a live link: the surface's modules are its own from birth,
    /// and neither side's later edits reach the other.
    pub library_entry_id: Option<Uuid>,
    /// Name captured when the library entry was seeded, retained if it is deleted.
    pub seeded_from_name: Option<String>,
    /// When the seeding happened, alongside `library_entry_id`.
    pub seeded_at: Option<DateTime<Utc>>,
}

/// A module instance on a surface: work product seeded from a canonical module
/// kind, legitimately divergent from the moment it is used.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfaceModule {
    pub id: Uuid,
    pub surface_id: Uuid,
    /// The canonical module kind this instance was seeded from ("document"
    /// first). Kinds are compiled-in until module authoring lands.
    pub kind: String,
    /// Ordering index within the surface: contiguous from 0, so a position
    /// is always an index into the surface's module list.
    pub position: i32,
    /// Advances by one on every change to `source`. A writer names the
    /// revision it read, and a replace lands only against that revision.
    pub revision: i64,
    /// The module's durable source, in the kind's own format (markdown for
    /// the document module).
    pub source: String,
    /// The run or turn that delivered this module, recorded as it was
    /// written; none for a module written by hand.
    pub delivery: Option<ModuleDelivery>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for creating a surface. `id` and timestamps are storage-assigned.
#[derive(Debug, Clone)]
pub struct NewSurface {
    pub session_id: Uuid,
    pub title: String,
}

/// Input for adding a module instance to a surface.
#[derive(Debug, Clone)]
pub struct NewSurfaceModule {
    pub surface_id: Uuid,
    pub kind: String,
    pub position: i32,
    pub source: String,
    pub delivery: Option<ModuleDelivery>,
}

/// The outcome of replacing a module's source against the revision the
/// writer read — the row as it now stands, either way.
#[derive(Debug, Clone)]
pub enum ModuleSourceReplacement {
    /// The source landed and the revision advanced.
    Replaced(SurfaceModule),
    /// The revision had moved on since the writer read it: nothing changed,
    /// and this is the row the writer had not seen.
    Stale(SurfaceModule),
}

/// A module removed from its surface, with the notes that hung on it. The
/// record of the removal holds it whole, which is what the module is put
/// back from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemovedSurfaceModule {
    #[serde(flatten)]
    pub module: SurfaceModule,
    pub annotations: Vec<SurfaceAnnotation>,
    /// The modules that came after it, in order. It goes back before the
    /// first of them still there, wherever that has moved since.
    pub followed_by: Vec<Uuid>,
}

/// A note hung on one of a surface's modules — the shared reference a user and
/// an agent both point at instead of describing a location to each other.
///
/// Anchoring is at module grain and only there: `module_id` names the module
/// the note is about. Nothing here addresses the surface as a whole, and nothing
/// addresses a position inside a module's content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfaceAnnotation {
    /// Resolution keeps the note in the record.
    pub resolved_at: Option<DateTime<Utc>>,
    pub id: Uuid,
    pub surface_id: Uuid,
    pub module_id: Uuid,
    /// The note's text, in whatever words its author used.
    pub body: String,
    /// Free-form labels the author attached, for sorting and filtering.
    pub tags: Vec<String>,
    /// Who left the note: an agent id, or "user" for the web surface.
    pub author: String,
    /// Who last changed what the note says, where anybody has.
    pub edited_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A surface preserved in the shared library for reuse across sessions,
/// topics and the general scope. The entry carries the surface's shape and
/// content as saved; a session that adds it gets a copy seeded from these
/// rows, and the copy is the session's own from birth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub id: Uuid,
    /// The catalogue name.
    pub name: String,
    /// What the surface does and when to use it — written when it was saved,
    /// and what an agent chooses by.
    pub description: String,
    /// Catalogue labels; an agent in a topic is shown the entries sharing
    /// one of the topic's tags first.
    pub tags: Vec<String>,
    /// The scope (topic or the general scope) the surface was saved from.
    /// Seeding into a session of this scope keeps the saved content; seeding
    /// anywhere else keeps the shape and leaves the content to the
    /// destination.
    pub origin_topic_id: Uuid,
    /// The surface the entry was saved from, when it still exists.
    pub saved_from_surface_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for leaving an annotation. `id` and timestamps are storage-assigned.
#[derive(Debug, Clone)]
pub struct NewSurfaceAnnotation {
    pub surface_id: Uuid,
    pub module_id: Uuid,
    pub body: String,
    pub tags: Vec<String>,
    pub author: String,
}

/// A module row a library entry keeps: the same shape a surface module has,
/// copied into a session's own rows when the entry is added.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryEntryModule {
    pub id: Uuid,
    pub entry_id: Uuid,
    pub kind: String,
    pub position: i32,
    /// The module's source as saved — the populated content.
    pub source: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for saving a surface to the library. The modules are copied from
/// the surface in position order at save time.
#[derive(Debug, Clone)]
pub struct NewLibraryEntry {
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub origin_topic_id: Uuid,
    pub saved_from_surface_id: Option<Uuid>,
}

/// What to change of a library entry's place in the catalogue. Each part
/// that is `Some` replaces the entry's, and a part left `None` stays as it
/// is. The entry's modules are no part of this: what was saved stays saved.
#[derive(Debug, Clone, Default)]
pub struct LibraryEntryChange {
    /// Applied to the current tags within the update transaction, removals first.
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
}

/// What came of a [`LibraryEntryChange`].
#[derive(Debug, Clone)]
pub struct LibraryEntryUpdate {
    /// The entry as it now stands.
    pub entry: LibraryEntry,
    /// False where the entry already had everything asked for: nothing was
    /// written then, and nothing recorded.
    pub changed: bool,
}

/// A module's shape and content as the library keeps it.
#[derive(Debug, Clone)]
pub struct NewLibraryEntryModule {
    pub kind: String,
    pub position: i32,
    pub source: String,
}

/// How a library entry's modules are seeded into a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySeeding {
    /// The session is in the entry's origin scope: the saved content comes
    /// with the shape.
    WithContent,
    /// The session is in another scope: the shape comes over, each module's
    /// content starts empty for the destination's own data.
    ShapeOnly,
}

/// Whether a recorded message participates in the model's rebuilt history.
/// Both kinds appear in the conversation with their recorded author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageHistory {
    Replay,
    TranscriptOnly,
}

/// What a turn's admission made of the input a drained queue recorded for it.
/// The drain records each queued input as transcript-only, because it has not
/// yet passed the checks a direct message passes before it is recorded; the
/// turn settles those rows once it has decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedInputAdmission {
    /// Every row passed: each, by id, takes the content the inbound hooks
    /// left and joins the model's history.
    Admitted(Vec<(Uuid, String)>),
    /// The input was refused before it reached the agent: the rows stay in
    /// the transcript only, attachments included, for the person to send
    /// again.
    Refused,
    /// An inbound hook vetoed the input: the rows are removed, as a vetoed
    /// direct message is never recorded.
    Discarded,
    /// The turn ended before its admission decided, as a turn cut off by a
    /// gateway that stopped does: the rows stay in the transcript only, as
    /// they were recorded, and their accounts say they were not admitted.
    Unreached,
}

/// The rows that account for a sent message, read at one instant. A turn
/// may return its input to the queue or remove it on refusal as it ends.
pub struct ThreadSnapshot {
    pub messages: Vec<Message>,
    pub turns: Vec<Turn>,
    pub queued: Vec<QueuedTurnInput>,
}

/// Transcript account of an inbound veto.
pub const INBOUND_VETO_NOTICE: &str = "Your message was refused before it reached the agent, and it was not kept in this conversation.";

/// A message an inbound veto removed from its conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VetoedMessage {
    pub id: Uuid,
    /// The id the client that sent it knows it by, where it gave one.
    pub client_id: Option<Uuid>,
}

/// What becomes of one queued message refused at admission while others
/// queued beside it go on to their turn (`refuse_queued_message`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuedMessageRefusal {
    /// The message stays in the transcript only, attachments included, as a
    /// refused direct message is kept.
    Kept,
    /// An inbound hook vetoed the message: its row is removed, as a vetoed
    /// direct message is never recorded.
    Discarded,
}

/// A message within a thread.
///
/// Messages are scoped to a thread and may optionally reference the turn that
/// produced them. `position` is monotonically increasing within the thread so
/// that the full conversation history can be reconstructed in order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<Uuid>,
    /// What a person reads in place of `content`, where Swage worded that
    /// for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_text: Option<String>,
    pub id: Uuid,
    /// The submitting client's correlation ID, preserved on branch copies.
    pub client_id: Option<Uuid>,
    /// The thread this message belongs to.
    pub thread_id: Uuid,
    /// The turn that produced this message, when known.
    ///
    /// Older rows and synthetic thread bootstrap messages may not have a turn.
    pub turn_id: Option<Uuid>,
    pub role: Role,
    /// Who authored the message: a person, the model, or the platform path
    /// (delegation, schedule, workflow, a notice) that composed it.
    pub origin: MessageOrigin,
    /// Whether the platform handed this row to the agent as material produced
    /// elsewhere — a delegated agent's result, a notice about the conversation
    /// — rather than someone addressing the agent: a typed message, a
    /// scheduled brief, a worker's prompt. Independent of `origin`, since one
    /// origin composes both briefs and deliveries, and recorded by the route
    /// that writes the row, so the history rebuild frames every delivered row
    /// for the model without guessing from role or origin.
    pub delivered: bool,
    pub history: MessageHistory,
    pub content: String,
    /// Content parts submitted beside the text, one generic JSON value per
    /// part exactly as the client wire carried it. Storage keeps them
    /// opaque; the gateway parses them against the wire contract when it
    /// projects the message and rejects a value outside it.
    pub attachments: Vec<serde_json::Value>,
    /// Monotonically increasing position within the thread.
    pub position: i32,
    /// The agent that produced or received this message.
    pub agent_id: String,
    /// Provider-assigned correlation ID for tool result messages (e.g. `call_abc123`).
    ///
    /// `None` for ordinary user/assistant messages.
    pub tool_call_id: Option<String>,
    /// Name of the tool associated with this message, for tool result messages.
    ///
    /// `None` for ordinary user/assistant messages.
    pub tool_name: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl Message {
    /// The message as a person reads it.
    pub fn for_person(mut self) -> Self {
        if let Some(text) = self.person_text.take() {
            self.content = text;
        }
        self
    }
}

/// How a row of a turn's transcript bears on the turn's ending account.
#[derive(Debug, Clone, Copy)]
pub struct TurnRow {
    /// The row is one of the model's replies.
    pub reply: bool,
    pub origin: MessageOrigin,
    pub delivered: bool,
}

/// Where a turn's ending account begins among its rows, in position order.
///
/// The account is the run of delivered platform messages that closes the
/// turn's transcript after its last reply: what an output limit, a content
/// filter, a provider's refusal or a provider's failure to finish the
/// response records. The returned index is the account's first row, and
/// equals `turn_rows.len()` where the turn has none. Other endings record
/// their cause in the turn's own fields and leave no account here: an
/// error the turn's failure_message carries, or an interruption by the
/// gateway's shutdown or by recovery at its next start.
pub fn ending_account_start<T>(turn_rows: &[T], row: impl Fn(&T) -> TurnRow) -> usize {
    let after_last_reply = turn_rows
        .iter()
        .rposition(|message| row(message).reply)
        .map_or(0, |index| index + 1);
    let notices = turn_rows[after_last_reply..]
        .iter()
        .rev()
        .take_while(|message| {
            let row = row(message);
            row.origin == MessageOrigin::Platform && row.delivered
        })
        .count();
    turn_rows.len() - notices
}

/// The call the nested call at `index` was made under: among a turn's
/// `records`, in the order a turn lists them, the latest call of its
/// parent's id started at or before it, else the earliest call of that id. A call id can recur within a turn,
/// so the parent's id alone does not say which call it was. `None` where
/// the call names no parent or no record carries the parent's id.
pub fn enclosing_call(records: &[ToolCallRecord], index: usize) -> Option<usize> {
    let call = &records[index];
    let parent = call.parent_call_id.as_deref()?;
    let candidates = || {
        records
            .iter()
            .enumerate()
            .filter(move |(other, record)| *other != index && record.call_id == parent)
    };
    // Of calls started at one instant, the one listed first: a later call
    // of the parent's id starts only after the parent's round has ended,
    // so where clocks tie, the parent is the earlier.
    candidates()
        .filter(|(_, record)| record.created_at <= call.created_at)
        .max_by(|(left, a), (right, b)| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| right.cmp(left))
        })
        .or_else(|| candidates().min_by_key(|(_, record)| record.created_at))
        .map(|(other, _)| other)
}

/// The outermost call the call at `index` was made under, following
/// [`enclosing_call`] outwards; a call made under none is its own. The walk
/// is bounded, so a persisted cycle ends where the bound stops it.
pub fn outermost_call(records: &[ToolCallRecord], index: usize) -> usize {
    let mut owner = index;
    for _ in 0..records.len() {
        let Some(parent) = enclosing_call(records, owner) else {
            break;
        };
        owner = parent;
    }
    owner
}

/// Where the call at `index` comes in its round: the positions of the calls
/// it was made under, outermost first, then its own. A nested call's
/// position counts among the calls of the call that made it, so ordering by
/// this places every call after the call that made it and before that
/// call's next sibling. The walk is bounded as [`outermost_call`]'s is.
pub fn call_order(records: &[ToolCallRecord], index: usize) -> Vec<i32> {
    let mut order = vec![records[index].position];
    let mut owner = index;
    for _ in 0..records.len() {
        let Some(parent) = enclosing_call(records, owner) else {
            break;
        };
        order.push(records[parent].position);
        owner = parent;
    }
    order.reverse();
    order
}

/// Why a turn the gateway's own stopping cut short was interrupted. Its work
/// was not ended, and can go on once the gateway runs again.
pub const TURN_SHUTDOWN_REASON: &str = "The gateway shut down while the turn was running.";

/// As [`TURN_SHUTDOWN_REASON`], where the gateway stopped without recording it.
pub const TURN_RECOVERY_REASON: &str = "The gateway stopped while the turn was running, and the turn was interrupted when it started again.";

/// How a turn that stops short of its reply ends: a person's Stop cancels
/// it; something that stops it on its own — a question nobody answered in
/// time — interrupts it, saying why; the gateway stopping interrupts it,
/// saying why, and marks a top-level turn waiting on a delegated child,
/// outside automation, to resume once the gateway starts again; an error
/// fails it, saying why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEnding {
    Completed,
    Cancelled,
    Interrupted(String),
    ShutDown(String),
    ProviderFailed {
        reason: String,
        failure: swage_protocol::client::conversation::ProviderFailure,
    },
    Failed(String),
}

impl TurnEnding {
    /// The state the turn ends in.
    pub fn state(&self) -> TurnState {
        match self {
            Self::Completed => TurnState::Completed,
            Self::Cancelled => TurnState::Cancelled,
            Self::Interrupted(_) | Self::ShutDown(_) => TurnState::Interrupted,
            Self::Failed(_) | Self::ProviderFailed { .. } => TurnState::Failed,
        }
    }

    /// Why the turn ended, where its ending says.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Completed | Self::Cancelled => None,
            Self::Interrupted(reason)
            | Self::ShutDown(reason)
            | Self::Failed(reason)
            | Self::ProviderFailed { reason, .. } => Some(reason),
        }
    }
}

/// A started call's result, as its settlement writes it: what it returned,
/// what the model is shown of it, and how it ran.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallSettlement {
    /// The call's record, as `create_tool_call` returned it.
    pub id: Uuid,
    pub result: String,
    pub model_result: String,
    pub status: String,
    pub duration_ms: i64,
    pub truncated: bool,
    pub total_bytes: Option<i64>,
    pub execution: Option<swage_protocol::client::conversation::ToolExecution>,
    pub admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
}

/// How a step's failure is told on its turn: as a notice on the reply that
/// went on without the step, or as the failure that ends the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepFailureTelling {
    Notice(String),
    TurnFailure(String),
}

/// A tool call within a turn — persisted for conversation history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admitted_as: Option<swage_protocol::client::conversation::ToolInvocation>,
    pub execution: Option<swage_protocol::client::conversation::ToolExecution>,
    pub id: Uuid,
    pub turn_id: Uuid,
    /// The agent that issued this tool call, for multi-agent query scoping.
    pub agent_id: String,
    /// Provider-assigned identifier for this individual call (e.g. Anthropic `tool_use` id).
    pub call_id: String,
    /// Name of the tool that was called.
    pub tool: String,
    /// Tool arguments serialised as a JSON string, as the call made them.
    /// History replays them with each long string value bounded.
    pub arguments: String,
    /// Raw output returned by the tool, if it has completed.
    pub result: Option<String>,
    /// Compact provider-visible replay envelope for the tool result.
    pub model_result: Option<String>,
    /// Execution outcome ("success", "error", etc.).
    pub status: Option<String>,
    /// Wall-clock execution time in milliseconds.
    pub duration_ms: Option<i64>,
    /// True when the result was cut off due to length limits.
    pub truncated: bool,
    /// Total byte count of the untruncated result, for reporting.
    pub total_bytes: Option<i64>,
    /// Provider request round that produced this tool call within the turn.
    ///
    /// Multiple calls can share a round when the model requests several tools in
    /// one response. Nested calls may be recorded before their parent call is
    /// persisted and can inherit the parent round during replay reconstruction.
    #[serde(default)]
    pub provider_round: i32,
    /// Ordering index within the parent turn.
    pub position: i32,
    pub created_at: DateTime<Utc>,
    /// call_id of the enclosing tool call, if this is a sub-tool invocation.
    ///
    /// None for native (top-level) tool calls. Set when a tool such as
    /// python_execute dispatches further tool calls on behalf of the model.
    pub parent_call_id: Option<String>,
    /// One-line human-readable headline for the call, derived from the
    /// tool's declared display hints and the call's arguments at execution
    /// time. None when the tool declares no hint — renderers then use their
    /// generic fallback.
    #[serde(default)]
    pub display_summary: Option<String>,
}

/// Input for inserting a new tool call record.
///
/// `id` and `created_at` are assigned by the storage layer.
#[derive(Debug, Clone)]
pub struct NewToolCall {
    pub execution: Option<swage_protocol::client::conversation::ToolExecution>,
    pub turn_id: Uuid,
    /// The agent that issued this tool call.
    pub agent_id: String,
    pub call_id: String,
    pub tool: String,
    pub arguments: String,
    pub result: Option<String>,
    pub model_result: Option<String>,
    pub status: Option<String>,
    pub duration_ms: Option<i64>,
    pub truncated: bool,
    pub total_bytes: Option<i64>,
    pub provider_round: i32,
    pub position: i32,
    /// call_id of the enclosing tool call, if this is a sub-tool invocation.
    ///
    /// None for native (top-level) tool calls.
    pub parent_call_id: Option<String>,
    /// One-line display headline derived from the tool's display hints;
    /// None when the tool declares no hint.
    pub display_summary: Option<String>,
}

/// Thread lifecycle state.
///
/// Threads move through a structured state machine — see `can_transition_to`
/// for the permitted edges. Completed is a terminal state with no exits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    Idle,
    Processing,
    Completed,
    Interrupted,
    /// A branch thread a person set aside. Terminal: the thread keeps its
    /// history and lineage but takes no further turns.
    Abandoned,
}

impl ThreadState {
    /// Whether this state can transition to `target`.
    ///
    /// Permitted edges:
    ///   Idle        → Processing, Completed, Abandoned
    ///   Processing  → Idle, Completed, Interrupted
    ///   Interrupted → Idle, Abandoned
    ///   Completed   → (terminal, no exits)
    ///   Abandoned   → (terminal, no exits)
    ///
    /// A thread mid-turn cannot be abandoned: cancel the turn first, so the
    /// turn settles its own record before the thread is set aside.
    pub fn can_transition_to(&self, target: &ThreadState) -> bool {
        matches!(
            (self, target),
            (ThreadState::Idle, ThreadState::Processing)
                | (ThreadState::Idle, ThreadState::Completed)
                | (ThreadState::Idle, ThreadState::Abandoned)
                | (ThreadState::Processing, ThreadState::Idle)
                | (ThreadState::Processing, ThreadState::Completed)
                | (ThreadState::Processing, ThreadState::Interrupted)
                | (ThreadState::Interrupted, ThreadState::Idle)
                | (ThreadState::Interrupted, ThreadState::Abandoned)
        )
    }
}

impl std::fmt::Display for ThreadState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ThreadState::Idle => "idle",
            ThreadState::Processing => "processing",
            ThreadState::Completed => "completed",
            ThreadState::Interrupted => "interrupted",
            ThreadState::Abandoned => "abandoned",
        };
        write!(f, "{s}")
    }
}

impl FromStr for ThreadState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(ThreadState::Idle),
            "processing" => Ok(ThreadState::Processing),
            "completed" => Ok(ThreadState::Completed),
            "interrupted" => Ok(ThreadState::Interrupted),
            "abandoned" => Ok(ThreadState::Abandoned),
            other => Err(format!("unknown thread state: {other}")),
        }
    }
}

/// A thread within a session, scoped to a single agent.
///
/// A session may contain multiple threads — one per agent invocation. Threads
/// own their turns and messages; the thread's state tracks whether the agent
/// is currently active.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Thread {
    pub id: Uuid,
    /// The session this thread belongs to.
    pub session_id: Uuid,
    /// The agent that owns this thread.
    pub agent_id: String,
    pub state: ThreadState,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Branch lineage connecting a child thread to its source thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadBranch {
    pub child_thread_id: Uuid,
    pub parent_thread_id: Uuid,
    pub branched_from_message_id: Uuid,
    pub created_at: DateTime<Utc>,
}

/// What a turn's requests opened with, where the turn opened afresh, and what
/// it told the model had changed since.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOpeningRecord {
    pub turn_id: Uuid,
    /// The text ahead of the conversation and the tools sent with it, in the
    /// gateway's own form. `None` where the turn kept an earlier one.
    pub opening: Option<serde_json::Value>,
    /// Why the turn opened afresh; present with `opening`.
    pub opened_for: Option<String>,
    /// The changes the turn told, in the gateway's own form.
    pub changes: serde_json::Value,
    /// The words they were told in.
    pub told_text: Option<String>,
    /// What the turn's instructions drew on that the person can take away
    /// again: their folders by path, and their reference material by id.
    pub lent: Vec<String>,
}

/// A skill that is currently active for a session.
///
/// Skills are activated by name and persist until explicitly deactivated or
/// until the session is deleted. The `activated_at` timestamp is used to
/// reconstruct the activation order when listing active skills.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSkillRecord {
    pub session_id: Uuid,
    pub skill_name: String,
    pub activated_at: DateTime<Utc>,
}

/// A person's choice to switch a skill on or off for the install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSwitchRecord {
    pub skill_name: String,
    pub switched_on: bool,
    pub changed_at: DateTime<Utc>,
}

/// One installed revision of a plugin: the package as it was copied into the
/// install root, and whether it is the revision serving now. Revisions are
/// immutable; a reinstall records the next one and makes it active.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRevisionRecord {
    pub id: Uuid,
    pub plugin_name: String,
    pub revision: u32,
    pub version: String,
    pub description: String,
    /// The manifest as installed, so the settings surface lists what a
    /// revision provides without reading the package again.
    pub manifest: serde_json::Value,
    /// Where the package was installed from.
    pub installed_from: String,
    /// `shipped` for a package compiled into the gateway and installed by
    /// its startup; `installed` for one an operator installed.
    pub provenance: String,
    /// The revision's directory under the install root.
    pub install_dir: String,
    pub installed_at: DateTime<Utc>,
    pub active: bool,
    /// This revision was the latest when the plugin was removed.
    pub removed: bool,
}

/// Input for recording an installed revision. The caller chooses the revision
/// number (the next after the plugin's last); the store refuses a repeat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewPluginRevision {
    pub package_digest: String,
    pub plugin_name: String,
    pub revision: u32,
    pub version: String,
    pub description: String,
    pub manifest: serde_json::Value,
    pub installed_from: String,
    /// See `PluginRevisionRecord::provenance`.
    pub provenance: String,
    pub install_dir: String,
}

/// One recorded revision of the turn graph: the declaration as proposed,
/// and whether it serves, failed validation, or was replaced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnGraphRevisionRecord {
    pub revision: u32,
    pub graph: serde_json::Value,
    /// `active`, `failed` or `superseded`.
    pub activation: String,
    pub failure: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct NewTurnGraphRevision {
    pub revision: u32,
    pub graph: serde_json::Value,
    pub activation: String,
    pub failure: Option<String>,
}

/// Whether a plugin is enabled for one scope: the install (`topic_id` absent)
/// or one topic. A scope with no row defers: a topic without one takes the
/// install's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEnablementRecord {
    pub plugin_name: String,
    pub topic_id: Option<Uuid>,
    pub enabled: bool,
    pub changed_at: DateTime<Utc>,
}

/// The declared name that may hold a grant on one installed revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSecretDeclaration {
    pub plugin_name: String,
    pub revision: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSecretGrant {
    pub declaration: PluginSecretDeclaration,
    pub secret_id: Uuid,
}

pub enum PluginSecretGrantChange {
    Applied,
    StaleRevision,
    UnavailableSecret,
    /// An agent named a secret that is not an agent's.
    NotAnAgentsSecret,
}

/// The values a person saved for one of a plugin's settings sections, and
/// the plugin revision whose declaration they were checked against. The
/// values are the section's fields by name, kept as the JSON object the
/// gateway validated; the gateway reads them back against the revision
/// serving at the time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettingsRecord {
    pub plugin_name: String,
    pub section: String,
    /// Dimension name and catalogue key. Both are empty for section defaults.
    pub dimension: String,
    pub target_key: String,
    pub revision: u32,
    pub values: serde_json::Value,
    pub changed_at: DateTime<Utc>,
}

/// The labelled settings state recorded when a section is saved or removed.
pub fn plugin_settings_audit_state(
    section: &str,
    declaration: Option<&swage_protocol::client::plugin::PluginSettingsSection>,
    values: &serde_json::Value,
    revision: u32,
    target: Option<(&str, &str)>,
    origin: &str,
) -> serde_json::Value {
    let fields: serde_json::Map<_, _> = values
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| {
            let label = declaration
                .and_then(|section| section.fields.get(name))
                .map_or(name, |field| &field.label);
            (
                name.clone(),
                serde_json::json!({ "label": label, "value": value }),
            )
        })
        .collect();
    let mut state = serde_json::json!({
        "revision": revision,
        "section": section,
        "label": declaration.map_or(section, |declaration| &declaration.label),
        "values": origin,
        "fields": fields,
    });
    if let Some((dimension, key)) = target {
        state["target"] = serde_json::json!({ "dimension": dimension, "key": key });
    }
    state
}

// Wire-visible schedule types come from the protocol crate — one
// definition, stored as TEXT columns via their string forms.
use swage_protocol::client::schedule::RunDeliveryStatus;
pub use swage_protocol::client::schedule::{
    GateConfig, GateDecision, GateObservation, GateVerdict, ScheduleCreator, ScheduleRunState,
    ScheduleRunTrigger, ScheduleScript, ScheduleStatus, ScriptFollowUp, ScriptResult, ScriptRun,
    SessionPolicy, SkipReason,
};

/// Canonical schedule kinds supported by the scheduler.
///
/// Stored beside the raw expression; the pair reconstructs the wire-level
/// `ScheduleSpec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    OneShot,
    Interval,
    Cron,
}

/// What keeps a schedule's runs from starting well, once whoever it delivers
/// to has been sent word of it. Kept with the schedule so that the word is
/// sent once for each time the trouble begins, however few runs are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleTrouble {
    /// Its script fails.
    ScriptFailed,
    /// The agent it runs as was deleted.
    AgentMissing,
    /// The agent's turn failed or stopped short.
    AgentFailed,
}

impl std::fmt::Display for ScheduleTrouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ScriptFailed => "script_failed",
            Self::AgentMissing => "agent_missing",
            Self::AgentFailed => "agent_failed",
        })
    }
}

impl FromStr for ScheduleTrouble {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "script_failed" => Ok(Self::ScriptFailed),
            "agent_missing" => Ok(Self::AgentMissing),
            "agent_failed" => Ok(Self::AgentFailed),
            other => Err(format!("unknown schedule trouble: {other}")),
        }
    }
}

impl std::fmt::Display for ScheduleKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ScheduleKind::OneShot => "one_shot",
            ScheduleKind::Interval => "interval",
            ScheduleKind::Cron => "cron",
        };
        write!(f, "{s}")
    }
}

impl FromStr for ScheduleKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "one_shot" => Ok(ScheduleKind::OneShot),
            "interval" => Ok(ScheduleKind::Interval),
            "cron" => Ok(ScheduleKind::Cron),
            other => Err(format!("unknown schedule kind: {other}")),
        }
    }
}

/// A durable schedule definition.
///
/// The session policy is first-class: fresh-policy schedules carry their
/// target topic and agent, continuation-policy schedules the session they
/// keep returning to. No agent id is copied off a session at creation time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub id: Uuid,
    pub message: String,
    pub status: ScheduleStatus,
    pub kind: ScheduleKind,
    /// Original schedule expression as authored.
    pub expression: String,
    pub session_policy: SessionPolicy,
    /// Where this schedule came from — a person or an agent.
    pub creator: ScheduleCreator,
    /// Delivery routing configuration serialised as JSON.
    pub delivery_routing: serde_json::Value,
    pub gate: Option<GateConfig>,
    /// What the agent that last made or changed the schedule could use, as
    /// the gateway's `RunAccess`, which its runs are held to; `None` where a
    /// person did.
    pub limits_handed_on: Option<serde_json::Value>,
    /// What each run starts with, before the gate or the agent.
    pub script: Option<ScheduleScript>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Schedule {
    /// Advance only the occurrence still due from the version the clock read.
    pub fn advance_due(
        &mut self,
        expected_updated_at: DateTime<Utc>,
        now: DateTime<Utc>,
        next: Option<DateTime<Utc>>,
    ) -> Result<(), StorageError> {
        if self.status != ScheduleStatus::Active || self.next_run_at.is_none_or(|at| at > now) {
            return Err(StorageError::Superseded {
                entity: "schedule".into(),
            });
        }
        self.updated_at = UpdateSchedule {
            expected_updated_at: Some(expected_updated_at),
            ..Default::default()
        }
        .next_revision(self)?;
        if self.kind == ScheduleKind::OneShot {
            self.status = ScheduleStatus::Completed;
        }
        self.last_run_at = Some(now);
        self.next_run_at = next;
        Ok(())
    }
}

/// A recorded execution of a schedule.
///
/// Every due occurrence produces one of these — executed, gated out,
/// settled by its script, or skipped for overlap — so the run history is
/// the complete account of what the scheduler did and why.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub id: Uuid,
    pub schedule_id: Uuid,
    pub trigger: ScheduleRunTrigger,
    pub state: ScheduleRunState,
    /// Set when `state` is `Skipped`: what made the skip deliberate.
    pub skip_reason: Option<SkipReason>,
    pub scheduled_for: Option<DateTime<Utc>>,
    /// The session the run executed in. Absent when the run never reached
    /// one (gated out or skipped).
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    /// The gate's verdict and reasoning, when the schedule declares a gate.
    pub gate: Option<GateDecision>,
    /// The schedule's script as this run ran it, when it has one.
    pub script: Option<ScriptRun>,
    /// The schedule's instructions as authorised when this run began.
    #[serde(default)]
    pub instructions: Option<String>,
    /// The schedule's delivery routing as authorised when this run began.
    #[serde(default)]
    pub delivery_routing: Option<serde_json::Value>,
    pub output_text: Option<String>,
    /// Retrying a notice can never make the work itself successful.
    #[serde(default)]
    pub sending_notice: bool,
    /// Why delivery stopped, independent of what still has to arrive.
    #[serde(default)]
    pub delivery_interruption: Option<String>,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Lifecycle state of an approval request.
///
/// Transitions: Pending → Approved | Rejected (human decision) or Expired
/// (timeout fired). Stored as snake_case text in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    /// Waiting for a human decision.
    Pending,
    /// The human approved the request.
    Approved,
    /// The human rejected the request.
    Rejected,
    /// The timeout elapsed before a decision was made.
    Expired,
}

impl std::fmt::Display for ApprovalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ApprovalState::Pending => "pending",
            ApprovalState::Approved => "approved",
            ApprovalState::Rejected => "rejected",
            ApprovalState::Expired => "expired",
        };
        write!(f, "{s}")
    }
}

impl FromStr for ApprovalState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(ApprovalState::Pending),
            "approved" => Ok(ApprovalState::Approved),
            "rejected" => Ok(ApprovalState::Rejected),
            "expired" => Ok(ApprovalState::Expired),
            other => Err(format!("unknown approval state: {other}")),
        }
    }
}

/// What a transaction found when it took a pending session question for
/// observation or decision. Only the writer of `ExpiredNow` announces expiry.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionQuestionResult<T> {
    InTime(T),
    ExpiredNow,
    /// Already settled, absent, or owned by someone else.
    Closed,
}

pub enum SessionQuestionDecision {
    Reject {
        reason: Option<String>,
    },
    /// Allowed for the work that asked, which is no longer waiting: it uses
    /// the answer once when it is taken up again
    /// (`ApprovalStore::use_answer`), and each of `remember` beyond that.
    Allow {
        /// How far the yes reaches, kept with the question.
        scope: AnswerScope,
        alternative: Option<u32>,
        remember: Vec<swage_protocol::client::question::RememberedAnswer>,
        reason: Option<String>,
    },
    /// Allowed because a remembered answer already covers this question.
    /// Consumes the single-use slot immediately so no stray one-time grant
    /// remains, while scheduling follow-up so held work resumes.
    AllowCovered {
        scope: AnswerScope,
        reason: Option<String>,
    },
    AllowPreset {
        choice: swage_protocol::client::permission::PermissionChoice,
        remember: Option<swage_protocol::client::question::RememberedAnswer>,
        reason: Option<String>,
    },
}

/// A value an agent changed that nobody has settled: what it goes back to
/// unless the person keeps it, and what the agent made it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnsettledChange {
    /// Which value it is, in the gateway's words.
    pub value: String,
    /// Whether the save that makes the change is still under way. Such a row
    /// stands beside the one for the changes before it.
    pub being_saved: bool,
    pub was: serde_json::Value,
    pub made: serde_json::Value,
    /// The conversation the question is put in.
    pub asked_in: Uuid,
    /// The question that asks about it; `None` where none was put, or it went
    /// with its conversation.
    pub question_id: Option<Uuid>,
}

/// One write to the values nobody has settled, with what it does to the
/// questions about them
/// ([`crate::ApprovalStore::replace_unsettled_changes`]).
#[derive(Debug, Default)]
pub struct UnsettledChangesEdit {
    /// Every row there is to be.
    pub now: Vec<UnsettledChange>,
    /// A question to put, under the id the rows it asks about name.
    pub ask: Option<(Uuid, NewApprovalRequest)>,
    /// Open questions that ask about less than they did, or about something
    /// else of the same value: what each now says.
    pub reworded: Vec<(
        Uuid,
        swage_protocol::client::question::QuestionSubject,
        String,
    )>,
    /// Questions with nothing left to ask, each with its session.
    pub closed: Vec<(Uuid, Uuid)>,
    /// What the person is to be told came of a refused question, kept with it
    /// until they have been.
    pub outcome: Option<(Uuid, String)>,
}

/// A persisted question to the person — one row in the `approval_requests`
/// table.
///
/// The owner identifies what an answer resumes or changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: Uuid,
    pub owner: QuestionOwner,
    /// Resolved from the owner. Absent for a row whose parent was lost.
    pub session_id: Option<Uuid>,
    /// Agent that triggered the gate.
    pub agent_id: String,
    /// What the person is asked to allow. Its kind, the answers it offers
    /// and what a remembered answer to it covers all follow from this
    /// (`swage_protocol::client::question`).
    pub subject: QuestionSubject,
    /// The scopes an allowing answer may be given, as the question was
    /// raised with them. A decision with any other scope is refused.
    pub offered: Vec<AnswerScope>,
    /// Other subjects offered for the same work, each valid for every
    /// offered scope beyond Once. The order fixes their decision indices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternatives: Vec<QuestionSubject>,
    /// The tool whose call raised the question, where a call did.
    pub tool_name: Option<String>,
    /// That call's arguments, for display with the question.
    pub tool_arguments: Option<serde_json::Value>,
    /// The hook that asked for the review, where one did.
    pub hook_name: Option<String>,
    /// Human-readable description of what is being approved.
    pub prompt: String,
    /// Further detail the asker supplies for display with the question.
    pub context: Option<serde_json::Value>,
    pub state: ApprovalState,
    /// When the question's timer runs out, or `None` where it has none and
    /// waits until answered.
    pub timeout_at: Option<DateTime<Utc>>,
    /// What happens when the timeout fires without a decision.
    pub timeout_policy: swage_core::ApprovalTimeoutPolicy,
    /// Free-text reason provided by the approver (or by the timeout handler).
    pub decision_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Set when the request reaches a terminal state.
    pub decided_at: Option<DateTime<Utc>>,
    /// When the work used a yes that nothing was waiting on as it was given
    /// (`ApprovalStore::use_answer`).
    pub used_at: Option<DateTime<Utc>>,
    /// How far the yes to a question that belongs to its session reaches.
    pub allowed_for: Option<AnswerScope>,
    /// Which alternative was chosen, absent for the original subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alternative: Option<u32>,
    /// Where it was asked, kept where the session alone does not say it.
    pub place: Option<QuestionPlace>,
}

/// The key in [`ApprovalRequest::context`] holding the `call_id` of the tool
/// call that raised the question.
pub const TOOL_CALL_ID_KEY: &str = "tool_call_id";

/// The key in [`ApprovalRequest::context`] holding the SHA-384 digest of the
/// schedule's work (instructions, script and check) at the time the question
/// was put.
pub const SCHEDULE_WORK_KEY: &str = "schedule_work";

/// The key in [`ApprovalRequest::context`] holding the authorised delivery
/// routing of the scheduled work that raised the question, carried across
/// waits, schedule edits, restarts, and run-history pruning.
pub const SCHEDULE_ROUTING_KEY: &str = "schedule_routing";

/// Attach `call_id` to `context` under [`TOOL_CALL_ID_KEY`], preserving any
/// other fields already present.
pub fn with_tool_call_id(
    context: Option<serde_json::Value>,
    call_id: Option<&str>,
) -> Option<serde_json::Value> {
    let Some(call_id) = call_id.filter(|id| !id.is_empty()) else {
        return context;
    };
    let mut map = match context {
        Some(serde_json::Value::Object(map)) => map,
        Some(other) => {
            let mut map = serde_json::Map::new();
            map.insert("detail".into(), other);
            map
        }
        None => serde_json::Map::new(),
    };
    map.insert(
        TOOL_CALL_ID_KEY.into(),
        serde_json::Value::String(call_id.to_owned()),
    );
    Some(serde_json::Value::Object(map))
}

/// The SHA-384 digest of a schedule's stored work definition, kept on
/// questions about that schedule so an edit invalidates an earlier card's yes.
///
/// Destructures [`Schedule`] exhaustively with no `..` so any field added later
/// must be explicitly included or justified for exclusion.
pub fn schedule_work_digest(schedule: &Schedule) -> serde_json::Value {
    use sha2::{Digest, Sha384};
    let Schedule {
        // Excluded: immutable row identity and audit timestamps.
        id: _,
        created_at: _,
        updated_at: _,
        // Excluded: scheduling clock and pause/completion lifecycle state
        // (ticking `next_run_at`/`last_run_at` or pausing/completing does not
        // change what the schedule does).
        status: _,
        next_run_at: _,
        last_run_at: _,
        // Included: every field that determines what runs, when, where, as
        // whom, under what handed-on limits, and where output goes.
        // (`limits_handed_on` is only written on create/update/resume, never
        // when answering a schedule's own questions, so it stays included.)
        message,
        kind,
        expression,
        session_policy,
        creator,
        delivery_routing,
        gate,
        limits_handed_on,
        script,
    } = schedule;
    let definition = serde_json::to_vec(&(
        message,
        kind,
        expression,
        session_policy,
        creator,
        delivery_routing,
        gate,
        limits_handed_on,
        script,
    ))
    .expect("schedule definition serialises as JSON");
    serde_json::json!(Sha384::digest(definition).as_slice())
}

/// Attach `schedule_work` for `schedule` to `context` under
/// [`SCHEDULE_WORK_KEY`], preserving any other fields already present.
pub fn with_schedule_work(
    context: Option<serde_json::Value>,
    schedule: &Schedule,
) -> Option<serde_json::Value> {
    let mut map = match context {
        Some(serde_json::Value::Object(map)) => map,
        Some(other) => {
            let mut map = serde_json::Map::new();
            map.insert("detail".into(), other);
            map
        }
        None => serde_json::Map::new(),
    };
    map.insert(SCHEDULE_WORK_KEY.into(), schedule_work_digest(schedule));
    Some(serde_json::Value::Object(map))
}

/// Attach the authorised delivery routing of scheduled work to `context` under
/// [`SCHEDULE_ROUTING_KEY`], preserving any other fields already present.
pub fn with_schedule_routing(
    context: Option<serde_json::Value>,
    routing: &[ResumedScheduleRouting],
) -> Option<serde_json::Value> {
    if routing.is_empty() {
        return context;
    }
    let Ok(value) = serde_json::to_value(routing) else {
        return context;
    };
    let mut map = match context {
        Some(serde_json::Value::Object(map)) => map,
        Some(other) => {
            let mut map = serde_json::Map::new();
            map.insert("detail".into(), other);
            map
        }
        None => serde_json::Map::new(),
    };
    map.insert(SCHEDULE_ROUTING_KEY.into(), value);
    Some(serde_json::Value::Object(map))
}

/// Read the authorised schedule routing snapshot kept in
/// [`ApprovalRequest::context`], if any. Returns `None` when the question was
/// recorded without a snapshot (such as one carried from an earlier release).
pub fn schedule_routing_of_context(
    context: Option<&serde_json::Value>,
) -> Option<Vec<ResumedScheduleRouting>> {
    let value = context?.get(SCHEDULE_ROUTING_KEY)?;
    serde_json::from_value(value.clone()).ok()
}

impl ApprovalRequest {
    /// The `call_id` of the tool call that raised this question, where recorded.
    pub fn tool_call_id(&self) -> Option<&str> {
        self.context
            .as_ref()?
            .get(TOOL_CALL_ID_KEY)?
            .as_str()
            .filter(|id| !id.is_empty())
    }

    /// The duration offered before answering, including when reconsidering a
    /// refusal. A closed question no longer has a live waiter.
    pub fn once_duration(&self) -> Option<OnceDuration> {
        self.subject.once_duration(
            (self.state == ApprovalState::Pending).then_some(self.owner),
            self.place.as_ref().and_then(|place| place.turn_id),
            self.hook_name.as_deref(),
        )
    }

    /// A one-time answer reserved for the turn that takes this work up.
    /// A schedule question with no asking turn can instead be taken up by
    /// a later run, which still has to match the call.
    pub fn resumed_resource(&self) -> Option<swage_protocol::client::resource::Resource> {
        if self.allowed_for != Some(AnswerScope::Once)
            || self.once_duration() != Some(OnceDuration::ResumedTurn)
        {
            return None;
        }
        self.subject.resource()
    }

    /// Whether this question, once allowed, allows `asked` this one time for
    /// work belonging to `schedule_id`. A question raised by a call is allowed
    /// for that call as it was shown, tool and arguments, so a late yes for a
    /// folder or a site is never used up by other work in the conversation.
    /// What it said a yes opens beside is allowed for the call it was raised by.
    ///
    /// `also_opens` is what the question now to be asked would say so. A yes
    /// allows nothing where its own question left one of those out.
    pub fn allows_once(
        &self,
        asked: &QuestionSubject,
        call: Option<&(String, serde_json::Value)>,
        also_opens: &[AlsoOpens],
        schedule_id: Option<Uuid>,
        expected_change_digest: Option<&str>,
    ) -> bool {
        // Not even an identical call in another turn may spend a yes
        // reserved for the resumption. Pending questions still compare calls.
        if self.resumed_resource().is_some() {
            return false;
        }
        let question_schedule = self.place.as_ref().and_then(|place| place.schedule_id);
        if question_schedule != schedule_id {
            return false;
        }
        if swage_protocol::client::question::reviewed_change_digest(self.context.as_ref())
            != expected_change_digest
        {
            return false;
        }
        let raised_by_it = call.is_some_and(|(tool, arguments)| {
            self.tool_name.as_deref() == Some(tool)
                && self.tool_arguments.as_ref() == Some(arguments)
        });
        let told = AlsoOpens::told_in(self.context.as_ref());
        let covers = if self.subject.covers(asked) {
            if self.tool_name.is_some() {
                raised_by_it
            } else {
                raised_by_it || !self.subject.is_about_the_call()
            }
        } else {
            raised_by_it
                && (told.iter())
                    .any(|opens| QuestionSubject::for_resource(&opens.resource).covers(asked))
        };
        covers
            && also_opens
                .iter()
                .all(|needed| told.iter().any(|opens| opens.allows(needed)))
    }

    /// What a yes to this question allows, what it opens beside its subject
    /// included.
    pub fn allows(&self) -> Vec<QuestionSubject> {
        let told = AlsoOpens::told_in(self.context.as_ref());
        let mut allows = self.subject.allows();
        allows.extend((told.iter()).map(|opens| QuestionSubject::for_resource(&opens.resource)));
        allows
    }
}

/// Input for creating a new approval request.
///
/// `id`, `state` (`Pending`), and `decided_at` are assigned by the storage
/// layer — callers supply only the fields they control.
#[derive(Debug, Clone)]
pub struct NewApprovalRequest {
    pub owner: QuestionOwner,
    pub agent_id: String,
    pub subject: QuestionSubject,
    pub offered: Vec<AnswerScope>,
    /// Other subjects offered for the same work, each valid for every
    /// offered scope beyond Once. The order fixes their decision indices.
    pub alternatives: Vec<QuestionSubject>,
    pub tool_name: Option<String>,
    pub tool_arguments: Option<serde_json::Value>,
    pub hook_name: Option<String>,
    pub prompt: String,
    pub context: Option<serde_json::Value>,
    pub timeout_at: Option<DateTime<Utc>>,
    pub timeout_policy: swage_core::ApprovalTimeoutPolicy,
    /// Where it is asked, where the session alone does not say it.
    pub place: Option<QuestionPlace>,
}

/// An allowing answer as the store keeps it: what it allows, the sessions
/// it allows it in, the work among them it leaves out, and the question it
/// was given to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRememberedAnswer {
    pub id: Uuid,
    pub answer: RememberedAnswer,
    /// The question the answer was given to. Absent once that question's
    /// record has gone with its session.
    pub approval_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// Agent messages — inter-agent communication
// ---------------------------------------------------------------------------

/// A persisted inter-agent message — one row in the `agent_messages` table.
///
/// Created by the sending agent and held in the storage layer until the
/// recipient agent polls its mailbox. The `status` field tracks delivery
/// lifecycle; `correlation_id` links Result and Cancel messages back to the
/// originating Delegate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: Uuid,
    /// Topic of the send, retained so a correlated reply can use the same topic.
    pub topic_id: Option<Uuid>,
    /// UTC delivery deadline in Unix milliseconds. Only an ephemeral Notify
    /// returned directly by the router has no deadline.
    pub expires_at_ms: Option<i64>,
    /// The agent that originated this message.
    pub sender_agent_id: String,
    /// The intended recipient agent.
    pub recipient_agent_id: String,
    /// Semantic category of the message — drives routing and hook events.
    pub kind: swage_core::MessageKind,
    /// References the originating Delegate message. Required on Result and
    /// Cancel messages; None for Delegate and Notify.
    pub correlation_id: Option<Uuid>,
    /// Message-specific content as a JSON object.
    pub payload: serde_json::Value,
    /// Current delivery state (Pending → Delivered | Failed).
    pub status: swage_core::MessageStatus,
    /// Populated when `status == Failed` with a human-readable error description.
    pub failure_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Set when `status` transitions to `Delivered`.
    pub delivered_at: Option<DateTime<Utc>>,
}

/// Input for creating a new inter-agent message.
///
/// `id`, `status` (`Pending`), `failure_reason`, `created_at`, and
/// `delivered_at` are assigned by the storage layer — callers supply only
/// the fields they control.
#[derive(Debug, Clone)]
pub struct NewAgentMessage {
    /// A Result or Cancel belongs to its delegate's recorded topic, including
    /// during restart recovery. A turn sends in its session topic. A direct
    /// send without either uses the request topic, or the Global and Agent
    /// layers alone when absent. An explicit topic must agree with the owner.
    pub topic_id: Option<Uuid>,
    /// The sending agent's effective communication.message_ttl_secs in that
    /// scope. Each durable send starts its own lifetime when enqueued.
    pub lifetime_secs: u64,
    pub sender_agent_id: String,
    pub recipient_agent_id: String,
    pub kind: swage_core::MessageKind,
    /// Required for Result and Cancel; None for Delegate and Notify.
    pub correlation_id: Option<Uuid>,
    pub payload: serde_json::Value,
}

impl NewAgentMessage {
    /// Stamp the deadline from the same clock reading used for creation.
    pub fn expires_at_ms(&self, created_at: DateTime<Utc>) -> Result<i64, StorageError> {
        self.lifetime_secs
            .checked_mul(1000)
            .and_then(|ms| created_at.timestamp_millis().checked_add_unsigned(ms))
            .ok_or_else(|| {
                StorageError::ConstraintViolation(
                    "message lifetime exceeds the supported deadline".into(),
                )
            })
    }

    pub fn validate(&self) -> Result<(), StorageError> {
        match self.kind {
            swage_core::MessageKind::Result | swage_core::MessageKind::Cancel => {
                if self.correlation_id.is_none() {
                    return Err(StorageError::ConstraintViolation(format!(
                        "{} messages require correlation_id",
                        self.kind
                    )));
                }
            }
            swage_core::MessageKind::Delegate
            | swage_core::MessageKind::Notify
            | swage_core::MessageKind::Shutdown => {
                if self.correlation_id.is_some() {
                    return Err(StorageError::ConstraintViolation(format!(
                        "{} messages must not set correlation_id",
                        self.kind
                    )));
                }
            }
        }

        Ok(())
    }
}

/// Input for creating a new topic.
#[derive(Debug, Clone)]
pub struct NewTopic {
    pub name: String,
    /// Filesystem-safe identifier for the topic directory.
    pub slug: TopicSlug,
}

/// Input for attaching a workspace to a topic.
#[derive(Debug, Clone)]
pub struct NewWorkspaceAttachment {
    pub topic_id: Uuid,
    pub label: String,
    pub path: String,
    pub permissions: Vec<String>,
    pub is_trusted: bool,
}

/// Input for creating a new session.
#[derive(Debug, Clone)]
pub struct NewSession {
    pub topic_id: Uuid,
    /// The agent that owns this session.
    pub agent_id: String,
    /// What is opening the session. See [`SessionOrigin`].
    pub origin: SessionOrigin,
    /// Host-managed opaque metadata to persist with the session.
    pub metadata: Option<serde_json::Value>,
    pub active_workspace_attachment_id: Option<Uuid>,
}

/// Input for persisting or replacing an device registration.
#[derive(Debug, Clone)]
pub struct NewDeviceRegistration {
    pub device_id: String,
    pub label: Option<String>,
    pub kind: String,
    pub shared_token: String,
    pub workspace_root: String,
    pub workspace_roots: Vec<String>,
    pub capabilities: Vec<String>,
}

/// Input for creating or replacing a durable channel onboarding link.
#[derive(Debug, Clone)]
pub struct NewChannelLink {
    pub integration: String,
    pub account: String,
    pub conversation: String,
    pub topic_id: Uuid,
    pub agent_id: String,
    pub session_id: Option<Uuid>,
    pub home_target: Option<serde_json::Value>,
}

/// Input for recording a durable outbound delivery.
#[derive(Debug, Clone)]
pub struct NewDeliveryRecord {
    pub session_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub target: serde_json::Value,
    pub content: String,
    pub status: String,
    pub error: Option<String>,
}

/// Input for creating a new thread.
///
/// `id`, `state`, `created_at`, and `updated_at` are assigned by the storage layer.
#[derive(Debug, Clone)]
pub struct NewThread {
    pub session_id: Uuid,
    pub agent_id: String,
}

/// Attendance, delivery and ownership recorded when a turn starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAttribution {
    /// The originating client submission for a direct turn. Queued turns
    /// keep each submission's identity on its own input account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<Uuid>,
    /// A batch is attended if any of its inputs was attended at its source.
    pub attended: bool,
    /// The automation that started this turn owns its recovery.
    pub automation_owned: bool,
    /// Where the turn's reply is delivered, as the inputs named it; empty
    /// for a turn that delivers nowhere.
    pub delivery_targets: Vec<serde_json::Value>,
    /// What the run that handed this turn its work could use, as the
    /// gateway's `RunAccess`; `None` for a person's own turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits_handed_on: Option<serde_json::Value>,
}

impl TurnAttribution {
    pub fn from_queue(queued: &[QueuedTurnInput]) -> Self {
        Self {
            client_id: None,
            attended: queued.iter().any(|input| input.attended),
            automation_owned: queued.iter().all(|input| {
                matches!(
                    input.origin,
                    MessageOrigin::Schedule | MessageOrigin::Workflow
                )
            }),
            delivery_targets: queued
                .iter()
                .flat_map(|input| input.delivery_targets.clone())
                .collect(),
            // One turn's inputs all came under the same limits
            // (`QueuedTurnInput::shares_turn_with`).
            limits_handed_on: queued
                .first()
                .and_then(|input| input.limits_handed_on.clone()),
        }
    }
}

/// Input for creating a new turn within a thread.
///
/// `id`, `created_at`, and `completed_at` are assigned by the storage layer.
#[derive(Debug, Clone)]
pub struct NewTurn {
    pub thread_id: Uuid,
    pub agent_id: String,
    pub state: TurnState,
    /// Raw user input captured at turn creation time.
    pub user_input: Option<String>,
    /// Optional parent turn for delegation chain tracking. `None` for
    /// user-initiated turns.
    pub parent_turn_id: Option<Uuid>,
}

/// Input for creating a durable schedule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewSchedule {
    /// Chosen by the caller so the recorded configuration change and the
    /// returned wire schedule can name the entity before it is written.
    pub id: Uuid,
    pub message: String,
    pub status: ScheduleStatus,
    pub kind: ScheduleKind,
    pub expression: String,
    pub session_policy: SessionPolicy,
    pub creator: ScheduleCreator,
    pub delivery_routing: serde_json::Value,
    pub gate: Option<GateConfig>,
    /// See `Schedule::limits_handed_on`.
    pub limits_handed_on: Option<serde_json::Value>,
    /// What each run starts with, before the gate or the agent.
    pub script: Option<ScheduleScript>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
}

/// Build the configuration record from the two rows inside the write transaction.
pub type ScheduleChangeAudit = Box<dyn FnOnce(&Schedule, &Schedule) -> NewAuditEvent + Send>;

/// Find the first occurrence still ahead when the store takes the write.
pub type ScheduleResume =
    Box<dyn FnOnce(DateTime<Utc>) -> (ScheduleStatus, Option<DateTime<Utc>>) + Send>;

/// Partial update for an existing schedule.
///
/// The session policy is fixed at creation; there is deliberately no way
/// to move a schedule between sessions or agents after the fact.
#[derive(Default)]
pub struct UpdateSchedule {
    pub message: Option<String>,
    pub status: Option<ScheduleStatus>,
    pub kind: Option<ScheduleKind>,
    pub expression: Option<String>,
    pub delivery_routing: Option<serde_json::Value>,
    /// The revision used to validate this change or select this occurrence.
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub audit: Option<ScheduleChangeAudit>,
    pub resume: Option<ScheduleResume>,
    /// `Some(None)` removes the gate; `Some(Some(_))` replaces it.
    pub gate: Option<Option<GateConfig>>,
    pub limits_handed_on: Option<LimitsChange<serde_json::Value>>,
    /// `Some(None)` removes the script; `Some(Some(_))` replaces it.
    pub script: Option<Option<ScheduleScript>>,
    pub next_run_at: Option<Option<DateTime<Utc>>>,
    pub last_run_at: Option<Option<DateTime<Utc>>>,
    /// An event written with the update, and only where it is made.
    pub beside: Option<NewAuditEvent>,
}

impl UpdateSchedule {
    /// Re-arm under the same lock that protects the revision check. A time
    /// that passed while validating or waiting for the store stays missed.
    pub fn apply_resume(&mut self) {
        if let Some(resume) = self.resume.take() {
            let (status, next) = resume(Utc::now());
            self.status = Some(status);
            self.next_run_at = Some(next);
        }
    }

    /// Check the snapshot while holding the write transaction. The timestamp
    /// doubles as a revision, so advance even on a coarse or corrected clock.
    pub fn next_revision(&self, current: &Schedule) -> Result<DateTime<Utc>, StorageError> {
        if self
            .expected_updated_at
            .is_some_and(|at| at != current.updated_at)
            || matches!(&self.limits_handed_on, Some(LimitsChange::Hold { worked_out_from, .. })
                if worked_out_from != &current.limits_handed_on)
        {
            return Err(StorageError::Superseded {
                entity: "schedule".into(),
            });
        }
        let now = Utc::now();
        if now > current.updated_at {
            return Ok(now);
        }
        current
            .updated_at
            .checked_add_signed(chrono::Duration::nanoseconds(1))
            .ok_or_else(|| StorageError::QueryFailed("schedule timestamp out of range".into()))
    }
}

/// What a change to work kept for later does to the limits its runs are held
/// to. They are written with the change, in one transaction, so nothing runs
/// what one maker left under the limits of another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitsChange<T> {
    /// A person made the work their own.
    Lift,
    /// An agent changed it. The change is refused as
    /// [`StorageError::Superseded`](swage_core::StorageError::Superseded)
    /// unless the work is still held to `worked_out_from`.
    Hold { to: T, worked_out_from: Option<T> },
}

/// Input for recording a schedule run.
///
/// An executing run is created `Pending` and everything else — gate
/// decision, session, turn, output — arrives through [`ScheduleRunUpdate`]
/// as it progresses. A run known-terminal at creation (an overlap skip that
/// never runs) is created in its terminal state directly, so it falls
/// outside the one-in-flight guard rather than tripping it.
#[derive(Debug, Clone)]
pub struct NewScheduleRun {
    pub schedule_id: Uuid,
    pub trigger: ScheduleRunTrigger,
    pub state: ScheduleRunState,
    pub skip_reason: Option<SkipReason>,
    pub scheduled_for: Option<DateTime<Utc>>,
    pub instructions: Option<String>,
    pub delivery_routing: Option<serde_json::Value>,
    pub error_message: Option<String>,
}

impl NewScheduleRun {
    pub fn due(schedule_id: Uuid, now: DateTime<Utc>, busy: bool) -> Self {
        if busy {
            Self::skipped_overlap(
                schedule_id,
                ScheduleRunTrigger::Tick,
                Some(now),
                Self::OVERLAP,
            )
        } else {
            Self::pending(schedule_id, ScheduleRunTrigger::Tick, Some(now))
        }
    }

    pub const OVERLAP: &str = "a previous run of this schedule was still in flight";

    /// Record the schedule's instructions and delivery routing as authorised
    /// when this run began.
    pub fn with_authorised(
        mut self,
        instructions: String,
        delivery_routing: serde_json::Value,
    ) -> Self {
        self.instructions = Some(instructions);
        self.delivery_routing = Some(delivery_routing);
        self
    }

    /// A run about to execute: created `Pending`, to be advanced through
    /// [`ScheduleRunUpdate`] as it progresses.
    pub fn pending(
        schedule_id: Uuid,
        trigger: ScheduleRunTrigger,
        scheduled_for: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            schedule_id,
            trigger,
            state: ScheduleRunState::Pending,
            skip_reason: None,
            scheduled_for,
            instructions: None,
            delivery_routing: None,
            error_message: None,
        }
    }

    /// A run that never executes because a predecessor was still active:
    /// recorded straight into its terminal skipped state, outside the
    /// one-in-flight guard.
    pub fn skipped_overlap(
        schedule_id: Uuid,
        trigger: ScheduleRunTrigger,
        scheduled_for: Option<DateTime<Utc>>,
        error_message: impl Into<String>,
    ) -> Self {
        Self {
            schedule_id,
            trigger,
            state: ScheduleRunState::Skipped,
            skip_reason: Some(SkipReason::Overlap),
            scheduled_for,
            instructions: None,
            delivery_routing: None,
            error_message: Some(error_message.into()),
        }
    }
}

/// Progress update for a schedule run.
///
/// Fields are only ever filled in, never cleared — a run's record
/// accumulates. `started_at`/`completed_at` are stamped by the storage
/// layer from the state transition.
#[derive(Debug, Clone, Default)]
pub struct ScheduleRunUpdate {
    pub state: Option<ScheduleRunState>,
    pub skip_reason: Option<SkipReason>,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub gate: Option<GateDecision>,
    /// Replaces what the run holds of its script: a script is recorded as
    /// it starts and again as it ends.
    pub script: Option<ScriptRun>,
    pub output_text: Option<String>,
    pub delivery_interruption: Option<String>,
    /// Record why nothing was sent in the same write as the ending.
    pub no_delivery: Option<String>,
    pub error_message: Option<String>,
}

/// Input for creating a new message within a thread.
///
/// `id` and `created_at` are assigned by the storage layer.
#[derive(Debug, Clone)]
pub struct NewMessage {
    pub thread_id: Uuid,
    /// The turn that produced this message, when known.
    pub turn_id: Option<Uuid>,
    pub role: Role,
    pub origin: MessageOrigin,
    /// Handed to the agent as material rather than addressed to it; see
    /// [`Message::delivered`].
    pub delivered: bool,
    pub content: String,
    /// Content parts beside the text; empty for a text-only message.
    pub attachments: Vec<serde_json::Value>,
    /// Monotonically increasing position within the thread.
    pub position: i32,
    /// The agent that produced or received this message.
    pub agent_id: String,
}

/// Settings kept with an input through queueing, admission and recovery.
/// Authorised delivery routing captured for one schedule when its work began,
/// carried with resumed work across waits, schedule edits, restarts, and
/// run-history pruning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumedScheduleRouting {
    pub schedule_id: Uuid,
    /// `None` only when the underlying run predates routing snapshots; such
    /// work never falls back to the schedule's current destinations.
    pub delivery_routing: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueuedTurnOptions {
    /// A message that stops this turn goes first, in a turn of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupt_turn_id: Option<Uuid>,
    /// Only this turn may take the input before an ordinary queue drain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_turn_id: Option<Uuid>,
    /// See [`Message::person_text`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_text: Option<String>,
    /// A retry must reach admission as its own request, even if it had to wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<Uuid>,
    pub output_schema: Option<serde_json::Value>,
    pub compaction_focus: Option<String>,
    /// The asking turn first, then the turns that handed it the work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_turns: Vec<Uuid>,
    /// A Stop of any enclosing workflow also stops this continuation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_runs: Vec<Uuid>,
    /// Schedules whose output this continues, even after history is cleared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_schedules: Vec<Uuid>,
    /// Authorised delivery routing captured when the resumed scheduled work
    /// began.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume_schedule_routing: Vec<ResumedScheduleRouting>,
    /// The links of the question this answer or expiry continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_links: Option<Vec<crate::agent_questions::QuestionLink>>,
    /// A person's message that a call staying for their answer goes on for.
    /// See [`Self::lets_go_of`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lets_go: bool,
    /// The chats whose answers take this work up. Each waits to hear how it
    /// ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answered_from: Vec<PendingChannelOrigin>,
}

impl QueuedTurnOptions {
    /// What work goes on under when a turn that took up earlier work hands it
    /// to another: the Stops that end it and the schedules it answers.
    pub fn carried_on(sources: &[crate::turn_input_account::QueuedInputSource]) -> Self {
        let mut carried = Self::default();
        for options in sources
            .iter()
            .filter_map(|source| source.queue.as_ref()?.turn_options.as_ref())
        {
            carried.add_work(options);
        }
        carried
    }

    /// Take on the work that `other` continues as well.
    pub fn add_work(&mut self, other: &Self) {
        for (kept, added) in [
            (&mut self.resume_turns, &other.resume_turns),
            (&mut self.resume_runs, &other.resume_runs),
            (&mut self.resume_schedules, &other.resume_schedules),
        ] {
            for id in added {
                if !kept.contains(id) {
                    kept.push(*id);
                }
            }
        }
        // Even an empty list matters: this work must not acquire a
        // conversation's newly linked chats when it pauses again.
        if let Some(links) = &other.question_links {
            let kept = self.question_links.get_or_insert_default();
            for link in links {
                if !kept.contains(link) {
                    kept.push(link.clone());
                }
            }
        }
        for entry in &other.resume_schedule_routing {
            if !self.resume_schedule_routing.contains(entry) {
                self.resume_schedule_routing.push(entry.clone());
            }
        }
        for chat in &other.answered_from {
            if !self.answered_from.contains(chat) {
                self.answered_from.push(chat.clone());
            }
        }
    }

    /// What a message carries that the person sent in place of an answer.
    pub fn message_instead() -> Self {
        Self {
            lets_go: true,
            ..Self::default()
        }
    }

    /// Whether no call of `turn`, a turn of the message's own thread, stays
    /// for an answer while the message is unread. One sent to a turn is for
    /// that turn alone: the person had not seen what a later one asks. One
    /// that names none, as a chat's does, is next for whatever turn is at
    /// work.
    pub fn lets_go_of(&self, turn: Uuid) -> bool {
        self.lets_go && self.steer_turn_id.is_none_or(|target| target == turn)
    }

    /// Whether this is the continuation of the turn or workflow run `work`.
    pub fn goes_on_from(&self, work: Uuid) -> bool {
        self.resume_turns.contains(&work) || self.resume_runs.contains(&work)
    }

    pub fn continues_work(&self) -> bool {
        !(self.resume_turns.is_empty()
            && self.resume_runs.is_empty()
            && self.resume_schedules.is_empty()
            && self.resume_schedule_routing.is_empty()
            && self.question_links.is_none())
    }
}

/// A message accepted while the session's turn was running, waiting in
/// arrival order to be the next turn's input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedTurnInput {
    pub delivery_targets: Vec<serde_json::Value>,
    /// Identifies the originating client's optimistic send, when supplied.
    pub client_id: Option<Uuid>,
    /// Whether the source expects a person to review tool approvals.
    pub attended: bool,
    /// A submission that drains alone under the ID of this row.
    pub own_turn: bool,
    pub id: Uuid,
    pub session_id: Uuid,
    pub thread_id: Uuid,
    /// A model explicitly requested for this input.
    pub requested_model: Option<String>,
    pub turn_options: Option<QueuedTurnOptions>,
    /// Skills the person's message named, activated by the turn that
    /// admits it.
    #[serde(default)]
    pub skill_names: Vec<String>,
    /// Delivery order within the session's queue.
    pub seq: i64,
    pub origin: MessageOrigin,
    pub content: String,
    /// Content parts beside the text, opaque as the wire carried them.
    pub attachments: Vec<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    /// Schedule run waiting for this input's turn.
    pub schedule_run_id: Option<Uuid>,
    /// Inbox rows owned by this input, presented only when the drain claims it.
    pub channel_message_ids: Vec<Uuid>,
    /// What the run that handed on this work could use, as the gateway's
    /// `RunAccess`; `None` for a person's own.
    #[serde(default)]
    pub limits_handed_on: Option<serde_json::Value>,
}

impl QueuedTurnInput {
    /// See [`Message::person_text`].
    pub fn person_text(&self) -> Option<&str> {
        self.turn_options.as_ref()?.person_text.as_deref()
    }

    /// The ID reserved for an independently submitted API turn.
    pub fn reserved_turn_id(&self) -> Option<Uuid> {
        self.own_turn.then_some(self.id)
    }

    pub fn shares_turn_with(&self, other: &Self) -> bool {
        let batchable = |input: &Self| {
            !input.own_turn
                && input.turn_options.as_ref().is_none_or(|options| {
                    options.interrupt_turn_id.is_none()
                        && options.retry_of.is_none()
                        && options.output_schema.is_none()
                        && options.compaction_focus.is_none()
                        && !options.continues_work()
                })
        };
        // Two separate schedule runs never share a turn, nor does a schedule
        // run share a turn with an external channel message: each has its own
        // authorised recipients and must not carry another run's or chat's
        // answer there.
        let separate_schedule_work = match (self.schedule_run_id, other.schedule_run_id) {
            (Some(a), Some(b)) => a != b,
            (Some(_), None) => {
                !other.delivery_targets.is_empty() || !other.channel_message_ids.is_empty()
            }
            (None, Some(_)) => {
                !self.delivery_targets.is_empty() || !self.channel_message_ids.is_empty()
            }
            (None, None) => false,
        };
        self.thread_id == other.thread_id
            && self.requested_model == other.requested_model
            // Work handed on keeps its limits, and what a person wrote has
            // none, so the two never run as one turn.
            && self.limits_handed_on == other.limits_handed_on
            && !separate_schedule_work
            && (self.id == other.id || (batchable(self) && batchable(other)))
    }

    /// Length of the longest leading group in `queued` whose members can all
    /// share one turn pairwise.
    pub fn group_len(queued: &[Self]) -> usize {
        let mut len = 0;
        for item in queued {
            if queued[..len]
                .iter()
                .all(|prior| item.shares_turn_with(prior))
            {
                len += 1;
            } else {
                break;
            }
        }
        len
    }
}

/// What became of an API request that has no turn yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedApiRequest {
    /// It waits in its conversation's queue.
    Waiting,
    /// It was removed before it ran; `reason` says how.
    Discarded { reason: String },
}

/// Input for queueing a message behind a running turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewQueuedTurnInput {
    pub delivery_targets: Vec<serde_json::Value>,
    pub client_id: Option<Uuid>,
    pub attended: bool,
    /// An API request: see `QueuedTurnInput::own_turn`.
    pub own_turn: bool,
    pub session_id: Uuid,
    pub thread_id: Uuid,
    /// A model explicitly requested for this input.
    pub requested_model: Option<String>,
    pub turn_options: Option<QueuedTurnOptions>,
    /// Skills the person's message named, activated by the turn that
    /// admits it.
    #[serde(default)]
    pub skill_names: Vec<String>,
    pub origin: MessageOrigin,
    pub content: String,
    pub attachments: Vec<serde_json::Value>,
    /// Schedule run waiting for this input's turn.
    pub schedule_run_id: Option<Uuid>,
    /// Inbox rows owned by this input, presented only when the drain claims it.
    pub channel_message_ids: Vec<Uuid>,
    /// See `QueuedTurnInput::limits_handed_on`.
    #[serde(default)]
    pub limits_handed_on: Option<serde_json::Value>,
}

/// The queue's first consecutive group of inputs that can run together.
#[derive(Debug, Clone)]
pub struct DrainedTurnQueue {
    /// A batch is attended if any of its inputs was attended at its source.
    pub attended: bool,
    pub delivery_targets: Vec<serde_json::Value>,
    pub schedule_run_ids: Vec<Uuid>,
    pub channel_origins: Vec<PendingChannelOrigin>,
    pub turn: Turn,
    pub messages: Vec<Message>,
    /// The inputs corresponding, in order, to the recorded messages.
    pub inputs: Vec<QueuedTurnInput>,
}

/// What a cancelled admission returned to the conversation's queue.
pub struct RestoredTurnQueue {
    pub session_id: Uuid,
    pub inputs: Vec<QueuedTurnInput>,
    pub removed_messages: Vec<Uuid>,
}

/// Input for appending a new message at the end of a thread.
///
/// The storage layer assigns the next monotonic position atomically.
#[derive(Debug, Clone)]
pub struct AppendMessage {
    /// The client ID supplied with this input, if any.
    pub client_id: Option<Uuid>,
    pub thread_id: Uuid,
    /// The turn that produced this message, when known.
    pub turn_id: Option<Uuid>,
    pub role: Role,
    pub origin: MessageOrigin,
    /// Handed to the agent as material rather than addressed to it; see
    /// [`Message::delivered`].
    pub delivered: bool,
    pub content: String,
    /// Content parts beside the text; empty for a text-only message.
    pub attachments: Vec<serde_json::Value>,
    /// The agent that produced or received this message.
    pub agent_id: String,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Workflow scripts and runs
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowScriptRecord {
    pub id: Uuid,
    pub topic_id: Uuid,
    pub name: String,
    pub description: String,
    pub delivery_grant: Option<serde_json::Value>,
    pub captured_sources_grant: bool,
    /// The conversation that authored this script, when a model authored it
    /// rather than an operator. Its presence is the durable mark that the
    /// script's authority is the authoring session's and no more.
    pub authoring_session_id: Option<Uuid>,
    /// What the agent that last wrote the script could use, as the gateway's
    /// `RunAccess`, which every run of it is held to; `None` where a person
    /// did.
    pub limits_handed_on: Option<serde_json::Value>,
    /// The conversations whose agents last wrote the script, as the gateway's
    /// list of `HeldBy`. Every run of it is as free as they are at most.
    /// `None` where a person wrote it.
    pub held_by: Option<serde_json::Value>,
    /// The script a run started now runs.
    pub head: WorkflowScriptVersion,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What every run of a saved workflow is held to, as
/// [`WorkflowScriptRecord`] keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkflowScriptLimits {
    pub limits_handed_on: Option<serde_json::Value>,
    pub held_by: Option<serde_json::Value>,
}

/// What a change to a saved workflow writes. A field left out stays as it is.
#[derive(Clone, Debug)]
pub struct UpdateWorkflowScript {
    pub description: Option<String>,
    /// The script of a new version.
    pub source: Option<String>,
    pub delivery_grant: Option<serde_json::Value>,
    pub captured_sources_grant: Option<bool>,
    pub authoring_session_id: Option<Uuid>,
    pub limits: LimitsChange<WorkflowScriptLimits>,
}

impl UpdateWorkflowScript {
    /// A person's change, with nothing changed yet.
    pub const BY_A_PERSON: Self = Self {
        description: None,
        source: None,
        delivery_grant: None,
        captured_sources_grant: None,
        authoring_session_id: None,
        limits: LimitsChange::Lift,
    };
}

impl WorkflowScriptRecord {
    pub fn limits(&self) -> WorkflowScriptLimits {
        WorkflowScriptLimits {
            limits_handed_on: self.limits_handed_on.clone(),
            held_by: self.held_by.clone(),
        }
    }

    /// The delivery grant a run resolved from this script may actually use.
    ///
    /// Delivery is how a run's effects leave the machine, so a script a model
    /// wrote never carries one: were it otherwise, a model could author a
    /// script naming any delivery target and then start it, minting itself
    /// authority its own session never held. The stored column stays readable
    /// so an operator can see what was asked for; every run-start path reads
    /// the grant through here.
    pub fn effective_delivery_grant(&self) -> Option<serde_json::Value> {
        if self.authoring_session_id.is_some() {
            return None;
        }
        self.delivery_grant.clone()
    }
}

#[derive(Clone, Debug)]
pub struct NewWorkflowScript {
    pub topic_id: Uuid,
    pub name: String,
    pub description: String,
    pub source: String,
    pub delivery_grant: Option<serde_json::Value>,
    pub captured_sources_grant: bool,
    /// Set when a model authored the script; see
    /// [`WorkflowScriptRecord::effective_delivery_grant`].
    pub authoring_session_id: Option<Uuid>,
    /// See [`WorkflowScriptRecord::limits_handed_on`].
    pub limits_handed_on: Option<serde_json::Value>,
    /// See [`WorkflowScriptRecord::held_by`].
    pub held_by: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowScriptVersion {
    pub id: Uuid,
    pub script_id: Uuid,
    pub version: u32,
    pub source: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowRunWorkerPlacement {
    /// The exact directory that bounds every worker dispatched by the run.
    pub path: String,
    pub can_write: bool,
    /// The durable grant provenance used to re-authorise `path` on every
    /// worker start without widening back to the topic's other attachments.
    pub authority_path: String,
    pub authority_context_id: Uuid,
}

/// Catalogue choices captured at launch and carried through workflow replay,
/// with the turn-graph step a run serves.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WorkflowRunModels {
    /// While replaying the release journal, use the role options and
    /// answer fields available when the run began.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub predates_role_work: bool,
    /// The model each of the script's applicable roles was given, by
    /// catalogue key, or `None` for a role that names none: its work runs
    /// where the run's other unnamed work does.
    pub roles: std::collections::BTreeMap<String, Option<String>>,
    /// The vendor family of the model each role runs on, where known.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub role_families: std::collections::BTreeMap<String, String>,
    /// The scope whose catalogue the run's own model names are read in: the
    /// conversation that started the run, for a run a conversation started,
    /// and the topic's workflow catalogue for any other.
    pub catalogue_scope: Option<WorkflowCatalogueScope>,
    /// The model of the conversation that started the run, which its work
    /// that names no model runs on.
    pub inherited: Option<String>,
    /// The scope whose catalogue `inherited` is a key of, where that is not
    /// `catalogue_scope`: a delegated child's model, handed to it from
    /// another agent's configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_scope: Option<WorkflowCatalogueScope>,
    /// The model `inherited` named when the run started, so a key its
    /// catalogue later points at another model is not taken for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_model: Option<WorkflowModelIdentity>,
    /// The id of the graph step the run serves. Its workers' turns, and
    /// those of the runs it composes, run without that step, so a step never
    /// starts itself again.
    pub graph_step: Option<String>,
}

/// Which model a catalogue key names: its provider and the model id sent
/// to that provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowModelIdentity {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowCatalogueScope {
    pub topic_id: Uuid,
    pub agent_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WorkflowNotice {
    pub thread_id: Uuid,
    pub run_id: Uuid,
    pub state: String,
    /// The run was interrupted and accounted for as one that cannot resume.
    /// It has ended, though its state still reads `parked` or `interrupted`.
    pub not_resumable: bool,
    /// A notice of continuing work belongs to the cancelled turn. A later
    /// ending stands on its own.
    pub stopped_turn: Option<Uuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowRunRecord {
    /// Last journal position at which the script header applied to every turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_worker_options_through: Option<u64>,
    pub id: Uuid,
    pub topic_id: Uuid,
    /// Set on a child run started by a parent's `workflow()` call: the parent
    /// run and the journal seq of the call that started it. The pair is what
    /// makes composed-run recovery deterministic — a resumed parent finds its
    /// existing child by (parent_run_id, parent_seq) instead of starting a
    /// duplicate.
    pub parent_run_id: Option<Uuid>,
    pub parent_seq: Option<u64>,
    pub script_version_id: Option<Uuid>,
    pub script_id: Option<Uuid>,
    pub script_name: Option<String>,
    pub script_version: Option<u32>,
    /// Canonical name of the skill whose bundled workflow source this run used.
    pub carrying_skill: Option<String>,
    /// Opaque identity declared by the workflow script for grouping its runs.
    pub task: Option<String>,
    pub source: Option<String>,
    pub source_hash: String,
    pub args: serde_json::Value,
    pub models: WorkflowRunModels,
    pub budget: serde_json::Value,
    pub state: String,
    pub final_output: Option<serde_json::Value>,
    pub handover: Option<serde_json::Value>,
    /// The run's terminal account as written at its ending. Generic JSON; the
    /// contract is `swage_protocol::client::workflow::WorkflowRunTerminalAccount`.
    pub terminal_account: Option<serde_json::Value>,
    pub error_message: Option<String>,
    pub engine_version: String,
    /// The full ordered lineage of agent contexts bounding this run. Worker
    /// sessions intersect their grants with every member — re-resolved at
    /// every worker turn, so nested dispatch cannot expand authority and
    /// suspension never freezes it. Empty means operator-started.
    pub dispatch_bound_agent_ids: Vec<String>,
    /// The full ordered lineage of task permission overlays bounding this
    /// run. Worker sessions re-resolve and intersect every definition at
    /// each turn; a missing definition therefore fails closed.
    pub dispatch_bound_task_definition_ids: Vec<String>,
    /// The call-scoped tool allow-list inherited from the worker session that
    /// launched this run. This is a final narrowing overlay on every worker
    /// the run dispatches, including workers of nested child runs.
    pub workflow_call_tools: Option<Vec<String>>,
    /// Filesystem authority inherited from the session that launched this
    /// run. `None` means the run was not launched by a placed worker.
    pub inherited_worker_placement: Option<WorkflowRunWorkerPlacement>,
    /// When a parked run is due to wake. Set only while `state` is
    /// `parked`; cleared on every other state transition.
    pub wake_at: Option<DateTime<Utc>>,
    pub timer_wake_at: Option<DateTime<Utc>>,
    /// The session whose turn started this run — the conversation the run's
    /// workers are grouped beneath in the recent-sessions list. `None` for a
    /// run started by the operator API or a schedule.
    pub dispatching_session_id: Option<Uuid>,
    /// What the run's workers are held to, as the gateway's `RunAccess`:
    /// what the turn that started it could use, and what the script itself
    /// carries. `None` for a person's run of a script with none.
    pub limits_handed_on: Option<serde_json::Value>,
    /// Every gateway interruption the run lived through, oldest first.
    /// Generic JSON; the contract is
    /// `swage_protocol::client::workflow::WorkflowRunInterruption`.
    pub interruptions: Vec<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// What a boot's interruption pass found: the runs it marked interrupted
/// because they were running, and the runs it found parked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GatewayInterruptionCounts {
    pub running_interrupted: u64,
    pub parked: u64,
}

#[derive(Clone, Debug)]
pub struct NewWorkflowRun {
    pub topic_id: Uuid,
    pub parent_run_id: Option<Uuid>,
    pub parent_seq: Option<u64>,
    /// See `WorkflowRunRecord::dispatching_session_id`.
    pub dispatching_session_id: Option<Uuid>,
    pub script_version_id: Option<Uuid>,
    /// Identity carried beside inline source when the source belongs to an
    /// immutable workflow outside the authored-version tables.
    pub inline_workflow_id: Option<Uuid>,
    pub inline_workflow_name: Option<String>,
    pub inline_workflow_version: Option<u32>,
    pub carrying_skill: Option<String>,
    /// See `WorkflowRunRecord::task`.
    pub task: Option<String>,
    pub source: Option<String>,
    pub source_hash: String,
    pub args: serde_json::Value,
    pub models: WorkflowRunModels,
    pub budget: serde_json::Value,
    pub engine_version: String,
    /// See `WorkflowRunRecord::dispatch_bound_agent_ids`.
    pub dispatch_bound_agent_ids: Vec<String>,
    /// See `WorkflowRunRecord::dispatch_bound_task_definition_ids`.
    pub dispatch_bound_task_definition_ids: Vec<String>,
    /// See `WorkflowRunRecord::workflow_call_tools`.
    pub workflow_call_tools: Option<Vec<String>>,
    /// See `WorkflowRunRecord::inherited_worker_placement`.
    pub inherited_worker_placement: Option<WorkflowRunWorkerPlacement>,
    /// See `WorkflowRunRecord::limits_handed_on`.
    pub limits_handed_on: Option<serde_json::Value>,
}

/// One entry in a run's durable event queue. Events are namespaced data from
/// registered posters, never instructions. `seq` is assigned by the store,
/// dense per run;
/// `journal_entry_id` keys the row to the journal entry that posted it, so a
/// replayed post finds its existing row instead of duplicating it. A pending
/// event has `delivered_at` NULL; delivery stamps the journal seq of the
/// wake that carried it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowRunEventRecord {
    pub id: Uuid,
    pub run_id: Uuid,
    pub journal_entry_id: Uuid,
    pub seq: u64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub source_surface: String,
    pub source_agent_id: Option<String>,
    pub source_session_id: Option<Uuid>,
    pub source_turn_id: Option<Uuid>,
    pub posted_at: DateTime<Utc>,
    pub delivered_wake_seq: Option<u64>,
    pub delivered_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
pub struct NewWorkflowRunEvent {
    pub run_id: Uuid,
    pub journal_entry_id: Uuid,
    pub kind: String,
    pub payload: serde_json::Value,
    pub source_surface: String,
    pub source_agent_id: Option<String>,
    pub source_session_id: Option<Uuid>,
    pub source_turn_id: Option<Uuid>,
}

/// A participant can distinguish a closed board from an id outside it
/// without learning whether another run has that id.
#[derive(Debug, PartialEq, Eq)]
pub enum BoardRefusal {
    Closed,
    Missing,
    SendIdUsed,
    UnknownFollower(usize),
    UnavailableRecipient(String),
    InvalidTarget(&'static str),
    AlreadyAnswered,
    Unsupported(&'static str),
}

pub type BoardResult<T> = Result<T, BoardRefusal>;

/// The part of one board post that came with a worker's task.
pub struct BoardPrefix {
    pub turn_id: Uuid,
    pub shown_body: String,
    pub whole: bool,
}

/// What settles what one worker on a board may call at its next turn.
#[derive(Debug, Clone)]
pub struct BoardWorkerSettings {
    pub worker_id: Uuid,
    /// What the worker was opened with, as the opening recorded it.
    pub creation: serde_json::Value,
    /// The session its next turn continues, once one of its turns has ended.
    pub session_id: Option<Uuid>,
}

/// A script opening commits the journal result with the post.
/// Other authors have only a receipt.
#[derive(Debug)]
pub struct BoardPublication {
    pub receipt: swage_protocol::client::workflow::board::BoardReceipt,
    pub journal: Option<WorkflowJournalRecord>,
    /// The send set a parked run going again, for a script waiting to hear
    /// that a worker has been written to.
    pub wake_provisioned: bool,
}

/// One attributed send. Resolve recipients from this intent in the same
/// transaction that records the post, including any specialist work due.
#[derive(Clone, Debug)]
pub struct NewBoardPost {
    pub run_id: Uuid,
    /// Only script openings settle a journal entry with their post.
    pub journal_entry_id: Option<Uuid>,
    pub author_id: Uuid,
    pub source: swage_protocol::client::workflow::WorkflowRunEventSource,
    pub request: swage_protocol::client::workflow::board::BoardPostRequest,
}

/// A decision a running script is waiting on. One row per raise, keyed to
/// the journal entry that raised it so a replayed raise reads its own row
/// back instead of opening a second decision.
#[derive(Clone, Debug)]
pub struct WorkflowRunHoldRecord {
    pub id: Uuid,
    pub run_id: Uuid,
    pub journal_entry_id: Uuid,
    pub seq: u64,
    pub content: String,
    pub verdicts: Vec<String>,
    pub state: String,
    pub verdict: Option<String>,
    pub answer_surface: Option<String>,
    pub answer_agent_id: Option<String>,
    pub answer_session_id: Option<Uuid>,
    pub answer_turn_id: Option<Uuid>,
    /// What the answerer said beside the verdict, where they said anything.
    pub answer_note: Option<String>,
    pub raised_at: DateTime<Utc>,
    pub answered_at: Option<DateTime<Utc>>,
}

/// A question of a run's that nobody has answered yet, whichever way its
/// script asked it.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenWorkflowQuestion {
    /// The event's sequence within its run, stable even when it leaves the queue.
    pub event_seq: Option<u64>,
    /// The hold to answer, where the question is one.
    pub hold_id: Option<Uuid>,
    /// The nonce an answer repeats, where the question was posted as an event.
    pub nonce: Option<String>,
    /// The script's own name for where in its work the question arose.
    pub stage: Option<String>,
    pub content: serde_json::Value,
    /// The answers the question takes.
    pub verdicts: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct NewWorkflowRunHold {
    pub run_id: Uuid,
    pub journal_entry_id: Uuid,
    pub content: String,
    pub verdicts: Vec<String>,
}

/// An answer refused for falling outside a hold's accepted set. Rejections
/// append to the hold they were offered to; nothing about a hold is ever
/// edited away.
#[derive(Clone, Debug)]
pub struct WorkflowRunHoldRejectionRecord {
    pub id: Uuid,
    pub hold_id: Uuid,
    pub attempted_verdict: String,
    pub feedback: String,
    pub source_surface: String,
    pub source_agent_id: Option<String>,
    pub source_session_id: Option<Uuid>,
    pub source_turn_id: Option<Uuid>,
    pub rejected_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct NewWorkflowRunHoldRejection {
    pub hold_id: Uuid,
    pub attempted_verdict: String,
    pub feedback: String,
    pub source_surface: String,
    pub source_agent_id: Option<String>,
    pub source_session_id: Option<Uuid>,
    pub source_turn_id: Option<Uuid>,
}

/// An answer to a hold: the verdict, anything the answerer said beside it,
/// and who answered. The attribution is derived by the gateway from the
/// answering session — never accepted as a parameter.
#[derive(Clone, Debug)]
pub struct WorkflowRunHoldAnswer {
    pub verdict: String,
    /// What the answerer said beside the verdict. It reaches the script with
    /// the verdict and decides nothing about whether the answer is accepted.
    pub note: Option<String>,
    pub surface: String,
    pub agent_id: Option<String>,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
}

/// What settling a hold did to it and to its run. The verdict and the
/// parked run's wake are one write, so an answered hold never sits on a run
/// still parked on its distant wake time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkflowHoldSettlement {
    /// The hold was open on a resumable run and now carries this verdict.
    /// `false` means another answerer, a cancellation, or the run's own
    /// completion settled it first.
    pub settled: bool,
    /// The run was parked on this decision and is now due, so the next wake
    /// pass relaunches it.
    pub wake_provisioned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowJournalRecord {
    pub id: Uuid,
    pub run_id: Uuid,
    pub seq: u64,
    pub completed_order: Option<u64>,
    pub kind: String,
    pub status: String,
    pub args_hash: String,
    pub request: serde_json::Value,
    pub result: Option<serde_json::Value>,
    pub terminal_metadata: Option<serde_json::Value>,
    pub error_message: Option<String>,
    pub effect_kind: Option<String>,
    pub idempotency_key: Option<Uuid>,
    pub target_kind: Option<String>,
    /// What the call was dispatched with, written before any provider work.
    /// Generic JSON; the contract is enforced where the record is projected.
    pub dispatch: Option<serde_json::Value>,
    /// Every attempt the call ran, oldest first, each carrying the options
    /// its own turn resolved. A call replay re-dispatched appends rather
    /// than overwrites, so the interrupted attempt stays in the record.
    pub dispatch_attempts: Option<serde_json::Value>,
    /// Why the entry's work stopped, when that is not the work's own ending.
    pub termination: Option<serde_json::Value>,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// One provider request round inside a turn.
///
/// The row is written when the request goes out and settled when the round
/// ends, so an outstanding request (no `completed_at`) is distinguishable
/// from one that came back slowly.
#[derive(Clone, Debug)]
pub struct ProviderRoundRecord {
    pub id: Uuid,
    pub turn_id: Uuid,
    pub round: i64,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Generic JSON; the outcome contract lives in swage-protocol.
    pub outcome: serde_json::Value,
}

/// Reasoning one provider round returned, in its provider's own form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRoundReasoning {
    pub round: i64,
    pub reasoning: swage_core::NativeReasoning,
}

/// A readable passage from the model, positioned within the text emitted
/// since the last recorded round. Replay data stays in the native record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningPassage {
    pub after_bytes: usize,
    pub text: String,
}

/// The text a provider round that kept reasoning or called tools settled its
/// reply on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRoundText {
    pub round: i64,
    pub text: String,
    /// The reply text sent to views since the previous recorded round, masked
    /// as the recorded reply is. Views receive it with secrets masked.
    /// Empty when they were sent none; `None` when carried from a release
    /// that did not record delivery order.
    pub emitted_text: Option<String>,
    /// None when the provider's native record is the only source.
    pub reasoning: Option<Vec<ReasoningPassage>>,
}

/// A run's outcome and the journal changes that must become visible with it.
pub struct WorkflowRunFinalisation {
    pub expected_state: &'static str,
    pub state: &'static str,
    pub output: Option<serde_json::Value>,
    pub handover: Option<serde_json::Value>,
    pub error: Option<String>,
    pub account: serde_json::Value,
    pub cut_short: Option<WorkflowCutShortSettlement>,
    pub held_worker_closures: Vec<(NewWorkflowJournalIntent, serde_json::Value)>,
    pub journal_len: usize,
    pub journal_last_completion: u64,
    pub budget_intent: NewWorkflowJournalIntent,
    pub budget_reading: serde_json::Value,
    /// The audit events that say what ended the run: written in the same
    /// transaction as its state, account and budget reading, or not at all.
    pub audit_events: Vec<NewAuditEvent>,
}

pub struct WorkflowCutShortSettlement {
    pub error: &'static str,
    pub termination: serde_json::Value,
    pub metadata: std::collections::HashMap<Uuid, serde_json::Value>,
    /// The turns whose workers the ending cuts short, and what their provider
    /// rounds still open are recorded as having come to.
    pub turns: Vec<Uuid>,
    pub open_round_outcome: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct NewWorkflowJournalIntent {
    pub run_id: Uuid,
    pub seq: u64,
    pub kind: String,
    pub args_hash: String,
    pub request: serde_json::Value,
    pub effect_kind: Option<String>,
    pub idempotency_key: Option<Uuid>,
    pub target_kind: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- ToolCallRecord serialisation ---

    #[test]
    fn tool_call_record_serialises_full() {
        let id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let now = Utc::now();
        let record = ToolCallRecord {
            admitted_as: None,
            execution: None,
            id,
            turn_id,
            agent_id: "agent-1".to_string(),
            call_id: "toolu_01".to_string(),
            tool: "shell".to_string(),
            arguments: r#"{"command":"ls"}"#.to_string(),
            result: Some("file1\nfile2".to_string()),
            model_result: Some("compact result".to_string()),
            status: Some("success".to_string()),
            duration_ms: Some(42),
            truncated: false,
            total_bytes: Some(20),
            provider_round: 2,
            position: 0,
            created_at: now,
            parent_call_id: None,
            display_summary: None,
        };

        let json = serde_json::to_string(&record).expect("serialisation should succeed");
        let back: ToolCallRecord =
            serde_json::from_str(&json).expect("deserialisation should succeed");

        assert_eq!(back.id, id);
        assert_eq!(back.turn_id, turn_id);
        assert_eq!(back.agent_id, "agent-1");
        assert_eq!(back.call_id, "toolu_01");
        assert_eq!(back.tool, "shell");
        assert_eq!(back.arguments, r#"{"command":"ls"}"#);
        assert_eq!(back.result, Some("file1\nfile2".to_string()));
        assert_eq!(back.model_result, Some("compact result".to_string()));
        assert_eq!(back.status, Some("success".to_string()));
        assert_eq!(back.duration_ms, Some(42));
        assert!(!back.truncated);
        assert_eq!(back.total_bytes, Some(20));
        assert_eq!(back.provider_round, 2);
        assert_eq!(back.position, 0);
    }

    #[test]
    fn tool_call_record_serialises_with_none_fields() {
        let record = ToolCallRecord {
            admitted_as: None,
            execution: None,
            id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            agent_id: "agent-2".to_string(),
            call_id: "toolu_02".to_string(),
            tool: "file_read".to_string(),
            arguments: r#"{"path":"/tmp/x"}"#.to_string(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 0,
            position: 1,
            created_at: Utc::now(),
            parent_call_id: None,
            display_summary: None,
        };

        let json = serde_json::to_string(&record).expect("serialisation should succeed");
        let back: ToolCallRecord =
            serde_json::from_str(&json).expect("deserialisation should succeed");

        assert!(back.result.is_none());
        assert!(back.model_result.is_none());
        assert!(back.status.is_none());
        assert!(back.duration_ms.is_none());
        assert!(back.total_bytes.is_none());
        assert_eq!(back.provider_round, 0);
        assert_eq!(back.position, 1);
    }

    #[test]
    fn new_tool_call_is_debug_clone() {
        let original = NewToolCall {
            execution: None,
            turn_id: Uuid::new_v4(),
            agent_id: "agent-1".to_string(),
            call_id: "toolu_03".to_string(),
            tool: "shell".to_string(),
            arguments: r#"{"command":"pwd"}"#.to_string(),
            result: Some("ok".to_string()),
            model_result: Some("compact result".to_string()),
            status: Some("success".to_string()),
            duration_ms: Some(10),
            truncated: false,
            total_bytes: Some(2),
            provider_round: 1,
            position: 0,
            parent_call_id: None,
            display_summary: None,
        };
        let cloned = original.clone();
        // Debug: just ensure it formats without panic.
        let _ = format!("{cloned:?}");
        assert_eq!(original.tool, cloned.tool);
    }

    #[test]
    fn tool_call_record_carries_parent_call_id() {
        let parent_id = "toolu_parent".to_string();
        let record = ToolCallRecord {
            admitted_as: None,
            execution: None,
            id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            agent_id: "agent-1".to_string(),
            call_id: "toolu_sub".to_string(),
            tool: "shell".to_string(),
            arguments: r#"{"cmd":"ls"}"#.to_string(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 1,
            position: 0,
            created_at: Utc::now(),
            parent_call_id: Some(parent_id.clone()),
            display_summary: None,
        };

        let json = serde_json::to_string(&record).expect("serialisation should succeed");
        let back: ToolCallRecord =
            serde_json::from_str(&json).expect("deserialisation should succeed");

        assert_eq!(back.parent_call_id, Some(parent_id));
    }

    #[test]
    fn new_tool_call_carries_parent_call_id() {
        let sub = NewToolCall {
            execution: None,
            turn_id: Uuid::new_v4(),
            agent_id: "agent-1".to_string(),
            call_id: "sub_01".to_string(),
            tool: "shell".to_string(),
            arguments: r#"{}"#.to_string(),
            result: None,
            model_result: None,
            status: None,
            duration_ms: None,
            truncated: false,
            total_bytes: None,
            provider_round: 1,
            position: 0,
            parent_call_id: Some("parent_01".to_string()),
            display_summary: None,
        };
        assert_eq!(sub.parent_call_id.as_deref(), Some("parent_01"));

        // Top-level calls use None.
        let top = NewToolCall {
            parent_call_id: None,
            ..sub
        };
        assert!(top.parent_call_id.is_none());
    }

    // --- Topic slug field ---

    #[test]
    fn topic_slug_field_present_and_serialises() {
        let id = Uuid::new_v4();
        let now = Utc::now();
        let topic = Topic {
            id,
            name: "my-topic".to_string(),
            description: String::new(),
            is_general: false,
            slug: "my-topic".into(),
            tags: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        let json = serde_json::to_string(&topic).expect("serialisation should succeed");
        assert!(
            json.contains("\"slug\":\"my-topic\""),
            "slug should appear in JSON"
        );
    }

    #[test]
    fn new_topic_slug_field_present() {
        let np = NewTopic {
            name: "test".to_string(),
            slug: "test".into(),
        };
        assert_eq!(np.slug, "test");
    }

    #[test]
    fn topic_slug_rejects_values_without_ascii_alphanumerics() {
        assert!(TopicSlug::new("").is_err());
        assert!(TopicSlug::new("!!! --- ___").is_err());
        assert!(TopicSlug::new("topic/escape").is_err());
        assert!(TopicSlug::new("topic-01").is_ok());
    }

    // --- ApprovalState round-trips ---

    #[test]
    fn approval_state_pending_displays_as_pending() {
        assert_eq!(ApprovalState::Pending.to_string(), "pending");
    }

    #[test]
    fn approval_state_display_from_str_round_trip() {
        let states = [
            ApprovalState::Pending,
            ApprovalState::Approved,
            ApprovalState::Rejected,
            ApprovalState::Expired,
        ];
        for state in &states {
            let s = state.to_string();
            let parsed: ApprovalState = s.parse().expect("round-trip should succeed");
            assert_eq!(state, &parsed, "round-trip failed for {s}");
        }
    }

    #[test]
    fn approval_state_from_str_unknown_errors() {
        assert!("bogus".parse::<ApprovalState>().is_err());
    }

    #[test]
    fn turn_state_pending_displays_as_pending() {
        assert_eq!(TurnState::Pending.to_string(), "pending");
    }

    #[test]
    fn turn_state_processing_displays_as_processing() {
        assert_eq!(TurnState::Processing.to_string(), "processing");
    }

    #[test]
    fn turn_state_display_from_str_round_trip() {
        // All variants must survive a Display→FromStr round-trip.
        let states = [
            TurnState::Pending,
            TurnState::Processing,
            TurnState::Completed,
            TurnState::Failed,
            TurnState::Interrupted,
            TurnState::AwaitingApproval,
        ];
        for state in &states {
            let s = state.to_string();
            let parsed: TurnState = s.parse().expect("round-trip should succeed");
            assert_eq!(state, &parsed);
        }
    }

    #[test]
    fn turn_state_awaiting_approval_displays_as_awaiting_approval() {
        assert_eq!(TurnState::AwaitingApproval.to_string(), "awaiting_approval");
    }

    #[test]
    fn turn_state_awaiting_approval_parses_from_str() {
        let parsed: TurnState = "awaiting_approval"
            .parse()
            .expect("awaiting_approval should parse");
        assert_eq!(parsed, TurnState::AwaitingApproval);
    }

    #[test]
    fn turn_state_from_str_unknown() {
        let result = "bogus".parse::<TurnState>();
        assert!(result.is_err());
    }

    // --- ThreadState transitions ---

    #[test]
    fn thread_state_valid_transitions() {
        // Idle can go to Processing or Completed.
        assert!(ThreadState::Idle.can_transition_to(&ThreadState::Processing));
        assert!(ThreadState::Idle.can_transition_to(&ThreadState::Completed));
        // Processing can go to Idle, Completed, or Interrupted.
        assert!(ThreadState::Processing.can_transition_to(&ThreadState::Idle));
        assert!(ThreadState::Processing.can_transition_to(&ThreadState::Completed));
        assert!(ThreadState::Processing.can_transition_to(&ThreadState::Interrupted));
        // Interrupted can only go back to Idle.
        assert!(ThreadState::Interrupted.can_transition_to(&ThreadState::Idle));
    }

    #[test]
    fn thread_state_invalid_transitions() {
        // Idle cannot stay Idle or go to Interrupted.
        assert!(!ThreadState::Idle.can_transition_to(&ThreadState::Idle));
        assert!(!ThreadState::Idle.can_transition_to(&ThreadState::Interrupted));
        // Processing cannot loop to itself.
        assert!(!ThreadState::Processing.can_transition_to(&ThreadState::Processing));
        // Completed is terminal — no exits.
        assert!(!ThreadState::Completed.can_transition_to(&ThreadState::Idle));
        assert!(!ThreadState::Completed.can_transition_to(&ThreadState::Processing));
        assert!(!ThreadState::Completed.can_transition_to(&ThreadState::Interrupted));
        assert!(!ThreadState::Completed.can_transition_to(&ThreadState::Completed));
        // Interrupted cannot go to Processing or Completed directly.
        assert!(!ThreadState::Interrupted.can_transition_to(&ThreadState::Processing));
        assert!(!ThreadState::Interrupted.can_transition_to(&ThreadState::Completed));
        assert!(!ThreadState::Interrupted.can_transition_to(&ThreadState::Interrupted));
    }

    #[test]
    fn thread_state_display_from_str_round_trip() {
        let states = [
            ThreadState::Idle,
            ThreadState::Processing,
            ThreadState::Completed,
            ThreadState::Interrupted,
        ];
        for state in &states {
            let s = state.to_string();
            let parsed: ThreadState = s.parse().expect("round-trip should succeed");
            assert_eq!(state, &parsed);
        }
    }

    #[test]
    fn thread_state_from_str_unknown() {
        let result = "bogus".parse::<ThreadState>();
        assert!(result.is_err());
    }

    // --- Thread serialisation ---

    #[test]
    fn thread_serialises_and_deserialises() {
        let id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let now = Utc::now();
        let thread = Thread {
            id,
            session_id,
            agent_id: "agent-1".to_string(),
            state: ThreadState::Idle,
            created_at: now,
            updated_at: now,
        };

        let json = serde_json::to_string(&thread).expect("serialisation should succeed");
        let back: Thread = serde_json::from_str(&json).expect("deserialisation should succeed");

        assert_eq!(back.id, id);
        assert_eq!(back.session_id, session_id);
        assert_eq!(back.agent_id, "agent-1");
        assert_eq!(back.state, ThreadState::Idle);
    }

    // --- Message: thread ownership + agent_id + tool fields ---

    #[test]
    fn message_serialises_full() {
        let id = Uuid::new_v4();
        let thread_id = Uuid::new_v4();
        let now = Utc::now();
        let msg = Message {
            workflow_run_id: None,
            person_text: None,
            id,
            turn_id: Some(Uuid::new_v4()),
            agent_id: "agent-1".to_string(),
            tool_call_id: Some("call_abc123".to_string()),
            tool_name: Some("shell".to_string()),
            created_at: now,
            ..crate::fixtures::message(thread_id, Role::User, "hello", 0)
        };

        let json = serde_json::to_string(&msg).expect("serialisation should succeed");
        let back: Message = serde_json::from_str(&json).expect("deserialisation should succeed");

        assert_eq!(back.id, id);
        assert_eq!(back.thread_id, thread_id);
        assert_eq!(back.role, Role::User);
        assert_eq!(back.agent_id, "agent-1");
        assert_eq!(back.tool_call_id, Some("call_abc123".to_string()));
        assert_eq!(back.tool_name, Some("shell".to_string()));
        assert_eq!(back.position, 0);
    }

    #[test]
    fn message_tool_fields_optional() {
        // tool_call_id and tool_name may both be None for non-tool messages.
        let id = Uuid::new_v4();
        let thread_id = Uuid::new_v4();
        let now = Utc::now();
        let msg = Message {
            workflow_run_id: None,
            person_text: None,
            id,
            origin: MessageOrigin::User,
            agent_id: "agent-1".to_string(),
            created_at: now,
            ..crate::fixtures::message(thread_id, Role::Assistant, "sure", 1)
        };

        let json = serde_json::to_string(&msg).expect("serialisation should succeed");
        let back: Message = serde_json::from_str(&json).expect("deserialisation should succeed");

        assert!(back.tool_call_id.is_none());
        assert!(back.tool_name.is_none());
    }

    #[test]
    fn new_message_carries_thread_id_and_agent_id() {
        let thread_id = Uuid::new_v4();
        let nm = NewMessage {
            agent_id: "agent-x".to_string(),
            ..crate::fixtures::new_message(thread_id, Role::User, "test", 0)
        };
        assert_eq!(nm.thread_id, thread_id);
        assert_eq!(nm.agent_id, "agent-x");
    }

    #[test]
    fn new_message_is_debug_clone() {
        let original = NewMessage {
            turn_id: Some(Uuid::new_v4()),
            agent_id: "agent-y".to_string(),
            ..crate::fixtures::new_message(Uuid::new_v4(), Role::User, "hi", 0)
        };
        let cloned = original.clone();
        let _ = format!("{cloned:?}");
        assert_eq!(original.thread_id, cloned.thread_id);
        assert_eq!(original.agent_id, cloned.agent_id);
    }

    #[test]
    fn new_thread_is_debug_clone() {
        let session_id = Uuid::new_v4();
        let original = NewThread {
            session_id,
            agent_id: "agent-x".to_string(),
        };
        let cloned = original.clone();
        let _ = format!("{cloned:?}");
        assert_eq!(original.session_id, cloned.session_id);
        assert_eq!(original.agent_id, cloned.agent_id);
    }

    // --- Session agent_id ---

    #[test]
    fn session_includes_agent_id() {
        let id = Uuid::new_v4();
        let topic_id = Uuid::new_v4();
        let session = Session {
            id,
            agent_id: "my-agent".to_string(),
            ..crate::fixtures::session(topic_id)
        };

        let json = serde_json::to_string(&session).expect("serialisation should succeed");
        let back: Session = serde_json::from_str(&json).expect("deserialisation should succeed");

        assert_eq!(back.id, id);
        assert_eq!(back.agent_id, "my-agent");
    }

    #[test]
    fn new_session_includes_agent_id() {
        let ns = NewSession {
            agent_id: "config-agent".to_string(),
            ..crate::fixtures::new_session(Uuid::new_v4())
        };
        assert_eq!(ns.agent_id, "config-agent");
    }

    // --- Turn serialisation ---

    #[test]
    fn turn_serialises_with_all_fields() {
        let id = Uuid::new_v4();
        let thread_id = Uuid::new_v4();
        let now = Utc::now();
        let turn = Turn {
            id,
            thread_id,
            agent_id: "agent-1".to_string(),
            state: TurnState::Processing,
            parent_turn_id: None,
            user_input: Some("hello".to_string()),
            inbound_audit: None,
            assistant_response: Some("hi".to_string()),
            input_tokens: Some(10),
            output_tokens: Some(20),
            cost_microcents: None,
            known_cost_microcents: None,
            structured_output: None,
            created_at: now,
            completed_at: None,
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            failure_message: None,
            provider_failure: None,
            step_failure_notices: Vec::new(),
            branch_source_turn_id: None,
            attribution: TurnAttribution::default(),
            resume_delegation: false,
        };

        let json = serde_json::to_string(&turn).expect("serialisation should succeed");
        let back: Turn = serde_json::from_str(&json).expect("deserialisation should succeed");

        assert_eq!(back.id, id);
        assert_eq!(back.thread_id, thread_id);
        assert_eq!(back.agent_id, "agent-1");
        assert_eq!(back.state, TurnState::Processing);
        assert_eq!(back.user_input, Some("hello".to_string()));
        assert_eq!(back.assistant_response, Some("hi".to_string()));
        assert_eq!(back.input_tokens, Some(10));
        assert_eq!(back.output_tokens, Some(20));
        assert!(back.completed_at.is_none());
    }

    #[test]
    fn new_turn_carries_thread_and_agent() {
        let thread_id = Uuid::new_v4();
        let turn = NewTurn {
            thread_id,
            agent_id: "agent-2".to_string(),
            state: TurnState::Pending,
            user_input: None,
            parent_turn_id: None,
        };
        assert_eq!(turn.thread_id, thread_id);
        assert_eq!(turn.agent_id, "agent-2");
    }

    // --- Turn.cost_microcents ---

    #[test]
    fn turn_cost_microcents_field_is_optional() {
        let id = Uuid::new_v4();
        let thread_id = Uuid::new_v4();
        let now = Utc::now();

        let turn_with_cost = Turn {
            id,
            thread_id,
            agent_id: "agent-1".to_string(),
            state: TurnState::Completed,
            parent_turn_id: None,
            user_input: None,
            inbound_audit: None,
            assistant_response: None,
            input_tokens: Some(100),
            output_tokens: Some(50),
            cost_microcents: Some(42),
            known_cost_microcents: Some(42),
            structured_output: None,
            created_at: now,
            completed_at: Some(now),
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            failure_message: None,
            provider_failure: None,
            step_failure_notices: Vec::new(),
            branch_source_turn_id: None,
            attribution: TurnAttribution::default(),
            resume_delegation: false,
        };
        assert_eq!(turn_with_cost.cost_microcents, Some(42));

        let turn_no_cost = Turn {
            cost_microcents: None,
            known_cost_microcents: None,
            ..turn_with_cost
        };
        assert_eq!(turn_no_cost.cost_microcents, None);
    }

    #[test]
    fn turn_serialises_with_cost_microcents() {
        let turn = Turn {
            id: Uuid::new_v4(),
            thread_id: Uuid::new_v4(),
            agent_id: "agent-1".to_string(),
            state: TurnState::Completed,
            parent_turn_id: None,
            user_input: None,
            inbound_audit: None,
            assistant_response: None,
            input_tokens: Some(100),
            output_tokens: Some(50),
            cost_microcents: Some(999),
            known_cost_microcents: Some(999),
            structured_output: None,
            created_at: Utc::now(),
            completed_at: None,
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            failure_message: None,
            provider_failure: None,
            step_failure_notices: Vec::new(),
            branch_source_turn_id: None,
            attribution: TurnAttribution::default(),
            resume_delegation: false,
        };
        let json = serde_json::to_string(&turn).expect("serialisation should succeed");
        assert!(
            json.contains("cost_microcents"),
            "cost_microcents field should appear in JSON"
        );
        let back: Turn = serde_json::from_str(&json).expect("deserialisation should succeed");
        assert_eq!(back.cost_microcents, Some(999));
    }

    // --- Turn.structured_output ---

    #[test]
    fn turn_serialises_with_structured_output_present() {
        let schema_result = serde_json::json!({"answer": "Paris", "confidence": 0.97});
        let turn = Turn {
            id: Uuid::new_v4(),
            thread_id: Uuid::new_v4(),
            agent_id: "agent-1".to_string(),
            state: TurnState::Completed,
            parent_turn_id: None,
            user_input: None,
            inbound_audit: None,
            assistant_response: Some("the answer is Paris".to_string()),
            input_tokens: None,
            output_tokens: None,
            cost_microcents: None,
            known_cost_microcents: None,
            structured_output: Some(schema_result.clone()),
            created_at: Utc::now(),
            completed_at: None,
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            failure_message: None,
            provider_failure: None,
            step_failure_notices: Vec::new(),
            branch_source_turn_id: None,
            attribution: TurnAttribution::default(),
            resume_delegation: false,
        };

        let json = serde_json::to_string(&turn).expect("serialisation should succeed");
        assert!(
            json.contains("structured_output"),
            "structured_output should appear in JSON"
        );
        let back: Turn = serde_json::from_str(&json).expect("deserialisation should succeed");
        assert_eq!(back.structured_output, Some(schema_result));
    }

    #[test]
    fn turn_serialises_with_structured_output_absent() {
        let turn = Turn {
            id: Uuid::new_v4(),
            thread_id: Uuid::new_v4(),
            agent_id: "agent-1".to_string(),
            state: TurnState::Pending,
            parent_turn_id: None,
            user_input: None,
            inbound_audit: None,
            assistant_response: None,
            input_tokens: None,
            output_tokens: None,
            cost_microcents: None,
            known_cost_microcents: None,
            structured_output: None,
            created_at: Utc::now(),
            completed_at: None,
            delegated_input_tokens: None,
            delegated_output_tokens: None,
            execution_isolation: None,
            failure_message: None,
            provider_failure: None,
            step_failure_notices: Vec::new(),
            branch_source_turn_id: None,
            attribution: TurnAttribution::default(),
            resume_delegation: false,
        };

        let json = serde_json::to_string(&turn).expect("serialisation should succeed");
        let back: Turn = serde_json::from_str(&json).expect("deserialisation should succeed");
        assert!(back.structured_output.is_none());
    }

    // --- AgentMessage constructibility ---

    #[test]
    fn agent_message_is_constructible() {
        use swage_core::{MessageKind, MessageStatus};
        let id = Uuid::new_v4();
        let now = Utc::now();
        let msg = AgentMessage {
            topic_id: None,
            expires_at_ms: None,
            id,
            sender_agent_id: "agent-a".to_string(),
            recipient_agent_id: "agent-b".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({"task": "summarise"}),
            status: MessageStatus::Pending,
            failure_reason: None,
            created_at: now,
            delivered_at: None,
        };
        assert_eq!(msg.id, id);
        assert_eq!(msg.kind, MessageKind::Delegate);
        assert_eq!(msg.status, MessageStatus::Pending);
    }

    #[test]
    fn agent_message_serialises_and_deserialises() {
        use swage_core::{MessageKind, MessageStatus};
        let now = Utc::now();
        let msg = AgentMessage {
            topic_id: None,
            expires_at_ms: None,
            id: Uuid::new_v4(),
            sender_agent_id: "a".to_string(),
            recipient_agent_id: "b".to_string(),
            kind: MessageKind::Notify,
            correlation_id: Some(Uuid::new_v4()),
            payload: serde_json::json!({"content": "hello"}),
            status: MessageStatus::Delivered,
            failure_reason: None,
            created_at: now,
            delivered_at: Some(now),
        };
        let json = serde_json::to_string(&msg).expect("serialisation should succeed");
        let back: AgentMessage =
            serde_json::from_str(&json).expect("deserialisation should succeed");
        assert_eq!(back.sender_agent_id, "a");
        assert_eq!(back.recipient_agent_id, "b");
        assert_eq!(back.kind, MessageKind::Notify);
        assert_eq!(back.status, MessageStatus::Delivered);
    }

    #[test]
    fn new_agent_message_is_constructible() {
        use swage_core::MessageKind;
        let sender = Uuid::new_v4();
        let _ = sender; // correlation_id is Option<Uuid>, not necessarily sender
        let nm = NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "agent-a".to_string(),
            recipient_agent_id: "agent-b".to_string(),
            kind: MessageKind::Cancel,
            correlation_id: Some(Uuid::new_v4()),
            payload: serde_json::json!({}),
        };
        assert_eq!(nm.sender_agent_id, "agent-a");
        assert_eq!(nm.kind, MessageKind::Cancel);
        assert!(nm.correlation_id.is_some());
    }
}
