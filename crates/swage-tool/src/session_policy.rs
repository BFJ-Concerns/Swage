//! Call admission and reach within an agent's tool grants. Each invocation,
//! including one made by another tool, checks its own call first. A granted
//! call then checks each location or browser destination it tries to reach.

use std::path::Path;

use serde_json::Value;
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::{
    permission::PermissionPreset,
    question::{LocationAccess, QuestionSubject},
};

use crate::{
    filesystem_authority::{FilesystemAuthority, LocationDecision},
    permission::{PermissionCheckResult, PermissionConfig, check_permission},
    tool::Tool,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAttendance {
    Attended,
    Unattended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEffect {
    /// Read, search or browse, including scrolling.
    Observe,
    /// Can change state outside the conversation.
    Act,
}

/// Inputs resolved for a session. The person's confirmation of a switch to
/// unrestricted precedes storing the selection. A requested sandbox that
/// fails to start still goes through the sandbox failure decision.
pub struct SessionPolicy {
    pub preset: PermissionPreset,
    pub sandbox_enabled: bool,
    pub skip_questions: bool,
    pub allow_unanswered_unattended: bool,
}

/// The root to use for a file operation, or () for a browser destination.
/// An allowance made by policy is recorded against the subject of this call.
#[derive(Debug, PartialEq, Eq)]
pub enum Reach<T> {
    Granted(T),
    AllowAndRecord(T, QuestionSubject),
    Ask(QuestionSubject),
    Refuse(String),
}

impl SessionPolicy {
    pub fn requests_sandbox(&self) -> bool {
        self.sandbox_enabled && self.preset != PermissionPreset::Unrestricted
    }

    pub fn reviews_calls(&self) -> bool {
        self.preset == PermissionPreset::Workspace && !self.skip_questions
    }

    /// Use the same grant check for dispatch and for the settings account of
    /// which tools can ask. A remembered tool answer covers only its review.
    pub fn check_call(
        &self,
        grants: &PermissionConfig,
        tool: &dyn Tool,
        args: &Value,
        attendance: TurnAttendance,
        sandboxed: bool,
        answered: impl FnOnce(&QuestionSubject) -> bool,
    ) -> Result<PermissionCheckResult, ToolError> {
        use PermissionCheckResult::{Allowed, RequiresApproval};
        let review = check_permission(grants, tool.name())?;
        let acts = tool.effect(args) == CallEffect::Act;
        if acts && !self.preset.allows_changes() {
            return Err(ToolError::PermissionDenied {
                name: tool.name().into(),
                reason: PermissionDeniedReason::ReadOnlySession,
            });
        }
        if !self.reviews_calls() || attendance == TurnAttendance::Unattended {
            return Ok(Allowed);
        }
        let review = if acts && !sandboxed && review == Allowed {
            RequiresApproval {
                timeout_secs: None,
                timeout_policy: None,
            }
        } else {
            review
        };
        if review != Allowed
            && answered(&QuestionSubject::ToolCall {
                tool: tool.name().into(),
            })
        {
            return Ok(Allowed);
        }
        Ok(review)
    }

    pub fn location<'a>(
        &self,
        authority: &FilesystemAuthority<'a>,
        path: &'a Path,
        access: LocationAccess,
        attendance: TurnAttendance,
    ) -> Reach<&'a Path> {
        if !self.preset.allows_changes() && access == LocationAccess::Write {
            return Reach::Refuse("This session is read-only".into());
        }
        match authority.resolve(path, access) {
            LocationDecision::Granted(root) => Reach::Granted(root),
            LocationDecision::ReadOnlyWorkspace(root) => {
                Reach::Refuse(format!("Workspace {} is read-only", root.display()))
            }
            LocationDecision::Unanswered => {
                let Some(name) = path.to_str() else {
                    return Reach::Refuse(
                        "The location cannot be represented in a question".into(),
                    );
                };
                self.unanswered(
                    path,
                    QuestionSubject::Location {
                        path: name.into(),
                        access,
                    },
                    attendance,
                )
            }
        }
    }

    /// The navigation consumer supplies the normalised destination and checks
    /// the site's configured allowance and answers in the session's scope.
    pub fn site(
        &self,
        host: &str,
        attendance: TurnAttendance,
        allowed: impl FnOnce(&QuestionSubject) -> bool,
    ) -> Reach<()> {
        let site = QuestionSubject::Site { host: host.into() };
        if allowed(&site) {
            Reach::Granted(())
        } else {
            self.unanswered((), site, attendance)
        }
    }

    fn unanswered<T>(
        &self,
        target: T,
        subject: QuestionSubject,
        attendance: TurnAttendance,
    ) -> Reach<T> {
        match (self.preset, attendance) {
            (PermissionPreset::ReadOnly, _) => {
                Reach::Refuse("Outside this read-only session's allowed locations and sites".into())
            }
            (PermissionPreset::Unrestricted, _) => Reach::AllowAndRecord(target, subject),
            (_, TurnAttendance::Unattended) if !self.allow_unanswered_unattended => {
                Reach::Refuse("No allowance covers this unattended request".into())
            }
            (_, TurnAttendance::Attended) if !self.skip_questions => Reach::Ask(subject),
            _ => Reach::AllowAndRecord(target, subject),
        }
    }
}
