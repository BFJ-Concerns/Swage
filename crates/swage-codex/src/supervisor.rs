use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use swage_sandbox::ChildProcessManager;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex, broadcast};

use crate::{AppServerClient, client::ClientError};

#[derive(Debug, Clone)]
pub struct AppServerConfig {
    pub command: String,
    pub state_dir: PathBuf,
    pub request_timeout: Duration,
}

impl AppServerConfig {
    pub fn codex(state_dir: PathBuf) -> Self {
        Self {
            command: "codex".to_string(),
            state_dir,
            request_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    Spawned {
        command: String,
        pid: u32,
        cli_version: Option<String>,
    },
    Initialised {
        user_agent: Option<String>,
    },
    Stopped {
        reason: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    #[error("failed to start Codex App Server: {0}")]
    Spawn(String),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("Codex App Server restart is temporarily throttled; retry in {retry_after_ms}ms")]
    Backoff { retry_after_ms: u64 },
}

pub struct AppServerHandle {
    pub client: AppServerClient,
    pub user_agent: Option<String>,
    pub cli_version: Option<String>,
    pub placement_id: Option<uuid::Uuid>,
}

struct RunningServer {
    process: Option<ChildProcessManager>,
    #[cfg(target_os = "linux")]
    lease: Option<tokio::task::JoinHandle<()>>,
    placement_id: Option<uuid::Uuid>,
    client: AppServerClient,
    user_agent: Option<String>,
    cli_version: Option<String>,
    started_at: tokio::time::Instant,
}

impl RunningServer {
    fn is_running(&mut self) -> bool {
        !self.client.is_closed()
            && self
                .process
                .as_mut()
                .is_none_or(ChildProcessManager::is_running)
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.client.disconnect();
        #[cfg(target_os = "linux")]
        if let Some(lease) = &self.lease {
            lease.abort();
        }
    }
}

#[derive(Default)]
struct SupervisorState {
    running: Option<RunningServer>,
    consecutive_failures: u32,
    next_spawn_at: Option<tokio::time::Instant>,
}

/// Lazily owns one app-server process for the gateway.
pub struct AppServerSupervisor {
    config: AppServerConfig,
    #[cfg(target_os = "linux")]
    installed: Option<InstalledServer>,
    state: Mutex<SupervisorState>,
    events: broadcast::Sender<RuntimeEvent>,
}

#[cfg(target_os = "linux")]
struct InstalledServer {
    client: swage_sandbox::launcher::PlacementClient,
    state_dir: Option<PathBuf>,
}

impl AppServerSupervisor {
    pub fn new(config: AppServerConfig) -> Arc<Self> {
        let (events, _) = broadcast::channel(32);
        Arc::new(Self {
            config,
            #[cfg(target_os = "linux")]
            installed: None,
            state: Mutex::new(SupervisorState::default()),
            events,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn installed(
        client: swage_sandbox::launcher::PlacementClient,
        state_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(32);
        Arc::new(Self {
            config: AppServerConfig::codex(PathBuf::new()),
            installed: Some(InstalledServer { client, state_dir }),
            state: Mutex::new(SupervisorState::default()),
            events,
        })
    }

    /// The host path to the service's persistent auth store and thread state.
    pub fn state_dir(&self) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        if let Some(installed) = &self.installed {
            return installed.state_dir.clone();
        }
        Some(self.config.state_dir.clone())
    }

    /// Connect protocol fixtures without starting a platform process.
    #[doc(hidden)]
    pub fn with_client(config: AppServerConfig, client: AppServerClient) -> Arc<Self> {
        let supervisor = Self::new(config);
        if let Ok(mut state) = supervisor.state.try_lock() {
            state.running = Some(RunningServer {
                process: None,
                #[cfg(target_os = "linux")]
                lease: None,
                placement_id: None,
                client,
                user_agent: Some("swage-fake-app-server/stream".to_string()),
                cli_version: Some("fake-stream".to_string()),
                started_at: tokio::time::Instant::now(),
            });
        }
        supervisor
    }

    pub fn subscribe_runtime(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.events.subscribe()
    }

    pub async fn ensure_running(&self) -> Result<AppServerHandle, SupervisorError> {
        let mut state = self.state.lock().await;
        if let Some((handle, stable)) = state.running.as_mut().and_then(|server| {
            server.is_running().then(|| {
                (
                    AppServerHandle {
                        client: server.client.clone(),
                        user_agent: server.user_agent.clone(),
                        cli_version: server.cli_version.clone(),
                        placement_id: server.placement_id,
                    },
                    server.started_at.elapsed() >= Duration::from_secs(30),
                )
            })
        }) {
            // A process which survives ordinary use clears crash-loop history.
            if stable {
                state.consecutive_failures = 0;
                state.next_spawn_at = None;
            }
            return Ok(handle);
        }

        if state.running.take().is_some() {
            register_start_failure(&mut state);
            let _ = self.events.send(RuntimeEvent::Stopped {
                reason: "process exited unexpectedly".to_string(),
            });
        }
        if let Some(next_spawn_at) = state.next_spawn_at
            && next_spawn_at > tokio::time::Instant::now()
        {
            let retry_after_ms = u64::try_from(
                next_spawn_at
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX);
            return Err(SupervisorError::Backoff { retry_after_ms });
        }

        #[cfg(target_os = "linux")]
        if let Some(installed) = &self.installed {
            return match self.start_installed(installed).await {
                Ok((handle, server)) => {
                    state.next_spawn_at = None;
                    state.running = Some(server);
                    Ok(handle)
                }
                Err(error) => {
                    register_start_failure(&mut state);
                    let _ = self.events.send(RuntimeEvent::Stopped {
                        reason: "installed service could not initialise".into(),
                    });
                    Err(error)
                }
            };
        }

        std::fs::create_dir_all(&self.config.state_dir)
            .map_err(|error| SupervisorError::Spawn(error.to_string()))?;
        let cli_version = tokio::process::Command::new(&self.config.command)
            .arg("--version")
            .output()
            .await
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|version| version.trim().to_string())
            .filter(|version| !version.is_empty());
        let mut command = tokio::process::Command::new(&self.config.command);
        command
            .arg("app-server")
            .env("CODEX_HOME", &self.config.state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = match ChildProcessManager::spawn(command) {
            Ok(process) => process,
            Err(error) => {
                register_start_failure(&mut state);
                return Err(SupervisorError::Spawn(error.to_string()));
            }
        };
        let pid = process.pid();
        let _ = self.events.send(RuntimeEvent::Spawned {
            command: self.config.command.clone(),
            pid,
            cli_version: cli_version.clone(),
        });
        let stdin = process
            .take_stdin()
            .ok_or_else(|| SupervisorError::Spawn("app-server stdin unavailable".to_string()))?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| SupervisorError::Spawn("app-server stdout unavailable".to_string()))?;
        if let Some(stderr) = process.take_stderr() {
            // A long-lived child must have every pipe drained; otherwise a
            // verbose CLI can fill the kernel buffer and stall unrelated RPCs.
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(message = %line, "Codex App Server stderr");
                }
            });
        }
        let client = AppServerClient::new(stdin, stdout, self.config.request_timeout);
        let user_agent = match client.initialise().await {
            Ok(user_agent) => user_agent,
            Err(error) => {
                let _ = process.graceful_shutdown(Duration::from_secs(1)).await;
                register_start_failure(&mut state);
                let _ = self.events.send(RuntimeEvent::Stopped {
                    reason: format!("initialisation failed: {error}"),
                });
                return Err(error.into());
            }
        };
        let _ = self.events.send(RuntimeEvent::Initialised {
            user_agent: user_agent.clone(),
        });
        state.next_spawn_at = None;
        state.running = Some(RunningServer {
            process: Some(process),
            #[cfg(target_os = "linux")]
            lease: None,
            placement_id: None,
            client: client.clone(),
            user_agent: user_agent.clone(),
            cli_version: cli_version.clone(),
            started_at: tokio::time::Instant::now(),
        });
        Ok(AppServerHandle {
            client,
            user_agent,
            cli_version,
            placement_id: None,
        })
    }

    #[cfg(target_os = "linux")]
    async fn start_installed(
        &self,
        installed: &InstalledServer,
    ) -> Result<(AppServerHandle, RunningServer), SupervisorError> {
        use swage_protocol::{
            client::settings::SandboxNetwork,
            sandbox::placement::{PlacementRequest, PlacementWorker},
            sandbox::worker::WorkerSettings,
        };
        if installed.state_dir.is_none() {
            return Err(SupervisorError::Spawn(
                "this installation has no protected Codex runtime".into(),
            ));
        }
        let request = PlacementRequest {
            worker: PlacementWorker::CodexAppServer,
            working_directory: "/work".into(),
            grants: Vec::new(),
            network: SandboxNetwork::Open,
            settings: WorkerSettings {
                shell_timeout_secs: 0,
                max_output_bytes: 0,
                tool_output_directory: None,
            },
            git: None,
        };
        let swage_sandbox::launcher::managed::ManagedProcess { calls, mut lease } = installed
            .client
            .acquire_process(&request, None, None)
            .await
            .map_err(|error| SupervisorError::Spawn(error.to_string()))?;
        let _ = self.events.send(RuntimeEvent::Spawned {
            command: "installed Codex App Server".into(),
            pid: lease.pid(),
            cli_version: None,
        });
        let mut handle = tokio::select! {
            biased;
            _ = lease.wait_for_exit() => return Err(ClientError::Closed.into()),
            result = crate::protected::connect(calls, self.config.request_timeout) => result?,
        };
        handle.placement_id = Some(lease.placement_id());
        let client = handle.client.clone();
        let monitor = tokio::spawn(async move {
            tokio::select! {
                _ = lease.wait_for_exit() => client.disconnect(),
                () = client.closed() => {}
            }
        });
        let _ = self.events.send(RuntimeEvent::Initialised {
            user_agent: handle.user_agent.clone(),
        });
        let server = RunningServer {
            process: None,
            lease: Some(monitor),
            placement_id: handle.placement_id,
            client: handle.client.clone(),
            user_agent: handle.user_agent.clone(),
            cli_version: None,
            started_at: tokio::time::Instant::now(),
        };
        Ok((handle, server))
    }

    pub async fn client(&self) -> Result<AppServerClient, SupervisorError> {
        let mut state = self.state.lock().await;
        if let Some(server) = state.running.as_mut()
            && server.is_running()
        {
            return Ok(server.client.clone());
        }
        drop(state);
        Ok(self.ensure_running().await?.client)
    }

    pub async fn shutdown(&self) {
        let mut state = self.state.lock().await;
        if let Some(mut server) = state.running.take() {
            if let Some(process) = server.process.as_mut()
                && let Err(error) = process.graceful_shutdown(Duration::from_secs(2)).await
            {
                tracing::warn!(error = %error, "failed to stop Codex App Server cleanly");
            }
            let _ = self.events.send(RuntimeEvent::Stopped {
                reason: "gateway shutdown".to_string(),
            });
        }
    }
}

fn register_start_failure(state: &mut SupervisorState) {
    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    state.next_spawn_at =
        Some(tokio::time::Instant::now() + restart_delay(state.consecutive_failures));
}

fn restart_delay(consecutive_failures: u32) -> Duration {
    const BASE_MS: u64 = 250;
    const MAX_MS: u64 = 5_000;
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    Duration::from_millis((BASE_MS.saturating_mul(1_u64 << exponent)).min(MAX_MS))
}

#[cfg(test)]
mod tests {
    use super::restart_delay;
    use std::time::Duration;

    #[test]
    fn restart_delay_uses_a_small_exponential_cap() {
        assert_eq!(restart_delay(1), Duration::from_millis(250));
        assert_eq!(restart_delay(2), Duration::from_millis(500));
        assert_eq!(restart_delay(8), Duration::from_secs(5));
        assert_eq!(restart_delay(u32::MAX), Duration::from_secs(5));
    }
}
