//! The turn graph: the versioned declaration of the turn pipeline's steps
//! and their order, which the gateway's kernel executes. A revision is
//! validated before it activates, inspectable, diffable and recorded; a
//! revision that fails validation is recorded as failed and the last good
//! one keeps serving.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// A named step of the turn the kernel runs: what a plugin fills or
/// replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnSlot {
    /// Assembles the model's context from the turn's elements.
    ContextProgram,
    /// Summarises history into a successor when the context is over the
    /// threshold. The successor a thread takes after running into a wall is
    /// diagnosed by the provider's readers, not summarised, and stays the
    /// kernel's.
    Succession,
    /// Sends the assembled context to the model and takes its reply for one
    /// round of the turn.
    ModelCall,
    /// Runs the model's tool calls through the session's gates.
    ToolDispatch,
    /// Writes memory pages from what the conversation said.
    Curator,
    /// Judges a request the session's grants do not cover.
    Judge,
}

impl TurnSlot {
    pub const ALL: [TurnSlot; 6] = [
        TurnSlot::ContextProgram,
        TurnSlot::Succession,
        TurnSlot::ModelCall,
        TurnSlot::ToolDispatch,
        TurnSlot::Curator,
        TurnSlot::Judge,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TurnSlot::ContextProgram => "context_program",
            TurnSlot::Succession => "succession",
            TurnSlot::ModelCall => "model_call",
            TurnSlot::ToolDispatch => "tool_dispatch",
            TurnSlot::Curator => "curator",
            TurnSlot::Judge => "judge",
        }
    }
}

/// What runs in a slot's place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepFiller {
    /// The kernel's own implementation.
    Builtin,
    /// An installed plugin that provides the slot.
    Plugin { name: String },
    /// A saved workflow script, run with the step's input as its arguments;
    /// its return value is the step's output.
    Workflow { name: String },
}

/// The revision, slot implementations, hooks and branches recorded for a turn.
#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
pub struct TurnGraphAccount {
    pub revision: u32,
    pub context_program: ContextProgramAccount,
    pub succession: SuccessionAccount,
    pub hooks: TurnHookAccount,
    /// The steps added before and after the kernel's own, each naming the
    /// plugin that placed it where one did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub steps: Vec<TurnStep>,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ContextProgramAccount {
    pub filler: StepFiller,
    pub served: String,
    pub fallback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub enum SuccessionAccount {
    Removed {
        #[schemars(with = "bool", extend("const" = true))]
        #[ts(type = "true")]
        removed: RemovedStep,
    },
    Configured {
        filler: StepFiller,
        summariser: String,
        served: Option<String>,
        fallback: Option<String>,
        /// Whether an attempted summary failed before it could serve the turn.
        #[serde(default)]
        #[ts(optional, as = "Option<_>")]
        summary_failed: bool,
    },
}

/// The literal true in a revision's `{"removed": true}` record.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct RemovedStep;

impl TryFrom<bool> for RemovedStep {
    type Error = &'static str;

    fn try_from(value: bool) -> Result<Self, Self::Error> {
        value.then_some(Self).ok_or("removed must be true")
    }
}

impl From<RemovedStep> for bool {
    fn from(_: RemovedStep) -> Self {
        true
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS, JsonSchema)]
pub struct TurnHookAccount {
    pub attached: Vec<HookAttachment>,
    pub skipped: Vec<HookAttachment>,
}

/// Where a step runs when the kernel reaches its slot. Steps on the same side
/// run in declaration order. The body transforms the slot's input into its
/// output. Steps before it transform the input and steps after it transform
/// the output.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepPosition {
    Before,
    #[default]
    Body,
    After,
}

impl StepPosition {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "Serde passes the field by reference"
    )]
    fn is_body(&self) -> bool {
        *self == Self::Body
    }
}

/// One step of the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TurnStep {
    /// The step's own name in the graph, unique across the live path and
    /// its branches.
    pub id: String,
    /// The kernel site at which this step is reached.
    pub slot: TurnSlot,
    #[serde(default, skip_serializing_if = "StepPosition::is_body")]
    #[ts(optional, as = "Option<_>")]
    pub position: StepPosition,
    pub filler: StepFiller,
    /// The package whose manifest placed this step, in the graph a turn
    /// serves. The gateway sets it; a proposed revision never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub placed_by: Option<PlacementSource>,
}

impl TurnStep {
    /// Name registered by the plugin with `swage.provide.slot`. The body
    /// fills the kernel's named slot. An added step provides its own name.
    pub fn function_name(&self) -> &str {
        match self.position {
            StepPosition::Body => self.slot.as_str(),
            StepPosition::Before | StepPosition::After => &self.id,
        }
    }
}

/// A point at which a hook sees a platform event before the kernel acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookPoint {
    /// A message arriving for the session, before it is persisted.
    MessageInbound,
    /// A tool call the model raised, before the dispatcher's gates.
    ToolCall,
    TurnStart,
    TurnEnd,
}

impl HookPoint {
    pub fn as_str(self) -> &'static str {
        match self {
            HookPoint::MessageInbound => "message_inbound",
            HookPoint::ToolCall => "tool_call",
            HookPoint::TurnStart => "turn_start",
            HookPoint::TurnEnd => "turn_end",
        }
    }
}

/// What a hook may do with the event it sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    /// Sees the event; cannot change it.
    Observe,
    /// May return a rewritten event, which the kernel then checks as if it
    /// had been raised fresh.
    Rewrite,
    /// May refuse the event with a reason.
    Veto,
}

impl HookMode {
    /// Whether a manifest declaration covers all actions allowed by this attachment.
    pub fn accepts_declaration(self, declared: &str) -> bool {
        match declared {
            "observe" => self == Self::Observe,
            "rewrite" => matches!(self, Self::Observe | Self::Rewrite),
            "veto" => true,
            _ => false,
        }
    }
}

/// One position in the ordered hook chain at a point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct HookAttachment {
    pub point: HookPoint,
    /// The package to run for a direct attachment, or the default for a shared function.
    pub plugin: String,
    /// The most the selected hook may do at this position.
    pub mode: HookMode,
    /// A function name unique at this point, matching `[a-z][a-z0-9_]*`.
    /// Omit it to attach the named plugin directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
    /// The package whose manifest placed this hook, in the graph a turn
    /// serves. The gateway sets it; a proposed revision never carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub placed_by: Option<PlacementSource>,
}

/// The installed package revision whose manifest declared a placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct PlacementSource {
    pub plugin: String,
    pub revision: u32,
}

impl HookAttachment {
    /// The location both the default package and its alternatives declare in
    /// `variant_of`. Each provides a hook at this point whose declared mode
    /// covers the attachment's mode.
    ///
    /// For example, a graph can attach these two hooks in order:
    ///
    /// ```json
    /// [
    ///   {"point":"message_inbound","mode":"rewrite","function":"trim","plugin":"trim-basic"},
    ///   {"point":"message_inbound","mode":"observe","plugin":"message-counter"}
    /// ]
    /// ```
    ///
    /// Both `trim-basic` and `trim-unicode` declare
    /// `variant_of = ["hooks.message_inbound.trim"]` and provide a
    /// `message_inbound` hook in rewrite or veto mode. One runs in rewrite
    /// mode. The counter sees the message it leaves.
    ///
    /// A fresh draw chooses among serving packages enabled for the topic.
    /// With experimentation off globally or at this location, it uses
    /// `plugin` as the default. A session keeps its recorded choice across
    /// turns. If the selected package is disabled for the topic, skip this
    /// attachment, record the skip and pass the event to the next hook.
    /// Enabling the package again resumes the recorded choice.
    pub fn variant_location(&self) -> Option<String> {
        self.function
            .as_ref()
            .map(|name| format!("hooks.{}.{name}", self.point.as_str()))
    }
}

/// A sub-path that runs beside the live path from one of its steps — a
/// shadow: its outputs are recorded and compared, never served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TurnBranch {
    pub id: String,
    /// The live step this branch runs beside.
    pub from: String,
    pub steps: Vec<TurnStep>,
}

/// The declaration: the live path in order, the hooks attached, and the
/// branches that shadow it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TurnGraph {
    pub steps: Vec<TurnStep>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub hooks: Vec<HookAttachment>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub branches: Vec<TurnBranch>,
    /// Packages whose declared placements this revision does not take:
    /// their steps and hooks run only where the revision places them itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<_>")]
    pub declined_placements: Vec<String>,
}

/// The plugin the gateway ships for the succession step; installed by the
/// gateway's startup with provenance `shipped`.
pub const SHIPPED_SUCCESSION_SUMMARISER: &str = "succession-summariser";

/// The shipped context composition plugin.
pub const SHIPPED_CONTEXT_PROGRAM: &str = "context-program";

/// The shipped plugin that runs a memory curation pass.
pub const SHIPPED_MEMORY_CURATOR: &str = "memory-curator";

impl TurnGraph {
    /// The graph the kernel ships with: context composition, succession and
    /// memory curation filled by their shipped plugins, every other slot the
    /// kernel's own, no hooks, no branches. Revision 0 on every install.
    pub fn shipped() -> Self {
        Self {
            steps: TurnSlot::ALL
                .iter()
                .map(|slot| TurnStep {
                    id: slot.as_str().to_owned(),
                    slot: *slot,
                    position: StepPosition::Body,
                    filler: match slot {
                        TurnSlot::ContextProgram => StepFiller::Plugin {
                            name: SHIPPED_CONTEXT_PROGRAM.to_owned(),
                        },
                        TurnSlot::Succession => StepFiller::Plugin {
                            name: SHIPPED_SUCCESSION_SUMMARISER.to_owned(),
                        },
                        TurnSlot::Curator => StepFiller::Plugin {
                            name: SHIPPED_MEMORY_CURATOR.to_owned(),
                        },
                        _ => StepFiller::Builtin,
                    },
                    placed_by: None,
                })
                .collect(),
            hooks: Vec::new(),
            branches: Vec::new(),
            declined_placements: Vec::new(),
        }
    }
}

impl TurnGraph {
    /// Steps at one position of a kernel site, in declaration order.
    pub fn steps_at(
        &self,
        slot: TurnSlot,
        position: StepPosition,
    ) -> impl Iterator<Item = &TurnStep> {
        self.steps
            .iter()
            .filter(move |step| step.slot == slot && step.position == position)
    }

    /// The steps standing before or after a slot's own, in the graph's order.
    pub fn added_steps(&self) -> Vec<TurnStep> {
        self.steps
            .iter()
            .filter(|step| step.position != StepPosition::Body)
            .cloned()
            .collect()
    }

    /// The live step carrying `slot`, when the graph has one.
    pub fn live_step(&self, slot: TurnSlot) -> Option<&TurnStep> {
        self.steps_at(slot, StepPosition::Body).next()
    }

    /// What serves `slot`: the kernel's own implementation unless the graph
    /// fills the slot otherwise.
    pub fn filler_for(&self, slot: TurnSlot) -> StepFiller {
        self.live_step(slot)
            .map(|step| step.filler.clone())
            .unwrap_or(StepFiller::Builtin)
    }

    /// The hooks attached at `point`, in order.
    pub fn hooks_at(&self, point: HookPoint) -> Vec<HookAttachment> {
        self.hooks
            .iter()
            .filter(|hook| hook.point == point)
            .cloned()
            .collect()
    }

    /// The branches shadowing the live step `step_id`.
    pub fn branches_from(&self, step_id: &str) -> Vec<TurnBranch> {
        self.branches
            .iter()
            .filter(|branch| branch.from == step_id)
            .cloned()
            .collect()
    }
}

/// Whether a recorded revision serves, failed to activate, or was replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RevisionActivation {
    Active,
    Failed,
    Superseded,
}

/// A recorded revision of the graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TurnGraphRevision {
    pub revision: u32,
    pub graph: TurnGraph,
    pub activation: RevisionActivation,
    /// Why a failed revision was refused.
    pub failure: Option<String>,
    pub created_at: String,
}

/// Where a package's manifest asks to attach in the turn graph (its
/// `[graph]` table): an added step around a slot, or a hook at a point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GraphPlacement {
    /// An added step, its ID also the function the package registers with
    /// `swage.provide.slot`.
    Step {
        id: String,
        slot: TurnSlot,
        position: StepPosition,
    },
    /// A direct hook attachment at `point`.
    Hook { point: HookPoint, mode: HookMode },
}

/// What became of one declared placement against the active revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PlacementOutcome {
    /// Composed into the graph: turns run it wherever the package serves.
    Placed,
    /// The active revision places this step or attaches this hook itself,
    /// so the revision's placement serves and the declaration adds nothing.
    TakenByRevision,
    /// The active revision declines this package's placements.
    Declined,
    /// The placement cannot serve; `reason` says why.
    Refused { reason: String },
}

/// One placement a serving package declares, as the gateway composed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct DeclaredPlacement {
    /// The package revision that declares it.
    pub source: PlacementSource,
    pub placement: GraphPlacement,
    pub outcome: PlacementOutcome,
    /// When the gateway first reached this outcome for this declaration.
    pub since: String,
}

/// The graph as it stands: the active revision, every revision recorded,
/// the placements serving packages declare, and the graph they compose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TurnGraphResponse {
    pub active: u32,
    pub revisions: Vec<TurnGraphRevision>,
    /// Every placement declared by a package serving in some scope, in the
    /// order the gateway composes them.
    pub placements: Vec<DeclaredPlacement>,
    /// The active revision with every placed declaration composed in. A
    /// turn runs a placed step or hook only where its package serves.
    pub composed: TurnGraph,
}

/// Propose a new revision: validated, recorded, and activated if valid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct ProposeTurnGraphRequest {
    /// The whole graph to serve: the `graph` of the revision serving now, with
    /// the change made. `composed` is not that graph, since it also holds the
    /// steps and hooks that plugins place for themselves, each marked
    /// `placed_by`, and a proposal carrying one is refused. A plugin named here
    /// has to be installed and switched on, and a workflow saved in the general
    /// scope.
    pub graph: TurnGraph,
    /// The number of the revision `graph` was made from: `active`, as the
    /// turn graph gave it when that graph was read. If another revision
    /// serves by the time the proposal arrives, the proposal is refused as a
    /// conflict and nothing is recorded, because accepting it would undo a
    /// change the sender had not seen.
    pub replaces: u32,
}

/// Make a recorded revision the one that serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
pub struct ActivateTurnGraphRequest {
    /// The number of the revision this takes out of service, not of the one
    /// it puts back: `active`, as the turn graph gave it when it was read to
    /// decide on this. If another revision serves by the time the request
    /// arrives, the request is refused as a conflict and nothing changes,
    /// because accepting it would undo a change the sender had not seen.
    pub replaces: u32,
}

/// A step whose filler changed between two revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct StepRefilled {
    pub id: String,
    pub before: StepFiller,
    pub after: StepFiller,
}

/// What changed from one revision to another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS, JsonSchema)]
#[ts(optional_fields = nullable)]
pub struct TurnGraphDiff {
    pub from: u32,
    pub to: u32,
    pub steps_added: Vec<TurnStep>,
    pub steps_removed: Vec<TurnStep>,
    pub steps_refilled: Vec<StepRefilled>,
    /// Steps present in both whose position in the live path changed.
    pub steps_reordered: Vec<String>,
    pub hooks_attached: Vec<HookAttachment>,
    pub hooks_detached: Vec<HookAttachment>,
    /// Whether the attachments present in both run in a different order —
    /// order is executable, since each hook at a point sees the event as
    /// the one before left it.
    pub hooks_reordered: bool,
    pub branches_added: Vec<TurnBranch>,
    pub branches_removed: Vec<TurnBranch>,
    /// Packages whose declared placements the later revision declines and
    /// the earlier one took.
    pub placements_declined: Vec<String>,
    /// Packages whose declared placements the earlier revision declined and
    /// the later one takes.
    pub placements_readmitted: Vec<String>,
}

impl TurnGraphDiff {
    /// The structural difference between two revisions' graphs. A step is
    /// the same step across revisions when its id, slot and position match: a
    /// step whose slot changed is one removed and one added, so no change
    /// to what a step runs can read as no change.
    pub fn between(from: u32, before: &TurnGraph, to: u32, after: &TurnGraph) -> Self {
        let before_steps: Vec<&TurnStep> = before.steps.iter().collect();
        let after_steps: Vec<&TurnStep> = after.steps.iter().collect();
        let find = |steps: &[&TurnStep], id: &str| {
            steps.iter().find(|step| step.id == id).copied().cloned()
        };
        let find = |steps: &[&TurnStep], probe: &TurnStep| {
            find(steps, &probe.id)
                .filter(|found| found.slot == probe.slot && found.position == probe.position)
        };
        let steps_added = after_steps
            .iter()
            .filter(|step| find(&before_steps, step).is_none())
            .map(|step| (*step).clone())
            .collect();
        let steps_removed = before_steps
            .iter()
            .filter(|step| find(&after_steps, step).is_none())
            .map(|step| (*step).clone())
            .collect();
        let steps_refilled = after_steps
            .iter()
            .filter_map(|step| {
                let earlier = find(&before_steps, step)?;
                (earlier.filler != step.filler).then(|| StepRefilled {
                    id: step.id.clone(),
                    before: earlier.filler,
                    after: step.filler.clone(),
                })
            })
            .collect();
        let shared_before: Vec<&str> = before_steps
            .iter()
            .filter(|step| find(&after_steps, step).is_some())
            .map(|step| step.id.as_str())
            .collect();
        let shared_after: Vec<&str> = after_steps
            .iter()
            .filter(|step| find(&before_steps, step).is_some())
            .map(|step| step.id.as_str())
            .collect();
        let steps_reordered = if shared_before == shared_after {
            Vec::new()
        } else {
            shared_after
                .iter()
                .zip(shared_before.iter())
                .filter(|(after, before)| after != before)
                .map(|(after, _)| (*after).to_owned())
                .collect()
        };
        let shared_hooks_before: Vec<&HookAttachment> = before
            .hooks
            .iter()
            .filter(|hook| after.hooks.contains(hook))
            .collect();
        let shared_hooks_after: Vec<&HookAttachment> = after
            .hooks
            .iter()
            .filter(|hook| before.hooks.contains(hook))
            .collect();
        Self {
            from,
            to,
            steps_added,
            steps_removed,
            steps_refilled,
            steps_reordered,
            hooks_reordered: shared_hooks_before != shared_hooks_after,
            hooks_attached: after
                .hooks
                .iter()
                .filter(|hook| !before.hooks.contains(hook))
                .cloned()
                .collect(),
            hooks_detached: before
                .hooks
                .iter()
                .filter(|hook| !after.hooks.contains(hook))
                .cloned()
                .collect(),
            branches_added: after
                .branches
                .iter()
                .filter(|branch| !before.branches.contains(branch))
                .cloned()
                .collect(),
            branches_removed: before
                .branches
                .iter()
                .filter(|branch| !after.branches.contains(branch))
                .cloned()
                .collect(),
            placements_declined: after
                .declined_placements
                .iter()
                .filter(|name| !before.declined_placements.contains(name))
                .cloned()
                .collect(),
            placements_readmitted: before
                .declined_placements
                .iter()
                .filter(|name| !after.declined_placements.contains(name))
                .cloned()
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum StepFailureAction {
    /// Show the failure and take the site's usual fallback.
    Report,
    /// Show the failure and end the reply as failed.
    Stop,
}
