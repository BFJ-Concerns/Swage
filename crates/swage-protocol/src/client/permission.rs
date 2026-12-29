//! How freely an agent runs, as the person chose it.
//!
//! One setting, kept where it always was: the install's configuration, a
//! topic's over it, and the session's own stored choice over both. Its
//! values are the ways an agent can run, and what each lets a run have is
//! `swage_tool::run_access::RunAccess::standing`.
//!
//! Beside it, in the same three places, is whether what an agent would
//! change waits for the person's yes. The two together are a
//! [`PermissionChoice`].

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

    /// The way's name as the person reads it, on the page
    /// (`ways-of-running.ts` in the frontend) and in a record.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Workspace => "Only what you gave it",
            Self::TakesWhatItNeeds => "Gets what it needs",
            Self::UnrestrictedButAsks => "No limits, but asks about the short list",
            Self::Unrestricted => "No limits",
        }
    }

    /// Whether this way holds an agent to less than `other` does: what a
    /// session is moved to with its work stopped first.
    pub fn is_narrower_than(self, other: Self) -> bool {
        self.freedom() < other.freedom()
    }

    /// The one of the two that lets an agent do less.
    pub fn narrower(self, other: Self) -> Self {
        if other.is_narrower_than(self) {
            other
        } else {
            self
        }
    }

    fn freedom(self) -> u8 {
        match self {
            Self::Workspace => 0,
            Self::TakesWhatItNeeds => 1,
            Self::UnrestrictedButAsks => 2,
            Self::Unrestricted => 3,
        }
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
    /// How new sessions start now: what an answer already given chose, for a
    /// window whose own comes after it.
    pub in_force: PermissionPreset,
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

/// What the person chose for how an agent runs: how freely, and whether what
/// it would change waits for their yes first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PermissionChoice {
    pub preset: PermissionPreset,
    pub ask_before_changes: bool,
}

impl From<PermissionPreset> for PermissionChoice {
    fn from(preset: PermissionPreset) -> Self {
        Self {
            preset,
            ask_before_changes: false,
        }
    }
}

impl PermissionChoice {
    /// The choice as the person reads it.
    pub fn describe(self) -> String {
        let preset = self.preset.describe();
        if self.ask_before_changes {
            format!("“{preset}”, asking before changes")
        } else {
            format!("“{preset}”")
        }
    }

    /// What holds an agent to both: the narrower way of the two, asking
    /// before changes where either does.
    pub fn narrower(self, other: Self) -> Self {
        Self {
            preset: self.preset.narrower(other.preset),
            ask_before_changes: self.ask_before_changes || other.ask_before_changes,
        }
    }

    /// Whether moving to this from `other` holds an agent to less in either
    /// respect: a session is moved so with its work stopped first.
    pub fn narrows(self, other: Self) -> bool {
        self.preset.is_narrower_than(other.preset)
            || (self.ask_before_changes && !other.ask_before_changes)
    }
}

/// Switch a session's preset. A switch to unrestricted that no remembered
/// answer covers is not made here: the response names the question that
/// confirms it, answered like any other through `/api/approvals`, and the
/// switch is made when the person allows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct SwitchPermissionPresetRequest {
    pub preset: PermissionPreset,
    /// Whether what the agent would change waits for the person's yes after the
    /// switch, whichever the preset. Absent means it does not, so a switch that
    /// is to keep it on sends true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub ask_before_changes: Option<bool>,
}

/// A program installed on Swage's computer that runs the session's model and
/// carries out commands of its own, which its sandbox confines and not
/// Swage's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum SelfConfiningProgram {
    /// Told every limit of the session's, and holds its commands to them.
    /// They have no network unless the session has no limits.
    Codex,
    /// Told which folders its commands may change, and nothing of the
    /// private places or the network.
    Antigravity,
}

/// A session's preset, or the confirmation a switch is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PermissionPresetResponse {
    /// The preset the session now runs under.
    Current {
        preset: PermissionPreset,
        /// Whether what the agent would change waits for the person's yes.
        ask_before_changes: bool,
        /// The program the session's model runs in, where that one confines
        /// commands of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional = nullable)]
        program: Option<SelfConfiningProgram>,
    },
    /// The switch waits on the person's answer to the question `approval_id`,
    /// with this subject and these scopes. It stays pending, for every
    /// client, until the question is answered.
    ConfirmationRequired {
        /// The preset the session runs under while it waits.
        current_preset: PermissionPreset,
        /// Whether what the agent would change waits for a yes meanwhile.
        current_ask_before_changes: bool,
        /// The preset taking effect if the person confirms the switch.
        preset: PermissionPreset,
        /// What `ask_before_changes` is then.
        ask_before_changes: bool,
        approval_id: Uuid,
        subject: QuestionSubject,
        offered: Vec<AnswerScope>,
        prompt: String,
    },
}

#[cfg(test)]
mod tests {
    use super::PermissionChoice;
    use super::PermissionPreset::{TakesWhatItNeeds, Unrestricted, UnrestrictedButAsks, Workspace};

    #[test]
    fn the_narrower_preset_is_the_one_that_lets_an_agent_do_less() {
        for (one, other, narrower) in [
            (Workspace, TakesWhatItNeeds, Workspace),
            (Workspace, Unrestricted, Workspace),
            (TakesWhatItNeeds, UnrestrictedButAsks, TakesWhatItNeeds),
            (UnrestrictedButAsks, Unrestricted, UnrestrictedButAsks),
            (Unrestricted, Unrestricted, Unrestricted),
        ] {
            assert_eq!(one.narrower(other), narrower);
            assert_eq!(other.narrower(one), narrower);
        }
    }

    /// Neither of two choices need hold an agent to less in both respects.
    #[test]
    fn two_choices_together_hold_an_agent_to_the_less_of_each() {
        let asking = PermissionChoice {
            preset: Unrestricted,
            ask_before_changes: true,
        };
        let both = PermissionChoice {
            preset: Workspace,
            ask_before_changes: true,
        };
        assert_eq!(asking.narrower(Workspace.into()), both);
        assert_eq!(PermissionChoice::from(Workspace).narrower(asking), both);
    }
}
