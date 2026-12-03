//! The installed systemd tool worker and its call endpoint.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::num::{NonZeroU8, NonZeroU32};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use swage_protocol::sandbox::placement::{PlacementWorker, ProcessExit};
use swage_protocol::sandbox::worker::WorkerStartup;
use tokio::net::UnixListener;

use super::{PreparedPlacement, ToolPlacement, pidfd};

#[derive(Clone)]
enum WorkerExit {
    Systemd(String),
    Isolated(Arc<Mutex<Child>>),
}

pub(super) struct WorkerProcess {
    exit: WorkerExit,
    pidfd: tokio::io::unix::AsyncFd<OwnedFd>,
}

impl WorkerProcess {
    pub(super) async fn exited(&self) -> io::Result<()> {
        self.pidfd.readable().await.map(|_| ())
    }

    pub(super) fn kill(&self) -> io::Result<()> {
        // SAFETY: the pidfd is held and no siginfo pointer is supplied.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.pidfd.get_ref().as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    pub(super) async fn exit_status(&self) -> io::Result<ProcessExit> {
        let WorkerExit::Systemd(unit) = &self.exit else {
            let WorkerExit::Isolated(child) = &self.exit else {
                unreachable!()
            };
            let child = Arc::clone(child);
            return tokio::task::spawn_blocking(move || {
                let status = child
                    .lock()
                    .map_err(|_| io::Error::other("worker reaper is unavailable"))?
                    .wait()?;
                process_exit(status)
            })
            .await?;
        };
        // The pidfd can wake before the service manager records waitid's
        // result. Keep the unit loaded until it has observed the same exit.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let output = tokio::process::Command::new("/usr/bin/systemctl")
                    .args([
                        "--system",
                        "show",
                        "--property=ExecMainCode,ExecMainStatus",
                        "--",
                        unit,
                    ])
                    .kill_on_drop(true)
                    .output()
                    .await?;
                if !output.status.success() {
                    return Err(io::Error::other(
                        "could not read the worker unit's exit status",
                    ));
                }
                if let Some(exit) = parse_exit(&String::from_utf8_lossy(&output.stdout))? {
                    return Ok(exit);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(io::Error::other)?
    }
}

fn parse_exit(output: &str) -> io::Result<Option<ProcessExit>> {
    let number = |key| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|text| text.parse::<i32>().ok())
    };
    match (number("ExecMainCode="), number("ExecMainStatus=")) {
        (Some(0), Some(0)) => Ok(None),
        (Some(libc::CLD_EXITED), Some(value)) => u8::try_from(value)
            .map(|code| Some(ProcessExit::Exited { code }))
            .map_err(io::Error::other),
        (Some(libc::CLD_KILLED | libc::CLD_DUMPED), Some(value)) => {
            let signal = u8::try_from(value)
                .ok()
                .and_then(NonZeroU8::new)
                .ok_or_else(|| io::Error::other("invalid worker exit signal"))?;
            Ok(Some(ProcessExit::Signalled { signal }))
        }
        _ => Err(io::Error::other("invalid worker exit status")),
    }
}

/// Check the installed unit's effective settings, including drop-ins. A
/// template that cannot preserve custody is unusable even on relaxed turns.
pub fn verify_worker_unit(unit: &str, placement: &ToolPlacement) -> io::Result<()> {
    let directory = placement.directory();
    let root = directory.join("root");
    let net = directory.join("net");
    let required = [
        ("LoadState", "loaded"),
        ("RootDirectory", root.to_str().expect("placement root")),
        (
            "NetworkNamespacePath",
            net.to_str().expect("placement namespace"),
        ),
        ("PrivatePIDs", "yes"),
        ("PrivateIPC", "yes"),
        ("PrivateDevices", "yes"),
        ("NoNewPrivileges", "yes"),
        ("BindLogSockets", "no"),
        ("CapabilityBoundingSet", ""),
        ("AmbientCapabilities", ""),
        ("KillMode", "control-group"),
    ];
    let output = std::process::Command::new("/usr/bin/systemctl")
        .args(["--system", "show", "--all"])
        .args(required.iter().map(|(key, _)| format!("--property={key}")))
        .args(["--", unit])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            "the system manager could not read the installed worker unit",
        ));
    }
    let output = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    let settings: BTreeMap<_, _> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    for (key, expected) in required {
        if settings.get(key).copied() != Some(expected) {
            return Err(io::Error::other(format!(
                "the installed worker unit has an invalid {key}"
            )));
        }
    }
    Ok(())
}

fn main_pid(unit: &str) -> io::Result<NonZeroU32> {
    let output = std::process::Command::new("/usr/bin/systemctl")
        .args([
            "--system",
            "show",
            "--value",
            "--property=MainPID",
            "--",
            unit,
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("could not read the worker unit PID"));
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .map_err(io::Error::other)
}

/// Retain the view until the worker and its descendants have exited.
pub struct ToolUnit<View> {
    owner: WorkerOwner,
    view: Option<View>,
}

enum WorkerOwner {
    Systemd(String),
    Isolated {
        child: Arc<Mutex<Child>>,
        lease: Option<ChildStdin>,
    },
}

impl<View> Drop for ToolUnit<View> {
    fn drop(&mut self) {
        let stopped = match &mut self.owner {
            WorkerOwner::Systemd(unit) => std::process::Command::new("/usr/bin/systemctl")
                .args(["--system", "--quiet", "stop", unit])
                .stdin(Stdio::null())
                .status()
                .is_ok_and(|status| status.success()),
            WorkerOwner::Isolated { child, lease } => {
                drop(lease.take());
                child.lock().is_ok_and(|mut child| child.wait().is_ok())
            }
        };
        if !stopped {
            tracing::error!("tool worker did not stop; retaining its placement");
            if let Some(view) = self.view.take() {
                std::mem::forget(view);
            }
        }
    }
}

fn process_exit(status: ExitStatus) -> io::Result<ProcessExit> {
    if let Some(code) = status.code() {
        return Ok(ProcessExit::Exited {
            code: u8::try_from(code).map_err(io::Error::other)?,
        });
    }
    let signal = status
        .signal()
        .and_then(|signal| u8::try_from(signal).ok())
        .and_then(NonZeroU8::new)
        .ok_or_else(|| io::Error::other("invalid worker exit signal"))?;
    Ok(ProcessExit::Signalled { signal })
}

fn start_isolated(
    directory: &Path,
    uid: u32,
    gid: u32,
) -> io::Result<(WorkerOwner, NonZeroU32, WorkerExit)> {
    let mut command = std::process::Command::new("/usr/bin/python3");
    command
        .args(["-I", "-c", include_str!("isolated_worker.py")])
        .arg(directory)
        .arg(uid.to_string())
        .arg(gid.to_string())
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = command.spawn()?;
    let lease = child.stdin.take();
    let stdout = child.stdout.take().expect("worker launch writes its PID");
    let child = Arc::new(Mutex::new(child));
    let owner = WorkerOwner::Isolated {
        child: Arc::clone(&child),
        lease,
    };
    let mut pid = String::new();
    let worker_pid = match BufReader::new(stdout)
        .read_line(&mut pid)
        .and_then(|_| pid.trim().parse::<NonZeroU32>().map_err(io::Error::other))
    {
        Ok(worker_pid) => worker_pid,
        Err(error) => {
            drop(ToolUnit {
                owner,
                view: Some(()),
            });
            return Err(error);
        }
    };
    Ok((owner, worker_pid, WorkerExit::Isolated(child)))
}

/// Start the fixed tool IPC unit in the view the supervisor provisioned.
/// The caller moves in the cleanup guard before systemd can queue a job.
pub async fn start_tool_unit<View: Send + 'static>(
    placement: ToolPlacement,
    tool_uid: u32,
    tool_gid: u32,
    startup: WorkerStartup,
    view: View,
    isolated: bool,
) -> io::Result<PreparedPlacement<ToolUnit<View>>> {
    // SAFETY: geteuid takes no arguments.
    if unsafe { libc::geteuid() } != 0 || tool_uid == 0 || tool_gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "starting a placement requires a root supervisor and a non-root worker",
        ));
    }
    let directory = placement.directory();
    let dir_metadata = fs::symlink_metadata(&directory)?;
    if !dir_metadata.is_dir() || dir_metadata.uid() != 0 || dir_metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the placement directory must be private to the root supervisor",
        ));
    }

    let record = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(directory.join("startup.json"))?;
    serde_json::to_writer(record, &startup).map_err(io::Error::other)?;
    if let Some(settings) = &startup.git {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(directory.join("gitconfig"))?;
        file.write_all(worker_git_config(settings)?.as_bytes())?;
    }
    let listener = bind_worker_socket(&directory.join("worker.sock"), tool_uid, tool_gid)?;
    let mut bridges = BTreeMap::new();
    for bridge in startup.bridges {
        let listener =
            bind_worker_socket(&directory.join(bridge.socket_name()), tool_uid, tool_gid)?;
        bridges.insert(bridge, listener);
    }
    let unit = if matches!(startup.program, PlacementWorker::CodexAppServer) {
        placement.codex_app_server_unit()
    } else {
        placement.relaxed_worker_unit()
    };
    // The task owns cleanup until start has settled. Cancellation can drop
    // its result, but cannot send stop before the start job was submitted.
    tokio::task::spawn_blocking(move || {
        let (resources, worker_pid, exit) = if isolated {
            let (owner, worker_pid, exit) = start_isolated(&directory, tool_uid, tool_gid)?;
            (
                ToolUnit {
                    owner,
                    view: Some(view),
                },
                worker_pid,
                exit,
            )
        } else {
            verify_worker_unit(&unit, &placement)?;
            let resources = ToolUnit {
                owner: WorkerOwner::Systemd(unit.clone()),
                view: Some(view),
            };
            let status = std::process::Command::new("/usr/bin/systemctl")
                .args(["--system", "--quiet", "start", &unit])
                .stdin(Stdio::null())
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!(
                    "could not start the tool worker ({status})"
                )));
            }
            let worker_pid = main_pid(&unit)?;
            (resources, worker_pid, WorkerExit::Systemd(unit))
        };
        let process = WorkerProcess {
            exit,
            pidfd: tokio::io::unix::AsyncFd::new(pidfd(worker_pid.get())?)?,
        };

        Ok(PreparedPlacement {
            placement,
            tool_uid,
            worker_pid,
            listener,
            bridges,
            codex_relay: None,
            resources,
            process: Some(process),
        })
    })
    .await?
}

fn worker_git_config(config: &swage_protocol::sandbox::git::WorkerGitConfig) -> io::Result<String> {
    let mut text = String::from(
        "[credential]\n  helper = \n  helper = !/usr/bin/swage git-credential\n  useHttpPath = true\n",
    );
    text.push_str("[user]\n");
    let mut option = |key: &str, value: Option<&str>| -> io::Result<()> {
        if let Some(value) = value {
            if value.contains(['\n', '\r', '\0']) {
                return Err(io::Error::other("invalid worker Git setting"));
            }
            let value = value.replace('\\', "\\\\").replace('"', "\\\"");
            text.push_str(&format!("  {key} = \"{value}\"\n"));
        }
        Ok(())
    };
    option("name", config.author_name.as_deref())?;
    option("email", config.author_email.as_deref())?;
    if let Some(signing) = &config.signing {
        option("signingKey", signing.key.as_deref())?;
        if !matches!(signing.format.as_str(), "ssh" | "openpgp") {
            return Err(io::Error::other("unsupported worker Git signing format"));
        }
        text.push_str(&format!(
            "[commit]\n  gpgSign = {}\n[tag]\n  gpgSign = {}\n[gpg]\n  format = {}\n             [gpg \"ssh\"]\n  program = /usr/bin/swage\n[gpg \"openpgp\"]\n  program = /usr/bin/swage\n",
            signing.sign_commits, signing.sign_tags, signing.format,
        ));
    }
    Ok(text)
}

fn bind_worker_socket(path: &Path, uid: u32, gid: u32) -> io::Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    chown(path, Some(uid), Some(gid))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_exit_reports_distinguish_exit_signal_and_unsettled_status() {
        let exited = format!("ExecMainCode={}\nExecMainStatus=7\n", libc::CLD_EXITED);
        assert!(matches!(
            parse_exit(&exited).unwrap(),
            Some(ProcessExit::Exited { code: 7 })
        ));
        let killed = format!("ExecMainCode={}\nExecMainStatus=9\n", libc::CLD_KILLED);
        assert!(
            matches!(parse_exit(&killed).unwrap(), Some(ProcessExit::Signalled { signal }) if signal.get() == 9)
        );
        assert!(
            parse_exit("ExecMainCode=0\nExecMainStatus=0\n")
                .unwrap()
                .is_none()
        );
        assert!(parse_exit("ExecMainStatus=0\n").is_err());
    }
}
