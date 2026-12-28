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
use swage_protocol::client::host::{
    HostSandboxGap, HostSandboxLimits, HostSandboxProblem, HostSandboxResponse,
};
use swage_protocol::client::settings::SandboxNetwork;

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

/// What this machine's kernel cannot refuse a sandboxed command, though the
/// command could act as the person through it.
pub fn cannot_refuse() -> Vec<HostSandboxGap> {
    gaps(swage_sandbox::KernelRefusals::here())
}

fn gaps(kernel: swage_sandbox::KernelRefusals) -> Vec<HostSandboxGap> {
    [
        (kernel.tcp_ports, HostSandboxGap::GatewayApi),
        (kernel.abstract_sockets, HostSandboxGap::AbstractSockets),
        (kernel.socket_paths, HostSandboxGap::LocalSockets),
    ]
    .into_iter()
    .filter_map(|(refused, gap)| (!refused).then_some(gap))
    .collect()
}

/// The sandbox settings a turn may run under: the install's, or those of a
/// topic or agent with a file of its own.
struct TurnSandbox {
    /// Where the settings are, as a person is told it.
    place: String,
    settings: swage_config::SandboxConfig,
}

/// Every setting of the sandbox some turn here runs under. A file that does
/// not load is left out: it fails its turns before they run anything.
async fn turn_sandboxes(state: &AppState) -> Vec<TurnSandbox> {
    let running = state.active_config();
    let mut found = vec![TurnSandbox {
        place: "this install".to_owned(),
        settings: running.sandbox.clone(),
    }];
    for layers in crate::settings::scope_files::scope_layers(&state.config_root) {
        let topic = match &layers.scope {
            swage_core::ScopeLocation::General => "General".to_owned(),
            swage_core::ScopeLocation::Topic(slug) => {
                match state.topic_store.get_by_slug(slug).await {
                    // Files left where a topic was.
                    Ok(None) => continue,
                    Ok(Some(topic)) => topic.display_name().to_owned(),
                    Err(_) => slug.clone(),
                }
            }
        };
        let Ok(config) = swage_config::overlay_scope_configuration(
            running.clone(),
            &state.config_root,
            &layers.scope,
            layers.agent.as_deref(),
        ) else {
            continue;
        };
        found.push(TurnSandbox {
            place: match layers.agent {
                Some(agent) => format!("agent {agent} in the topic {topic}"),
                None => format!("the topic {topic}"),
            },
            settings: config.sandbox,
        });
    }
    found
}

/// What this machine's kernel cannot refuse the sandboxed commands of some
/// turn here, under the settings as they stand.
pub(crate) async fn limits(state: &AppState) -> Option<HostSandboxLimits> {
    let gaps = cannot_refuse();
    if gaps.is_empty() {
        return None;
    }
    limits_under(
        gaps,
        matches!(state.host_sandbox(), HostSandbox::Available),
        &turn_sandboxes(state).await,
    )
}

/// `isolates` is whether the sandbox starts here. Where it does not, a turn
/// allowed to go on has the kernel's rules alone: it shares the host's
/// network whatever `sandbox.network` says, and no socket is hidden from it.
fn limits_under(
    mut gaps: Vec<HostSandboxGap>,
    isolates: bool,
    turns: &[TurnSandbox],
) -> Option<HostSandboxLimits> {
    let sandboxed: Vec<_> = turns.iter().filter(|turn| turn.settings.enabled).collect();
    if sandboxed.is_empty() {
        return None;
    }
    let open: Vec<&str> = sandboxed
        .iter()
        .filter(|turn| turn.settings.network == SandboxNetwork::Open)
        .map(|turn| turn.place.as_str())
        .collect();
    let shares_network = !isolates || !open.is_empty();
    gaps.retain(|gap| shares_network || *gap == HostSandboxGap::LocalSockets);
    let version = match gaps.last()? {
        HostSandboxGap::GatewayApi => "6.7",
        HostSandboxGap::AbstractSockets => "6.12",
        HostSandboxGap::LocalSockets => "7.1",
    };
    let finding: Vec<&str> = gaps
        .iter()
        .map(|gap| match (gap, isolates) {
            (HostSandboxGap::GatewayApi, true) => "Where the sandbox's network is open, a command an agent runs can call this gateway as you do: read stored secrets, answer approvals and change settings.",
            (HostSandboxGap::GatewayApi, false) => "Run without isolation, a command can call this gateway as you do: read stored secrets, answer approvals and change settings.",
            (HostSandboxGap::AbstractSockets, true) => "Where the network is open, it can reach programs of yours that listen on a local socket with no file, such as an X display.",
            (HostSandboxGap::AbstractSockets, false) => "It can reach programs of yours that listen on a local socket with no file, such as an X display.",
            (HostSandboxGap::LocalSockets, true) => "Whatever the network setting, the sandbox hides the local sockets it finds as it starts. A command can still reach one made later, such as Docker's when Docker restarts during a turn, and some made outside /run.",
            (HostSandboxGap::LocalSockets, false) => "Run without isolation, a command can reach your local sockets, your session bus's and Docker's among them, and start programs through them.",
        })
        .collect();
    let mut way_out = format!(
        "To close this, run Linux {version} or later with Landlock and seccomp enabled and restart the gateway."
    );
    if isolates && gaps.iter().any(|gap| *gap != HostSandboxGap::LocalSockets) {
        way_out.push_str(&format!(
            " Setting the sandbox's network to none closes what an open network leaves. It is open for {}; change it in Settings → Security, or in the topic's or agent's own config.toml.",
            named(&open)
        ));
    }
    Some(HostSandboxLimits {
        finding: finding.join(" "),
        way_out,
        gaps,
    })
}

/// How many places a notice names before it counts the rest.
const PLACES_NAMED: usize = 5;

fn named(places: &[&str]) -> String {
    match places.split_at_checked(PLACES_NAMED) {
        Some((first, rest)) if !rest.is_empty() => {
            format!("{} and {} more", first.join(", "), rest.len())
        }
        _ => places.join(", "),
    }
}

/// `limits` as the command line and the log say it.
pub(crate) fn limits_notice(limits: &HostSandboxLimits) -> String {
    format!(
        "This machine's kernel cannot fully keep sandboxed commands from acting as you. {}\n{}",
        limits.finding, limits.way_out
    )
}

/// What happens to a turn whose sandbox is on, on a machine that cannot
/// sandbox, until a way out is taken, under the install's own configuration —
/// a topic or agent may set otherwise: where it permits it, the turn runs
/// without isolation unasked; otherwise an attended turn asks, an approval
/// lets the session's later attended turns run so unasked (a refusal is not
/// remembered), and an unattended or delegated turn fails. Then what running
/// without isolation still confines: the governor's Landlock rules, as far
/// as the running kernel's Landlock supports them.
pub fn until_then(allow_degraded_execution: bool) -> String {
    let falls_back = if allow_degraded_execution {
        "Until then, the install's configuration (sandbox.allow_degraded_execution) lets a turn whose sandbox is on run without isolation, without asking, unless its topic or agent sets otherwise."
    } else {
        "Until then, unless a topic or agent sets otherwise, a turn whose sandbox is on asks before it runs without isolation, and allowing it lets that session's later attended turns do the same without asking; an unattended or delegated turn fails."
    };
    format!("{falls_back} {WITHOUT_ISOLATION}")
}

/// What Landlock still keeps a turn from that runs without isolation, and
/// the local sockets it leaves open to one: those the turn's policy names
/// (`swage_sandbox`'s `local_sockets`), which a sandboxed command reaches too.
const WITHOUT_ISOLATION: &str = "Without isolation, Landlock keeps what commands and Python write to the turn's writable folders, and keeps them from this gateway and from most of your local sockets, as far as this machine's kernel supports it; a kernel without Landlock confines neither. The sockets left open to them are your SSH agent's, those in the folders the turn was given, the system's lookups of names, and any you have listed in the security settings.";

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
    let problem = response
        .problem
        .filter(|_| response.sandbox_enabled)
        .and_then(|problem| {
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
        });
    let empty_agent = (response.sandbox_enabled
        && response.problem.is_none()
        && response.ssh_agent_empty == Some(true))
    .then(|| EMPTY_AGENT_NOTICE.to_owned());
    let notices: Vec<String> = problem
        .into_iter()
        .chain(response.limits.as_ref().map(limits_notice))
        .chain(empty_agent)
        .collect();
    (!notices.is_empty()).then(|| notices.join("\n"))
}

fn sandbox_error_detail(error: swage_core::SandboxError) -> String {
    match error {
        swage_core::SandboxError::Unavailable { message } => message,
        other => other.to_string(),
    }
}

pub(crate) const ENTITY_KIND: &str = "host";
const ENTITY_ID: &str = "sandbox";
const EVENT_KIND: &str = "host_sandbox_probed";

/// Record what this start found, unless the last record already says it.
/// A first start on a machine that can sandbox records that too, so the
/// trail says when the machine stopped being able to.
///
/// `gaps` is all the kernel cannot refuse, recorded whatever the settings
/// leave open, which change without a start.
pub(crate) async fn record_probe(
    state: &AppState,
    found: &HostSandbox,
    gaps: &[HostSandboxGap],
) -> Result<(), swage_core::GatewayError> {
    let mut metadata = found.metadata();
    if !gaps.is_empty() {
        metadata["cannot_refuse"] = serde_json::json!(gaps);
    }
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
                None if gaps.is_empty() => "This machine can run the sandbox".into(),
                None => "This machine can run the sandbox, but its kernel cannot fully keep sandboxed commands from acting as the person".into(),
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
        limits: limits(&state).await,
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
        let gaps = [HostSandboxGap::GatewayApi, HostSandboxGap::AbstractSockets];
        record_probe(&state, &missing, &[]).await.unwrap();
        record_probe(&state, &missing, &[]).await.unwrap();
        record_probe(&state, &HostSandbox::Available, &[])
            .await
            .unwrap();
        record_probe(&state, &HostSandbox::Available, &gaps)
            .await
            .unwrap();
        record_probe(&state, &HostSandbox::Available, &gaps)
            .await
            .unwrap();
        let records: Vec<_> = state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == EVENT_KIND)
            .collect();
        assert_eq!(records.len(), 3, "{records:?}");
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
        assert!(records.iter().any(|event| event.metadata["cannot_refuse"]
            == serde_json::json!(["gateway_api", "abstract_sockets"])));
    }

    fn kernel(tcp_ports: bool, abstract_sockets: bool) -> Vec<HostSandboxGap> {
        gaps(swage_sandbox::KernelRefusals {
            tcp_ports,
            abstract_sockets,
            socket_paths: false,
        })
    }

    fn turn(place: &str, enabled: bool, network: SandboxNetwork) -> TurnSandbox {
        TurnSandbox {
            place: place.into(),
            settings: swage_config::SandboxConfig {
                enabled,
                network,
                ..Default::default()
            },
        }
    }

    #[test]
    fn a_kernel_that_refuses_all_leaves_nothing_to_tell() {
        assert!(
            gaps(swage_sandbox::KernelRefusals {
                tcp_ports: true,
                abstract_sockets: true,
                socket_paths: true,
            })
            .is_empty()
        );
        let open = [turn("this install", true, SandboxNetwork::Open)];
        for isolates in [true, false] {
            assert!(limits_under(Vec::new(), isolates, &open).is_none());
        }
    }

    #[test]
    fn local_sockets_a_kernel_cannot_refuse_are_told_of_under_every_network() {
        for network in [
            SandboxNetwork::Open,
            SandboxNetwork::None,
            SandboxNetwork::Proxy,
        ] {
            let limits = limits_under(
                kernel(true, true),
                true,
                &[turn("this install", true, network)],
            )
            .unwrap();
            assert_eq!(limits.gaps, [HostSandboxGap::LocalSockets]);
            let told = limits_notice(&limits);
            assert!(told.contains("when Docker restarts"), "{told}");
            assert!(told.contains("Linux 7.1 or later"), "{told}");
            assert!(!told.contains("this gateway as you do"), "{told}");
            assert!(!told.contains("network to none"), "{told}");
        }
    }

    #[test]
    fn what_an_open_network_leaves_is_told_of_wherever_it_is_open() {
        let install = |enabled, network| turn("this install", enabled, network);
        let topic = turn("the topic Orchard", true, SandboxNetwork::Open);
        for turns in [
            [install(true, SandboxNetwork::None), topic],
            [
                install(false, SandboxNetwork::Open),
                turn("the topic Orchard", true, SandboxNetwork::Open),
            ],
        ] {
            let limits = limits_under(kernel(false, false), true, &turns).unwrap();
            assert_eq!(limits.gaps, kernel(false, false));
            let told = limits_notice(&limits);
            for said in [
                "call this gateway as you do",
                "an X display",
                "Settings → Security",
                "It is open for the topic Orchard;",
            ] {
                assert!(told.contains(said), "{said}: {told}");
            }
        }
        let closed = [install(true, SandboxNetwork::Proxy)];
        assert_eq!(
            limits_under(kernel(false, false), true, &closed)
                .unwrap()
                .gaps,
            [HostSandboxGap::LocalSockets]
        );
        let off = [install(false, SandboxNetwork::Open)];
        assert!(limits_under(kernel(false, false), true, &off).is_none());
    }

    #[test]
    fn a_turn_without_isolation_has_no_network_or_socket_closed_to_it_by_a_setting() {
        let turns = [turn("this install", true, SandboxNetwork::None)];
        let limits = limits_under(kernel(false, false), false, &turns).unwrap();
        assert_eq!(limits.gaps, kernel(false, false));
        assert!(limits.finding.contains("your session bus's and Docker's"));
        assert!(!limits.way_out.contains("network to none"));
    }

    #[test]
    fn a_long_list_of_places_is_cut_short() {
        assert_eq!(named(&["a", "b"]), "a, b");
        assert_eq!(named(&["a", "b", "c", "d", "e"]), "a, b, c, d, e");
        assert_eq!(
            named(&["a", "b", "c", "d", "e", "f", "g"]),
            "a, b, c, d, e and 2 more"
        );
    }

    /// A turn under a topic or an agent takes its own file's settings, so
    /// each file counts, and files no turn runs under do not.
    #[tokio::test]
    async fn the_settings_of_every_topic_and_agent_are_read() {
        let state = crate::test_support::make_state_with_session(Vec::new())
            .await
            .0;
        let topic = state
            .topic_store
            .create(swage_storage::NewTopic {
                name: "Orchard".into(),
                slug: swage_storage::TopicSlug::new("orchard").unwrap(),
            })
            .await
            .unwrap();
        let orchard = topic.location().data_dir(&state.config_root);
        let write = |file: std::path::PathBuf, text: &str| {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        let open = "[sandbox]\nenabled = true\nnetwork = \"open\"\n";
        state.runtime_config.write().unwrap().sandbox.network = SandboxNetwork::None;
        write(orchard.join("config.toml"), open);
        write(
            orchard.join("agents/scribe/config.toml"),
            "[sandbox]\nnetwork = \"proxy\"\n",
        );
        write(
            state.config_root.join("general/agents/clerk/config.toml"),
            open,
        );
        write(state.config_root.join("topics/gone/config.toml"), open);
        write(
            orchard.join("agents/broken/config.toml"),
            "[sandbox]\nnetwork = 7\n",
        );
        let found: Vec<_> = turn_sandboxes(&state)
            .await
            .into_iter()
            .map(|turn| (turn.place, turn.settings.network))
            .collect();
        assert_eq!(
            found,
            [
                ("this install".to_owned(), SandboxNetwork::None),
                (
                    "agent clerk in the topic General".to_owned(),
                    SandboxNetwork::Open
                ),
                ("the topic Orchard".to_owned(), SandboxNetwork::Open),
                (
                    "agent scribe in the topic Orchard".to_owned(),
                    SandboxNetwork::Proxy
                ),
            ]
        );
    }

    #[test]
    fn the_notice_names_a_sandbox_problem_or_a_confirmed_empty_agent() {
        let response = |problem, sandbox_enabled, allow_degraded_execution| HostSandboxResponse {
            problem,
            detail: problem.map(|_| "bwrap not found on PATH".to_owned()),
            sandbox_enabled,
            allow_degraded_execution,
            limits: None,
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
        // Either way a turn without isolation keeps the sockets its policy
        // names, and the notice says which.
        for told in [&told, &permitted] {
            assert!(told.contains("from most of your local sockets"), "{told}");
            assert!(
                told.contains("The sockets left open to them are your SSH agent's"),
                "{told}"
            );
        }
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
        // The install's own switch does not speak for a topic that is on.
        running.limits = Some(HostSandboxLimits {
            gaps: vec![HostSandboxGap::LocalSockets],
            finding: "A command can reach one made later.".into(),
            way_out: "Run Linux 7.1.".into(),
        });
        let told = notice(&running).unwrap();
        assert!(told.contains("made later") && told.contains("Linux 7.1"));
        let mut both = response(Some(HostSandboxProblem::Missing), true, false);
        both.limits = running.limits.clone();
        let told = notice(&both).unwrap();
        assert!(told.contains("Install bubblewrap") && told.contains("made later"));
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
