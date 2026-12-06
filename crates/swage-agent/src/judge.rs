//! The judge seam: who answers for a request a session's grants do not cover.
//!
//! A tool call that reaches beyond the session's grants — a filesystem
//! location outside its granted locations — needs someone to answer for it.
//! The judging model sees the call and the agent's stated justification and
//! says yes or no with a reason. In an attended session it decides confident
//! cases and passes uncertain or unavailable judgements to the person. In an
//! unattended session nobody is watching, so without a yes — a refusal or an
//! unreadable verdict — the request fails closed and the model is told why.
//! The judge is off unless the operator switches it on; while it is off, an
//! attended request goes straight to the person, an unattended one is
//! refused, and neither leaves a judgement in the record.
//!
//! The agent runtime owns the seam and the fail-closed rule; what judges, and
//! how, is the caller's: the gateway supplies a [`RequestJudge`] backed by its
//! configured judging model and records every judgement in the audit trail.
//! A judged yes covers that one request and nothing else — it never widens
//! the session's grants.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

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

/// The reach a request asks for beyond the session's grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedReach {
    /// A filesystem location outside the session's granted locations.
    Location {
        path: String,
        /// `read` or `write`, as the tool reported it.
        access: String,
    },
    /// A network host a sandboxed command asked to reach that no standing
    /// list allows.
    NetworkHost { host: String, port: u16 },
}

impl RequestedReach {
    /// The reach in a few words for an audit summary: `read /srv/data`,
    /// `connect example.org:443`.
    pub fn summary(&self) -> String {
        match self {
            RequestedReach::Location { path, access } => format!("{access} {path}"),
            RequestedReach::NetworkHost { host, port } => format!("connect {host}:{port}"),
        }
    }

    /// The reach as the audit record keeps it.
    pub fn record(&self) -> Value {
        match self {
            RequestedReach::Location { path, access } => {
                serde_json::json!({ "kind": "location", "path": path, "access": access })
            }
            RequestedReach::NetworkHost { host, port } => {
                serde_json::json!({ "kind": "network_host", "host": host, "port": port })
            }
        }
    }

    /// The reach in one clause, as the judge and the record read it.
    pub fn describe(&self) -> String {
        match self {
            RequestedReach::Location { path, access } => format!(
                "{access} access to the location `{path}`, which is outside the session's \
                 granted locations"
            ),
            RequestedReach::NetworkHost { host, port } => format!(
                "a network connection to `{host}` on port {port}, which no standing list of \
                 reachable hosts allows"
            ),
        }
    }
}

/// Everything the judge is given about one request.
#[derive(Debug, Clone)]
pub struct JudgeRequest {
    pub session_id: Uuid,
    pub turn_id: Uuid,
    pub agent_id: String,
    pub tool_name: String,
    /// The call's arguments as the model sent them.
    pub arguments: Value,
    /// The agent's stated reason for the request, when it gave one.
    pub justification: Option<String>,
    /// The task the turn was given — a person's, a schedule's or a
    /// delegating agent's own words, as the turn's record holds them — the
    /// one thing the judge reads that this agent did not write, which is why
    /// it says what the request is for and never that it is permitted;
    /// `None` when the record has none.
    pub task: Option<String>,
    pub reach: RequestedReach,
}

/// What the judge decided, or why it could not decide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgeVerdict {
    /// This one request may proceed.
    Allowed,
    /// The request may not proceed.
    Refused,
    /// No judgement was made: no judge is configured, its model could not be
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
/// model that gave it (absent when none did).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub verdict: JudgeVerdict,
    /// Whether the judge can decide without asking the person.
    pub confident: bool,
    pub reason: String,
    pub judge: Option<String>,
}

impl Judgement {
    /// A judgement no model made, with the reason none could.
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
    /// request goes straight to the person, an unattended one is refused.
    fn is_configured(&self) -> bool {
        true
    }
}

pub type SharedRequestJudge = Arc<dyn RequestJudge>;

/// Characters of a turn's task the judge reads; a longer task is cut here,
/// its tail marked, so one request's judgement stays one capped completion.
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

/// What the model reads when an unattended turn asks for a location
/// beyond its grants and no judge is switched on to answer for it.
pub(crate) fn unanswered_location_feedback(tool_name: &str, path: &str, access: &str) -> String {
    format!(
        "Tool error: `{tool_name}` may not {access} `{path}`: the location lies outside this \
         session's granted locations, and in this turn nobody is asked to allow a request beyond \
         them. The call did not run. Work within the session's granted locations; if the task cannot be done \
         without this location, say so in your reply, naming the location and why it is needed."
    )
}

/// What the model reads when a read-only session refuses a location nobody
/// has answered for.
pub(crate) fn read_only_location_feedback(tool_name: &str, path: &str, access: &str) -> String {
    format!(
        "Tool error: `{tool_name}` may not {access} `{path}`: the location lies outside this \
         read-only session's granted locations, and a read-only session asks nobody to allow \
         more. The call did not run."
    )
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
            access: "write".into(),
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
            &Judgement::unavailable("no judge model is configured"),
        );
        assert!(unavailable.contains("no judge could allow it (no judge model is configured)"));
    }
}
