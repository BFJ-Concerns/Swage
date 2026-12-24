#![cfg(target_os = "linux")]

use std::{
    cell::Cell,
    ffi::CString,
    fs,
    io::Read,
    net::{Ipv4Addr, SocketAddr},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    process::Output,
};

use futures::FutureExt;
use serde_json::Value;

use swage_client::{http::GatewayClient, runtime::RuntimeMetadata};
use tokio::{io::unix::AsyncFd, process::Command};

use super::support::journey;

struct GatewayProbe {
    binary: PathBuf,
    root: tempfile::TempDir,
    runtime: tempfile::TempDir,
    home: tempfile::TempDir,
    port: Cell<u16>,
    explicit_root: bool,
    xdg_runtime: bool,
    metadata_events: AsyncFd<fs::File>,
}

impl GatewayProbe {
    fn new() -> Self {
        Self::with_environment(true, true)
    }

    fn without_explicit_root() -> Self {
        Self::with_environment(false, true)
    }

    fn with_default_root() -> Self {
        Self::with_environment(false, false)
    }

    fn with_environment(explicit_root: bool, xdg_runtime: bool) -> Self {
        let root = tempfile::TempDir::new().expect("failed to create the probe root");
        let runtime = super::support::scratch_tempdir();
        let home = tempfile::TempDir::new().expect("failed to create the probe home");
        let metadata_directory = if explicit_root {
            root.path().join("run")
        } else if xdg_runtime {
            runtime.path().join("swage")
        } else {
            home.path().join(".swage/run")
        };
        fs::create_dir_all(&metadata_directory).expect("create metadata watch directory");
        let metadata_events = watch_metadata(&metadata_directory);
        Self {
            binary: PathBuf::from(env!("CARGO_BIN_EXE_swage")),
            root,
            runtime,
            home,
            metadata_events,
            port: Cell::new(0),
            explicit_root,
            xdg_runtime,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command.kill_on_drop(true);
        command.env("HOME", self.home.path());
        if self.explicit_root {
            command.env("SWAGE_HOME", self.root.path());
        } else {
            command.env_remove("SWAGE_HOME");
        }
        if self.xdg_runtime {
            command.env("XDG_RUNTIME_DIR", self.runtime.path());
        } else {
            command.env_remove("XDG_RUNTIME_DIR");
        }
        command
    }

    async fn run(&self, arguments: &[&str]) -> Output {
        self.command()
            .args(arguments)
            .output()
            .await
            .expect("failed to invoke the Swage CLI")
    }

    fn assert_success(&self, output: Output) {
        assert!(
            output.status.success(),
            "command failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn assert_ready_after_start(
        &self,
        output: Output,
        previous_pid: Option<u32>,
        requested_port: u16,
    ) {
        self.assert_success(output);
        self.wait_for_ready_process(previous_pid, requested_port)
            .await;
    }

    async fn wait_for_ready_process(&self, previous_pid: Option<u32>, requested_port: u16) -> u32 {
        loop {
            if let Ok(metadata) = RuntimeMetadata::load_from(&self.metadata_path())
                && Some(metadata.pid) != previous_pid
            {
                assert!(
                    !metadata.is_stale(),
                    "gateway published a dead PID: {metadata:?}"
                );
                let address: SocketAddr = metadata
                    .address
                    .strip_prefix("http://")
                    .expect("gateway publishes an HTTP address")
                    .parse()
                    .expect("gateway publishes its bound socket address");
                assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
                assert_ne!(
                    address.port(),
                    0,
                    "gateway must publish the actual assigned port"
                );
                if requested_port != 0 {
                    assert_eq!(address.port(), requested_port);
                }
                // Startup publishes metadata after binding. The live request can
                // wait for the server to accept it; a failed health check is a
                // product failure, not a reason to retry or extend a deadline.
                GatewayClient::new(&metadata.address)
                    .health()
                    .await
                    .expect("published replacement must serve its health endpoint");
                self.port.set(address.port());
                return metadata.pid;
            }
            // The directory watch is installed before any CLI invocation. An
            // atomic metadata rename wakes this reader even if it occurred
            // between the read above and registering interest in the fd.
            let mut ready = self
                .metadata_events
                .readable()
                .await
                .expect("metadata event readiness");
            let mut events = [0u8; 4096];
            match ready.try_io(|fd| {
                let mut file = fd.get_ref();
                file.read(&mut events)
            }) {
                Ok(result) => {
                    result.expect("read metadata events");
                }
                Err(_) => continue,
            }
        }
    }

    fn metadata_path(&self) -> PathBuf {
        if self.explicit_root {
            self.root.path().join("run/metadata.json")
        } else if self.xdg_runtime {
            self.runtime.path().join("swage/metadata.json")
        } else {
            self.home.path().join(".swage/run/metadata.json")
        }
    }

    fn pid(&self) -> u32 {
        let bytes = fs::read(self.metadata_path()).expect("failed to read runtime metadata");
        let metadata: Value =
            serde_json::from_slice(&bytes).expect("runtime metadata was not valid JSON");
        metadata["pid"]
            .as_u64()
            .expect("runtime metadata did not contain a numeric PID") as u32
    }

    async fn start(&self) {
        self.assert_ready_after_start(
            self.run(&["gateway", "start", "--port", "0"]).await,
            None,
            0,
        )
        .await;
    }

    async fn stop(&self) {
        let output = self.run(&["gateway", "stop", "--force"]).await;
        assert!(
            output.status.success()
                || (!self.metadata_path().exists()
                    && String::from_utf8_lossy(&output.stderr).contains("no metadata file found")),
            "fixture cleanup failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    async fn journey(self, body: impl AsyncFnOnce(&Self)) {
        // Keep the disposable roots alive through asynchronous cleanup even
        // when the journey panics or its hang guard expires.
        let result = AssertUnwindSafe(journey(body(&self))).catch_unwind().await;
        let cleanup = AssertUnwindSafe(journey(self.stop())).catch_unwind().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        if let Err(panic) = cleanup {
            std::panic::resume_unwind(panic);
        }
    }
}

impl Drop for GatewayProbe {
    fn drop(&mut self) {
        let data_root = if self.explicit_root {
            self.root.path().to_path_buf()
        } else {
            self.home.path().join(".swage")
        };
        eprintln!(
            "gateway fixture final state: metadata {:?}; daemon log: {}",
            fs::read_to_string(self.metadata_path()),
            fs::read_to_string(data_root.join("gateway.log")).unwrap_or_default()
        );
        // No subprocess or wait may block Drop after a timeout. The metadata
        // belongs to this disposable fixture; terminate a surviving daemon if
        // its asynchronous cleanup could not finish.
        if let Ok(metadata) = RuntimeMetadata::load_from(&self.metadata_path()) {
            let expected_home = format!("HOME={}", self.home.path().display());
            let environment =
                fs::read(format!("/proc/{}/environ", metadata.pid)).unwrap_or_default();
            if environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == expected_home.as_bytes())
            {
                // SAFETY: signal only a process belonging to this disposable HOME.
                unsafe { libc::kill(metadata.pid as i32, libc::SIGKILL) };
            }
        }
    }
}

#[tokio::test]
async fn start_names_the_launch_directory_and_temporary_output_on_failure() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let probe = GatewayProbe::new();
    let launches = probe.runtime.path().join("swage-launches");
    let check = async |operation: &str, path: &Path| {
        let output = journey(probe.run(&["gateway", "start", "--port", "0"])).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(
            stderr.contains(operation) && stderr.contains(&path.display().to_string()),
            "{stderr}"
        );
        assert!(!stderr.contains("read gateway metadata"), "{stderr}");
    };
    symlink(&launches, &launches).unwrap();
    check("locate the launch directory", &launches).await;
    fs::remove_file(&launches).unwrap();
    let directory =
        swage_gateway::launch::directory_in(Some(probe.runtime.path()), None, probe.root.path())
            .unwrap();
    fs::create_dir(&launches).unwrap();
    fs::set_permissions(&launches, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&directory, "").unwrap();
    check("prepare launch directory", &directory).await;
    fs::remove_file(&directory).unwrap();
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    let output = swage_gateway::launch::output_file(&directory);
    fs::create_dir(&output).unwrap();
    check("open detached startup output", &output).await;
}

#[tokio::test]
async fn lifecycle_and_run_name_the_file_that_could_not_be_read() {
    let probe = GatewayProbe::new();
    let defaults = probe.root.path().join("service.json");
    fs::write(&defaults, "{").unwrap();
    for command in ["start", "stop", "restart"] {
        let output = journey(probe.run(&["gateway", command])).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains("parse gateway defaults")
                && stderr.contains(&defaults.display().to_string()),
            "{stderr}"
        );
    }
    let pairings = probe.root.path().join("client-pairings.json");
    fs::write(&pairings, "{").unwrap();
    let output = journey(probe.run(&["run", "hello"])).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("read gateway pairings")
            && stderr.contains(&pairings.display().to_string()),
        "{stderr}"
    );
    fs::write(probe.metadata_path(), "{").unwrap();
    let output = journey(probe.run(&["gateway", "stop"])).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("read gateway metadata")
            && stderr.contains(&probe.metadata_path().display().to_string()),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_log_write_reports_the_destination_after_the_child_exits() {
    let probe = GatewayProbe::new();
    let log = probe.root.path().join("gateway.log");
    fs::create_dir(&log).unwrap();
    let output = journey(probe.run(&["gateway", "start", "--port", "0"])).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&log.display().to_string()), "{stderr}");
    assert!(!stderr.contains("/proc/self/fd/"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_provider_placement_leaves_the_running_gateway_serving() {
    GatewayProbe::new()
        .journey(async |probe| {
            probe.start().await;
            let running = RuntimeMetadata::load_from(&probe.metadata_path()).unwrap();
            let placement = swage_config::ProviderCallPlacement::path(probe.root.path());
            fs::write(&placement, "[").unwrap();
            let refused = probe.run(&["gateway", "restart"]).await;
            assert!(!refused.status.success());
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert!(
                stderr.contains(&placement.display().to_string()),
                "{stderr}"
            );
            assert!(!stderr.contains("/proc/self/fd/"), "{stderr}");
            assert_eq!(probe.pid(), running.pid);
            GatewayClient::new(&running.address).health().await.unwrap();
        })
        .await;
}

/// The run of the gateway serving at the published address, which a restart
/// changes though its PID stays; `None` while none answers.
async fn serving_run(probe: &GatewayProbe) -> Option<(RuntimeMetadata, String)> {
    let metadata = RuntimeMetadata::load_from(&probe.metadata_path()).ok()?;
    let settings: Value = reqwest::get(format!("{}/api/settings", metadata.address))
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let run = settings["revision"]["gateway_run"].as_str()?.to_owned();
    Some((metadata, run))
}

/// A gateway `swage gateway start` left running starts itself again when it
/// is asked to over its API, as the same process at the same address with the
/// environment it was started with, and goes on where a fresh start would fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_gateway_restarts_itself_and_refuses_where_it_could_not_start_again() {
    GatewayProbe::new()
        .journey(async |probe| {
            probe.start().await;
            let (first, first_run) = serving_run(probe).await.expect("the gateway serves");
            let http = reqwest::Client::new();
            let ask = async |address: &str| {
                http.post(format!("{address}/api/settings/restart"))
                    .send()
                    .await
                    .expect("the restart route answers")
            };

            let placement = swage_config::ProviderCallPlacement::path(probe.root.path());
            let placed = fs::read_to_string(&placement).unwrap();
            let defaults = probe.root.path().join("service.json");
            for broken in [&placement, &defaults] {
                fs::write(broken, "[").unwrap();
                let refused = ask(&first.address).await;
                assert!(refused.status().is_client_error());
                let reason = refused.text().await.unwrap();
                assert!(reason.contains("could not start again"), "{reason}");
                assert_eq!(serving_run(probe).await.unwrap().1, first_run);
                fs::write(&placement, &placed).unwrap();
            }
            fs::remove_file(&defaults).unwrap();

            let environment = process_environment(first.pid);
            let status: Value = ask(&first.address)
                .await
                .error_for_status()
                .expect("the restart is accepted")
                .json()
                .await
                .unwrap();
            assert_eq!(status["can_restart"], true);
            let second = loop {
                match serving_run(probe).await {
                    Some((metadata, run)) if run != first_run => break metadata,
                    _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                }
            };
            assert_eq!(second.pid, first.pid);
            assert_eq!(second.address, first.address);
            // The hold is passed under a variable that names descriptors,
            // which the detached start passed too. The port the first run
            // served on is the restart's own to pass.
            let named = |environment: Vec<u8>| {
                let mut names: Vec<_> = environment
                    .split(|byte| *byte == 0)
                    .filter_map(|entry| entry.split(|byte| *byte == b'=').next())
                    .map(<[u8]>::to_vec)
                    .collect();
                names.retain(|name| name != b"SWAGE_RESTART_PORT");
                names.sort();
                names
            };
            assert_eq!(named(process_environment(second.pid)), named(environment));

            // The process still answers to the command line's stop.
            let output = probe.run(&["gateway", "stop", "--force"]).await;
            probe.assert_success(output);
            assert!(!probe.metadata_path().exists());
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_file_that_cannot_be_opened_is_not_a_running_gateway() {
    let probe = GatewayProbe::new();
    fs::create_dir(
        probe
            .root
            .path()
            .join(swage_gateway::data_root_hold::LOCK_FILE),
    )
    .unwrap();
    for command in ["stop", "restart"] {
        let output = journey(probe.run(&["gateway", command])).await;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("cannot reserve the data root"), "{stderr}");
        assert!(!stderr.contains("already running"), "{stderr}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_reports_the_daemons_configuration_error_on_stderr() {
    let probe = GatewayProbe::new();
    fs::write(
        probe.root.path().join("config.toml"),
        "[server]\nport = \"broken-port\"\n",
    )
    .unwrap();
    let output = journey(probe.run(&["gateway", "start", "--port", "0"])).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "invalid configuration was accepted"
    );
    assert!(
        stderr.contains("server.port: expected integer, found string"),
        "startup diagnostic missing from CLI stderr: {stderr}"
    );
    assert!(
        !stderr.contains("did not become ready"),
        "startup error became a readiness timeout: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_bare_ipv6_host_serves_at_the_address_printed_on_start() {
    GatewayProbe::new()
        .journey(async |probe| {
            probe.assert_success(
                probe
                    .run(&["gateway", "set-defaults", "--host", "::1", "--port", "0"])
                    .await,
            );
            let output = probe.run(&["gateway", "start"]).await;
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            probe.assert_success(output);
            let address = stdout
                .lines()
                .find_map(|line| line.strip_prefix("Gateway started on "))
                .expect("startup must print a browser address");
            assert!(address.starts_with("http://[::1]:"), "{address}");
            GatewayClient::new(address).health().await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_reports_the_missing_provider_on_a_healthy_gateway() {
    GatewayProbe::new()
        .journey(async |probe| {
            probe.start().await;
            let output = probe.run(&["run", "hello"]).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{stderr}");
            assert!(
                stderr.contains("no default provider/model pair is configured"),
                "{stderr}"
            );
            assert!(!stderr.contains("Gateway is not running"), "{stderr}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_stop_status_reports_not_running_without_an_error() {
    GatewayProbe::new()
        .journey(async |probe| {
            probe.start().await;
            probe.assert_success(probe.run(&["gateway", "stop"]).await);
            assert!(!probe.metadata_path().exists());

            let output = probe.run(&["gateway", "status"]).await;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && !stdout.contains("Error:") && !stderr.contains("Error:"),
                "stopped status must succeed without an error\nstdout: {stdout}\nstderr: {stderr}"
            );
            assert!(
                stdout.contains("not running") || stderr.contains("not running"),
                "stopped status must report not running\nstdout: {stdout}\nstderr: {stderr}"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_after_sigkill_recovers_without_a_status_call() {
    GatewayProbe::new().journey(async |probe| {
        let mut child = probe.command()
            .args(["gateway", "start", "--foreground", "--port", "0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn foreground gateway");
        let first_pid = tokio::select! {
            pid = probe.wait_for_ready_process(None, 0) => pid,
            status = child.wait() => panic!("foreground gateway exited before readiness: {status:?}"),
        };
        assert_eq!(Some(first_pid), child.id());
        child.start_kill().expect("SIGKILL foreground gateway");
        // Do not poll child.wait(): start must recover while the terminated
        // process is still an unreaped zombie and its metadata remains intact.
        loop {
            let status = fs::read_to_string(format!("/proc/{first_pid}/status"))
                .expect("unreaped foreground process still has a proc entry");
            if status.lines().any(|line| line.starts_with("State:") && line.contains('Z')) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(probe.pid(), first_pid);
        let metadata = RuntimeMetadata::load_from(&probe.metadata_path()).expect("killed gateway metadata");
        assert!(
            GatewayClient::new(&metadata.address).health().await.is_err(),
            "killed gateway must no longer serve health"
        );
        let output = probe.run(&["gateway", "start", "--port", "0"]).await;
        probe.assert_ready_after_start(output, Some(first_pid), 0).await;
        assert_ne!(probe.pid(), first_pid, "start must publish a replacement PID");
        child.wait().await.expect("reap killed foreground gateway");
    }).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_start_regenerates_fresh_and_damaged_shipped_skill_projection() {
    GatewayProbe::new()
        .journey(async |probe| {
            use std::os::unix::fs::PermissionsExt;
            let projected = probe
                .root
                .path()
                .join("generated/shipped-skills/commission/scripts/create-annexe.sh");
            let projection_root = probe.root.path().join("generated/shipped-skills");
            let expected =
                include_str!("../../../../shipped/skills/commission/scripts/create-annexe.sh");

            probe.start().await;
            assert_eq!(
                fs::read(&projected).expect("gateway startup projected shipped skill"),
                expected.as_bytes(),
                "the gateway startup consumer must project bundled skill bytes into a fresh root"
            );
            probe.stop().await;

            fs::write(&projected, "damaged projection").expect("damage projected skill");
            fs::set_permissions(&projected, fs::Permissions::from_mode(0o600))
                .expect("remove projected script execute mode");
            let stray = projection_root.join("stray.txt");
            fs::write(&stray, "stray").expect("write stray projection file");

            probe.start().await;
            assert_eq!(
                fs::read(&projected).expect("gateway startup restored shipped skill"),
                expected.as_bytes(),
                "a later gateway startup must replace damaged projected bytes"
            );
            assert!(
                !stray.exists(),
                "a later gateway startup must replace the complete shipped-skill projection"
            );
            assert_eq!(
                fs::metadata(&projected)
                    .expect("gateway startup restored projected script metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755,
                "a later gateway startup must restore executable projected scripts"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_recovers_xdg_metadata_without_swage_home() {
    GatewayProbe::without_explicit_root()
        .journey(async |probe| {
            assert_restart_recovers_without_swage_home(probe).await;
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_recovers_default_root_metadata_without_overrides() {
    GatewayProbe::with_default_root()
        .journey(async |probe| {
            assert_restart_recovers_without_swage_home(probe).await;
        })
        .await;
}

async fn assert_restart_recovers_without_swage_home(probe: &GatewayProbe) {
    probe.start().await;
    let first_pid = probe.pid();
    fs::remove_file(probe.metadata_path()).expect("failed to remove live runtime metadata");

    let port = probe.port.get().to_string();
    let output = probe
        .run(&["gateway", "restart", "--force", "--port", &port])
        .await;
    probe
        .assert_ready_after_start(output, Some(first_pid), probe.port.get())
        .await;

    let second_pid = probe.pid();
    assert_ne!(first_pid, second_pid);
    let environment = process_environment(second_pid);
    assert!(
        !environment
            .split(|byte| *byte == 0)
            .any(|entry| entry.starts_with(b"SWAGE_HOME=")),
        "replacement gateway gained an explicit SWAGE_HOME"
    );
    let expected_home = format!("HOME={}", probe.home.path().display());
    assert!(
        environment
            .split(|byte| *byte == 0)
            .any(|entry| entry == expected_home.as_bytes()),
        "replacement gateway did not receive recovered HOME"
    );
    let recovered_xdg = environment
        .split(|byte| *byte == 0)
        .find(|entry| entry.starts_with(b"XDG_RUNTIME_DIR="));
    if probe.xdg_runtime {
        let expected_xdg = format!("XDG_RUNTIME_DIR={}", probe.runtime.path().display());
        assert_eq!(recovered_xdg, Some(expected_xdg.as_bytes()));
    } else {
        assert_eq!(recovered_xdg, None);
    }
}

fn process_environment(pid: u32) -> Vec<u8> {
    fs::read(Path::new("/proc").join(pid.to_string()).join("environ"))
        .expect("failed to read the replacement process environment")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_preserves_running_environment_and_still_starts_when_nothing_is_running() {
    GatewayProbe::new()
        .journey(async |probe| {
            probe.start().await;
            let first_pid = probe.pid();

            let invoking_runtime =
                tempfile::TempDir::new().expect("failed to create invoking runtime");
            let invoking_home = tempfile::TempDir::new().expect("failed to create invoking home");
            let invoking_metadata = invoking_runtime.path().join("swage/metadata.json");
            fs::create_dir_all(invoking_metadata.parent().unwrap())
                .expect("failed to create invoking metadata directory");
            // Keep the live metadata discoverable while giving the restart process a
            // conflicting runtime directory whose inherited value would fail below.
            fs::hard_link(probe.metadata_path(), &invoking_metadata)
                .expect("failed to expose runtime metadata to the restart command");

            let live_log = probe.root.path().join("gateway.log");
            fs::remove_file(&live_log).expect("failed to remove the initial gateway log");

            let port = "0";
            let mut restart = probe.command();
            let output = restart
                .env_remove("SWAGE_HOME")
                .env("HOME", invoking_home.path())
                .env("XDG_RUNTIME_DIR", invoking_runtime.path())
                .args(["gateway", "restart", "--force", "--port", port])
                .output()
                .await
                .expect("failed to invoke gateway restart");
            probe
                .assert_ready_after_start(output, Some(first_pid), 0)
                .await;

            let second_pid = probe.pid();
            assert_ne!(first_pid, second_pid);
            let environment = process_environment(second_pid);
            for (name, value) in [
                ("SWAGE_HOME", probe.root.path()),
                ("HOME", probe.home.path()),
                ("XDG_RUNTIME_DIR", probe.runtime.path()),
            ] {
                let expected = format!("{name}={}", value.display());
                assert!(
                    environment
                        .split(|byte| *byte == 0)
                        .any(|entry| entry == expected.as_bytes()),
                    "replacement gateway did not receive recovered {name}"
                );
            }
            assert!(live_log.exists());
            assert_eq!(
                RuntimeMetadata::load_from(&invoking_metadata).unwrap().pid,
                first_pid
            );
            assert!(!invoking_home.path().join(".swage/gateway.log").exists());
            assert!(!invoking_home.path().join(".swage/swage.db").exists());

            probe.stop().await;
            assert!(!probe.metadata_path().exists());

            let output = probe
                .run(&["gateway", "restart", "--force", "--port", port])
                .await;
            probe.assert_ready_after_start(output, None, 0).await;
            assert!(probe.metadata_path().exists());
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_restart_preserves_running_environment() {
    GatewayProbe::new().journey(async |probe| {
        probe.start().await;
        let first_pid = probe.pid();

        let invoking_runtime = tempfile::TempDir::new().expect("failed to create invoking runtime");
        let invoking_home = tempfile::TempDir::new().expect("failed to create invoking home");
        let invoking_metadata = invoking_runtime.path().join("swage/metadata.json");
        fs::create_dir_all(invoking_metadata.parent().unwrap())
            .expect("failed to create invoking metadata directory");
        fs::hard_link(probe.metadata_path(), &invoking_metadata)
            .expect("failed to expose runtime metadata to the restart command");

        let port = "0";
        let mut restart = probe.command()
            .kill_on_drop(true)
            .env_remove("SWAGE_HOME")
            .env("HOME", invoking_home.path())
            .env("XDG_RUNTIME_DIR", invoking_runtime.path())
            .args([
                "gateway",
                "restart",
                "--force",
                "--foreground",
                "--port",
                port,
            ])
            .spawn()
            .expect("failed to invoke foreground gateway restart");

        let second_pid = tokio::select! {
            pid = probe.wait_for_ready_process(Some(first_pid), 0) => pid,
            status = restart.wait() => panic!("foreground restart exited before readiness: {status:?}"),
        };
        let environment = process_environment(second_pid);
        for (name, value) in [
            ("SWAGE_HOME", probe.root.path()),
            ("HOME", probe.home.path()),
            ("XDG_RUNTIME_DIR", probe.runtime.path()),
        ] {
            let expected = format!("{name}={}", value.display());
            assert!(
                environment
                    .split(|byte| *byte == 0)
                    .any(|entry| entry == expected.as_bytes()),
                "foreground replacement gateway did not receive recovered {name}"
            );
        }
        assert_eq!(RuntimeMetadata::load_from(&invoking_metadata).unwrap().pid, first_pid);

        let stop_output = probe.run(&["gateway", "stop", "--force"]).await;
        probe.assert_success(stop_output);
        let status = restart
            .wait()
            .await
            .expect("failed to wait for foreground gateway restart");
        assert!(status.success(), "foreground restart failed: {status}");
        assert!(!probe.metadata_path().exists());
    })
    .await;
}

/// A configuration FIFO lets the test interrupt the launcher while the
/// detached gateway is still before commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_a_detached_start_stops_its_child_before_commit() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        assert_detached_start_forwards_shutdown(signal).await;
    }
}

async fn assert_detached_start_forwards_shutdown(signal: libc::c_int) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::Stdio;
    use std::time::Duration;

    let probe = GatewayProbe::new();
    let config = probe.root.path().join("config.toml");
    let fifo = CString::new(config.as_os_str().as_bytes()).expect("configuration FIFO path");
    // SAFETY: the path is a valid, NUL-terminated name in the disposable root.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let launcher = probe
        .command()
        .args(["gateway", "start", "--port", "0"])
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn detached launcher");
    let directory =
        swage_gateway::launch::directory_in(Some(probe.runtime.path()), None, probe.root.path())
            .expect("resolve the fixture launch directory");
    let (launch, _writer) = journey(async {
        loop {
            if let Some(launch) = swage_gateway::launch::LaunchRecord::observe(&directory)
                .expect("read the detached launch record")
            {
                match fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&config)
                {
                    Ok(writer) => break (launch, writer),
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
                    Err(error) => panic!("opening the test FIFO: {error}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    struct GatewayChild(swage_gateway::launch::ProcessIdentity);
    impl Drop for GatewayChild {
        fn drop(&mut self) {
            if self.0.is_running() {
                // SAFETY: this is still the test gateway's process identity.
                unsafe { libc::kill(self.0.pid.cast_signed(), libc::SIGKILL) };
            }
        }
    }
    let _child = GatewayChild(launch.record.process);
    let pid = launch.record.process.pid.cast_signed();
    // SAFETY: this PID is the disposable fixture's live gateway.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    journey(async {
        loop {
            let status = fs::read_to_string(format!("/proc/{pid}/status"))
                .expect("read the stopped gateway's status");
            if status.lines().any(|line| line.starts_with("State:\tT")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // SAFETY: this PID is the fixture's live launcher.
    assert_eq!(
        unsafe {
            libc::kill(
                launcher.id().expect("detached launcher PID").cast_signed(),
                signal,
            )
        },
        0
    );

    // A stopped process cannot consume the forwarded SIGTERM. Wait for the
    // kernel to show it was sent before releasing the configuration read.
    let forwarded = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let status = fs::read_to_string(format!("/proc/{pid}/status"))
                .expect("read pending signals from the stopped gateway");
            let pending = status
                .lines()
                .find_map(|line| line.strip_prefix("ShdPnd:"))
                .expect("find the pending signal mask");
            let signals =
                u64::from_str_radix(pending.trim(), 16).expect("parse the pending signal mask");
            if signals & (1 << (libc::SIGTERM - 1)) != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    // SAFETY: the fixture still owns this stopped child.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
    // Keep the FIFO writer open and silent through exit. A stopped launch
    // must release its hold without receiving configuration bytes or EOF.
    let output = journey(launcher.wait_with_output())
        .await
        .expect("wait for the interrupted launcher");
    assert!(
        forwarded.is_ok(),
        "signal {signal} did not forward SIGTERM to the child"
    );
    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("startup was interrupted"), "{error}");
    assert!(!launch.record.process.is_running());
    assert!(!probe.root.path().join("swage.db").exists());
    assert!(!probe.root.path().join("gateway.log").exists());
    assert!(
        !probe
            .root
            .path()
            .join(swage_gateway::data_root_hold::LOCK_FILE)
            .exists()
    );
    assert!(!probe.metadata_path().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_account_cannot_block_gateway_start_or_restart_with_a_directory_lock() {
    use std::os::unix::fs::PermissionsExt;
    use swage_gateway::data_root_hold::{LOCK_FILE, second_account};

    GatewayProbe::new()
        .journey(async |probe| {
            let root = probe.root.path();
            second_account::open_to_other_accounts(root);
            let Some(_directory_lock) = second_account::lock_directory(root) else {
                return;
            };

            probe.start().await;
            let first_pid = probe.pid();
            let lock = root.join(LOCK_FILE);
            assert_eq!(
                fs::metadata(&lock)
                    .expect("gateway lock exists")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            let read = second_account::command("cat")
                .env("LC_ALL", "C")
                .arg(&lock)
                .output()
                .expect("probe lock-file access as the second account");
            assert!(!read.status.success(), "{read:?}");
            assert!(
                String::from_utf8_lossy(&read.stderr).contains("Permission denied"),
                "{read:?}"
            );

            let competing = probe.run(&["gateway", "start", "--port", "0"]).await;
            assert!(!competing.status.success(), "{competing:?}");
            assert!(
                String::from_utf8_lossy(&competing.stderr)
                    .contains("Another gateway is running or starting")
            );
            assert_eq!(probe.pid(), first_pid);

            let restarted = probe.run(&["gateway", "restart", "--port", "0"]).await;
            probe
                .assert_ready_after_start(restarted, Some(first_pid), 0)
                .await;
            assert_ne!(probe.pid(), first_pid);
            probe.stop().await;
            assert!(!lock.exists(), "orderly stop removes the account lock file");

            let refused = probe.run(&["gateway", "start", "--host", "invalid"]).await;
            assert!(!refused.status.success(), "{refused:?}");
            assert!(String::from_utf8_lossy(&refused.stderr).contains("Invalid gateway host"));
            assert!(
                !lock.exists(),
                "a refused detached start removes the account lock file"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_restart_refuses_a_root_alias_that_now_names_another_directory() {
    use std::os::unix::fs::symlink;

    GatewayProbe::new()
        .journey(async |probe| {
            let alias = probe.runtime.path().join("root-alias");
            symlink(probe.root.path(), &alias).expect("create a path to the gateway root");
            let started = probe
                .command()
                .env("SWAGE_HOME", &alias)
                .args(["gateway", "start", "--port", "0"])
                .output()
                .await
                .expect("start gateway through the root alias");
            probe.assert_ready_after_start(started, None, 0).await;
            let running =
                RuntimeMetadata::load_from(&probe.metadata_path()).expect("ready gateway metadata");

            let other = probe.runtime.path().join("another-root");
            fs::create_dir(&other).expect("create the unrelated root");
            fs::remove_file(&alias).expect("clear the gateway alias");
            symlink(&other, &alias).expect("point the alias at the unrelated root");
            let refused = probe.run(&["gateway", "restart", "--port", "0"]).await;
            assert!(!refused.status.success(), "{refused:?}");
            assert!(
                String::from_utf8_lossy(&refused.stderr).contains("does not hold the data root")
            );
            assert_eq!(probe.pid(), running.pid);
            GatewayClient::new(&running.address)
                .health()
                .await
                .expect("the original gateway still serves");
            assert!(
                fs::read_dir(other)
                    .expect("read the unrelated root")
                    .next()
                    .is_none()
            );
            probe.stop().await;
            assert!(
                !probe.metadata_path().exists(),
                "shutdown removes metadata from the held root"
            );
        })
        .await;
}

/// Exercise the real cgroup check with a disposable user unit. Hosts
/// without a systemd user bus cannot supply this integration fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_discovers_the_service_without_metadata_and_survives_a_failed_pid_query() {
    use std::os::unix::fs::PermissionsExt;

    let Ok(bus) = Command::new("/usr/bin/systemctl")
        .args(["--user", "show-environment"])
        .output()
        .await
    else {
        return;
    };
    if !bus.status.success() {
        eprintln!("Skipping supervised restart: no systemd user bus");
        return;
    }
    let probe = GatewayProbe::new();
    let unit = format!("swage-lifecycle-test-{}.service", uuid::Uuid::new_v4());
    struct Unit(String);
    impl Drop for Unit {
        fn drop(&mut self) {
            let _ = std::process::Command::new("/usr/bin/systemctl")
                .args(["--user", "stop", "--", &self.0])
                .output();
        }
    }
    let unit = Unit(unit);
    let started = Command::new("/usr/bin/systemd-run")
        .args(["--user", "--unit", &unit.0])
        .arg(format!("--setenv=HOME={}", probe.home.path().display()))
        .arg(format!(
            "--setenv=SWAGE_HOME={}",
            probe.root.path().display()
        ))
        .arg(format!(
            "--setenv=XDG_RUNTIME_DIR={}",
            probe.runtime.path().display()
        ))
        .arg(&probe.binary)
        .args(["--server-mode", "gateway", "start", "--port", "0"])
        .output()
        .await
        .expect("create the disposable systemd gateway");
    probe.assert_success(started);
    let first = journey(probe.wait_for_ready_process(None, 0)).await;
    let port = probe.port.get().to_string();
    probe.assert_success(
        probe
            .run(&["gateway", "set-defaults", "--port", &port])
            .await,
    );
    fs::remove_file(probe.metadata_path()).expect("remove the ready gateway's metadata");
    let directory =
        swage_gateway::launch::directory_in(Some(probe.runtime.path()), None, probe.root.path())
            .expect("resolve the service launch directory");
    // Simulate a serving gateway whose runtime records were lost.
    let record = fs::read_dir(directory)
        .expect("read the service launch directory")
        .find_map(|entry| {
            let path = entry.expect("read a service launch directory entry").path();
            (path
                .extension()
                .is_some_and(|extension| extension == "json"))
            .then_some(path)
        })
        .expect("find the service launch record");
    fs::remove_file(record).expect("remove the ready gateway's launch record");

    let shim = probe.runtime.path().join("systemctl");
    fs::write(
        &shim,
        r#"#!/bin/sh
case " $* " in
  *" --property=MainPID --value "*) echo owner >> "$SWAGE_TEST_MANAGER_LOG" ;;
  *" --property=MainPID,InvocationID "*) echo failed-query >> "$SWAGE_TEST_MANAGER_LOG"; exit 1 ;;
esac
exec /usr/bin/systemctl "$@"
"#,
    )
    .expect("write the systemctl fixture");
    fs::set_permissions(shim, fs::Permissions::from_mode(0o700))
        .expect("make the systemctl fixture executable");
    let manager_log = probe.runtime.path().join("manager.log");
    let path = std::env::join_paths(std::iter::once(probe.runtime.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").expect("read the test process PATH")),
    ))
    .expect("prepend the systemctl fixture to PATH");
    let restart = journey(
        probe
            .command()
            .env("PATH", path)
            .env("SWAGE_TEST_MANAGER_LOG", &manager_log)
            .args(["gateway", "restart"])
            .output(),
    )
    .await
    .expect("run restart through the test service manager");
    let stdout = String::from_utf8_lossy(&restart.stdout).into_owned();
    probe.assert_success(restart);
    assert!(
        stdout.contains(&format!("Gateway restarted through {}", unit.0)),
        "{stdout}"
    );
    let calls = fs::read_to_string(manager_log).expect("read the service manager's recorded calls");
    assert!(calls.starts_with("owner\n"), "{calls}");
    assert!(calls.contains("failed-query"), "{calls}");
    let second = journey(probe.wait_for_ready_process(Some(first), 0)).await;
    assert_ne!(first, second);
}

fn watch_metadata(directory: &Path) -> AsyncFd<fs::File> {
    // SAFETY: inotify_init1 takes only flags and returns a new owned fd.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(
        fd >= 0,
        "create metadata event fd: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: fd is valid, newly allocated and transferred exactly once.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let path = CString::new(directory.as_os_str().as_bytes()).expect("metadata directory path");
    // SAFETY: file owns a live inotify fd and path is NUL-terminated.
    let watch = unsafe {
        libc::inotify_add_watch(
            file.as_raw_fd(),
            path.as_ptr(),
            libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
        )
    };
    assert!(
        watch >= 0,
        "watch metadata directory: {}",
        std::io::Error::last_os_error()
    );
    AsyncFd::new(file).expect("register metadata events with the test runtime")
}
