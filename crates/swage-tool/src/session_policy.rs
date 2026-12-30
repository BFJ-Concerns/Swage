//! Call admission and reach within an agent's tool grants. Each invocation,
//! including one made by another tool, checks its own call first. A granted
//! call then checks each location or browser destination it tries to reach.

use std::borrow::Cow;

use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::{
    permission::{PermissionChoice, PermissionPreset},
    question::QuestionSubject,
};

use crate::{
    permission::{PermissionCheckResult, PermissionConfig, check_permission},
    tool::Tool,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAttendance {
    Attended,
    Unattended,
}

/// Whether a tool call may run alongside neighbouring calls in the same
/// reply. Separate from [`CallEffect`], which decides whether the person is
/// asked about the call: a call that changes state outside the conversation
/// may still stand on its own (such as delegating to a helper or starting a
/// workflow run), while an observation that mutates shared session state
/// (such as browser navigation or skill activation) keeps reply order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallConcurrency {
    /// May run alongside any other non-serial call in the same reply.
    Concurrent,
    /// May run alongside non-serial calls that do not share this conflict
    /// key; calls with the same key run in reply order.
    Scoped(Cow<'static, str>),
    /// Must run alone in reply order: waits for earlier calls to finish and
    /// holds later calls until it completes.
    Serial,
}

impl CallConcurrency {
    /// Whether this call may overlap other calls without holding a conflict key.
    pub fn is_concurrent(&self) -> bool {
        matches!(self, Self::Concurrent)
    }

    /// Whether this call must run alone in reply order.
    pub fn is_serial(&self) -> bool {
        matches!(self, Self::Serial)
    }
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
    /// Acts with the person's authority. Each call needs its own yes,
    /// including when a session would otherwise skip questions.
    StandIn,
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

/// Dispatch and the account of configured reviews use the same decision.
/// A joined tool declares each effect, so the account needs no invented call.
pub(crate) fn review_grant(
    grants: &PermissionConfig,
    name: &str,
    effect: CallEffect,
    policy: Option<(&SessionPolicy, bool)>,
    changes_limits: impl FnOnce() -> bool,
) -> Result<PermissionCheckResult, ToolError> {
    let review = check_permission(grants, name)?;
    if effect == CallEffect::StandIn {
        return Ok(review.requiring_review());
    }
    let Some((session, sandboxed)) = policy else {
        return Ok(review);
    };
    if session.reviews_each(effect) {
        return Ok(review.requiring_review());
    }
    if !session.reviews_calls() {
        return Ok(PermissionCheckResult::Allowed);
    }
    // The sandbox cannot confine code admitted to later turns or changes
    // to an agent's limits. A requested sandbox that did not start also
    // leaves actions unconfined.
    if effect == CallEffect::Admit
        || changes_limits()
        || (effect != CallEffect::Observe && session.sandbox_enabled && !sandboxed)
    {
        return Ok(review.requiring_review());
    }
    Ok(review)
}

impl SessionPolicy {
    /// How the person chose for the session to run.
    pub fn permission_choice(&self) -> PermissionChoice {
        PermissionChoice {
            preset: self.preset,
            ask_before_changes: self.ask_before_changes,
        }
    }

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
        crate::operation::authority(tool, args)
            .map_or(true, |(_, effect)| self.reviews_each(effect))
    }

    fn reviews_each(self, effect: CallEffect) -> bool {
        effect == CallEffect::StandIn || (self.ask_before_changes && effect != CallEffect::Observe)
    }

    /// Use the same grant check for dispatch and for the settings account of
    /// which tools can ask. A remembered tool answer covers only its review,
    /// and only where it is an answer to this call's own subject
    /// (`crate::approval_subject`).
    ///
    /// Who attends makes no difference: a turn nobody attends leaves the
    /// question with the person. Otherwise an agent that must ask before a
    /// tool would have it unasked by making a schedule, or by delegating.
    pub fn check_call(
        &self,
        grants: &PermissionConfig,
        tool: &dyn Tool,
        args: &Value,
        sandboxed: bool,
        answered: impl FnOnce(&QuestionSubject) -> bool,
    ) -> Result<PermissionCheckResult, ToolError> {
        let (name, effect) = crate::operation::authority(tool, args)?;
        let review = review_grant(grants, name, effect, Some((self, sandboxed)), || {
            tool.changes_limits(args)
        })?;
        if review != PermissionCheckResult::Allowed
            && !self.reviews_each(effect)
            && answered(&crate::approval_subject::approval_subject(tool, args))
        {
            return Ok(PermissionCheckResult::Allowed);
        }
        Ok(review)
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
            ..Default::default()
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
        policy.check_call(grants, tool, &Value::Null, sandboxed, |_| false)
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
            (PermissionPreset::TakesWhatItNeeds, false),
            (PermissionPreset::UnrestrictedButAsks, false),
            (PermissionPreset::Unrestricted, false),
        ] {
            let asking = SessionPolicy {
                ask_before_changes: true,
                ..policy(preset, skip_questions)
            };
            let check = |tool: &Probe| {
                // A yes remembered from another call is not a yes to this one.
                asking.check_call(&all, tool, &Value::Null, true, |_| true)
            };
            for tool in [&WRITE, &SHELL, &INSTALL, &LIMITS] {
                assert!(asks(check(tool)), "{preset:?}");
            }
            assert_eq!(check(&READ).unwrap(), PermissionCheckResult::Allowed);
        }
    }

    #[test]
    fn only_no_limits_skips_the_question_about_changing_limits() {
        let all = grants(&["*"], &[], &[]);
        for preset in [
            PermissionPreset::Workspace,
            PermissionPreset::TakesWhatItNeeds,
            PermissionPreset::UnrestrictedButAsks,
        ] {
            assert!(
                asks(check(policy(preset, false), &all, &LIMITS, true)),
                "{preset:?}"
            );
        }
        let unrestricted = policy(PermissionPreset::Unrestricted, false);
        for tool in [&LIMITS, &WRITE] {
            assert_eq!(
                check(unrestricted, &all, tool, false).unwrap(),
                PermissionCheckResult::Allowed
            );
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
    fn only_an_answer_passes_the_review() {
        let workspace = policy(PermissionPreset::Workspace, false);
        let gated = grants(&["*"], &[], &["file_write"]);
        let answered = workspace.check_call(&gated, &WRITE, &Value::Null, true, |_| true);
        assert_eq!(answered.unwrap(), PermissionCheckResult::Allowed);
        assert!(asks(check(workspace, &gated, &WRITE, true)));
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
