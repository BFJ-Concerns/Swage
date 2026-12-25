//! How freely an agent runs, as the person chose it.
//!
//! One setting, kept where it always was: the install's configuration, a
//! topic's over it, and the session's own stored choice over both. Its
//! values are the ways an agent can run, and what each lets a run have is
//! `swage_tool::run_access::RunAccess::standing`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use uuid::Uuid;

use super::question::{AnswerScope, QuestionSubject};

/// How freely an agent runs.
///
/// `Workspace` is the default for ever, because it is what a setting nobody
/// wrote has always meant: a release that starts new installs on another way
/// writes that way into their configuration, so an install that upgrades
/// keeps what it had.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    /// Only what the person gave it. It cannot take more; it can ask.
    #[default]
    Workspace,
    /// Reads, searches and browses; refuses to act, and asks nothing.
    ReadOnly,
    /// What the person gave it, and whatever else it names, with nobody
    /// asked but for what waits for a yes.
    TakesWhatItNeeds,
    /// Everything, with nobody asked but for what waits for a yes.
    UnrestrictedButAsks,
    /// Asks nothing and runs without the sandbox, within its grants.
    Unrestricted,
}

impl PermissionPreset {
    /// The way a new install starts on, offered first as it is set up and
    /// written into its configuration.
    pub const NEW_INSTALL: Self = Self::Workspace;

    /// Capture the initial selection when opening a session. Subsequent turns
    /// take the session's stored selection, even if a default has changed.
    pub fn for_new_session(install: Self, topic: Option<Self>) -> Self {
        topic.unwrap_or(install)
    }

    /// The way's name as the person reads it, on the page
    /// (`ways-of-running.ts` in the frontend) and in a record.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Workspace => "Only what you gave it",
            Self::ReadOnly => "Read-only",
            Self::TakesWhatItNeeds => "Gets what it needs",
            Self::UnrestrictedButAsks => "No limits, but asks about the short list",
            Self::Unrestricted => "No limits",
        }
    }

    /// Whether this way holds an agent to less than `other` does: what a
    /// session is moved to with its work stopped first, and which of two
    /// ways work handed from one agent to another runs under.
    pub fn is_narrower_than(self, other: Self) -> bool {
        self.freedom() < other.freedom()
    }

    fn freedom(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::Workspace => 1,
            Self::TakesWhatItNeeds => 2,
            Self::UnrestrictedButAsks => 3,
            Self::Unrestricted => 4,
        }
    }

    pub fn allows_changes(self) -> bool {
        self != Self::ReadOnly
    }

    /// Ask through the question surface before storing this switch, unless
    /// the person has already chosen to skip its confirmation. That answer
    /// covers only a deliberate switch, never a sandbox startup failure.
    pub fn needs_switch_confirmation(self, next: Self) -> bool {
        self != next && next == Self::Unrestricted
    }
}

/// Whether a new install still waits for the person to say how its agents
/// run, and what is offered them first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SetupResponse {
    /// Whether nobody has answered yet. Never so for an install that was in
    /// use before it was upgraded, or whose configuration already says.
    pub waiting: bool,
    /// Offered first and already chosen, and what skipping the question
    /// writes ([`PermissionPreset::NEW_INSTALL`]).
    pub offered_first: PermissionPreset,
}

/// The person's answer to what a new install asks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[ts(optional_fields = nullable)]
pub struct AnswerSetupRequest {
    /// How agents run in new sessions from now on. Absent where the person
    /// skipped the question, which writes what was offered first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_preset: Option<PermissionPreset>,
}

/// Switch a session's preset. A switch to unrestricted that no remembered
/// answer covers is not made here: the response names the question that
/// confirms it, answered like any other through `/api/approvals`, and the
/// switch is made when the person allows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SwitchPermissionPresetRequest {
    pub preset: PermissionPreset,
}

/// A session's preset, or the confirmation a switch is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PermissionPresetResponse {
    /// The preset the session now runs under.
    Current { preset: PermissionPreset },
    /// The switch waits on the person's answer to the question `approval_id`,
    /// with this subject and these scopes. It stays pending, for every
    /// client, until the question is answered.
    ConfirmationRequired {
        /// The preset the session runs under while it waits.
        current_preset: PermissionPreset,
        /// The preset taking effect if the person confirms the switch.
        preset: PermissionPreset,
        approval_id: Uuid,
        subject: QuestionSubject,
        offered: Vec<AnswerScope>,
        prompt: String,
    },
}
