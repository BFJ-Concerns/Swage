//! Start a gateway in its own process and wait for its launch record.

use std::path::{Path, PathBuf};
use std::time::Duration;

use swage_client::{error::ClientError, http::GatewayClient, runtime::RuntimeMetadata};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::data_root_hold::{DataRootHold, HoldRefused};
use crate::launch::{Boundary, Observed, Phase, ProcessIdentity};

use super::{StartArgs, recovery::GatewayLifecycleEnvironment};

const READY_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub async fn run(args: &StartArgs) -> Result<(), ClientError> {
    let root = swage_config::discovery::effective_root_path();
    let hold = DataRootHold::acquire(&root).map_err(|error| {
        if matches!(error, HoldRefused::Taken(_))
            && let Some(launch) = super::stop::active_launch(&root)
        {
            return ClientError::GatewayAlreadyRunning {
                reason: format!(
                    "Another gateway is running or starting on {} (PID {}).",
                    root.display(),
                    launch.record.process.pid
                ),
            };
        }
        hold_error(error)
    })?;
    run_holding(args, None, hold).await
}

pub(super) fn hold_error(error: HoldRefused) -> ClientError {
    let reason = error.to_string();
    match error {
        HoldRefused::Taken(_) => ClientError::GatewayAlreadyRunning { reason },
        HoldRefused::Failed(_) | HoldRefused::Moved(_) => {
            ClientError::GatewayStartFailed { reason }
        }
    }
}

fn failed(reason: impl Into<String>) -> ClientError {
    ClientError::GatewayStartFailed {
        reason: reason.into(),
    }
}

pub(super) async fn run_holding(
    args: &StartArgs,
    environment: Option<&GatewayLifecycleEnvironment>,
    hold: DataRootHold,
) -> Result<(), ClientError> {
    let root = hold.path().to_owned();
    let directory = match environment {
        Some(environment) => environment.launch_directory(),
        None => crate::launch::directory(&root),
    }
    .map_err(|source| {
        failed(format!(
            "Cannot locate the launch directory for {}: {source}",
            root.display()
        ))
    })?;
    crate::launch::make_launch_directory(&directory).map_err(|source| {
        failed(format!(
            "Cannot prepare launch directory {}: {source}",
            directory.display()
        ))
    })?;
    let metadata_path =
        environment.map_or_else(RuntimeMetadata::metadata_path, |env| env.metadata_path());
    if let Some(metadata) =
        super::recovery::find_running(args.host.as_deref(), args.port, &root, &metadata_path)
            .await?
    {
        return Err(ClientError::GatewayAlreadyRunning {
            reason: format!(
                "gateway is already running at {} (PID {})",
                metadata.address, metadata.pid
            ),
        });
    }

    let binary = std::env::current_exe()
        .map_err(|source| failed(format!("Cannot locate the Swage executable: {source}")))?;
    let mut command = std::process::Command::new(&binary);
    command.args(build_spawn_args(args.port, args.host.clone()));
    if let Some(environment) = environment {
        environment.apply_to_command(&mut command);
    }
    use std::os::unix::process::CommandExt;
    if args.foreground {
        hold.pass_to(&mut command);
        let error = command.exec();
        hold.not_passed();
        return Err(failed(format!(
            "Cannot execute foreground gateway {}: {error}",
            binary.display()
        )));
    }

    let stop = CancellationToken::new();
    let log = gateway_log_path(args.log_file.as_deref(), &root);
    let output = crate::launch::output_file(&directory);
    let (stdout, stderr) = open_detached_output(&output, false).map_err(|source| {
        failed(format!(
            "Cannot open detached startup output {}: {source}",
            output.display()
        ))
    })?;
    let signals = crate::shutdown::watch_startup_signals(stop.clone())
        .map_err(|error| failed(format!("Cannot watch gateway shutdown signals: {error}")))?;
    command.arg("--log-file").arg(&log);
    command
        .stdout(stdout)
        .stderr(stderr)
        .stdin(std::process::Stdio::null());
    command.process_group(0);
    hold.pass_to(&mut command);
    let mut child = match tokio::process::Command::from(command).spawn() {
        Ok(child) => child,
        Err(source) => {
            hold.not_passed();
            signals.abort();
            return Err(failed(format!(
                "Cannot start detached gateway {}: {source}",
                binary.display()
            )));
        }
    };
    drop(hold);
    let pid = child.id().expect("spawned child has a PID");
    // The unreaped child owns its PID even if it exits before the first poll.
    let process = ProcessIdentity::of(pid).ok();
    let observe = async || {
        let observed =
            super::recovery::observe_launch(&directory, &metadata_path, &root, |record| {
                record.process.pid == pid && process.is_none_or(|child| child == record.process)
            })?;
        if observed.is_none() && !process.is_some_and(|process| process.is_running()) {
            return Err(read_startup_output(&output));
        }
        Ok(observed)
    };
    let ready = tokio::select! {
        biased;
        _ = stop.cancelled() => Err(LaunchFailure::new("Gateway startup was interrupted.", None)),
        ready = wait_for_launch(READY_TIMEOUT, observe, healthy) => ready,
    };
    signals.abort();
    let address = match ready {
        Ok(address) => address,
        Err(reason) => {
            let last_boundary = observe()
                .await
                .ok()
                .flatten()
                .map(|entry| entry.record.boundary);
            if child.try_wait().ok().flatten().is_none() {
                signal_child(pid);
            }
            let ending =
                match tokio::time::timeout(super::stop::SHUTDOWN_TIMEOUT, child.wait()).await {
                    Ok(Ok(_)) => "The gateway exited.",
                    Ok(Err(_)) => "The gateway could not be waited for.",
                    Err(_) => "The gateway has been asked to stop and is still settling its work.",
                };
            let boundary = observe()
                .await
                .ok()
                .flatten()
                .map(|entry| entry.record.boundary)
                .or(last_boundary);
            return Err(failed(format!(
                "{} {ending}",
                LaunchFailure {
                    boundary: boundary.or(reason.boundary),
                    ..reason
                }
            )));
        }
    };
    if let Ok(Some(entry)) = observe().await
        && let Boundary::After {
            carried_from: Some(release),
        } = entry.record.boundary
    {
        eprintln!("The store was carried forward from the schema introduced in release {release}.");
    }
    println!("Gateway started on {address}");
    println!("Detached output: {}", log.display());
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

fn signal_child(pid: u32) {
    // The child remains ours and unreaped while this function is called.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
}

fn read_startup_output(path: &Path) -> String {
    use std::io::{Read, Seek};
    let read = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        file.seek(std::io::SeekFrom::Start(
            file.metadata()?.len().saturating_sub(65_536),
        ))?;
        let mut output = Vec::new();
        file.take(65_536).read_to_end(&mut output)?;
        Ok(String::from_utf8_lossy(&output).trim().to_owned())
    };
    match read() {
        Ok(output) if !output.is_empty() => format!("Gateway exited during startup: {output}"),
        Ok(_) => "Gateway exited during startup without reporting a reason.".into(),
        Err(error) => format!(
            "Gateway exited during startup. Cannot read startup output {}: {error}",
            path.display()
        ),
    }
}

fn open_detached_output(
    path: &Path,
    append: bool,
) -> std::io::Result<(std::fs::File, std::fs::File)> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let stdout = std::fs::OpenOptions::new()
        .mode(0o600)
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(path)?;
    let stderr = stdout.try_clone()?;
    Ok((stdout, stderr))
}

/// Move detached output to its permanent destination after the store commits.
/// The temporary file is left empty, so a gateway that starts itself again
/// adds nothing to the log that is there already.
pub(crate) fn publish_detached_output(directory: &Path, path: &Path) -> Result<(), String> {
    use std::os::fd::AsRawFd;

    let publish = || -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let (mut log, _) = open_detached_output(path, true)?;
        let output = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(crate::launch::output_file(directory));
        let copied = match output {
            Ok(mut output) => {
                let source = output.metadata()?;
                let target = log.metadata()?;
                if (source.dev(), source.ino()) == (target.dev(), target.ino()) {
                    None
                } else {
                    std::io::copy(&mut output, &mut log)?;
                    Some(output)
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        for target in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // The file remains open throughout duplication.
            if unsafe { libc::dup2(log.as_raw_fd(), target) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        if let Some(output) = copied {
            output.set_len(0)?;
        }
        Ok(())
    };
    publish().map_err(|error| {
        format!(
            "Cannot write detached gateway output to {}: {error}",
            path.display()
        )
    })
}

pub(super) async fn healthy(address: &str) -> bool {
    match GatewayClient::from_local_address(address) {
        Ok(client) => client.health().await.is_ok(),
        Err(_) => false,
    }
}

#[derive(Debug)]
pub(super) struct LaunchFailure {
    reason: String,
    boundary: Option<Boundary>,
}

impl LaunchFailure {
    fn new(reason: impl Into<String>, boundary: Option<Boundary>) -> Self {
        Self {
            reason: reason.into(),
            boundary,
        }
    }
}

impl std::fmt::Display for LaunchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)?;
        if let Some(boundary) = &self.boundary {
            write!(f, " {}", describe_boundary(boundary))?;
        }
        Ok(())
    }
}

pub(super) async fn wait_for_launch(
    timeout: Duration,
    observe: impl AsyncFn() -> Result<Option<Observed>, String>,
    health: impl AsyncFn(&str) -> bool,
) -> Result<String, LaunchFailure> {
    let mut deadline = Instant::now() + timeout;
    let mut preparing = false;
    let mut latest = None;
    loop {
        if let Some(entry) = observe()
            .await
            .map_err(|reason| LaunchFailure::new(reason, latest.clone()))?
        {
            if latest.as_ref() != Some(&entry.record.boundary) {
                deadline = Instant::now() + timeout;
            }
            latest = Some(entry.record.boundary.clone());
            match &entry.record.phase {
                Phase::Stopped => {
                    return Err(LaunchFailure::new("Gateway startup was stopped.", latest));
                }
                Phase::Failed { reason } => {
                    return Err(LaunchFailure::new(reason, latest));
                }
                _ if !entry.running => {
                    return Err(LaunchFailure::new(
                        "The gateway exited before it was ready.",
                        latest,
                    ));
                }
                _ if entry.record.boundary == Boundary::Crossing => preparing = true,
                Phase::ReadingStore => preparing = true,
                Phase::Carrying { from } => {
                    if !preparing {
                        eprintln!(
                            "Carrying the store forward from the schema introduced in release {from}..."
                        );
                    }
                    preparing = true;
                }
                _ if std::mem::take(&mut preparing) => deadline = Instant::now() + timeout,
                _ => {}
            }
            if let Phase::Ready { address } = entry.record.phase
                && tokio::time::timeout_at(deadline, health(&address)).await == Ok(true)
                && entry.record.process.is_running()
            {
                return Ok(address);
            }
        } else {
            preparing = false;
        }
        if !preparing && Instant::now() >= deadline {
            return Err(LaunchFailure::new(
                format!(
                    "Gateway did not become ready within {}s.",
                    timeout.as_secs()
                ),
                latest,
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn describe_boundary(boundary: &Boundary) -> String {
    match boundary {
        Boundary::Before => "The store was left as it was.".into(),
        Boundary::Crossing => "The next start will check whether the store committed.".into(),
        Boundary::After {
            carried_from: Some(release),
        } => format!(
            "The store was carried forward from the schema introduced in release {release}."
        ),
        Boundary::After { carried_from: None } => {
            "The store has committed to this build's form.".into()
        }
    }
}

/// The chosen output file, or a gateway log under the held root.
fn gateway_log_path(log_file: Option<&str>, root: &Path) -> PathBuf {
    log_file.map_or_else(|| root.join("gateway.log"), PathBuf::from)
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

#[cfg(test)]
mod tests {
    use crate::launch::LaunchRecord;
    use std::io::Write;

    use crate::test_support::{SwageHomeGuard, XdgRuntimeDirGuard};

    use super::*;

    #[tokio::test]
    async fn a_carry_seen_before_the_deadline_gets_a_fresh_wait() {
        let poll = std::cell::Cell::new(0);
        let process = ProcessIdentity::current().unwrap();
        let observe = async || {
            let phase = match poll.get() {
                0 => Phase::Carrying {
                    from: "0.0.2".into(),
                },
                1 => Phase::Admitting,
                _ => Phase::Ready {
                    address: "http://127.0.0.1:1".into(),
                },
            };
            poll.set(poll.get() + 1);
            Ok(Some(Observed {
                running: true,
                record: LaunchRecord {
                    process,
                    root: PathBuf::from("/unused"),
                    began_at: chrono::Utc::now(),
                    invocation: None,
                    boundary: Boundary::Before,
                    phase,
                },
            }))
        };
        let result = wait_for_launch(Duration::from_millis(125), observe, async |_| true).await;
        assert_eq!(result.unwrap(), "http://127.0.0.1:1");
    }

    #[tokio::test]
    async fn a_failed_launch_reports_its_own_reason() {
        let observe = async || {
            Ok(Some(Observed {
                running: false,
                record: LaunchRecord {
                    process: ProcessIdentity::current().unwrap(),
                    root: PathBuf::from("/unused"),
                    began_at: chrono::Utc::now(),
                    invocation: None,
                    boundary: Boundary::After { carried_from: None },
                    phase: Phase::Failed {
                        reason: "Failed to write runtime metadata".into(),
                    },
                },
            }))
        };
        let error = wait_for_launch(Duration::from_secs(5), observe, async |_| false)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to write runtime metadata")
        );
        assert!(error.to_string().contains("committed"));
    }

    #[test]
    fn log_path_uses_swage_root() {
        let swage_home = SwageHomeGuard::new();
        let path = gateway_log_path(None, swage_home.path());
        assert_eq!(path, swage_home.path().join("gateway.log"));
    }

    #[test]
    fn explicit_log_path_is_preserved() {
        let path = gateway_log_path(Some("relative/logs/gateway.txt"), Path::new("/unused"));
        assert_eq!(path, PathBuf::from("relative/logs/gateway.txt"));
    }

    #[test]
    fn detached_stdout_and_stderr_share_the_selected_log() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("nested/gateway.log");
        let (mut stdout, mut stderr) = open_detached_output(&path, true).unwrap();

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

    #[tokio::test]
    async fn an_unexecutable_command_names_the_binary_and_launch_mode() {
        let _runtime_dir = XdgRuntimeDirGuard::new();
        let _swage_home = SwageHomeGuard::new();
        let binary = std::env::current_exe().unwrap();
        for (foreground, mode) in [(false, "detached"), (true, "foreground")] {
            // exec cannot accept a NUL in an argument. No child can run.
            let args = StartArgs {
                host: Some("invalid\0host".into()),
                port: None,
                foreground,
                log_file: None,
            };
            let error = run(&args).await.unwrap_err();
            let message = error.to_string();
            assert!(matches!(error, ClientError::GatewayStartFailed { .. }));
            assert!(
                message.contains(mode) && message.contains(&binary.display().to_string()),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn an_unrelated_live_pid_does_not_block_a_start() {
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

        assert!(
            crate::cli::recovery::find_running(
                args.host.as_deref(),
                args.port,
                _swage_home.path(),
                &RuntimeMetadata::metadata_path()
            )
            .await
            .unwrap()
            .is_none()
        );
    }
}
