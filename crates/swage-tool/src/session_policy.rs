//! Call admission and reach within an agent's tool grants. Each invocation,
//! including one made by another tool, checks its own call first. A granted
//! call then checks each location or browser destination it tries to reach.

use serde_json::Value;
use swage_core::{PermissionDeniedReason, ToolError};
use swage_protocol::client::{permission::PermissionPreset, question::QuestionSubject};

use crate::{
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

/// Inputs resolved for a session. The person's confirmation of a switch to
/// unrestricted precedes storing the selection. A requested sandbox that
/// fails to start still goes through the sandbox failure decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPolicy {
    pub preset: PermissionPreset,
    /// Whether each call that can change something waits for the person's
    /// yes to that call. No setting that relaxes questions and no answer
    /// remembered from another call gives it.
    pub ask_before_changes: bool,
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
            PermissionPreset::Unrestricted => false,
        };
        asks && !self.skip_questions
    }

    /// Whether a call of `tool` with `args` waits for a yes to that call
    /// alone.
    pub fn asks_each_time(&self, tool: &dyn Tool, args: &Value) -> bool {
        self.ask_before_changes && tool.effect(args) != CallEffect::Observe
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
        let asked = |review| match review {
            Allowed => RequiresApproval {
                timeout_secs: None,
                timeout_policy: None,
            },
            review => review,
        };
        if self.asks_each_time(tool, args) {
            return match attendance {
                TurnAttendance::Attended => Ok(asked(review)),
                TurnAttendance::Unattended => Err(ToolError::PermissionDenied {
                    name: tool.name().into(),
                    reason: PermissionDeniedReason::NobodyToAllowChange,
                }),
            };
        }
        let effect = tool.effect(args);
        if !self.reviews_calls() || attendance == TurnAttendance::Unattended {
            return Ok(Allowed);
        }
        // A call the session meant to sandbox that runs outside the sandbox
        // is reviewed when it can change something. A sandbox the
        // configuration switched off is a relaxation of that check alone,
        // so it adds no review. A call admitting code the sandbox cannot
        // confine is reviewed whatever the sandbox.
        let unconfined = effect == CallEffect::Admit
            || (effect != CallEffect::Observe && self.sandbox_enabled && !sandboxed);
        let review = if unconfined { asked(review) } else { review };
        if review != Allowed && answered(&crate::approval_subject::approval_subject(tool, args)) {
            return Ok(Allowed);
        }
        Ok(review)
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
            (PermissionPreset::Unrestricted, _) => Reach::AllowAndRecord(target, subject),
            (_, TurnAttendance::Unattended) if !self.allow_unanswered_unattended => {
                Reach::Refuse("No allowance covers this unattended request".into())
            }
            (_, TurnAttendance::Attended) if !self.skip_questions => Reach::Ask(subject),
            _ => Reach::AllowAndRecord(target, subject),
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
            ask_before_changes: false,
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
    fn asking_before_changes_holds_every_call_but_one_that_only_reads() {
        let all = grants(&["*"], &[], &[]);
        for (preset, skip_questions) in [
            (PermissionPreset::Workspace, false),
            (PermissionPreset::Workspace, true),
            (PermissionPreset::Unrestricted, false),
        ] {
            let asking = SessionPolicy {
                ask_before_changes: true,
                ..policy(preset, skip_questions)
            };
            let check = |tool: &Probe, attendance| {
                // A yes remembered from another call is not a yes to this one.
                asking.check_call(&all, tool, &Value::Null, attendance, true, |_| true)
            };
            for tool in [&WRITE, &SHELL, &INSTALL] {
                assert!(asks(check(tool, TurnAttendance::Attended)), "{preset:?}");
                assert!(matches!(
                    check(tool, TurnAttendance::Unattended),
                    Err(ToolError::PermissionDenied {
                        reason: PermissionDeniedReason::NobodyToAllowChange,
                        ..
                    })
                ));
            }
            for attendance in [TurnAttendance::Attended, TurnAttendance::Unattended] {
                assert_eq!(
                    check(&READ, attendance).unwrap(),
                    PermissionCheckResult::Allowed
                );
            }
        }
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
        let unattended = policy(PermissionPreset::Workspace, false).check_call(
            &all,
            &INSTALL,
            &Value::Null,
            TurnAttendance::Unattended,
            true,
            |_| false,
        );
        assert_eq!(
            unattended.unwrap(),
            PermissionCheckResult::Allowed,
            "an unattended turn admits without asking"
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
        assert!(!policy(PermissionPreset::Unrestricted, false).requests_sandbox());
    }
}
