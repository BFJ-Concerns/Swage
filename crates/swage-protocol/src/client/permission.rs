//! The permission preset selected by the person in the conversation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use uuid::Uuid;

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

    /// The one of the two that lets an agent do less.
    pub fn narrower(self, other: Self) -> Self {
        let room = |preset| match preset {
            Self::ReadOnly => 0,
            Self::Workspace => 1,
            Self::Unrestricted => 2,
        };
        if room(other) < room(self) {
            other
        } else {
            self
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

#[cfg(test)]
mod tests {
    use super::PermissionPreset::{ReadOnly, Unrestricted, Workspace};

    #[test]
    fn the_narrower_preset_is_the_one_that_lets_an_agent_do_less() {
        for (one, other, narrower) in [
            (ReadOnly, Workspace, ReadOnly),
            (ReadOnly, Unrestricted, ReadOnly),
            (Workspace, Unrestricted, Workspace),
            (Unrestricted, Unrestricted, Unrestricted),
        ] {
            assert_eq!(one.narrower(other), narrower);
            assert_eq!(other.narrower(one), narrower);
        }
    }
}
