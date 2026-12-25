//! A plugin's brokered process as the gateway places and records it.
//!
//! The kernel's `ProcessPlugin` starts a process per session and speaks the
//! plugin-process contract with it; the gateway decides where that process
//! runs and what is recorded of it. A process runs inside the same sandbox
//! the session's turn built for its commands — the same namespaces,
//! read-only root and mounts — and plainly where the turn itself runs
//! without one (a declared boundary, the sandbox disabled, or the permitted
//! degraded fallback). Every start, stop and exit is an audit event on the
//! plugin, with the session it served.

use std::path::Path;
use std::sync::Arc;

use swage_plugin::{PlainLauncher, PluginError, ProcessLauncher, ProcessObserver, ProcessSpec};
use swage_protocol::client::question::RememberedFor;
use swage_protocol::plugin::{PLUGIN_SOCKET_ENV, PluginProcessStopReason};
use swage_sandbox::{SandboxConfig, TurnEgress};
use swage_storage::model::NewAuditEvent;
use swage_storage::store::Storage;
use uuid::Uuid;

use crate::state::AppState;

/// Where a session's turn places the processes started on its behalf: the
/// boundary its own commands run under.
#[derive(Clone)]
pub enum ProcessPlacement {
    /// No boundary: the turn itself has none (a declared boundary, or the
    /// sandbox disabled), and the process runs as the gateway does.
    Plain,
    /// Inside bubblewrap with the sandbox `config` — namespaces, read-only
    /// root, mounts — and under its Landlock rules.
    Sandboxed(SandboxedPlacement),
    /// The permitted fallback the turn's commands run under: no bubblewrap,
    /// but the sandbox's Landlock rules applied by the governor.
    Fallback(SandboxedPlacement),
}

/// The policy a process runs under and, where the turn's commands reach the
/// network through the recording proxy, what decides and records its
/// connections.
#[derive(Clone)]
pub struct SandboxedPlacement {
    config: SandboxConfig,
    egress: Option<TurnEgress>,
}

impl ProcessPlacement {
    pub fn plain() -> Self {
        Self::Plain
    }

    pub fn sandboxed(config: SandboxConfig, egress: Option<TurnEgress>) -> Self {
        Self::Sandboxed(SandboxedPlacement { config, egress })
    }

    pub fn fallback(config: SandboxConfig, egress: Option<TurnEgress>) -> Self {
        Self::Fallback(SandboxedPlacement { config, egress })
    }
}

/// The sessions a change to what processes may reach applies to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LimitsChangedFor {
    Everywhere,
    Topic(Uuid),
    Session(Uuid),
}

impl From<RememberedFor> for LimitsChangedFor {
    fn from(remembered_for: RememberedFor) -> Self {
        match remembered_for {
            RememberedFor::Session { session_id } => Self::Session(session_id),
            RememberedFor::Topic { topic_id } => Self::Topic(topic_id),
            // Which sessions work for a schedule, a task or an agent is not
            // told by their ids, so every process is looked at again.
            RememberedFor::Schedule { .. }
            | RememberedFor::Task { .. }
            | RememberedFor::Agent { .. }
            | RememberedFor::Everywhere => Self::Everywhere,
        }
    }
}

impl LimitsChangedFor {
    async fn includes(self, state: &AppState, session_id: Uuid) -> bool {
        match self {
            Self::Everywhere => true,
            Self::Session(id) => id == session_id,
            // A session that cannot be read is taken to be the topic's: its
            // next call starts another process.
            Self::Topic(id) => match state.storage.get_session(session_id).await {
                Ok(Some(session)) => session.topic_id == id,
                Ok(None) => true,
                Err(error) => {
                    tracing::warn!(%session_id, %error, "cannot read which topic a plugin's process serves; it is stopped");
                    true
                }
            },
        }
    }
}

/// What the processes of `whose` sessions may reach has changed in the
/// record: stop each one kept from before. A turn that is running keeps the
/// limits it started with, so the processes of its session go once it has
/// ended ([`stop_outdated`]). Call it after the change is written.
pub(crate) async fn limits_changed(state: &AppState, whose: LimitsChangedFor) {
    let mut running = state.turn_ownership.held_sessions().await;
    let mut changed = Vec::new();
    for session in state.plugins.sessions_with_processes().union(&running) {
        if whose.includes(state, *session).await {
            changed.push(*session);
        }
    }
    // Marked before the turns are read again: one that started meanwhile is
    // either seen running here, or takes the mark off a process it can use.
    state.plugins.mark_outdated(&changed);
    running.extend(state.turn_ownership.held_sessions().await);
    let (in_a_turn, idle): (Vec<_>, Vec<_>) = changed
        .into_iter()
        .partition(|session| running.contains(session));
    state
        .plugins
        .outdated_after_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .extend(in_a_turn);
    state.plugins.stop_outdated(idle);
}

/// Stop the processes of the sessions whose limits changed during a turn
/// that has since ended.
pub(crate) async fn stop_outdated(state: &AppState) {
    // Marked before the turns are read, as in [`limits_changed`], and marked
    // again: the turn may have started one since, under the limits it began
    // with.
    state.plugins.mark_outdated(
        &*state
            .plugins
            .outdated_after_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let running = state.turn_ownership.held_sessions().await;
    let ended: Vec<Uuid> = state
        .plugins
        .outdated_after_turn
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .extract_if(|session| !running.contains(session))
        .collect();
    state.plugins.stop_outdated(ended);
}

/// Places a plugin's process where the turn's placement says.
pub struct GatewayProcessLauncher {
    placement: Arc<ProcessPlacement>,
}

impl GatewayProcessLauncher {
    pub fn new(placement: Arc<ProcessPlacement>) -> Self {
        Self { placement }
    }
}

impl ProcessLauncher for GatewayProcessLauncher {
    fn command(
        &self,
        spec: &ProcessSpec,
        socket: &Path,
        egress: Option<&Path>,
    ) -> Result<tokio::process::Command, PluginError> {
        // The turn's rules mask the gateway's data root, where the package
        // is installed: the package joins them as a read-only path, which
        // reopens that directory alone, so the program can be read and run
        // from it and nothing else under the root shows.
        let with_install = |config: &SandboxConfig| {
            let mut config = config.clone();
            if let Some(install) = spec.command.parent() {
                config.read_only_paths.push(install.to_path_buf());
            }
            config
        };
        match &*self.placement {
            ProcessPlacement::Sandboxed(placement) => {
                let config = with_install(&placement.config);
                let mut command = swage_sandbox::build_bwrap_command_for(
                    &config,
                    socket,
                    PLUGIN_SOCKET_ENV,
                    egress,
                    &spec.command,
                    &spec.args,
                    &[],
                )
                .map_err(|error| PluginError::Process(error.to_string()))?;
                command.stdin(std::process::Stdio::null());
                command.stdout(std::process::Stdio::null());
                Ok(command)
            }
            ProcessPlacement::Fallback(placement) => {
                let mut config = with_install(&placement.config);
                config.reachable_sockets.extend(
                    [Some(socket), egress]
                        .into_iter()
                        .flatten()
                        .map(Path::to_path_buf),
                );
                let mut command =
                    swage_sandbox::governed_command(&config, &spec.command, &spec.args)
                        .map_err(|error| PluginError::Process(error.to_string()))?;
                command.env(PLUGIN_SOCKET_ENV, socket);
                if let Some(egress) = egress {
                    command.env(swage_sandbox::egress::EGRESS_SOCKET_ENV, egress);
                }
                command.stdin(std::process::Stdio::null());
                command.stdout(std::process::Stdio::null());
                Ok(command)
            }
            ProcessPlacement::Plain => PlainLauncher.command(spec, socket, egress),
        }
    }

    fn egress(&self) -> Option<TurnEgress> {
        match &*self.placement {
            ProcessPlacement::Sandboxed(placement) | ProcessPlacement::Fallback(placement) => {
                placement.egress.clone()
            }
            ProcessPlacement::Plain => None,
        }
    }

    fn boundary(&self) -> String {
        // The policy says the same of a network reached through the proxy as
        // of none at all, and only one of them has a proxy to reach.
        let policy = |kind: &str, placement: &SandboxedPlacement| {
            format!(
                "{kind}{} {}",
                if placement.egress.is_some() {
                    " proxied"
                } else {
                    ""
                },
                serde_json::to_string(&placement.config).unwrap_or_default()
            )
        };
        match &*self.placement {
            ProcessPlacement::Sandboxed(placement) => policy("sandboxed", placement),
            ProcessPlacement::Fallback(placement) => policy("fallback", placement),
            ProcessPlacement::Plain => "plain".to_owned(),
        }
    }
}

/// Records each process's start, stop and exit as an audit event on the
/// plugin, with the session it served.
pub struct AuditingObserver {
    storage: Arc<dyn Storage>,
    /// The writes in flight, joined by [`Self::flush`] so a stop at gateway
    /// stop is recorded before the runtime goes.
    writes: std::sync::Mutex<tokio::task::JoinSet<()>>,
}

impl AuditingObserver {
    pub fn new(storage: Arc<dyn Storage>) -> Self {
        Self {
            storage,
            writes: std::sync::Mutex::new(tokio::task::JoinSet::new()),
        }
    }

    /// Wait for every event written so far to land.
    pub async fn flush(&self) {
        let mut writes = std::mem::take(
            &mut *self
                .writes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        while writes.join_next().await.is_some() {}
    }

    fn record(
        &self,
        plugin: &str,
        session: &str,
        kind: &str,
        summary: String,
        metadata: serde_json::Value,
    ) {
        let storage = Arc::clone(&self.storage);
        let event = NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: session.parse::<Uuid>().ok(),
            entity_kind: "plugin".to_owned(),
            entity_id: plugin.to_owned(),
            event_kind: kind.to_owned(),
            summary,
            metadata,
        };
        let kind = kind.to_owned();
        let mut writes = self
            .writes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while writes.try_join_next().is_some() {}
        writes.spawn(async move {
            if let Err(error) = storage.create_audit_event(event).await {
                tracing::warn!(%error, kind, "plugin process event could not be recorded");
            }
        });
    }
}

impl ProcessObserver for AuditingObserver {
    fn started(&self, plugin: &str, session: &str, pid: u32) {
        self.record(
            plugin,
            session,
            "plugin_process_started",
            format!("Plugin {plugin} started a process for session {session}"),
            serde_json::json!({ "session": session, "pid": pid }),
        );
    }

    fn stopped(&self, plugin: &str, session: &str, reason: PluginProcessStopReason) {
        let reason = serde_json::to_value(reason).unwrap_or(serde_json::Value::Null);
        self.record(
            plugin,
            session,
            "plugin_process_stopped",
            format!("Plugin {plugin}'s process for session {session} was stopped: {reason}"),
            serde_json::json!({ "session": session, "reason": reason }),
        );
    }

    fn exited(&self, plugin: &str, session: &str, detail: &str) {
        self.record(
            plugin,
            session,
            "plugin_process_exited",
            format!("Plugin {plugin}'s process for session {session} ended on its own: {detail}"),
            serde_json::json!({ "session": session, "detail": detail }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;
    use swage_plugin::ProcessLauncher;

    fn spec() -> ProcessSpec {
        ProcessSpec {
            plugin: "driver".into(),
            command: PathBuf::from("/data/plugins/driver/1/driver"),
            args: vec!["--serve".into()],
            idle: Duration::from_secs(60),
            grants: Vec::new(),
            tools: vec!["open".into()],
        }
    }

    fn config() -> SandboxConfig {
        SandboxConfig::builder()
            .working_directory("/tmp/turn-workspace")
            .build()
            .unwrap()
    }

    /// Allows nothing and records nothing: a proxy no test here connects to.
    struct Unused;

    #[async_trait::async_trait]
    impl swage_sandbox::EgressPolicy for Unused {
        async fn decide(&self, _: &swage_sandbox::EgressRequest) -> swage_sandbox::EgressVerdict {
            swage_sandbox::EgressVerdict::Refused {
                reason: "unused".into(),
            }
        }
    }

    #[async_trait::async_trait]
    impl swage_sandbox::EgressRecorder for Unused {
        async fn record(&self, _: swage_sandbox::EgressConnection) -> Result<(), String> {
            Ok(())
        }
    }

    /// A process whose turn reaches the network through the proxy is given
    /// the proxy's socket, and one started without it is not reused there.
    #[test]
    fn a_proxied_turns_process_is_given_the_proxy() {
        let proxy = Path::new("/run/swage/egress.sock");
        let setup = TurnEgress {
            setup: swage_sandbox::EgressSetup {
                policy: Arc::new(Unused),
                recorder: Arc::new(Unused),
                gateway_port: None,
            },
            ended: Default::default(),
        };
        let launcher = |egress| {
            GatewayProcessLauncher::new(Arc::new(ProcessPlacement::fallback(config(), egress)))
        };
        let proxied = launcher(Some(setup));
        assert!(proxied.egress().is_some());
        assert!(launcher(None).egress().is_none());
        assert_ne!(proxied.boundary(), launcher(None).boundary());

        let command = proxied
            .command(&spec(), Path::new("/run/swage/plugin.sock"), Some(proxy))
            .unwrap();
        let variable = |wanted: &str| {
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == wanted)
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
        };
        assert_eq!(
            variable(swage_sandbox::egress::EGRESS_SOCKET_ENV).as_deref(),
            Some("/run/swage/egress.sock")
        );
        let rules = variable(swage_sandbox::SANDBOX_CONFIG_ENV).expect("the rules travel");
        let rules: SandboxConfig = serde_json::from_str(&rules).unwrap();
        assert!(rules.reachable_sockets.contains(&proxy.to_path_buf()));
    }

    /// The placement decides the boundary: a sandboxed placement is the
    /// bubblewrap command through the governor, a fallback placement the
    /// governor alone, a plain placement the program itself.
    #[test]
    fn the_launcher_runs_the_program_where_the_placement_says() {
        let socket = Path::new("/run/swage/plugin.sock");
        let program_of =
            |command: &tokio::process::Command| command.as_std().get_program().to_os_string();
        let args_of = |command: &tokio::process::Command| {
            command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        let plain = GatewayProcessLauncher::new(Arc::new(ProcessPlacement::plain()))
            .command(&spec(), socket, None)
            .unwrap();
        assert_eq!(program_of(&plain), "/data/plugins/driver/1/driver");
        assert_eq!(args_of(&plain), vec!["--serve"]);

        let fallback =
            GatewayProcessLauncher::new(Arc::new(ProcessPlacement::fallback(config(), None)))
                .command(&spec(), socket, None)
                .unwrap();
        let governor = swage_sandbox::resolve_agent_binary().unwrap();
        assert_eq!(program_of(&fallback), governor.as_os_str());
        assert_eq!(
            args_of(&fallback),
            vec![
                swage_sandbox::SANDBOX_EXEC_FLAG,
                "/data/plugins/driver/1/driver",
                "--serve"
            ]
        );
        let env: Vec<(String, Option<String>)> = fallback
            .as_std()
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let rules = env
            .iter()
            .find(|(name, _)| name == swage_sandbox::SANDBOX_CONFIG_ENV)
            .and_then(|(_, value)| value.clone())
            .expect("the rules travel in the environment");
        assert!(
            rules.contains("/data/plugins/driver/1"),
            "the rules let the program be read and run from its install directory: {rules}"
        );
        assert!(env.iter().any(|(name, value)| name == PLUGIN_SOCKET_ENV
            && value.as_deref() == Some("/run/swage/plugin.sock")));

        match GatewayProcessLauncher::new(Arc::new(ProcessPlacement::sandboxed(config(), None)))
            .command(&spec(), socket, None)
        {
            Ok(sandboxed) => {
                assert!(
                    program_of(&sandboxed).to_string_lossy().ends_with("bwrap"),
                    "a sandboxed placement is the bubblewrap command"
                );
                let args = args_of(&sandboxed);
                assert!(
                    args.windows(2)
                        .any(|pair| pair[0] == "--ro-bind" && pair[1] == "/data/plugins/driver/1"),
                    "the install directory is bound in: {args:?}"
                );
                assert!(
                    args.iter()
                        .any(|arg| arg == swage_sandbox::SANDBOX_EXEC_FLAG)
                );
                assert_eq!(args.last().map(String::as_str), Some("--serve"));
            }
            Err(error) => assert!(
                error.to_string().contains("bubblewrap") || error.to_string().contains("bwrap"),
                "without bubblewrap the placement is refused by name: {error}"
            ),
        }
    }
}
