//! Context-assembly reports exposed to client inspectors.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::provider_account::ProviderVisibleSummary;
use super::settings::RequireApprovalEntry;
use super::turn_graph::TurnGraphAccount;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct AssemblyReport {
    pub assembly_name: String,
    pub elements: Vec<ElementReport>,
    /// Skills whose instructions the turn's first request carried whole,
    /// ahead of the conversation or in it, in assembly order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub loaded_skills: Vec<String>,
    pub total_tokens: usize,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub provider_attempts: Vec<ProviderAttemptRecord>,
    pub budget: Option<usize>,
    pub budget_remaining: Option<isize>,
    /// The definition of each tool sent with the turn's requests, which a
    /// provider is sent apart from `elements` and `total_tokens` leaves out.
    /// Empty in a record made before they were measured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub tool_definitions: Vec<ToolDefinitionReport>,
    /// Which turn's opening the turn's requests began with. Absent where a
    /// conversation's opening is built again for each turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<OpeningAccount>,
    pub compaction_applied: Vec<CompactionRecord>,
    pub warnings: Vec<String>,
    pub errors: Vec<AssemblyError>,
    /// Baseline elements the assembly script renounced by name, with the
    /// reason it gave. An element absent from the assembled context and
    /// absent from this list is a floor breach, not a choice.
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub declared_omissions: Vec<DeclaredOmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_tool_permissions: Option<EffectiveToolPermissions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_scope: Option<ToolScope>,
    /// The turn-graph revision the turn ran under and what filled its
    /// slots — the kernel's own implementation, a plugin, or a workflow —
    /// with the hooks attached and the branches that shadowed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_graph: Option<TurnGraphAccount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_visible: Option<ProviderVisibleSummary>,
    #[ts(type = "{ secs: number; nanos: number }")]
    pub duration: std::time::Duration,
}

/// What the definition of one tool adds to each request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolDefinitionReport {
    pub name: String,
    /// Estimated as the elements' tokens are.
    pub token_count: usize,
}

/// What a turn's requests held ahead of the conversation, and what the turn
/// said had changed since that was first sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct OpeningAccount {
    /// The turn that first sent this opening: the turn itself where it
    /// opened afresh.
    pub first_sent_by: Uuid,
    /// Why that turn opened afresh.
    pub opened_for: OpeningReason,
    /// What had changed, each by what it is about, that this turn told the
    /// model after the conversation so far. A turn that opened afresh tells
    /// only of a skill loaded in the conversation and since switched off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub told: Vec<String>,
}

/// Why a turn sent a new opening and not the one its conversation had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum OpeningReason {
    /// The conversation had none.
    First,
    /// Another model answers now, which holds nothing of what the last one
    /// was sent.
    Model,
    /// A tool was added or its definition altered. A model can be offered a
    /// tool only among the definitions, ahead of everything else.
    Tools,
    /// A summary took the place of the earlier conversation, or messages
    /// were left out of it that told of a change since.
    Compaction,
    /// What composes the context leaves out other elements than it did.
    Assembly,
    /// What was sent before drew on something the person has since taken from
    /// the agent: a folder, the trust they gave one, or reference material.
    TakenAway,
    /// What was sent before, or what this turn would have told, holds a value
    /// stored as a secret.
    Secret,
    /// The opening as it was sent could no longer be read back, or could not
    /// be checked for stored secrets.
    Unrecoverable,
}

/// The expanded tool settings in force for this turn.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct EffectiveToolPermissions {
    /// The tools the turn's model was sent, by name. Absent from a record
    /// that kept only the rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<Vec<String>>,
    /// Names in the agent's definition that give it no tools at the start
    /// of the turn, each with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub without_effect: Vec<ToolWithoutEffect>,
    /// Deny entries that match no tool here, even through a bundle or pattern.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub unmatched_denials: Vec<String>,
    /// Starting grants by name or `*` for all tools, subject to `deny`.
    /// A run can obtain other tools by name unless denied.
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub require_approval: Vec<RequireApprovalEntry>,
}

/// A name in an agent definition's allow list that gives the agent nothing,
/// with one rule that has to change before it does. A name that takes
/// changes to several rules is listed once for each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolWithoutEffect {
    pub name: String,
    pub reason: ToolWithoutEffectReason,
}

/// Why a name in an agent definition's allow list gives the agent nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ToolWithoutEffectReason {
    /// The installation's allow rules leave the tool out of the starting
    /// grants. Only a deny rule keeps it from the agent however it runs.
    NotAllowed,
    /// One of the installation's deny rules withholds the tool.
    Denied,
    /// The configuration file of the topic or of the agent withholds the
    /// tool: by an allow list, which stands in place of the installation's
    /// and leaves the tool out, or by a deny list.
    WithheldByFile,
    /// The name is a tool bundle of the installation's. An allow list
    /// reads only the bundles its own definition sets out.
    InstallationBundle,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolScope {
    pub effective_root: std::path::PathBuf,
}

impl AssemblyReport {
    pub fn new(assembly_name: impl Into<String>) -> Self {
        Self {
            assembly_name: assembly_name.into(),
            elements: Vec::new(),
            total_tokens: 0,
            provider_attempts: Vec::new(),
            budget: None,
            budget_remaining: None,
            tool_definitions: Vec::new(),
            opening: None,
            compaction_applied: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
            loaded_skills: Vec::new(),
            declared_omissions: Vec::new(),
            effective_tool_permissions: None,
            tool_scope: None,
            turn_graph: None,
            provider_visible: None,
            duration: std::time::Duration::ZERO,
        }
    }
}

impl Default for AssemblyReport {
    fn default() -> Self {
        Self::new("default")
    }
}

/// One baseline element the assembly deliberately left out of the context.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct DeclaredOmission {
    /// The omitted element's name, as it appears in the elements projection.
    pub element: String,
    /// The reason the assembly gave for leaving it out.
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ElementReport {
    pub name: String,
    pub source: String,
    pub token_count: usize,
    pub preview: Option<String>,
    /// The element's rendered text after substitution and assembly compaction.
    pub full_text: Option<String>,
    pub priority: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_assembly: Option<NamedAssemblyReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct NamedAssemblyReport {
    pub assembly_name: String,
    pub resolved_level: String,
    pub child_elements: Vec<ElementReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct CompactionRecord {
    pub element: String,
    pub requested_strategy: String,
    pub actual_strategy: String,
    pub messages_removed: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub source_message_range: Option<(usize, usize)>,
    pub budget: Option<usize>,
    pub failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub focus: Option<String>,
    /// Every model call this succession pass made, in order: readers,
    /// synthesis, then summary. A reused diagnosis makes no call: it
    /// carries the notes and synthesis of the pass that wrote it. Ordinary
    /// succession records its summary here too.
    pub calls: Vec<SuccessionCall>,
    /// The walls a successor built for a stalled session answers and the
    /// diagnosis it carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub diagnosis: Option<DiagnosisRecord>,
    /// How long a succession pass took, in milliseconds, from its start to
    /// its successor or its failure: the time a turn spent preparing before
    /// its first request. Readers run side by side, so this can be less
    /// than the sum of the calls' own durations. Absent for a reduction
    /// other than a succession pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub duration_ms: Option<u64>,
}

/// The diagnosis behind a degradation-triggered successor, recorded so the
/// assembly report alone reconstructs the pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct DiagnosisRecord {
    /// The wall the thread's recent turns ran into, as the synthesis was
    /// told it.
    pub signal: String,
    /// Every wall in the window the signal was read over, by the record it
    /// was read from (`tool_call:<id>`, `turn:<id>`). A later turn reuses
    /// this diagnosis while its window's walls are the same set.
    pub walls: Vec<String>,
    /// The account of what went wrong, written from the readers' reports,
    /// which the successor carries after `notes`; absent when it could not
    /// be written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub synthesis: Option<String>,
    /// The notes on what the conversation established, written from the
    /// same reports, which the successor carries in place of the summarised
    /// history ahead of `synthesis`; absent when they could not be written.
    /// A turn that carries this diagnosis again carries these notes too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub notes: Option<String>,
    /// The turn whose recorded diagnosis this successor carries again,
    /// when the walls had not changed since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub reused_from_turn: Option<Uuid>,
}

/// One model call a succession pass made.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct SuccessionCall {
    pub stage: SuccessionStage,
    /// The serving model reported by the provider, or the model addressed
    /// when the provider gave no model identity.
    pub model: String,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub cost: Option<f64>,
    /// What a reader reported on its part of the history: what the part
    /// established and where the work went wrong in it. A synthesis's output
    /// is in `CompactionRecord.diagnosis.synthesis` and the notes written
    /// from the reports in `CompactionRecord.diagnosis.notes`; a summary
    /// written from the messages is carried in the successor's conversation
    /// context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub report: Option<String>,
    /// Why the call failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub failure_reason: Option<String>,
    /// The provider request the adapter reported sending for this summary,
    /// masked of every registered secret value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "unknown")]
    pub request: Option<serde_json::Value>,
    /// The text a summary call's reply carried, as it came back — a refusal's
    /// words or a cut reply included — masked of every registered secret
    /// value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub response: Option<String>,
    /// The provider's own words on why a summary call's reply stopped, when
    /// it gave any (a filter's explanation, a blocked prompt's reason),
    /// masked of every registered secret value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub provider_stop_reason: Option<String>,
    /// How long the call took, in milliseconds, from its dispatch to its
    /// reply or failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub duration_ms: Option<u64>,
}

/// Which part of succession a model call was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum SuccessionStage {
    /// A reader reporting on one part of a stalled conversation's history:
    /// what the part established and where the work went wrong in it.
    Reader,
    /// The synthesis naming the problems from the readers' reports.
    Synthesis,
    /// The summary of established conversation state.
    Summary,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct AssemblyError {
    pub assembly_name: String,
    pub error_kind: String,
    pub message: String,
    pub fallback_used: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct TurnContextResponse {
    pub turn_id: Uuid,
    pub report: AssemblyReport,
    /// The turn has not yet ended, so its record is still being written:
    /// further provider attempts and their settlements may follow.
    pub running: bool,
    /// Whether the turn's commands ran sandboxed, as the turn recorded when
    /// its tools were set up; absent until then.
    pub execution_isolation: Option<super::turn::TurnIsolationView>,
    /// What the turn cost in microcents, its hooks included; absent until
    /// that has settled, and where any call of it has no known price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub cost_microcents: Option<i64>,
    /// What is known of the settled cost, which came to at least this; absent
    /// where nothing is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number | null")]
    pub known_cost_microcents: Option<i64>,
    /// More may yet be charged to the turn, so its cost is still to come. A
    /// turn that has ended can still be waiting for the calls of its hooks.
    pub cost_pending: bool,
    /// What plugins and saved workflows changed in the turn, in the order
    /// they changed it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub changes: Vec<TurnChange>,
}

/// One change made to what a turn sent, received or ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct TurnChange {
    pub by: TurnChangeMaker,
    pub changed: TurnChangePart,
    /// The turn graph step that made the change, where a step did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// The round in which the change was made, where recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<usize>,
    /// The identifier of the affected tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// The tool the hook or step received, or the tool that produced the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// The parts that differ, as they were and as they were made, with
    /// registered secret values masked.
    #[ts(type = "unknown")]
    pub before: serde_json::Value,
    #[ts(type = "unknown")]
    pub after: serde_json::Value,
}

/// What made a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnChangeMaker {
    Plugin {
        name: String,
    },
    /// A saved workflow.
    Workflow {
        name: String,
    },
    /// Whatever serves a location where variants can stand in for one
    /// another. The audit trail says which did.
    Location {
        location: String,
    },
}

/// The part of a turn a change was made to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum TurnChangePart {
    /// A message the turn was started with.
    Message,
    /// The context the turn was assembled from.
    Context,
    /// What was asked of the model summarising earlier messages.
    SummaryRequest,
    Summary,
    /// What was sent to the model.
    Request,
    /// What the model answered.
    Reply,
    ToolCall,
    ToolRefusal,
    ToolResult,
}

/// One actual stream attempt, including the initial request and any retries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderAttemptRecord {
    pub id: String,
    pub round: usize,
    pub attempt: u32,
    /// Provider adapter that opened this attempt (for example, `anthropic`).
    pub provider: String,
    /// Swage's configured provider ID, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub model_id: String,
    /// Model output escaped this attempt into the turn before it ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub contributed_output: bool,
    /// Some of that output was words of the reply, and the turn keeps them.
    /// Words held back for a step that never got to them are not kept. A call
    /// the model made is in the turn's own record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub contributed_reply: bool,
    /// The reply is whole and the steps after the model call have yet to
    /// settle it. Still so where the turn ended before they had, and the turn
    /// then keeps none of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<_>")]
    pub reply_undecided: bool,
    /// Stable position in the provider chain, independent of retry number and
    /// cooldown order. A standalone provider uses `direct`.
    pub route_id: String,
    /// Where this attempt was sent, absent when the adapter that opened it
    /// cannot say. The destination is stated here and never inside
    /// `request`, whose shape is the provider's own.
    pub destination: Option<ProviderAttemptDestination>,
    /// Concrete provider-visible request for this attempt, omitted if secret
    /// redaction could not be completed when the attempt left.
    #[ts(optional, type = "unknown")]
    pub request: Option<serde_json::Value>,
    #[ts(type = "number")]
    pub started_at_ms: u64,
    #[ts(optional, type = "number | null")]
    pub ended_at_ms: Option<u64>,
    pub outcome: ProviderAttemptOutcome,
    /// Counts reported for this attempt, including an attempt that failed
    /// before releasing output into the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::provider::TokenUsage>,
    pub error: Option<String>,
}

/// Where a provider attempt was sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderAttemptDestination {
    /// The URL the attempt requested, without any credentials it carried or
    /// its fragment, which is never sent. A query is part of the destination
    /// and stays. Registered secret values in it are masked before the
    /// record is kept, as they are in the attempt's request.
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAttemptOutcome {
    Outstanding,
    Succeeded,
    Failed,
    Interrupted,
    /// Nothing left the gateway: the provider answers every request with
    /// the reason it cannot send, recorded as the attempt's error.
    NotSent,
}

#[cfg(test)]
mod tests {
    use super::{AssemblyReport, DeclaredOmission};

    #[test]
    fn a_declared_omission_crosses_the_wire_as_its_element_and_reason() {
        let mut report = AssemblyReport::new("focus");
        report.declared_omissions.push(DeclaredOmission {
            element: "working_norms".to_string(),
            reason: "the operator instructions carry their own".to_string(),
        });

        let serialised = serde_json::to_value(&report).expect("serialise report");
        assert_eq!(
            serialised["declared_omissions"][0]["element"],
            "working_norms"
        );
        assert_eq!(
            serialised["declared_omissions"][0]["reason"],
            "the operator instructions carry their own"
        );

        let parsed: AssemblyReport =
            serde_json::from_value(serialised).expect("a serialised report round-trips");
        assert_eq!(parsed.declared_omissions[0].element, "working_norms");
    }

    #[test]
    fn a_report_without_declared_omissions_parses_with_none_recorded() {
        let parsed: AssemblyReport = serde_json::from_value(serde_json::json!({
            "assembly_name": "default",
            "elements": [],
            "total_tokens": 0,
            "compaction_applied": [],
            "warnings": [],
            "errors": [],
            "provider_visible": null,
            "duration": {"secs": 0, "nanos": 0}
        }))
        .expect("a report omitting the field parses");

        assert!(parsed.declared_omissions.is_empty());
    }
}
