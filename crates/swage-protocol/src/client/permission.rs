//! The permission preset selected by the person in the conversation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::question::{AnswerScope, QuestionSubject};

/// How much a session asks before it acts, and how it is confined.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPreset {
    /// Works inside its granted locations without asking, sandboxed; asks
    /// at the boundary.
    #[default]
    Workspace,
    /// Reads, searches and browses; refuses to act, and asks nothing.
    ReadOnly,
    /// Asks nothing and runs without the sandbox, within its grants.
    Unrestricted,
}

impl PermissionPreset {
    /// Capture the initial selection when opening a session. Subsequent turns
    /// take the session's stored selection, even if a default has changed.
    pub fn for_new_session(install: Self, topic: Option<Self>) -> Self {
        topic.unwrap_or(install)
    }

    /// The preset's name as the person reads it.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::ReadOnly => "read-only",
            Self::Unrestricted => "unrestricted",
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

/// Switch a session's preset. A switch to unrestricted is confirmed first:
/// without `answer`, or where no remembered answer covers it, the response
/// asks for the confirmation instead of switching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct SwitchPermissionPresetRequest {
    pub preset: PermissionPreset,
    /// The person's confirmation of the switch, with the scope it is
    /// remembered for: `once`, or `everywhere` not to be asked again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub answer: Option<AnswerScope>,
}

/// A session's preset, or the confirmation a switch is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PermissionPresetResponse {
    /// The preset the session now runs under.
    Current { preset: PermissionPreset },
    /// The switch was not made: the person confirms it first, through the
    /// question with this subject and these scopes.
    ConfirmationRequired {
        preset: PermissionPreset,
        subject: QuestionSubject,
        offered: Vec<AnswerScope>,
    },
}
