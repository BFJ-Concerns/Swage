//! Whether this machine can run the per-turn sandbox, found once per
//! process and recorded when the finding changes.
//!
//! The gateway probes bubblewrap when it starts (`run_gateway`): present on
//! `PATH`, and able to start a sandbox here. Turns read that finding rather
//! than probe again, the web UI and `swage gateway start` show it with the
//! two ways out, and the audit trail gains a `host_sandbox_probed` record
//! whenever a start finds something other than the last one recorded — so
//! an unchanged restart adds nothing.

use axum::extract::State;
use swage_protocol::client::host::{HostSandboxProblem, HostSandboxResponse};

use crate::{error::Json, state::AppState};

/// What the probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSandbox {
    Available,
    Unavailable {
        problem: HostSandboxProblem,
        detail: String,
    },
}

impl HostSandbox {
    /// Probe this machine as the gateway's own commands would find it.
    pub fn probe() -> Self {
        let Err(error) = swage_sandbox::find_bwrap() else {
            return match swage_sandbox::probe_host() {
                Ok(()) => Self::Available,
                Err(error) => Self::Unavailable {
                    problem: HostSandboxProblem::CannotStart,
                    detail: sandbox_error_detail(error),
                },
            };
        };
        Self::Unavailable {
            problem: HostSandboxProblem::Missing,
            detail: sandbox_error_detail(error),
        }
    }

    /// Why the sandbox cannot run here, or `None` where it can.
    pub fn unavailable_detail(&self) -> Option<&str> {
        match self {
            Self::Available => None,
            Self::Unavailable { detail, .. } => Some(detail),
        }
    }

    /// The two ways out of a machine that cannot sandbox, for a person
    /// reading a refusal or a question; `None` where the sandbox runs.
    pub fn ways_out(&self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::Unavailable {
                problem: HostSandboxProblem::Missing,
                ..
            } => Some(
                "Install bubblewrap and restart the gateway, or turn the sandbox off for this install in Settings → Security.",
            ),
            Self::Unavailable {
                problem: HostSandboxProblem::CannotStart,
                ..
            } => Some(
                "Let bubblewrap start a sandbox on this machine and restart the gateway, or turn the sandbox off for this install in Settings → Security.",
            ),
        }
    }

    fn metadata(&self) -> serde_json::Value {
        match self {
            Self::Available => serde_json::json!({"available": true}),
            Self::Unavailable { problem, detail } => serde_json::json!({
                "available": false,
                "problem": problem,
                "detail": detail,
            }),
        }
    }
}

/// What happens to a turn whose sandbox is on, on a machine that cannot
/// sandbox, until a way out is taken, under the install's own configuration —
/// a topic or agent may set otherwise: where it permits it, the turn runs
/// without isolation unasked; otherwise an attended turn asks, an approval
/// lets the session's later attended turns run so unasked (a refusal is not
/// remembered), and an unattended or delegated turn fails. Then what running
/// without isolation still confines: the governor's Landlock rules, as far
/// as the running kernel's Landlock supports them.
pub fn until_then(allow_degraded_execution: bool) -> &'static str {
    if allow_degraded_execution {
        "Until then, the install's configuration (sandbox.allow_degraded_execution) lets a turn whose sandbox is on run without isolation, without asking, unless its topic or agent sets otherwise. Without isolation, Landlock keeps what commands and Python write to the turn's writable folders as far as this machine's kernel supports it; a kernel without Landlock leaves their writes unconfined."
    } else {
        "Until then, unless a topic or agent sets otherwise, a turn whose sandbox is on asks before it runs without isolation, and allowing it lets that session's later attended turns do the same without asking; an unattended or delegated turn fails. Without isolation, Landlock keeps what commands and Python write to the turn's writable folders as far as this machine's kernel supports it; a kernel without Landlock leaves their writes unconfined."
    }
}

pub(crate) const EMPTY_AGENT_NOTICE: &str = "\
Sandboxed SSH and Git over SSH use your SSH agent because the sandbox hides private keys in ~/.ssh. \
Your agent has no identities. Load a key with ssh-add in your own shell. \
The sandbox cannot write ~/.ssh/known_hosts. To trust a new host, connect from your own shell and verify its key.";

/// Check from the gateway, which may have a different agent from the
/// terminal running the status command.
pub(crate) async fn ssh_agent_empty(host: &HostSandbox, enabled: bool) -> Option<bool> {
    use swage_context::orientation::SshAgentStatus;
    if !enabled || !matches!(host, HostSandbox::Available) {
        return None;
    }
    match crate::ssh_agent::status(crate::ssh_agent::operator_socket().as_deref()).await {
        SshAgentStatus::Empty => Some(true),
        SshAgentStatus::HoldsIdentities => Some(false),
        SshAgentStatus::Unavailable | SshAgentStatus::Inconclusive => None,
    }
}

/// What a person starting or checking the gateway needs to act on.
pub fn notice(response: &HostSandboxResponse) -> Option<String> {
    if !response.sandbox_enabled {
        return None;
    }
    let Some(problem) = response.problem else {
        return (response.ssh_agent_empty == Some(true)).then(|| EMPTY_AGENT_NOTICE.to_owned());
    };
    let detail = response.detail.clone().unwrap_or_default();
    let ways_out = HostSandbox::Unavailable {
        problem,
        detail: detail.clone(),
    }
    .ways_out()?;
    let until_then = until_then(response.allow_degraded_execution);
    Some(format!(
        "This machine cannot run the sandbox: {detail}\n{ways_out}\n{until_then}"
    ))
}

fn sandbox_error_detail(error: swage_core::SandboxError) -> String {
    match error {
        swage_core::SandboxError::Unavailable { message } => message,
        other => other.to_string(),
    }
}

const ENTITY_KIND: &str = "host";
const ENTITY_ID: &str = "sandbox";
const EVENT_KIND: &str = "host_sandbox_probed";

/// Record what this start found, unless the last record already says it.
/// A first start on a machine that can sandbox records that too, so the
/// trail says when the machine stopped being able to.
pub(crate) async fn record_probe(
    state: &AppState,
    found: &HostSandbox,
) -> Result<(), swage_core::GatewayError> {
    let metadata = found.metadata();
    let last = state
        .storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            entity_kind: Some(ENTITY_KIND.into()),
            entity_id: Some(ENTITY_ID.into()),
            limit: 1,
            ..Default::default()
        })
        .await?
        .into_iter()
        .next();
    if last.is_some_and(|event| event.metadata == metadata) {
        return Ok(());
    }
    state
        .storage
        .create_audit_event(swage_storage::NewAuditEvent {
            id: format!("host-sandbox-{}", uuid::Uuid::new_v4()),
            session_id: None,
            entity_kind: ENTITY_KIND.into(),
            entity_id: ENTITY_ID.into(),
            event_kind: EVENT_KIND.into(),
            summary: match found.unavailable_detail() {
                None => "This machine can run the sandbox".into(),
                Some(detail) => format!("This machine cannot run the sandbox: {detail}"),
            },
            metadata,
        })
        .await?;
    Ok(())
}

/// `GET /api/host/sandbox` — what the gateway found at startup, and whether
/// the install asks for the sandbox.
pub async fn host_sandbox(State(state): State<AppState>) -> Json<HostSandboxResponse> {
    let found = state.host_sandbox();
    let config = state.active_config();
    let (problem, detail) = match found {
        HostSandbox::Available => (None, None),
        HostSandbox::Unavailable { problem, detail } => (Some(*problem), Some(detail.clone())),
    };
    Json(HostSandboxResponse {
        problem,
        detail,
        sandbox_enabled: config.sandbox.enabled,
        allow_degraded_execution: config.sandbox.allow_degraded_execution,
        ssh_agent_empty: ssh_agent_empty(found, config.sandbox.enabled).await,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unchanged_finding_is_recorded_once_and_a_change_again() {
        let state = crate::test_support::make_state_with_session(Vec::new())
            .await
            .0;
        let missing = HostSandbox::Unavailable {
            problem: HostSandboxProblem::Missing,
            detail: "bwrap not found on PATH".into(),
        };
        record_probe(&state, &missing).await.unwrap();
        record_probe(&state, &missing).await.unwrap();
        record_probe(&state, &HostSandbox::Available).await.unwrap();
        let records: Vec<_> = state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == EVENT_KIND)
            .collect();
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(
            records
                .iter()
                .any(|event| event.summary.contains("bwrap not found on PATH"))
        );
        assert!(
            records
                .iter()
                .any(|event| event.metadata["available"] == true)
        );
    }

    #[test]
    fn the_notice_names_a_sandbox_problem_or_a_confirmed_empty_agent() {
        let response = |problem, sandbox_enabled, allow_degraded_execution| HostSandboxResponse {
            problem,
            detail: problem.map(|_| "bwrap not found on PATH".to_owned()),
            sandbox_enabled,
            allow_degraded_execution,
            ssh_agent_empty: None,
        };
        let told = notice(&response(Some(HostSandboxProblem::Missing), true, false)).unwrap();
        assert!(told.contains("bwrap not found on PATH"), "{told}");
        assert!(told.contains("Install bubblewrap"), "{told}");
        assert!(told.contains("asks before it runs"), "{told}");
        assert!(told.contains("later attended turns do the same"), "{told}");
        assert!(
            told.contains("unless a topic or agent sets otherwise"),
            "{told}"
        );
        assert!(
            told.contains("as far as this machine's kernel supports it"),
            "{told}"
        );
        let permitted = notice(&response(Some(HostSandboxProblem::Missing), true, true)).unwrap();
        assert!(permitted.contains("without asking"), "{permitted}");
        assert!(!permitted.contains("asks before"), "{permitted}");
        assert!(notice(&response(Some(HostSandboxProblem::Missing), false, false)).is_none());
        let mut running = response(None, true, false);
        assert!(notice(&running).is_none());
        running.ssh_agent_empty = Some(false);
        assert!(notice(&running).is_none());
        running.ssh_agent_empty = Some(true);
        let warning = notice(&running).unwrap();
        for detail in ["private keys", "no identities", "ssh-add", "known_hosts"] {
            assert!(warning.contains(detail), "{warning}");
        }
        running.sandbox_enabled = false;
        assert!(notice(&running).is_none());
    }

    #[test]
    fn each_problem_names_its_own_first_way_out_and_the_relaxation() {
        for (problem, first) in [
            (HostSandboxProblem::Missing, "Install bubblewrap"),
            (HostSandboxProblem::CannotStart, "Let bubblewrap start"),
        ] {
            let ways_out = HostSandbox::Unavailable {
                problem,
                detail: String::new(),
            }
            .ways_out()
            .unwrap();
            assert!(ways_out.starts_with(first), "{ways_out}");
            assert!(ways_out.contains("Settings → Security"), "{ways_out}");
        }
        assert!(HostSandbox::Available.ways_out().is_none());
    }
}
