//! Hosting and operator control-plane contract.

pub mod sandbox;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;
use uuid::Uuid;

use crate::{
    channel::ChannelStatusListResponse,
    client::{approval, question, schedule},
    device,
};

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PresenceGatewayResponse {
    pub status: String,
    pub shutdown_requested: bool,
    #[ts(type = "number")]
    pub seconds_since_activity: u64,
    pub active_turn_count: usize,
    pub active_connection_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ClientPresenceResponse {
    pub session_id: Uuid,
    pub state: String,
    pub connected_at: Option<DateTime<Utc>>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub disconnected_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct DevicePresenceResponse {
    pub device_id: String,
    pub label: Option<String>,
    pub state: String,
    pub registered_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub disconnected_at: Option<DateTime<Utc>>,
    #[ts(type = "number")]
    pub stale_after_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PresenceSnapshotResponse {
    pub gateway: PresenceGatewayResponse,
    pub clients: Vec<ClientPresenceResponse>,
    pub devices: Vec<DevicePresenceResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ApprovalSummary {
    pub id: Uuid,
    /// What is waiting for the answer.
    #[serde(flatten)]
    pub owner: question::QuestionOwner,
    /// The conversation whose work asks, whichever part of it waits for the
    /// answer. Absent where that conversation is no longer stored, and in a
    /// turn's own stream, which is read from its conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<Uuid>,
    pub agent_id: String,
    /// What the person is asked to allow.
    pub subject: question::QuestionSubject,
    /// Other subjects the person may choose to remember, in index order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub alternatives: Vec<question::QuestionSubject>,
    /// The scopes an allowing answer may be given.
    pub offered: Vec<question::AnswerScope>,
    /// How long a one-time answer lasts, where it covers more than one use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub once_duration: Option<question::OnceDuration>,
    pub tool_name: Option<String>,
    /// That call's parsed arguments, shown with the question.
    #[ts(optional, type = "unknown")]
    pub tool_arguments: Option<serde_json::Value>,
    pub prompt: String,
    pub timeout_at: Option<String>,
    /// The turn whose call met the question, which it keeps when the question
    /// is left to its conversation.
    pub asked_in_turn: Option<Uuid>,
    /// The schedule whose work asks.
    pub schedule_id: Option<Uuid>,
    /// The tool call (`call_id`) that raised this question, where a call did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ApprovalListResponse {
    pub approvals: Vec<ApprovalSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ApprovalListQuery {
    pub agent_id: Option<String>,
    /// List the questions asked in this session that were refused, or ran
    /// out, and that the person may allow after all, in place of the ones
    /// that wait.
    pub refused_in: Option<Uuid>,
    /// List, in the same way, what schedules asked for and may still be
    /// allowed: the latest question for each thing they do not have.
    pub refused_to_schedules: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ApprovalDecisionRequest {
    #[serde(flatten)]
    #[ts(flatten)]
    pub answer: approval::ApprovalDecision,
    /// Whether the person explicitly chose to allow a question that was
    /// already refused or expired.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub allow_after_all: bool,
}

/// The answer a question was settled with.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct ApprovalDecisionResponse {
    pub approval_id: Uuid,
    pub decision: approval::ApprovalDecisionValue,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorGatewaySummary {
    pub status: String,
    pub health: String,
    pub shutdown_requested: bool,
    #[ts(type = "number")]
    pub seconds_since_activity: u64,
    pub active_turn_count: usize,
    pub active_connection_count: usize,
}

/// A terminal turn's standing on the operator surface.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorSessionEnding {
    Cancelled,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorSessionSummary {
    pub id: Uuid,
    /// Absent for a session in the general scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<Uuid>,
    /// The topic's display name, including the current name of the default topic.
    pub topic_name: String,
    pub created_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub message_preview: Option<String>,
    /// The first non-empty message the person sent, for naming the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening_message: Option<String>,
    pub has_interrupted_turn: bool,
    pub has_active_connection: bool,
    pub has_running_turn: bool,
    /// The running turn is held on a request only the person can answer.
    pub awaiting_approval: bool,
    pub ending: Option<OperatorSessionEnding>,
    pub agent_id: String,
    /// What the agent is called, a workflow's worker with no agent of its
    /// own included.
    pub agent_display_name: String,
    pub parent_session_id: Option<Uuid>,
    /// What started this work, including a schedule continuing an existing session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::client::conversation::SessionOrigin>,
    /// What started the schedule run, while its record is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_trigger: Option<schedule::ScheduleRunTrigger>,
    /// The schedule or workflow run that opened this session, when applicable.
    pub source: Option<String>,
    /// The workflow run this session is a worker of, when it is one.
    pub workflow_worker: Option<crate::client::conversation::SessionWorkflowWorker>,
    pub activity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorDeviceSummary {
    pub device_id: String,
    pub label: Option<String>,
    pub kind: String,
    pub workspace_root: String,
    pub capabilities: Vec<String>,
    pub registered_at: DateTime<Utc>,
    pub state: String,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub disconnected_at: Option<DateTime<Utc>>,
}

/// A question a workflow run has asked and nobody has answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorWorkflowQuestion {
    /// The workflow's own name for where in its work the question arose.
    pub stage: Option<String>,
    /// What is asked, in a line; the run's page has it whole. Absent where
    /// the workflow gave the question no words.
    pub asks: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorWorkflowRunSummary {
    pub id: Uuid,
    pub name: String,
    pub state: String,
    pub agent_id: Option<String>,
    /// What the agent that started the run is called.
    pub agent_display_name: Option<String>,
    pub parent_session_id: Option<Uuid>,
    pub parent_run_id: Option<Uuid>,
    pub activity: String,
    pub started_at: DateTime<Utc>,
    /// What the run was started with, in a line. Absent where it was started
    /// with nothing.
    pub given: Option<String>,
    /// What the run is waiting to be told, first asked first.
    pub questions: Vec<OperatorWorkflowQuestion>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorOverviewResponse {
    pub gateway: OperatorGatewaySummary,
    pub sessions: Vec<OperatorSessionSummary>,
    pub workflow_runs: Vec<OperatorWorkflowRunSummary>,
    pub approvals: Vec<ApprovalSummary>,
    pub schedules: schedule::ScheduleListResponse,
    pub channels: ChannelStatusListResponse,
    pub devices: Vec<OperatorDeviceSummary>,
}

/// One durable configuration change as recorded at the mutation boundary.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConfigurationHistoryEvent {
    pub id: String,
    pub resource_kind: String,
    pub resource_id: String,
    pub action: String,
    pub source: String,
    pub session_id: Option<Uuid>,
    #[ts(type = "unknown")]
    pub prior_state: serde_json::Value,
    #[ts(type = "unknown")]
    pub new_state: serde_json::Value,
    /// Each setting that differs between the two states, named as the
    /// settings surface names it. Empty where the states do not differ.
    pub changes: Vec<SettingChange>,
    pub recorded_at: DateTime<Utc>,
}

/// One setting a configuration change altered: what the settings surface
/// calls it, and its value before and after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
pub struct SettingChange {
    /// Where the setting sits in the changed entity's recorded state, one
    /// segment per key. A key that names a member of a collection, a
    /// provider's id for one, is a whole segment whatever characters it holds.
    pub path: Vec<String>,
    /// The setting's name in the settings surface's words, with the
    /// collection member or group it belongs to: `Providers › local › Base URL`.
    pub label: String,
    /// The value before the change, as the prior state recorded it: null
    /// where the setting was unset or the entity did not yet exist. A secret
    /// appears as its record redacts it, never as its value.
    #[ts(type = "unknown")]
    pub prior: serde_json::Value,
    /// The value after the change, under the same rules as `prior`: null
    /// where the change unset the setting or removed the entity.
    #[ts(type = "unknown")]
    pub new: serde_json::Value,
}

/// One recorded experiment selection, exposed only in operator history.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct VariantSelectionHistoryEvent {
    pub id: String,
    pub location_id: String,
    pub variant: String,
    pub reason: String,
    pub turn_id: Option<Uuid>,
    pub session_id: Option<Uuid>,
    pub recorded_at: DateTime<Utc>,
}

/// One turn whose persisted assembly report can be opened in the context inspector.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AssemblyHistoryEntry {
    pub turn_id: Uuid,
    pub session_id: Uuid,
    pub topic_id: Uuid,
    pub recorded_at: DateTime<Utc>,
    pub assembly_name: String,
}

/// Read-only history reconstructed from the local audit and context records.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorHistoryResponse {
    pub configuration_changes: Vec<ConfigurationHistoryEvent>,
    pub variant_selections: Vec<VariantSelectionHistoryEvent>,
    pub assembly_reports: Vec<AssemblyHistoryEntry>,
}

/// Filters for the operator's list of supervised runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RunListQuery {
    pub active_only: Option<bool>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct RunListResponse {
    pub runs: Vec<RunSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Stuck,
    AwaitingApproval,
    Delegating,
    Completed,
    Refused,
    Incomplete,
    Failed,
    Interrupted,
    Cancelled,
    BranchPrefix,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    UserTurn,
    DelegatedTurn,
    ScheduleRun,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RunSummary {
    pub kind: RunKind,
    #[serde(flatten)]
    pub record: RunRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct RunRecord {
    pub id: Uuid,
    pub status: RunStatus,
    pub title: String,
    pub session_id: Option<Uuid>,
    pub topic_id: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunDetailResponse {
    UserTurn {
        run: RunRecord,
        detail: TurnRunDetail,
    },
    DelegatedTurn {
        run: RunRecord,
        detail: TurnRunDetail,
    },
    ScheduleRun {
        run: RunRecord,
        detail: ScheduleRunDetail,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct TurnRunDetail {
    pub thread_id: Uuid,
    pub agent_id: String,
    pub user_input: Option<String>,
    pub assistant_response: Option<String>,
    pub failure_message: Option<String>,
    pub parent_turn_id: Option<Uuid>,
    #[ts(optional, type = "number | null")]
    pub input_tokens: Option<i64>,
    #[ts(optional, type = "number | null")]
    pub output_tokens: Option<i64>,
    #[ts(optional, type = "number | null")]
    pub cost_microcents: Option<i64>,
    /// What is known of the cost, which came to at least this; absent where
    /// nothing is.
    #[ts(optional, type = "number | null")]
    pub known_cost_microcents: Option<i64>,
    /// Output defined by the agent's own response schema.
    #[ts(optional, type = "unknown | null")]
    pub structured_output: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct ScheduleRunDetail {
    pub schedule_id: Uuid,
    pub trigger: schedule::ScheduleRunTrigger,
    /// When the occurrence was due, which can be well before the run began
    /// where Swage was not running then. Absent for a run started outside the
    /// schedule's timing.
    pub scheduled_for: Option<DateTime<Utc>>,
    pub session_id: Option<Uuid>,
    pub turn_id: Option<Uuid>,
    pub skip_reason: Option<schedule::SkipReason>,
    pub gate: Option<schedule::GateDecision>,
    pub script: Option<schedule::ScriptRun>,
    pub output_text: Option<String>,
    pub error_message: Option<String>,
    pub expression: String,
    /// The IANA name of the zone a cron `expression` is read in; UTC where
    /// there is none.
    pub time_zone: Option<String>,
    pub session_policy: schedule::SessionPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorUsageQuery {
    pub session_id: Option<Uuid>,
    pub schedule_id: Option<Uuid>,
    pub run_kind: Option<RunKind>,
    pub run_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct UsageAggregate {
    pub scope: String,
    pub id: String,
    /// Every run that had a turn, one whose turn has since been deleted
    /// included: nothing is known of what that one used.
    pub run_count: usize,
    /// Absent where a count is missing for any of it, which `known_` then
    /// gives the rest of.
    #[ts(optional, type = "number | null")]
    pub input_tokens: Option<i64>,
    #[ts(optional, type = "number | null")]
    pub output_tokens: Option<i64>,
    /// Absent where any part of it has no known cost.
    #[ts(optional, type = "number | null")]
    pub cost_microcents: Option<i64>,
    /// The input that was reported; absent where none was.
    #[ts(optional, type = "number | null")]
    pub known_input_tokens: Option<i64>,
    #[ts(optional, type = "number | null")]
    pub known_output_tokens: Option<i64>,
    /// What is known of the cost, which came to at least this; absent where
    /// nothing is.
    #[ts(optional, type = "number | null")]
    pub known_cost_microcents: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RunUsage {
    pub kind: RunKind,
    pub id: String,
    pub session_id: Option<Uuid>,
    /// Absent where the provider did not report it.
    #[ts(optional, type = "number | null")]
    pub input_tokens: Option<i64>,
    #[ts(optional, type = "number | null")]
    pub output_tokens: Option<i64>,
    /// Absent where any call of the run has no known cost.
    #[ts(optional, type = "number | null")]
    pub cost_microcents: Option<i64>,
    /// What is known of the cost, which came to at least this; absent where
    /// nothing is.
    #[ts(optional, type = "number | null")]
    pub known_cost_microcents: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct OperatorUsageResponse {
    pub run: Option<RunUsage>,
    pub session: Option<UsageAggregate>,
    pub schedule: Option<UsageAggregate>,
}

/// How one provider call fared with the prompt cache it could expect: the
/// earlier requests of its conversation on the same provider and model are
/// what it could read from the cache, as far as it opens the way one of
/// them did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheVerdict {
    /// The cache served it: where it extends an earlier request of its
    /// conversation, all but a little of that request's input.
    Served,
    /// It extended an earlier request of its conversation and the cache
    /// served some of that request's input, but well short of all of it.
    PartlyServed,
    /// It extended an earlier request the provider had cached, within that
    /// cache's lifetime where the provider said what it was, and the cache
    /// served none of it.
    Missed,
    /// It extended an earlier request the provider had cached, after the
    /// lifetime that cache was last written or read for had run out, and
    /// the cache served none of it.
    Lapsed,
    /// It shared most with an earlier request the provider had cached, or
    /// may have, but did not extend it: their openings differ at the part
    /// `changed_at` names, and the cache could serve no more than the
    /// part before it.
    Changed,
    /// The cache served none of it and no earlier request is known to have
    /// left anything to read: it is its conversation's first on this
    /// provider and model since the gateway started, outside a
    /// conversation, its request was not seen, or it follows only requests
    /// the provider did not cache or said nothing of.
    NothingToRead,
    /// The provider said nothing of its cache for this call.
    Unreported,
}

/// `GET /api/operator/prompt-cache`: the record of prompt-cache use by
/// provider and model over the last `days` days (30 unless given).
#[derive(Debug, Clone, Serialize, Deserialize, Default, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PromptCacheRecordQuery {
    pub days: Option<u32>,
}

/// How often an opening changed at one part of a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PromptCacheChange {
    /// The first part that differed: `tools`, `system`, `settings` (the
    /// request's other fields, such as its model's thinking or effort) or
    /// `message <n>`, counting from 0.
    pub changed_at: String,
    #[ts(type = "number")]
    pub calls: u64,
}

/// One provider and model's record of prompt-cache use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PromptCacheModelRecord {
    pub provider_id: String,
    pub model: String,
    /// Calls judged, whether or not their provider reported their usage.
    #[ts(type = "number")]
    pub calls: u64,
    /// Every input token the calls that reported their usage sent, cached
    /// or not.
    #[ts(type = "number")]
    pub input_tokens: u64,
    /// Of `input_tokens`, those the cache served, which the provider
    /// charges at its cached rate rather than its full one.
    #[ts(type = "number")]
    pub cache_read_tokens: u64,
    /// Of `input_tokens`, those written to the cache.
    #[ts(type = "number")]
    pub cache_write_tokens: u64,
    /// Of the writes, those kept for the longer, dearer of the two
    /// lifetimes the provider sells (Anthropic's hour, OpenAI's twelve
    /// hours).
    #[ts(type = "number")]
    pub cache_write_long_tokens: u64,
    /// The calls of each verdict.
    pub verdicts: Vec<PromptCacheVerdictCount>,
    /// Where the openings of the `changed` calls first differed, most
    /// frequent first.
    pub changes: Vec<PromptCacheChange>,
    /// The longest wait, since the cache an extended request left was last
    /// written or read, after which it still served a call: a floor for
    /// how long it lasts as this installation reaches it.
    #[ts(optional, type = "number | null")]
    pub longest_wait_served_seconds: Option<u64>,
    /// The shortest wait, since the cache an extended request left was last
    /// written or read and within any lifetime the provider stated, after
    /// which it served a call nothing.
    #[ts(optional, type = "number | null")]
    pub shortest_wait_missed_seconds: Option<u64>,
    /// The lifetime the provider said its latest writes got, where it says.
    #[ts(optional, type = "number | null")]
    pub stated_lifetime_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PromptCacheVerdictCount {
    pub verdict: PromptCacheVerdict,
    #[ts(type = "number")]
    pub calls: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct PromptCacheRecordResponse {
    /// The record's start: calls since then are counted.
    pub since: DateTime<Utc>,
    pub models: Vec<PromptCacheModelRecord>,
}

/// What a model call was made for, as whoever asked for it named it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelCallPurpose {
    /// A round of an agent's turn: the model reading the conversation and
    /// answering, or asking for tools.
    Reply,
    /// A summary of a conversation's earlier messages, written to stand in
    /// for them once the conversation outgrows what its model can read.
    ConversationSummary,
    /// A reading of a conversation that keeps failing, written from outside
    /// it: a report on one part of its history, or the account of what went
    /// wrong drawn from those reports.
    StallDiagnosis,
    /// A summary of a conversation handed to an agent it delegates to.
    DelegationBrief,
    /// The judging model answering for a request a session's grants do not
    /// cover.
    Judge,
    /// A schedule's check of whether its run is worth starting.
    ScheduleCheck,
    /// A workflow run's check of whether its pending events are worth
    /// waking its lead for.
    WorkflowWakeCheck,
    /// A small request to find out what a model on its provider does.
    ModelCheck,
    /// A call a plugin made for itself.
    Plugin,
}

impl ModelCallPurpose {
    /// The purpose as a call's record names it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reply => "reply",
            Self::ConversationSummary => "conversation_summary",
            Self::StallDiagnosis => "stall_diagnosis",
            Self::DelegationBrief => "delegation_brief",
            Self::Judge => "judge",
            Self::ScheduleCheck => "schedule_check",
            Self::WorkflowWakeCheck => "workflow_wake_check",
            Self::ModelCheck => "model_check",
            Self::Plugin => "plugin",
        }
    }

    /// The purpose a call's record names as `name`, where it names one this
    /// build knows.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        [
            Self::Reply,
            Self::ConversationSummary,
            Self::StallDiagnosis,
            Self::DelegationBrief,
            Self::Judge,
            Self::ScheduleCheck,
            Self::WorkflowWakeCheck,
            Self::ModelCheck,
            Self::Plugin,
        ]
        .into_iter()
        .find(|purpose| purpose.as_str() == name)
    }

    /// The purpose in a few words, as a reader of the record is told it.
    #[must_use]
    pub fn in_words(self) -> &'static str {
        match self {
            Self::Reply => "a round of the agent's turn",
            Self::ConversationSummary => "a summary of earlier conversation",
            Self::StallDiagnosis => "a diagnosis of a stalled conversation",
            Self::DelegationBrief => "a summary for a delegated agent",
            Self::Judge => "the judge answering for a request",
            Self::ScheduleCheck => "a schedule's check before its run",
            Self::WorkflowWakeCheck => "a workflow run's wake check",
            Self::ModelCheck => "finding out what the model does",
            Self::Plugin => "a plugin's own call",
        }
    }
}

/// `GET /api/operator/model-calls`: the model calls a session caused, its
/// own and those of the work it set going, or with no `session_id` the
/// calls that belong to no session. Newest first; `before` and `before_id`
/// are the cursor the previous page handed back.
#[derive(Debug, Clone, Serialize, Deserialize, Default, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ModelCallQuery {
    pub session_id: Option<Uuid>,
    pub before: Option<DateTime<Utc>>,
    pub before_id: Option<String>,
    pub limit: Option<u32>,
}

/// One model call the gateway made, as it was recorded beside the call's
/// `completion` event in the audit record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ModelCallView {
    /// The call's `completion` event, where everything it was sent and
    /// everything it returned is kept.
    pub id: String,
    /// When the call ended.
    pub ended_at: DateTime<Utc>,
    /// The session whose work the call was; absent for a call that belongs
    /// to none.
    pub session_id: Option<Uuid>,
    /// The turn the call was made in, where it was made in one.
    pub turn_id: Option<Uuid>,
    /// What the call was for; absent where whoever made it did not say, as
    /// for a call recorded before purposes were.
    pub purpose: Option<ModelCallPurpose>,
    /// The model that served the call.
    pub model: String,
    /// How the call ended, in the record's own words: `finished`, `asked
    /// for tools`, `cut off at its length limit`, `refused`, `filtered`,
    /// `interrupted`, `failed` or `ended`.
    pub outcome: String,
    /// Whether the call's request may have reached the provider. A call that
    /// was never sent has no cost.
    pub sent: bool,
    /// Everything the model read, cached or not; absent where the provider
    /// reported no usage.
    #[ts(optional, type = "number | null")]
    pub input_tokens: Option<u64>,
    #[ts(optional, type = "number | null")]
    pub output_tokens: Option<u64>,
    /// Of `input_tokens`, those the provider's prompt cache served; absent
    /// where the provider said nothing of its cache.
    #[ts(optional, type = "number | null")]
    pub cache_read_tokens: Option<u64>,
    /// Of `input_tokens`, those written to the provider's prompt cache.
    #[ts(optional, type = "number | null")]
    pub cache_write_tokens: Option<u64>,
    /// How the call fared with the cache it could expect.
    pub cache_verdict: Option<PromptCacheVerdict>,
    /// What the call cost in microcents: the provider's own figure where
    /// it gave one, otherwise the tokens at the model's configured prices,
    /// cached input at its cached rates. Absent where neither is known.
    #[ts(optional, type = "number | null")]
    pub cost_microcents: Option<i64>,
    #[ts(optional, type = "number | null")]
    pub duration_ms: Option<u64>,
}

/// A session some of the listed calls are recorded under.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ModelCallSession {
    pub id: Uuid,
    pub agent_id: String,
    /// What the agent is called, a workflow's worker with no agent of its
    /// own included.
    pub agent_display_name: String,
    /// What opened the session: for work the asked-about session set going,
    /// the delegation, workflow run or memory pass that led to it.
    pub origin: crate::client::conversation::SessionOrigin,
    /// The workflow run this session is a worker of, when it is one.
    pub workflow_worker: Option<crate::client::conversation::SessionWorkflowWorker>,
}

/// What a set of model calls came to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ModelCallTotals {
    #[ts(type = "number")]
    pub calls: u64,
    /// The input of the calls whose provider reported their usage; absent
    /// where none did.
    #[ts(optional, type = "number | null")]
    pub input_tokens: Option<u64>,
    /// The output of the calls whose provider reported their usage; absent
    /// where none did.
    #[ts(optional, type = "number | null")]
    pub output_tokens: Option<u64>,
    /// Of the input, what the prompt cache served; absent where no call
    /// reported cache reads.
    #[ts(optional, type = "number | null")]
    pub cache_read_tokens: Option<u64>,
    /// Of the input, what was written to the prompt cache; absent where no
    /// call reported cache writes.
    #[ts(optional, type = "number | null")]
    pub cache_write_tokens: Option<u64>,
}

/// Turns among the sessions a list of model calls covers that ran in a
/// program installed on the gateway's machine (Codex, Antigravity, Claude
/// Code). Such a program sends its own requests to its model, so the gateway
/// never sees them: the turns' model calls are in no list, and what is
/// known of them is what the program reported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProgramTurnCalls {
    /// What a person knows the program by; absent for turns recorded
    /// before their program was.
    pub program: Option<String>,
    /// The provider the program is configured as.
    pub provider_id: Option<String>,
    /// How many turns ran in the program.
    #[ts(type = "number")]
    pub turns: u64,
    /// How many model calls in them the program reported the usage of. A
    /// program may make calls it does not report.
    #[ts(type = "number")]
    pub reported_calls: u64,
    /// What those calls read in all; absent where it reported none.
    #[ts(optional, type = "number | null")]
    pub input_tokens: Option<u64>,
    /// What the model wrote in the turns that hold a count of it for every
    /// call they reported, which are `output_turns` of `turns`; absent
    /// where none does.
    #[ts(optional, type = "number | null")]
    pub output_tokens: Option<u64>,
    /// How many of the turns `output_tokens` is the count of.
    #[ts(type = "number")]
    pub output_turns: u64,
    /// Of the input, what the program reported its prompt cache served;
    /// absent where it said nothing of its cache.
    #[ts(optional, type = "number | null")]
    pub cache_read_tokens: Option<u64>,
    /// Of the input, what the program reported writing to its prompt cache.
    #[ts(optional, type = "number | null")]
    pub cache_write_tokens: Option<u64>,
}

/// Where a page of model calls ended, handed back for the next request as
/// `before` and `before_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ModelCallCursor {
    pub ended_at: DateTime<Utc>,
    pub id: String,
}

/// A page of the model calls a session caused, or of those that belong to
/// no session, newest first.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ModelCallListResponse {
    pub calls: Vec<ModelCallView>,
    /// The sessions the calls are recorded under: the asked-about session
    /// first, then each session its work set going, whether or not this page
    /// holds a call of it, and then any other that a call on this page is
    /// recorded under, the asked-about session having shared in causing it.
    /// Empty for the calls of no session.
    pub sessions: Vec<ModelCallSession>,
    /// Every call the request covers, on this page or not.
    pub totals: ModelCallTotals,
    /// The turns of those sessions that ran in an installed program, by
    /// program, whose model calls are not among `calls` or in `totals`
    /// because the gateway never saw them. Empty where no such turn is
    /// among them, and for the calls of no session.
    pub program_turns: Vec<ProgramTurnCalls>,
    /// Names the page after this one; absent when this page ends the list.
    pub next_cursor: Option<ModelCallCursor>,
}

/// One event of the local audit record, as recorded.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AuditEventView {
    pub id: String,
    pub session_id: Option<Uuid>,
    pub entity_kind: String,
    pub entity_id: String,
    pub event_kind: String,
    pub summary: String,
    #[ts(type = "unknown")]
    pub metadata: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

/// Where a page of the audit record ended, handed back for the next request
/// as `before` and `before_id`.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AuditEventCursor {
    pub created_at: DateTime<Utc>,
    pub id: String,
}

/// A page of the audit record, newest first, under the filters the request
/// named. `next_cursor` names the page after this one — absent when this
/// page ends the record.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AuditEventListResponse {
    pub events: Vec<AuditEventView>,
    pub next_cursor: Option<AuditEventCursor>,
}

/// Scope filter for durable agent-definition reads and deletes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AgentDefinitionScopeQuery {
    pub topic_id: Option<Uuid>,
}

/// Whole definition supplied when creating a durable agent.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct CreateAgentDefinitionRequest {
    pub id: String,
    pub topic_id: Option<Uuid>,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub model_id: Option<String>,
    #[ts(optional, type = "unknown")]
    pub tool_permissions: Option<serde_json::Value>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub skills: Vec<String>,
    #[ts(optional, type = "unknown")]
    pub output_schema: Option<serde_json::Value>,
    #[ts(optional, type = "number | null")]
    pub output_max_retries: Option<u32>,
    /// Whether the agent's work is light: a session another agent
    /// delegates to it runs on the Light work model where one is chosen
    /// and no model is named for it. Absent, false.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub light_work: bool,
}

/// Whole replacement supplied when updating a durable agent definition.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct UpdateAgentDefinitionRequest {
    pub topic_id: Option<Uuid>,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub model_id: Option<String>,
    #[ts(optional, type = "unknown")]
    pub tool_permissions: Option<serde_json::Value>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub skills: Vec<String>,
    #[ts(optional, type = "unknown")]
    pub output_schema: Option<serde_json::Value>,
    #[ts(optional, type = "number | null")]
    pub output_max_retries: Option<u32>,
    /// Whether the agent's work is light: a session another agent
    /// delegates to it runs on the Light work model where one is chosen
    /// and no model is named for it. Absent, false.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub light_work: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AgentDefinitionResponse {
    pub id: String,
    pub topic_id: Option<Uuid>,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub model_id: Option<String>,
    #[ts(optional, type = "unknown")]
    pub tool_permissions: Option<serde_json::Value>,
    pub skills: Vec<String>,
    #[ts(optional, type = "unknown")]
    pub output_schema: Option<serde_json::Value>,
    #[ts(optional, type = "number | null")]
    pub output_max_retries: Option<u32>,
    /// Whether the agent's work is light: a session another agent
    /// delegates to it runs on the Light work model where one is chosen
    /// and no model is named for it.
    pub light_work: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AgentDefinitionListResponse {
    pub definitions: Vec<AgentDefinitionResponse>,
}

/// Where an effective agent definition comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum EffectiveAgentDefinitionSourceScope {
    BuiltIn,
    Global,
    Topic,
}

/// The model choices and default available to a conversation in this scope.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ConversationModelCatalogue {
    /// Offered catalogue keys and their display names.
    pub offered: std::collections::BTreeMap<String, String>,
    /// What each offered model offers someone choosing a conversation's
    /// effort on it, by catalogue key.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub effort_choices: std::collections::BTreeMap<String, crate::client::settings::EffortChoices>,
    pub switched_off: Vec<String>,
    pub default_model: Option<String>,
    pub configuration_error: Option<String>,
}

/// An agent definition available when creating a session in one topic.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct EffectiveAgentDefinitionResponse {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub instructions: String,
    pub model_id: Option<String>,
    #[ts(optional, type = "unknown")]
    pub tool_permissions: Option<serde_json::Value>,
    /// The tools `tool_permissions` names that the agent is not given in
    /// this scope, each with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub tools_without_effect: Vec<crate::client::context::ToolWithoutEffect>,
    /// Deny entries that match no tool here, even through a bundle or pattern.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub unmatched_denials: Vec<String>,
    pub skills: Vec<String>,
    #[ts(optional, type = "unknown")]
    pub output_schema: Option<serde_json::Value>,
    #[ts(optional, type = "number | null")]
    pub output_max_retries: Option<u32>,
    /// Whether the agent's work is light: a session another agent
    /// delegates to it runs on the Light work model where one is chosen
    /// and no model is named for it.
    pub light_work: bool,
    pub is_builtin: bool,
    /// Whether the picker offers it for a new session; a platform agent that
    /// runs only where the platform runs it is listed but not offered.
    pub selectable: bool,
    /// The agent chosen when a new conversation omits its agent selector.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub is_default: bool,
    pub model_catalogue: Option<ConversationModelCatalogue>,
    /// How a session started as this agent here runs. Absent where its
    /// configuration cannot be read.
    pub session_start: Option<SessionStart>,
    pub source_scope: EffectiveAgentDefinitionSourceScope,
}

/// What a new session takes from the install's, its topic's and its agent's
/// configuration that decides how freely its agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct SessionStart {
    /// The preset it starts under where the request names none.
    pub permission_preset: crate::client::permission::PermissionPreset,
    /// Whether what its agent would change then waits for the person's yes.
    pub ask_before_changes: bool,
    /// Whether its commands are to run in the sandbox. A preset holds
    /// commands to no limit where they do not.
    pub sandbox_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct EffectiveAgentDefinitionListResponse {
    /// The default explicitly set in this scope. Absent when it inherits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    pub definitions: Vec<EffectiveAgentDefinitionResponse>,
}

/// The outcome of an agent-definition mutation. The full account of the
/// change — prior and new state under a named action — lives in the audit
/// trail.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct AgentDefinitionMutationResponse {
    pub agent_id: String,
    pub topic_id: Option<Uuid>,
    pub summary: String,
    /// The schedules that ran as an agent this deleted, whose runs no longer
    /// start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub schedules_without_agent: Vec<ScheduleWithoutAgent>,
}

/// A schedule whose agent was deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ScheduleWithoutAgent {
    pub id: Uuid,
    /// What each run of the schedule asks the agent to do.
    pub message: String,
}

/// Result of regenerating a topic's knowledge-base browse mirror — a
/// disposable markdown projection of the database-authoritative store.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct KnowledgeMirrorRegenerateResponse {
    /// Absolute path of the regenerated mirror directory.
    pub mirror_root: String,
    pub files_written: u32,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct HostingSurface {
    pub sandbox: sandbox::SandboxPolicy,
    pub git_credential_request: GitCredentialRequest,
    pub git_credential_response: GitCredentialResponse,
    pub git_sign_request: GitSignRequest,
    pub git_sign_response: GitSignResponse,
    secrets: SecretListResponse,
    create_secret_request: CreateSecretRequest,
    rotate_secret_request: RotateSecretRequest,
    generate_secret_request: GenerateSecretRequest,
    change_secret_request: ChangeSecretRequest,
    secret_removal: SecretRemovalResponse,
    login_requests: LoginRequestListResponse,
    store_requested_login: StoreRequestedLoginRequest,
    allow_stored_login: AllowStoredLoginRequest,
    pub login_fetch_request: LoginFetchRequest,
    pub login_fetch_response: LoginFetchResponse,
    secret_validation: SecretValidationResponse,
    presence: PresenceSnapshotResponse,
    approvals: ApprovalListResponse,
    approval_decision: ApprovalDecisionRequest,
    approval_decision_response: ApprovalDecisionResponse,
    operator_overview: OperatorOverviewResponse,
    operator_history: OperatorHistoryResponse,
    run_list_query: RunListQuery,
    run_list: RunListResponse,
    run_detail: RunDetailResponse,
    operator_usage_query: OperatorUsageQuery,
    operator_usage: OperatorUsageResponse,
    prompt_cache_query: PromptCacheRecordQuery,
    prompt_cache_record: PromptCacheRecordResponse,
    model_call_query: ModelCallQuery,
    model_calls: ModelCallListResponse,
    audit_events: AuditEventListResponse,
    agent_definition_scope: AgentDefinitionScopeQuery,
    agent_definition_list: AgentDefinitionListResponse,
    effective_agent_definition_list: EffectiveAgentDefinitionListResponse,
    agent_definition_create: CreateAgentDefinitionRequest,
    agent_definition_update: UpdateAgentDefinitionRequest,
    agent_definition_mutation: AgentDefinitionMutationResponse,
    devices: device::DeviceListResponse,
    knowledge_mirror: KnowledgeMirrorRegenerateResponse,
}

/// One HTTPS git credential lookup on the turn's private IPC socket.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct GitCredentialRequest {
    pub protocol: String,
    pub host: String,
    pub path: Option<String>,
    pub username: Option<String>,
    /// The directory git ran the helper in: the repository asking, which
    /// decides the operator's directory-conditional configuration.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub directory: Option<String>,
}

/// An absent credential makes git continue without this helper's answer.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct GitCredentialResponse {
    pub username: Option<String>,
    pub password: Option<String>,
}

/// What a program asks of a stored login, by the name the login is listed as,
/// on the private IPC socket of the run it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct LoginFetchRequest {
    pub name: String,
    pub part: LoginPart,
    /// The call the program belongs to, as that call's environment names it
    /// where the person allowed the call a login once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub call: Option<Uuid>,
}

/// The part of a login a program asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoginPart {
    /// What signs in: the password, token or key, and for one-time codes the
    /// code that holds now.
    Value,
    /// The user name or address kept with it.
    Username,
}

/// The part asked for, or why the program is not given it.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoginFetchResponse {
    Given(String),
    Refused(String),
}

/// One request to sign a git payload on the host, from the sandboxed git's
/// signing program over the turn's private IPC socket, in the operator's
/// signing format. The payload is base64-encoded.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "format", rename_all = "snake_case")]
pub enum GitSignRequest {
    /// `ssh-keygen -Y sign`: the signing namespace git names (`git`) and the
    /// public key git was configured with.
    Ssh {
        namespace: String,
        public_key: String,
        payload: String,
    },
    /// `gpg -bsau <key>`: the key git names.
    Openpgp { key: String, payload: String },
}

/// The armoured signature for the payload, or the refusal that explains why
/// the host did not sign. An OpenPGP signature comes with the signer's
/// status lines, which git reads to confirm the signature was made.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct GitSignResponse {
    pub signature: Option<String>,
    pub status: Option<String>,
    pub refusal: Option<String>,
}

/// How long a login is kept. One with none of these is kept until somebody
/// removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KeptUntil {
    /// Until this moment.
    Date { at: chrono::DateTime<Utc> },
    /// Until this conversation is archived or deleted.
    Conversation { session_id: Uuid },
    /// Until this schedule has made its last run or is deleted.
    Schedule { schedule_id: Uuid },
}

/// What is kept with a login beside its value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct LoginDetails {
    /// What the login is for, in the words of whoever stored it.
    #[serde(default)]
    pub purpose: Option<String>,
    /// The user name or address it signs in with.
    #[serde(default)]
    pub username: Option<String>,
    /// The ids of the agents that may use it. Left out, any agent may, as far
    /// as its own permissions let it; an empty list lets none.
    #[serde(default)]
    pub agents: Option<Vec<String>>,
    /// Whether an agent waits for the person's yes before it uses the login.
    /// The unrestricted preset asks nothing, so it does not wait.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub waits_for_yes: bool,
    /// When the login is removed. Left out, it is kept until somebody removes
    /// it.
    #[serde(default)]
    pub kept_until: Option<KeptUntil>,
}

/// Change what a secret is listed as and what is kept with it. Its value stays
/// as it is. With the `updated_at` it was read with in the header
/// `x-swage-secret-version`, the change of a secret that has changed since is
/// refused.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ChangeSecretRequest {
    /// What the secret is listed as from now on. Programs fetch a login by this
    /// name, and stop finding it under the old one.
    pub name: String,
    /// All that is kept with it from now on: a detail left out is cleared. An
    /// agent changes `purpose` and `username` alone, and sends the others as
    /// they stand, because they are the person's to change.
    pub details: LoginDetails,
}

/// The secret that was removed.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SecretRemovalResponse {
    pub id: Uuid,
    pub name: String,
    /// Where its value still is, in words for the person: the password store,
    /// file or environment variable it was read from, which Swage did not
    /// clear. Absent where the value was removed too.
    pub value_left_in: Option<String>,
}

/// What became of an agent's request for a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoginRequestState {
    /// The person has not answered it.
    Waiting,
    /// The person stored the login.
    Stored,
    /// The person said no.
    Declined,
}

impl LoginRequestState {
    /// The stored and wire spelling: the serde name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Stored => "stored",
            Self::Declined => "declined",
        }
    }
}

impl std::str::FromStr for LoginRequestState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        [Self::Waiting, Self::Stored, Self::Declined]
            .into_iter()
            .find(|state| state.as_str() == s)
            .ok_or_else(|| format!("unknown login request state '{s}'"))
    }
}

/// A login an agent asked the person to store. It holds what the agent said
/// of the login and never the login's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct LoginRequest {
    pub id: Uuid,
    pub session_id: Uuid,
    pub turn_id: Option<Uuid>,
    /// The agent that asked, which is among those that may use the login once
    /// it is stored.
    pub agent_id: String,
    /// What the agent would have the login listed as.
    pub name: String,
    /// What the agent said it is for.
    pub purpose: String,
    /// The kind of login it asked for, as `material_kind` names one.
    pub material_kind: String,
    pub username: Option<String>,
    /// The one website it is for, where the agent named one.
    pub site: Option<String>,
    pub state: LoginRequestState,
    /// The stored login, while it is kept.
    pub secret_id: Option<Uuid>,
    pub created_at: chrono::DateTime<Utc>,
    pub settled_at: Option<chrono::DateTime<Utc>>,
}

impl LoginRequest {
    /// Whether it asks for a login called `name`. A login's name goes without
    /// regard to case.
    pub fn asks_for(&self, name: &str) -> bool {
        self.name.trim().to_lowercase() == name.trim().to_lowercase()
    }

    /// Whether a login serves what it asks for: one of its name and kind, that
    /// can be used where the agent needs it. One kept for a website is typed
    /// there alone, and one at the `global` scope on any site and by any
    /// program.
    pub fn is_served_by(
        &self,
        name: &str,
        material_kind: &str,
        (scope_kind, scope_id): (&str, Option<&str>),
    ) -> bool {
        let where_needed = match scope_kind {
            "global" => true,
            "site" => self.site.is_some() && self.site.as_deref() == scope_id,
            _ => false,
        };
        where_needed && self.asks_for(name) && self.material_kind == material_kind
    }
}

/// Whose waiting requests a listing gives.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct LoginRequestQuery {
    /// One conversation's; every conversation's where none is named.
    #[serde(default)]
    pub session_id: Option<Uuid>,
}

/// The logins agents are waiting for the person to store, oldest first.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct LoginRequestListResponse {
    pub requests: Vec<WaitingLoginRequest>,
}

/// A login an agent is waiting for, as the person is asked about it.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct WaitingLoginRequest {
    #[serde(flatten)]
    pub request: LoginRequest,
    /// The login of the same name the person already has, which does not settle
    /// the request: the agent that asked may not use it, or it is not what the
    /// agent asked for.
    pub already_stored: Option<SecretResponse>,
    /// Whether `already_stored` is of the kind asked for and can be used where
    /// the agent needs it. `allow_stored_login` then lets the agent use it.
    /// Where it is false, the login the person enters needs another name.
    pub already_stored_fits: bool,
}

/// Let the agent that asked for a login use one the person already has.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct AllowStoredLoginRequest {
    /// The login the person was shown with the request, as `already_stored`.
    pub secret_id: Uuid,
}

/// The login the person entered for an agent's request.
#[derive(Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct StoreRequestedLoginRequest {
    pub name: String,
    pub value: String,
    pub material_kind: String,
    /// The one website the login may be entered on. Left out, it is kept for
    /// any program or website an allowed agent signs in to.
    #[serde(default)]
    pub site: Option<String>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub details: LoginDetails,
}

/// Store a secret.
///
/// A secret is a login unless its kind is `provider_key`, `channel_token`,
/// `device_credential`, `shared_token`, `plugin_secret`, `oauth_access_token`
/// or `oauth_refresh_token`. The gateway or a plugin uses those directly, and
/// they are never typed on a website or fetched by a program. A login goes
/// where its scope says: `global`, on any website and to any program that
/// fetches it; `site`, on that one site and no other, not even a subdomain of
/// it, and to no program; any other scope, neither. A `totp_secret` is given
/// out as the code valid at that moment, never as the key.
///
/// No two logins can have the same name, however it is capitalised.
///
/// With the header `x-swage-separate-login`, one that would answer an agent's
/// waiting request for a login is refused.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct CreateSecretRequest {
    /// What the secret is listed as.
    pub name: String,
    /// What the credential is: `token`, `password`, `totp_secret`, `ssh_key`,
    /// `provider_key`, `channel_token`, `device_credential`, `plugin_secret`,
    /// or a name of your own for another kind. The kinds from `provider_key`
    /// on are ones Swage uses itself and enters on no website.
    pub material_kind: String,
    /// Whose the secret is. An agent stores one only as `agent`, and may
    /// grant only such a secret to a plugin; `operator` is the person's own.
    pub owner_kind: String,
    /// Where the value lives: `managed`, kept by the gateway, which needs
    /// `value`; or `env`, `file` or `command`, read from the gateway's
    /// environment, from a file on its host or from what a command prints
    /// there, which needs `external_reference`. An agent stores only a
    /// `managed` secret, which becomes a `command` one where a login is saved
    /// in the person's own password store.
    pub backend_kind: String,
    /// What the secret is for: `global` for anything in the installation,
    /// `plugin` for the one plugin `scope_id` names, `site` for the one
    /// website it may be entered on, or `provider` for a model provider's
    /// key, which is given to no plugin or website. `provider` does not hold
    /// the key to the provider `scope_id` names: any provider the person's
    /// configuration points at the key sends it.
    pub scope_kind: String,
    /// The plugin or provider the scope names, or for `site` the website's
    /// address alone: its scheme, host and any port, such as
    /// `https://example.org`, with no page. Left out for `global`.
    pub scope_id: Option<String>,
    /// Notes kept with the secret and shown with it. For `file`, a
    /// `json_pointer` here names the JSON field of the file to read.
    #[ts(optional, type = "unknown | null")]
    pub metadata: Option<Value>,
    /// The value to keep, for a `managed` secret.
    pub value: Option<String>,
    /// The environment variable's name for `env`, the file's path for
    /// `file`, or the command line for `command`.
    pub external_reference: Option<String>,
    /// What is kept with a login beside its value.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub details: LoginDetails,
}

/// The header, set to anything, with which `POST /api/secrets` adds a login
/// that nobody asked for. An addition that would answer an agent's waiting
/// request is then refused. Without it, the login answers the request.
pub const SEPARATE_LOGIN_HEADER: &str = "x-swage-separate-login";

/// The header that carries, to `PUT /api/secrets/{id}/details`, the
/// `updated_at` the secret had when it was read. The change is refused where
/// the secret has changed since. Without it, the change is made whatever the
/// secret has become.
pub const SECRET_VERSION_HEADER: &str = "x-swage-secret-version";

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct RotateSecretRequest {
    /// The new value, for a `managed` secret and for a login that was saved in
    /// the person's own password store. That login's value is saved there
    /// again, in an entry of its own, and the secret is read from it. A value
    /// that is empty, or that does not suit the secret's kind, is refused and
    /// the stored one stays.
    pub value: Option<String>,
    /// Where an `env`, `file` or `command` secret is read from now on. An
    /// agent cannot change it, and it is refused for a login that was saved in
    /// the person's own password store, which stays there.
    pub external_reference: Option<String>,
    /// Replaces the notes kept with the secret; left out, they stay.
    #[ts(optional, type = "unknown | null")]
    pub metadata: Option<Value>,
}

pub const MAX_GENERATED_SECRET_LENGTH: usize = 1024;

/// Make a secret's value and store it. The value is shown to nobody. A password
/// for one website has `material_kind` `password`, `scope_kind` `site` and the
/// site's address in `scope_id`, and is typed on that site and no other.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct GenerateSecretRequest {
    /// What the secret is listed as.
    pub name: String,
    /// What the credential is, which decides the form of the value: `token`,
    /// `provider_key`, `channel_token`, `device_credential`, `plugin_secret`,
    /// `password` or `totp_secret`. No other kind can be generated.
    pub material_kind: String,
    /// Whose the secret is. An agent stores one only as `agent`, and may
    /// grant only such a secret to a plugin; `operator` is the person's own.
    pub owner_kind: String,
    /// What the secret is for: `global` for anything in the installation,
    /// `plugin` for the one plugin `scope_id` names, `site` for the one
    /// website it may be entered on, or `provider` for a model provider's
    /// key, which is given to no plugin or website. `provider` does not hold
    /// the key to the provider `scope_id` names: any provider the person's
    /// configuration points at the key sends it.
    pub scope_kind: String,
    /// The plugin or provider the scope names, or for `site` the website's
    /// address alone: its scheme, host and any port, such as
    /// `https://example.org`, with no page. Left out for `global`.
    pub scope_id: Option<String>,
    /// Requested total length. Shorter values are raised to the minimum for
    /// the material kind. The default is 32 characters.
    #[schemars(range(max = MAX_GENERATED_SECRET_LENGTH))]
    #[ts(optional, type = "number | null")]
    pub length: Option<usize>,
    /// Notes kept with the secret and shown with it.
    #[ts(optional, type = "unknown | null")]
    pub metadata: Option<Value>,
    /// What is kept with a login beside its value.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub details: LoginDetails,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct SecretValidationResponse {
    pub id: Uuid,
    pub valid: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SecretResponse {
    pub id: Uuid,
    pub name: String,
    pub material_kind: String,
    pub owner_kind: String,
    pub backend_kind: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub reference: String,
    /// Where an `env`, `file` or `command` secret's value is read from: the
    /// environment variable's name, the file's path on the gateway host or
    /// the command line run there. Absent for a managed secret, whose value
    /// the gateway holds.
    pub external_reference: Option<String>,
    /// Whether its value is in the person's own password store, where the
    /// commands they have set now replace and remove it.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub in_own_store: bool,
    #[ts(type = "unknown")]
    pub metadata: Value,
    pub status: String,
    pub created_at: chrono::DateTime<Utc>,
    pub updated_at: chrono::DateTime<Utc>,
    pub revoked_at: Option<chrono::DateTime<Utc>>,
    pub details: LoginDetails,
    /// When its value was last read to be used, by whatever used it.
    pub last_used_at: Option<chrono::DateTime<Utc>>,
    /// The part of Swage that takes a secret of this kind and presents it
    /// itself. Such a secret is given to no agent and no program one runs;
    /// one without this is a login they may be allowed to use.
    pub presented_by_swage: Option<String>,
    pub revealed_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct SecretListResponse {
    pub secrets: Vec<SecretResponse>,
    /// The active secrets among them that need the person's attention, and what
    /// may be left in the person's own password store.
    pub problems: Vec<SecretProblem>,
    pub managed_backend: ManagedSecretEncryptionDiagnostics,
}

/// A stored secret that cannot be used, or that Swage does not hide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct SecretProblem {
    pub secret_id: Uuid,
    pub name: String,
    pub kind: SecretProblemKind,
    /// What is wrong and what can be done about it, in words for the person.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecretProblemKind {
    /// Its value cannot be read, so what needs it may not work.
    Unreadable,
    /// Its value is so short that it is left as it is wherever it appears.
    TooShortToHide,
    /// A value is left in the person's own password store, or may be. Either a
    /// login's time has come and the commands that work the store have changed
    /// since it was saved, so it was not removed. Or the login was removed,
    /// replaced or not saved to the end, and its entry could not be seen to
    /// go; `secret_id` is then the notice's own, and removing that clears the
    /// notice.
    LeftInOwnStore,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ManagedSecretEncryptionDiagnostics {
    pub status: String,
    pub detail: String,
    pub key_source: Option<String>,
}
