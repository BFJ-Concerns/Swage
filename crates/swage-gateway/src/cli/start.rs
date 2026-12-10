//! `swage gateway start` — launch the gateway as a background process.
//!
//! Forks a copy of the current binary with `--server-mode` and waits for the
//! gateway to become ready (health endpoint responds). Reports the listening
//! address on success, or an error if startup fails.

use std::{path::PathBuf, time::Duration};

use swage_client::{error::ClientError, http::GatewayClient, runtime::RuntimeMetadata};
use tokio::time::Instant;

use crate::cli::StartArgs;

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Run the `swage gateway start` command.
///
/// Detects an already-running gateway (or cleans up stale metadata), then
/// either runs the gateway in the foreground or spawns it as a detached
/// background daemon and polls until it is ready.
pub async fn run(args: &StartArgs) -> Result<(), ClientError> {
    run_with_environment(args, None, None).await
}

/// Start on the data root `environment` names, or this command's own where
/// it names none. A restart passes the root the gateway it stopped was
/// holding as `stopped`, and the start is on that directory.
pub(super) async fn run_with_environment(
    args: &StartArgs,
    environment: Option<&super::recovery::GatewayLifecycleEnvironment>,
    stopped: Option<crate::data_root_lock::RunningRoot>,
) -> Result<(), ClientError> {
    // The data root is held from here until the gateway this starts stops,
    // so no other start reads or changes its store meanwhile. Before this
    // command writes its log or clears stale metadata under it, a store this
    // build will not open is refused with the root left as it was.
    let root = environment.map_or_else(
        swage_config::discovery::effective_root_path,
        |environment| environment.swage_home().to_path_buf(),
    );
    let hold = match stopped {
        Some(stopped) => stopped.hold(),
        None => crate::data_root_lock::DataRootLock::acquire(&root),
    }
    .map_err(|refused| match refused {
        crate::data_root_lock::HoldRefused::Taken(reason) => {
            ClientError::GatewayAlreadyRunning { reason }
        }
        crate::data_root_lock::HoldRefused::Moved(reason)
        | crate::data_root_lock::HoldRefused::NotHeld(reason)
        | crate::data_root_lock::HoldRefused::Failed(reason) => {
            ClientError::GatewayStartFailed { reason }
        }
    })?;
    let carry_owed = crate::startup::check_data_root_store(&root)
        .map_err(|reason| ClientError::GatewayStartFailed { reason })?;
    let installed = match environment {
        Some(environment) => {
            super::install::load_install_config_for_root(environment.swage_home())?
        }
        None => super::install::load_install_config()?,
    };
    let effective_port = args
        .port
        .or_else(|| installed.as_ref().and_then(|cfg| cfg.port));
    let effective_host = args
        .host
        .clone()
        .or_else(|| installed.as_ref().and_then(|cfg| cfg.host.clone()));

    // Step 1: Check runtime metadata to detect an existing gateway.
    let metadata_path = environment
        .map(|environment| environment.metadata_path())
        .unwrap_or_else(RuntimeMetadata::metadata_path);
    match RuntimeMetadata::load_from(&metadata_path) {
        Ok(meta) if super::stop::is_pid_dead(meta.pid) => {
            // A terminated gateway is dead even while its parent has not reaped it.
            eprintln!("Cleaning up stale metadata...");
            RuntimeMetadata::remove_at(&metadata_path)
                .map_err(|e| ClientError::MetadataIo { source: e })?;
        }
        Ok(meta) => {
            // PID is alive — the gateway is already running.
            eprintln!("Gateway is already running (PID {})", meta.pid);
            return Err(ClientError::GatewayAlreadyRunning {
                reason: format!(
                    "gateway is already running at {} (PID {})",
                    meta.address, meta.pid
                ),
            });
        }
        // No metadata file. Before spawning, recover a daemon that is already
        // serving at the configured address but lost its runtime metadata.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(meta) = super::recovery::recover_configured_gateway_metadata_at(
                effective_host.as_deref(),
                effective_port,
                &metadata_path,
            )
            .await
            {
                eprintln!("Gateway is already running (PID {})", meta.pid);
                return Err(ClientError::GatewayAlreadyRunning {
                    reason: format!(
                        "gateway is already running at {} (PID {})",
                        meta.address, meta.pid
                    ),
                });
            }
        }
        Err(e) => return Err(ClientError::MetadataIo { source: e }),
    }

    // Step 2: Carry the store forward where it is owed, before the gateway
    // starts, so the wait for it below covers its start alone and a long
    // carry is never cut short by it.
    if let Some(release) = carry_owed {
        eprintln!(
            "Carrying the store forward from release {release} to this build's form; this can take a while on a large store..."
        );
        crate::startup::carry_data_root_store(&root)
            .map_err(|reason| ClientError::GatewayStartFailed { reason })?;
        eprintln!("The store was carried forward from release {release}.");
    }

    // Step 3: Foreground mode — run the gateway inline, blocking until shutdown.
    if args.foreground {
        if let Some(environment) = environment {
            return run_foreground_gateway(args.port, args.host.as_deref(), environment, &hold);
        }
        crate::startup::run_gateway_holding(effective_port, effective_host, hold).await;
        return Ok(());
    }

    // Step 4: Background mode — spawn a detached child process, which takes
    // over the hold on the data root.
    let log_path = gateway_log_path(args.log_file.as_deref(), environment);
    let log_offset = std::fs::metadata(&log_path).map_or(0, |metadata| metadata.len());
    // The child is given only the bind this command named; it reads the
    // saved defaults itself (`install::with_saved_defaults`), so a restart
    // that reads its command line back keeps an explicit bind and follows a
    // default saved since.
    let mut child = spawn_background_gateway(
        args.port,
        args.host.as_deref(),
        args.log_file.as_deref(),
        environment,
        &hold,
    )?;
    drop(hold);

    // Step 5: Poll until the gateway writes its metadata and passes a health
    // check. A gateway that misses the wait is stopped, so a start reported
    // failed is not left running.
    let address = match poll_for_gateway(
        Duration::from_secs(5),
        &metadata_path,
        Some((&mut child, &log_path, log_offset)),
    )
    .await
    {
        Ok(address) => address,
        Err(PollFailure::Exited(reason)) => {
            return Err(ClientError::GatewayStartFailed { reason });
        }
        Err(PollFailure::NotReady(reason)) => {
            let stopped = stop_unready_child(&mut child).await;
            return Err(ClientError::GatewayStartFailed {
                reason: format!("{reason}; {stopped}"),
            });
        }
    };

    // Step 6: Report success to the user.
    println!("Gateway started on {address}");
    println!(
        "Detached output: {}",
        gateway_log_path(args.log_file.as_deref(), environment).display()
    );
    // What the gateway found about this machine's sandbox, while it can
    // still be acted on: the person starting it is the one to choose.
    if let Ok(client) = GatewayClient::from_local_address(&address)
        && let Some(notice) = client
            .host_sandbox()
            .await
            .ok()
            .as_ref()
            .and_then(crate::host_sandbox::notice)
    {
        eprintln!("{notice}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Background process spawning
// ---------------------------------------------------------------------------

/// Spawn the current binary as a detached background gateway process.
///
/// Redirects stdout/stderr to the selected log file, defaulting under the canonical Swage root.
/// Sets the child process into its own process group so it survives the CLI
/// process exiting without receiving SIGHUP from the terminal.
fn spawn_background_gateway(
    port: Option<u16>,
    host: Option<&str>,
    log_file: Option<&str>,
    environment: Option<&super::recovery::GatewayLifecycleEnvironment>,
    hold: &crate::data_root_lock::DataRootLock,
) -> Result<std::process::Child, ClientError> {
    let binary = std::env::current_exe().map_err(|e| ClientError::MetadataIo { source: e })?;

    let log_path = gateway_log_path(log_file, environment);
    let (log_file, log_stderr) = open_detached_output(&log_path)?;

    let args = build_spawn_args(port, host.map(str::to_owned));

    let mut cmd = std::process::Command::new(&binary);
    cmd.args(&args);
    cmd.stdout(log_file);
    cmd.stderr(log_stderr);
    cmd.stdin(std::process::Stdio::null());
    if let Some(environment) = environment {
        environment.apply_to_command(&mut cmd);
    }
    hold.pass_to(&mut cmd);

    // Detach the child into its own process group so it outlives the CLI.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn()
        .map_err(|e| ClientError::MetadataIo { source: e })
}

fn run_foreground_gateway(
    port: Option<u16>,
    host: Option<&str>,
    environment: &super::recovery::GatewayLifecycleEnvironment,
    hold: &crate::data_root_lock::DataRootLock,
) -> Result<(), ClientError> {
    let binary = std::env::current_exe().map_err(|source| ClientError::MetadataIo { source })?;
    let mut command = std::process::Command::new(binary);
    command.args(build_spawn_args(port, host.map(str::to_owned)));
    environment.apply_to_command(&mut command);
    hold.pass_to(&mut command);
    let status = command
        .status()
        .map_err(|source| ClientError::MetadataIo { source })?;
    if status.success() {
        Ok(())
    } else {
        Err(ClientError::GatewayNotRunning {
            reason: format!("foreground gateway exited with status {status}"),
        })
    }
}

fn open_detached_output(
    log_path: &std::path::Path,
) -> Result<(std::fs::File, std::fs::File), ClientError> {
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ClientError::MetadataIo { source: e })?;
    }

    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| ClientError::MetadataIo { source: e })?;
    let stderr = stdout
        .try_clone()
        .map_err(|e| ClientError::MetadataIo { source: e })?;
    Ok((stdout, stderr))
}

// ---------------------------------------------------------------------------
// Health polling
// ---------------------------------------------------------------------------

/// Poll until the gateway is ready, with exponential backoff.
///
/// Reads the runtime metadata file to discover the address, then calls the
/// health endpoint. Returns the address on success or an error string on
/// timeout.
#[cfg(test)]
pub(crate) async fn poll_until_ready(timeout: Duration) -> Result<String, String> {
    poll_for_gateway(timeout, &RuntimeMetadata::metadata_path(), None)
        .await
        .map_err(|failure| match failure {
            PollFailure::Exited(reason) | PollFailure::NotReady(reason) => reason,
        })
}

/// Why a started gateway was not found ready.
enum PollFailure {
    /// The process exited, with what it wrote.
    Exited(String),
    /// The wait ran out, or the readiness check failed, while the process
    /// still runs.
    NotReady(String),
}

async fn poll_for_gateway(
    timeout: Duration,
    metadata_path: &std::path::Path,
    mut child: Option<(&mut std::process::Child, &std::path::Path, u64)>,
) -> Result<String, PollFailure> {
    let deadline = Instant::now() + timeout;
    let mut delay = Duration::from_millis(100);

    loop {
        if let Some((process, log_path, offset)) = child.as_mut()
            && let Some(status) = process
                .try_wait()
                .map_err(|error| PollFailure::NotReady(error.to_string()))?
        {
            use std::io::{Read, Seek};
            let output = (|| -> std::io::Result<String> {
                let mut file = std::fs::File::open(log_path)?;
                let start = (*offset).max(file.metadata()?.len().saturating_sub(65_536));
                file.seek(std::io::SeekFrom::Start(start))?;
                let mut bytes = Vec::new();
                file.take(65_536).read_to_end(&mut bytes)?;
                Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
            })()
            .unwrap_or_else(|error| format!("could not read startup output: {error}"));
            return Err(PollFailure::Exited(format!(
                "gateway exited with {status}: {output}"
            )));
        }

        if Instant::now() >= deadline {
            return Err(PollFailure::NotReady(format!(
                "gateway did not become ready within {}s",
                timeout.as_secs()
            )));
        }

        // Check for the metadata file — the gateway writes it after binding.
        if let Ok(meta) = RuntimeMetadata::load_from(metadata_path) {
            let client = GatewayClient::from_local_address(&meta.address)
                .map_err(|error| PollFailure::NotReady(error.to_string()))?;
            if matches!(
                tokio::time::timeout_at(deadline, client.health()).await,
                Ok(Ok(()))
            ) {
                return Ok(meta.address);
            }
        }

        tokio::time::sleep_until((Instant::now() + delay).min(deadline)).await;
        // Double the delay up to 800 ms to avoid hammering the process.
        delay = (delay * 2).min(Duration::from_millis(800));
    }
}

/// Stop a started gateway that missed its wait: asked to stop first, as
/// `gateway stop` asks, and killed if it has not within five seconds. Says
/// what became of it.
async fn stop_unready_child(child: &mut std::process::Child) -> String {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        // SAFETY: signalling the process this command started, which it has
        // not yet reaped, so the pid is still its.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return format!("the gateway (PID {pid}) was stopped");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    match child.kill().and_then(|()| child.wait()) {
        Ok(_) => format!("the gateway (PID {}) was killed", child.id()),
        Err(error) => format!(
            "the gateway (PID {}) could not be stopped and may still be running: {error}",
            child.id()
        ),
    }
}

// ---------------------------------------------------------------------------
// Path helpers (extracted for testability)
// ---------------------------------------------------------------------------

/// Returns the caller's log path, or the default under the canonical Swage root.
pub(crate) fn gateway_log_path(
    log_file: Option<&str>,
    environment: Option<&super::recovery::GatewayLifecycleEnvironment>,
) -> PathBuf {
    log_file
        .map(PathBuf::from)
        .unwrap_or_else(|| match environment {
            Some(environment) => environment.swage_home().join("gateway.log"),
            None => swage_config::discovery::resolve_root()
                .unwrap_or_else(|_| swage_config::discovery::effective_root_path())
                .join("gateway.log"),
        })
}

/// Builds the argument list for spawning the binary in server mode.
///
/// Always starts with `--server-mode gateway start`, followed by the bind the
/// person named, so the spawned process reuses the same `StartArgs` parser as
/// the foreground CLI path. Saved defaults are never written here: the
/// command line carries only what was explicit.
///
/// This is a pure function — extracted so tests can verify the args without
/// actually spawning a process.
pub(crate) fn build_spawn_args(port: Option<u16>, host: Option<String>) -> Vec<String> {
    let mut args = vec![
        "--server-mode".to_string(),
        "gateway".to_string(),
        "start".to_string(),
    ];
    if let Some(p) = port {
        args.push("--port".to_string());
        args.push(p.to_string());
    }
    if let Some(h) = host {
        args.push("--host".to_string());
        args.push(h);
    }
    args
}

// ---------------------------------------------------------------------------
// Tests — written first; they fail until the implementation is present
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crate::test_support::{SwageHomeGuard, XdgRuntimeDirGuard};

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn background_start_reports_only_this_childs_failure() {
        let directory = tempfile::tempdir().unwrap();
        let log_path = directory.path().join("gateway.log");
        std::fs::write(&log_path, "an earlier startup failed\n").unwrap();
        let offset = std::fs::metadata(&log_path).unwrap().len();
        let (stdout, stderr) = open_detached_output(&log_path).unwrap();
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                "printf 'invalid configuration: unknown provider broken\n' >&2; exit 1",
            ])
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap();
        let Err(PollFailure::Exited(error)) = poll_for_gateway(
            Duration::from_millis(500),
            &directory.path().join("metadata.json"),
            Some((&mut child, &log_path, offset)),
        )
        .await
        else {
            panic!("the child exited");
        };
        assert!(
            error.contains("invalid configuration: unknown provider broken"),
            "{error}"
        );
        assert!(!error.contains("an earlier startup failed"), "{error}");
        assert!(child.try_wait().unwrap().is_some());
    }

    /// A started gateway that misses the wait is stopped, so the failure the
    /// command reports is not one that goes on running.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_gateway_that_misses_the_wait_is_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let log_path = directory.path().join("gateway.log");
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();

        let Err(PollFailure::NotReady(reason)) = poll_for_gateway(
            Duration::from_millis(200),
            &directory.path().join("metadata.json"),
            Some((&mut child, &log_path, 0)),
        )
        .await
        else {
            panic!("the child runs without becoming ready");
        };
        let stopped = stop_unready_child(&mut child).await;

        assert!(reason.contains("did not become ready"), "{reason}");
        assert!(stopped.contains("was stopped"), "{stopped}");
        assert!(child.try_wait().unwrap().is_some(), "the child has exited");
    }

    #[test]
    fn log_path_uses_swage_root() {
        let swage_home = SwageHomeGuard::new();
        let path = gateway_log_path(None, None);
        assert_eq!(path, swage_home.path().join("gateway.log"));
    }

    #[test]
    fn explicit_log_path_is_preserved() {
        let path = gateway_log_path(Some("relative/logs/gateway.txt"), None);
        assert_eq!(path, PathBuf::from("relative/logs/gateway.txt"));
    }

    #[test]
    fn detached_stdout_and_stderr_share_the_selected_log() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("nested/gateway.log");
        let (mut stdout, mut stderr) = open_detached_output(&path).unwrap();

        writeln!(stdout, "standard output").unwrap();
        writeln!(stderr, "standard error").unwrap();
        drop(stdout);
        drop(stderr);

        let output = std::fs::read_to_string(path).unwrap();
        assert!(output.contains("standard output"));
        assert!(output.contains("standard error"));
    }

    // When no flags are given, only --server-mode should appear.
    #[test]
    fn spawn_args_with_no_overrides_contains_only_server_mode() {
        let args = build_spawn_args(None, None);
        assert_eq!(args, vec!["--server-mode", "gateway", "start"]);
    }

    // Port flag is added when provided.
    #[test]
    fn spawn_args_includes_port_when_set() {
        let args = build_spawn_args(Some(8080), None);
        assert!(args.contains(&"--server-mode".to_string()));
        assert!(args.contains(&"--port".to_string()));
        assert!(args.contains(&"8080".to_string()));
    }

    // Host flag is added when provided.
    #[test]
    fn spawn_args_includes_host_when_set() {
        let args = build_spawn_args(None, Some("0.0.0.0".to_string()));
        assert!(args.contains(&"--host".to_string()));
        assert!(args.contains(&"0.0.0.0".to_string()));
    }

    // All flags together.
    #[test]
    fn spawn_args_with_all_overrides() {
        let args = build_spawn_args(Some(9090), Some("127.0.0.1".to_string()));
        let expected = vec![
            "--server-mode",
            "gateway",
            "start",
            "--port",
            "9090",
            "--host",
            "127.0.0.1",
        ];
        assert_eq!(args, expected);
    }

    // Polling with a very short timeout and no running gateway should return an error.
    #[tokio::test]
    async fn poll_until_ready_times_out_with_no_gateway() {
        use std::time::Duration;
        let _runtime_dir = XdgRuntimeDirGuard::new();
        // Use a 50ms timeout — fast enough for a unit test.
        let result = poll_until_ready(Duration::from_millis(50)).await;
        assert!(result.is_err(), "expected timeout error, got: {result:?}");
    }

    #[tokio::test]
    async fn start_against_live_pid_reports_gateway_already_running() {
        let _runtime_dir = XdgRuntimeDirGuard::new();
        let _swage_home = SwageHomeGuard::new();
        RuntimeMetadata::new(std::process::id(), "http://127.0.0.1:3000".to_string())
            .save()
            .unwrap();
        let args = StartArgs {
            port: None,
            host: None,
            foreground: false,
            log_file: None,
        };

        let error = run(&args).await.unwrap_err();

        match error {
            ClientError::GatewayAlreadyRunning { reason } => {
                assert!(reason.contains(&format!("PID {}", std::process::id())));
            }
            other => panic!("expected GatewayAlreadyRunning, got: {other:?}"),
        }
    }
}
