//! The judge seam: who answers for a request a session's grants do not cover.
//!
//! A tool call that reaches beyond the session's grants — a filesystem
//! location outside its granted locations — needs someone to answer for it.
//! A judging plugin sees the call and the agent's stated justification and
//! says yes or no with a reason. In an attended session it decides confident
//! cases and passes uncertain or unavailable judgements to the person. In an
//! unattended session nobody is watching, so without a yes — a refusal or an
//! unreadable verdict — the request fails closed and the model is told why.
//! The judge is off unless the operator switches it on; while it is off, an
//! attended request goes straight to the person, an unattended one is left
//! with them, and neither leaves a judgement in the record.
//!
//! The agent runtime owns the seam and the fail-closed rule; what judges, and
//! how, is the caller's: the gateway supplies a [`RequestJudge`] backed by its
//! selected plugin and records every judgement in the audit trail.
//! A judged yes covers that one request and nothing else — it never widens
//! the session's grants.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

/// The parameter an agent attaches to a call to say why it reaches beyond
/// its grants. Tools that may reach outside the session's granted locations
/// declare it in their schema; the judge reads it from the call's arguments.
pub const JUSTIFICATION_PARAMETER: &str = "justification";

/// What a tool's schema says of [`JUSTIFICATION_PARAMETER`]. It holds for
/// every session that reads it, whoever answers for its requests: the
/// person, the judge when one is switched on, or nobody, when none is.
pub const JUSTIFICATION_DESCRIPTION: &str = "Why this file is needed, in one or two sentences, \
     when it lies outside the session's granted locations. It is kept in the session's record \
     with the request, and a judge configured to answer such requests weighs it; a person asked \
     to allow the request sees the location, not this reason.";

pub use swage_protocol::plugin::isolate::{JudgeRequest, RequestedReach};

/// What the judge decided, or why it could not decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgeVerdict {
    /// This one request may proceed.
    Allowed,
    /// The request may not proceed.
    Refused,
    /// No judgement was made: no judge is configured, the plugin could not be
    /// reached, or its reply was unreadable. Treated as a refusal.
    Unavailable,
}

impl JudgeVerdict {
    /// The verdict's recorded name.
    pub fn as_str(&self) -> &'static str {
        match self {
            JudgeVerdict::Allowed => "allowed",
            JudgeVerdict::Refused => "refused",
            JudgeVerdict::Unavailable => "unavailable",
        }
    }
}

/// One judgement: the verdict, confidence, the judge's reason, and the
/// plugin that gave it (absent when none did).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub verdict: JudgeVerdict,
    /// Whether the judge can decide without asking the person.
    pub confident: bool,
    pub reason: String,
    pub judge: Option<String>,
}

impl Judgement {
    /// A judgement no plugin made, with the reason none could.
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            verdict: JudgeVerdict::Unavailable,
            confident: false,
            reason: reason.into(),
            judge: None,
        }
    }
}

/// Decides whether a request beyond the session's grants may proceed.
#[async_trait]
pub trait RequestJudge: Send + Sync {
    async fn judge(&self, request: JudgeRequest) -> Judgement;

    /// Whether the operator has switched this judge on. One that is off
    /// answers nothing and leaves nothing in the record: an attended
    /// request goes straight to the person, and an unattended one is left
    /// with them.
    fn is_configured(&self) -> bool {
        true
    }
}

pub type SharedRequestJudge = Arc<dyn RequestJudge>;

/// Characters of a turn's task the judge reads; a longer task is cut here,
/// its tail marked.
pub const TASK_EXCERPT_CHARS: usize = 2000;

/// The turn's task as the judge reads it: its opening `TASK_EXCERPT_CHARS`
/// characters, marked where a longer task was cut.
pub fn task_excerpt(task: &str) -> String {
    if task.chars().count() <= TASK_EXCERPT_CHARS {
        task.to_owned()
    } else {
        let head: String = task.chars().take(TASK_EXCERPT_CHARS).collect();
        format!("{head}…")
    }
}

/// The justification a call carries, read from its arguments.
pub fn justification_from_arguments(arguments: &Value) -> Option<String> {
    arguments
        .get(JUSTIFICATION_PARAMETER)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// What the model reads when a request beyond its grants is refused.
pub(crate) fn refused_feedback(
    tool_name: &str,
    reach: &RequestedReach,
    judgement: &Judgement,
) -> String {
    let decision = match judgement.verdict {
        JudgeVerdict::Refused => "the judge refused it",
        JudgeVerdict::Allowed | JudgeVerdict::Unavailable => "no judge could allow it",
    };
    match reach {
        RequestedReach::Location { path, access } => format!(
            "Tool error: `{tool_name}` may not {access} `{path}`: the location lies outside this \
             session's granted locations and {decision} ({}). The call did not run. Work within \
             the session's granted locations, or state in `{JUSTIFICATION_PARAMETER}` why this \
             one is needed.",
            judgement.reason
        ),
        RequestedReach::NetworkHost { host, port } => format!(
            "Tool error: `{tool_name}` may not reach `{host}:{port}`: the host is on no standing \
             list of reachable hosts and {decision} ({}). The connection was refused. Reach the \
             hosts the session may, or state in `{JUSTIFICATION_PARAMETER}` why this one is \
             needed.",
            judgement.reason
        ),
    }
}

/// What the model reads above a result the judge let through.
pub(crate) fn allowed_note(reach: &RequestedReach, judgement: &Judgement) -> String {
    match reach {
        RequestedReach::Location { path, access } => format!(
            "[The judge allowed this call to {access} `{path}` ({}). This one request ran; the \
             session's granted locations are unchanged.]",
            judgement.reason
        ),
        RequestedReach::NetworkHost { host, port } => format!(
            "[The judge allowed this connection to `{host}:{port}` ({}). This one connection \
             was made; the session's reachable hosts are unchanged.]",
            judgement.reason
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_justification_is_read_from_the_arguments_and_blank_text_is_none() {
        assert_eq!(
            justification_from_arguments(&serde_json::json!({
                "path": "/etc/hosts",
                "justification": "  the task names this file  "
            })),
            Some("the task names this file".to_owned())
        );
        assert_eq!(
            justification_from_arguments(&serde_json::json!({ "justification": "   " })),
            None
        );
        assert_eq!(
            justification_from_arguments(&serde_json::json!({ "path": "/etc/hosts" })),
            None
        );
    }

    #[test]
    fn refusal_text_names_the_tool_the_location_and_the_reason() {
        let reach = RequestedReach::Location {
            path: "/srv/data".into(),
            access: swage_protocol::client::question::LocationAccess::Write,
        };
        let refused = refused_feedback(
            "file_write",
            &reach,
            &Judgement {
                verdict: JudgeVerdict::Refused,
                confident: true,
                reason: "the task never named this path".into(),
                judge: Some("judge".into()),
            },
        );
        assert!(
            refused.contains("`file_write` may not write `/srv/data`"),
            "{refused}"
        );
        assert!(refused.contains("the judge refused it (the task never named this path)"));
        assert!(refused.contains("did not run"));

        let unavailable = refused_feedback(
            "file_read",
            &reach,
            &Judgement::unavailable("no plugin is configured"),
        );
        assert!(unavailable.contains("no judge could allow it (no plugin is configured)"));
    }
}
