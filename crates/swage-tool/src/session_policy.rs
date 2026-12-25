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
    /// Can change state outside the conversation. Where the session asks
    /// for the sandbox and the call runs outside it, a session that asks
    /// reviews each such call.
    Act,
    /// Runs commands or code that the turn's sandbox confines. Where the
    /// session asks for the sandbox and nothing confines the call, a session
    /// that asks reviews each call.
    Run,
    /// Admits code that will run outside the turn's sandbox in later turns,
    /// such as installing or enabling a plugin. The sandbox cannot confine
    /// what it admits, so a session that asks reviews each such call
    /// whether or not this turn is sandboxed.
    Admit,
}

/// Whether a call waits for the person's yes whoever attends: one that opens
/// something to later turns, or that changes what holds an agent.
pub fn needs_yes(tool: &dyn Tool, args: &Value) -> bool {
    tool.effect(args) == CallEffect::Admit || tool.changes_limits(args)
}

/// Inputs resolved for a session. The person's confirmation of a switch to
/// unrestricted precedes storing the selection. A requested sandbox that
/// fails to start still goes through the sandbox failure decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPolicy {
    pub preset: PermissionPreset,
    pub sandbox_enabled: bool,
    pub skip_questions: bool,
    pub allow_unanswered_unattended: bool,
}

/// A session's policy as one turn's dispatcher applies it to every call:
/// who can answer the turn, and whether its commands run in the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnCallPolicy {
    pub session: SessionPolicy,
    pub attendance: TurnAttendance,
    pub sandboxed: bool,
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
        let asks = match self.preset {
            PermissionPreset::Workspace
            | PermissionPreset::TakesWhatItNeeds
            | PermissionPreset::UnrestrictedButAsks => true,
            PermissionPreset::ReadOnly | PermissionPreset::Unrestricted => false,
        };
        asks && !self.skip_questions
    }

    /// Use the same grant check for dispatch and for the settings account of
    /// which tools can ask. A remembered tool answer covers only its review,
    /// and only where it is an answer to this call's own subject
    /// (`crate::approval_subject`).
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
        let effect = tool.effect(args);
        // What holds agents is changed on the person's yes in every session,
        // the read-only one and the unrestricted one too: a person who can
        // only speak to an agent must be able to change it from either. Where
        // questions are skipped there is no yes, so read-only stays as it is.
        let limits = tool.changes_limits(args) && !self.skip_questions;
        if effect != CallEffect::Observe && !self.preset.allows_changes() && !limits {
            return Err(ToolError::PermissionDenied {
                name: tool.name().into(),
                reason: PermissionDeniedReason::ReadOnlySession,
            });
        }
        if !(limits || self.reviews_calls())
            || (attendance == TurnAttendance::Unattended && !needs_yes(tool, args))
        {
            return Ok(Allowed);
        }
        // A call the session meant to sandbox that runs outside the sandbox
        // is reviewed when it can change something. A sandbox the
        // configuration switched off is a relaxation of that check alone,
        // so it adds no review. A call admitting code the sandbox cannot
        // confine is reviewed whatever the sandbox.
        let unconfined = needs_yes(tool, args)
            || (effect != CallEffect::Observe && self.sandbox_enabled && !sandboxed);
        let review = if unconfined && review == Allowed {
            RequiresApproval {
                timeout_secs: None,
                timeout_policy: None,
            }
        } else {
            review
        };
        if review != Allowed && answered(&crate::approval_subject::approval_subject(tool, args)) {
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

    /// What happens to reach nobody has answered for: a location or site
    /// outside the session's grants and remembered answers.
    pub fn unanswered<T>(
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
            (_, TurnAttendance::Unattended) if self.allow_unanswered_unattended => {
                Reach::AllowAndRecord(target, subject)
            }
            (_, TurnAttendance::Attended) if self.skip_questions => {
                Reach::AllowAndRecord(target, subject)
            }
            // Where nobody attends, the question is left with the person.
            _ => Reach::Ask(subject),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::context::ToolContext;
    use crate::permission::RequireApprovalEntry;

    struct Probe {
        name: &'static str,
        effect: CallEffect,
    }

    #[async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "probe"
        }
        fn effect(&self, _params: &Value) -> CallEffect {
            self.effect
        }
        fn changes_limits(&self, _params: &Value) -> bool {
            self.name == LIMITS.name
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }
    }

    const READ: Probe = Probe {
        name: "file_read",
        effect: CallEffect::Observe,
    };
    const WRITE: Probe = Probe {
        name: "file_write",
        effect: CallEffect::Act,
    };
    const SHELL: Probe = Probe {
        name: "shell",
        effect: CallEffect::Run,
    };
    const LIMITS: Probe = Probe {
        name: "security_settings",
        effect: CallEffect::Act,
    };
    const INSTALL: Probe = Probe {
        name: "plugin_package",
        effect: CallEffect::Admit,
    };

    fn grants(allow: &[&str], deny: &[&str], approve: &[&str]) -> PermissionConfig {
        PermissionConfig {
            allow: allow.iter().map(|tool| tool.to_string()).collect(),
            deny: deny.iter().map(|tool| tool.to_string()).collect(),
            bundles: HashMap::new(),
            require_approval: approve
                .iter()
                .map(|tool| RequireApprovalEntry {
                    tool_name: tool.to_string(),
                    timeout_secs: None,
                    timeout_policy: None,
                })
                .collect(),
        }
    }

    fn policy(preset: PermissionPreset, skip_questions: bool) -> SessionPolicy {
        SessionPolicy {
            preset,
            sandbox_enabled: true,
            skip_questions,
            allow_unanswered_unattended: skip_questions,
        }
    }

    fn check(
        policy: SessionPolicy,
        grants: &PermissionConfig,
        tool: &Probe,
        sandboxed: bool,
    ) -> Result<PermissionCheckResult, ToolError> {
        policy.check_call(
            grants,
            tool,
            &Value::Null,
            TurnAttendance::Attended,
            sandboxed,
            |_| false,
        )
    }

    fn asks(result: Result<PermissionCheckResult, ToolError>) -> bool {
        matches!(result, Ok(PermissionCheckResult::RequiresApproval { .. }))
    }

    #[test]
    fn a_read_only_session_refuses_acting_and_running_but_reads() {
        let read_only = policy(PermissionPreset::ReadOnly, false);
        let all = grants(&["*"], &[], &[]);
        assert_eq!(
            check(read_only, &all, &READ, true).unwrap(),
            PermissionCheckResult::Allowed
        );
        for tool in [&WRITE, &SHELL] {
            assert!(matches!(
                check(read_only, &all, tool, true),
                Err(ToolError::PermissionDenied {
                    reason: PermissionDeniedReason::ReadOnlySession,
                    ..
                })
            ));
        }
    }

    /// Someone who can only speak to an agent gets out of read-only by a yes,
    /// and where questions are skipped there is none to give.
    #[test]
    fn a_read_only_session_asks_before_what_holds_agents_is_changed() {
        let all = grants(&["*"], &[], &[]);
        assert!(asks(check(
            policy(PermissionPreset::ReadOnly, false),
            &all,
            &LIMITS,
            true
        )));
        assert!(matches!(
            check(
                policy(PermissionPreset::ReadOnly, true),
                &all,
                &LIMITS,
                true
            ),
            Err(ToolError::PermissionDenied {
                reason: PermissionDeniedReason::ReadOnlySession,
                ..
            })
        ));
    }

    #[test]
    fn a_workspace_session_asks_about_every_change_only_outside_the_sandbox() {
        let workspace = policy(PermissionPreset::Workspace, false);
        let all = grants(&["*"], &[], &[]);
        assert!(!asks(check(workspace, &all, &SHELL, true)));
        assert!(!asks(check(workspace, &all, &WRITE, true)));
        assert!(asks(check(workspace, &all, &SHELL, false)));
        assert!(asks(check(workspace, &all, &WRITE, false)));
        assert!(!asks(check(workspace, &all, &READ, false)));
    }

    #[test]
    fn a_sandbox_switched_off_adds_no_review() {
        let relaxed = SessionPolicy {
            sandbox_enabled: false,
            ..policy(PermissionPreset::Workspace, false)
        };
        let all = grants(&["*"], &[], &[]);
        for tool in [&READ, &WRITE, &SHELL] {
            assert!(!asks(check(relaxed, &all, tool, false)), "{}", tool.name);
        }
        let gated = grants(&["*"], &[], &["shell"]);
        assert!(asks(check(relaxed, &gated, &SHELL, false)));
    }

    #[test]
    fn admitting_code_is_asked_about_inside_the_sandbox_too() {
        let all = grants(&["*"], &[], &[]);
        let relaxed = SessionPolicy {
            sandbox_enabled: false,
            ..policy(PermissionPreset::Workspace, false)
        };
        for workspace in [policy(PermissionPreset::Workspace, false), relaxed] {
            assert!(asks(check(workspace, &all, &INSTALL, true)));
            assert!(asks(check(workspace, &all, &INSTALL, false)));
        }
        assert_eq!(
            check(
                policy(PermissionPreset::Workspace, true),
                &all,
                &INSTALL,
                true
            )
            .unwrap(),
            PermissionCheckResult::Allowed,
            "a session that skips questions admits without asking"
        );
        let unattended = |policy: SessionPolicy, tool| {
            policy
                .check_call(
                    &all,
                    tool,
                    &Value::Null,
                    TurnAttendance::Unattended,
                    true,
                    |_| false,
                )
                .unwrap()
        };
        assert!(
            matches!(
                unattended(policy(PermissionPreset::Workspace, false), &INSTALL),
                PermissionCheckResult::RequiresApproval { .. }
            ),
            "what waits for a yes waits for it with nobody there"
        );
        assert_eq!(
            unattended(policy(PermissionPreset::Workspace, false), &SHELL),
            PermissionCheckResult::Allowed,
            "nothing else is asked about in an unattended turn"
        );
    }

    #[test]
    fn relaxing_questions_never_widens_the_grants() {
        let denied = grants(&["*"], &["shell"], &["file_write"]);
        let narrow = grants(&["file_read"], &[], &[]);
        for policy in [
            policy(PermissionPreset::Unrestricted, false),
            policy(PermissionPreset::Workspace, true),
        ] {
            assert!(check(policy, &denied, &SHELL, false).is_err());
            assert!(check(policy, &narrow, &WRITE, false).is_err());
            assert_eq!(
                check(policy, &denied, &WRITE, false).unwrap(),
                PermissionCheckResult::Allowed,
                "an approval entry asks nothing when questions are relaxed"
            );
        }
    }

    #[test]
    fn an_answer_or_a_reviewed_caller_passes_the_review() {
        let workspace = policy(PermissionPreset::Workspace, false);
        let gated = grants(&["*"], &[], &["file_write"]);
        let answered = workspace.check_call(
            &gated,
            &WRITE,
            &Value::Null,
            TurnAttendance::Attended,
            true,
            |_| true,
        );
        assert_eq!(answered.unwrap(), PermissionCheckResult::Allowed);
        let unattended = workspace.check_call(
            &gated,
            &WRITE,
            &Value::Null,
            TurnAttendance::Unattended,
            true,
            |_| false,
        );
        assert_eq!(unattended.unwrap(), PermissionCheckResult::Allowed);
    }

    #[test]
    fn reach_nobody_answered_for_follows_the_preset() {
        let site = || QuestionSubject::Site {
            host: "example.org".into(),
        };
        let attended = TurnAttendance::Attended;
        let unattended = TurnAttendance::Unattended;
        assert!(matches!(
            policy(PermissionPreset::Workspace, false).unanswered((), site(), attended),
            Reach::Ask(_)
        ));
        assert!(matches!(
            policy(PermissionPreset::Workspace, false).unanswered((), site(), unattended),
            Reach::Ask(_)
        ));
        assert!(matches!(
            policy(PermissionPreset::ReadOnly, true).unanswered((), site(), attended),
            Reach::Refuse(_)
        ));
        assert!(matches!(
            policy(PermissionPreset::Unrestricted, false).unanswered((), site(), unattended),
            Reach::AllowAndRecord((), _)
        ));
    }

    #[test]
    fn only_a_session_that_is_not_unrestricted_asks_for_the_sandbox() {
        assert!(policy(PermissionPreset::Workspace, false).requests_sandbox());
        assert!(policy(PermissionPreset::ReadOnly, false).requests_sandbox());
        assert!(!policy(PermissionPreset::Unrestricted, false).requests_sandbox());
    }
}
