//! The run's end of `swage-login`: the socket its programs ask over, and the
//! directory that puts the command on their path.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Weak;
use std::time::Duration;

use swage_core::SandboxError;
use swage_protocol::hosting::{LoginFetchRequest, LoginFetchResponse};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{PROGRAM, SOCKET_ENV};
use crate::turn::TurnAccess;

/// How long one fetch may take. A login kept in a password store of the
/// person's own can wait for them to unlock it.
pub(super) const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(90);

const RUN_ENDED: &str = "the run this program belongs to has ended";

/// The longest line either side reads: a key file is the longest login.
pub(super) const LONGEST_LINE: u64 = 1024 * 1024;

/// Answers one run's programs until it is dropped, which stops the service
/// and removes the socket and the command.
pub(crate) struct LoginServer {
    socket: swage_sandbox::SocketManager,
    /// Holds the command alone, so that it adds nothing else to a path.
    programs: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LoginServer {
    fn drop(&mut self) {
        self.task.abort();
        if let Err(error) = std::fs::remove_dir_all(&self.programs) {
            tracing::debug!(%error, path = %self.programs.display(), "the run's login command was not removed");
        }
    }
}

impl LoginServer {
    /// Serve the programs of `run`. The run owns the server, so the server
    /// holds it weakly and gives nothing once it is gone.
    pub(crate) fn start(run: Weak<TurnAccess>) -> Result<Self, SandboxError> {
        let (socket, listener) = swage_sandbox::SocketManager::create("login")?;
        let programs = socket.path().with_extension("bin");
        let failed = |error: std::io::Error| SandboxError::SpawnFailed {
            message: format!(
                "the command that fetches logins could not be placed at {}: {error}",
                programs.display()
            ),
        };
        std::fs::create_dir(&programs).map_err(failed)?;
        let placed = std::fs::set_permissions(&programs, std::fs::Permissions::from_mode(0o700))
            .map_err(failed)
            .and_then(|()| {
                std::os::unix::fs::symlink(
                    swage_sandbox::resolve_agent_binary()?,
                    programs.join(PROGRAM),
                )
                .map_err(failed)
            });
        if let Err(error) = placed {
            let _ = std::fs::remove_dir_all(&programs);
            return Err(error);
        }
        let task = tokio::spawn(async move {
            // One program's fetch may wait on the person's password store, so
            // each has a task of its own. They end with this one.
            let mut exchanges = tokio::task::JoinSet::new();
            loop {
                while exchanges.try_join_next().is_some() {}
                let stream = match listener.accept().await {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        tracing::warn!(%error, "programs can no longer fetch logins in this run");
                        break;
                    }
                };
                let run = run.clone();
                exchanges.spawn(async move {
                    match tokio::time::timeout(EXCHANGE_TIMEOUT, answer(stream, run)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            tracing::debug!(%error, "a program went away before its login was given");
                        }
                        Err(_) => tracing::warn!("fetching a login took too long"),
                    }
                });
            }
        });
        Ok(Self {
            socket,
            programs,
            task,
        })
    }

    /// What a program needs in its environment to find the command and the
    /// socket, over the `path` it would otherwise have.
    pub(crate) fn environment(&self, path: Option<&str>) -> Vec<(String, String)> {
        let programs = self.programs.display();
        vec![
            (SOCKET_ENV.into(), self.socket.path().display().to_string()),
            (
                "PATH".into(),
                match path.filter(|path| !path.is_empty()) {
                    Some(path) => format!("{programs}:{path}"),
                    None => programs.to_string(),
                },
            ),
        ]
    }

    /// Open the command and the socket to programs run under `config`.
    pub(crate) fn configure(&self, config: &mut swage_sandbox::SandboxConfig) {
        config.read_only_paths.push(self.socket.path().to_owned());
        config.reachable_sockets.push(self.socket.path().to_owned());
        config.read_only_paths.push(self.programs.clone());
        let path = config
            .environment
            .get("PATH")
            .cloned()
            .or_else(|| std::env::var("PATH").ok());
        config.environment.extend(self.environment(path.as_deref()));
    }
}

async fn answer(stream: UnixStream, run: Weak<TurnAccess>) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    (&mut stream)
        .take(LONGEST_LINE)
        .read_line(&mut line)
        .await?;
    let request: LoginFetchRequest = serde_json::from_str(&line).map_err(std::io::Error::other)?;
    // The run is held only to settle the fetch and never while its value is
    // read: it ends, and closes this with it, though a password store is still
    // waiting to be unlocked.
    let admitted = match run.upgrade() {
        Some(run) => run.admit_fetch(&request).await,
        None => Err(RUN_ENDED.into()),
    };
    let response = match admitted {
        Err(why) => LoginFetchResponse::Refused(why),
        Ok(fetch) => match (fetch.read().await, run.upgrade()) {
            (Err(why), _) => LoginFetchResponse::Refused(why),
            (Ok(_), None) => LoginFetchResponse::Refused(RUN_ENDED.into()),
            (Ok(value), Some(run)) => {
                run.keep_masked(fetch.login(), &value);
                LoginFetchResponse::Given(value)
            }
        },
    };
    let mut body = serde_json::to_vec(&response).map_err(std::io::Error::other)?;
    body.push(b'\n');
    stream.get_mut().write_all(&body).await
}
