//! Host Git uses a protected operator profile selected by the live grant.
//! The supervisor maintains these files and their stable names outside every
//! worker view. The child opens the configuration after exec, so it needs
//! the installed path rather than a path through the gateway's own fd table.

use std::io;
use std::process::Stdio;

use tokio::process::Command;
use uuid::Uuid;

use super::{OperatorPolicyStore, host_program::HostProgram};

impl OperatorPolicyStore {
    /// Construct only the host half of an HTTPS lookup. The caller supplies
    /// validated credential fields on stdin and owns the child through the
    /// lease. Profile selection and authorisation precede this call.
    pub(crate) fn git_credential_fill(&self, placement_id: Uuid) -> io::Result<Command> {
        let git = self.path.join("git");
        let profile = git.join("placements").join(placement_id.to_string());
        let config = profile.join("config");
        if !std::fs::symlink_metadata(&config)?.is_file() {
            return Err(io::Error::other("expected a protected Git profile"));
        }

        let mut command = self.host_command(HostProgram::Git)?;
        command
            .args(["credential", "fill"])
            .current_dir(git.join("empty"))
            .env("GIT_CEILING_DIRECTORIES", &git)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", config)
            .env("HOME", git.join("home"))
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/false")
            .env("SSH_ASKPASS", "/bin/false")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(command)
    }
}

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};
use swage_protocol::hosting::{GitCredentialResponse, GitSignRequest, GitSignResponse};
use swage_protocol::sandbox::git::{
    CredentialProtocol, GitReply, GitRequest, MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use super::OperatorPolicy;
mod profile;
pub(crate) use profile::GitProfile;
use profile::ProfileDirectory;

const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) fn worker_socket() -> PathBuf {
    swage_protocol::sandbox::worker::PrivateBridge::Git.worker_path()
}

pub(crate) async fn worker_exchange(request: &GitRequest) -> io::Result<GitReply> {
    tokio::time::timeout(EXCHANGE_TIMEOUT, async {
        let mut socket = UnixStream::connect(worker_socket()).await?;
        socket
            .write_all(&frame(request, MAX_REQUEST_BYTES)?)
            .await?;
        read_frame(&mut socket, MAX_REPLY_BYTES).await
    })
    .await
    .map_err(io::Error::other)?
}

async fn read_frame<T: DeserializeOwned>(socket: &mut UnixStream, limit: u32) -> io::Result<T> {
    let bytes = socket.read_u32().await?;
    if bytes == 0 || bytes > limit {
        return Err(io::Error::other("Git broker frame exceeds its limit"));
    }
    let mut payload = vec![0; bytes as usize];
    socket.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload).map_err(|_| io::Error::other("invalid Git broker frame"))
}

fn frame(message: &impl Serialize, limit: u32) -> io::Result<Vec<u8>> {
    let mut payload = vec![0; 4];
    serde_json::to_writer(&mut payload, message).map_err(io::Error::other)?;
    let length = u32::try_from(payload.len() - 4).map_err(io::Error::other)?;
    if length > limit {
        return Err(io::Error::other("Git broker frame exceeds its limit"));
    }
    payload[..4].copy_from_slice(&length.to_be_bytes());
    Ok(payload)
}

pub(crate) struct GitAdmission {
    pub(crate) policy: Arc<OperatorPolicy>,
    pub(crate) storage: Arc<dyn swage_storage::Storage>,
    pub(crate) session: Option<Uuid>,
    pub(crate) turn: Option<Uuid>,
    pub(crate) topic: Uuid,
    pub(crate) grant: Uuid,
    pub(crate) root: PathBuf,
}

impl GitAdmission {
    pub(crate) fn bridge(self, profile: GitProfile) -> swage_sandbox::launcher::GitBridge {
        let admission = Arc::new(self);
        let profile = Arc::new(profile);
        Arc::new(move |lease, uid, listener| {
            admission.admit(|| Ok(()))?;
            let directory = admission
                .policy
                .store
                .publish_git_profile(lease, &profile)?;
            let admission = admission.clone();
            let profile = profile.clone();
            let task = tokio::spawn(async move {
                admission
                    .serve(lease, uid, listener, &directory, &profile)
                    .await;
            });
            Ok(Box::new(Broker(task)))
        })
    }

    fn admit<T>(&self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        self.policy
            .database
            .with_writable_workspace_grant(self.topic, self.grant, &self.root, operation)
    }

    async fn revoked(&self) {
        while self.admit(|| Ok(())).is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn serve(
        &self,
        lease: Uuid,
        uid: u32,
        listener: UnixListener,
        directory: &ProfileDirectory,
        profile: &GitProfile,
    ) {
        loop {
            let mut stream = tokio::select! {
                biased;
                () = self.revoked() => break,
                peer = listener.accept() => match peer { Ok((stream, _)) => stream, Err(_) => break },
            };
            if stream.peer_cred().map(|peer| peer.uid()).ok() != Some(uid) || uid == 0 {
                continue;
            }
            let exchange = async {
                let request = read_frame(&mut stream, MAX_REQUEST_BYTES).await?;
                let reply = tokio::select! {
                    biased;
                    noise = stream.read_u8() => {
                        noise?;
                        return Err(io::Error::other("unexpected bytes after Git request"));
                    }
                    reply = self.resolve(lease, directory, profile, request) => reply?,
                };
                let bytes = frame(&reply, MAX_REPLY_BYTES)?;
                let mut offset = 0;
                while offset < bytes.len() {
                    stream.writable().await?;
                    match self.admit(|| stream.try_write(&bytes[offset..])) {
                        Ok(0) => return Err(io::Error::other("Git peer closed before its reply")),
                        Ok(n) => offset += n,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok::<_, io::Error>(())
            };
            tokio::select! {
                biased;
                () = self.revoked() => break,
                _ = tokio::time::timeout(EXCHANGE_TIMEOUT, exchange) => {}
            }
        }
    }

    async fn resolve(
        &self,
        lease: Uuid,
        directory: &ProfileDirectory,
        profile: &GitProfile,
        request: GitRequest,
    ) -> io::Result<GitReply> {
        self.admit(|| Ok(()))?;
        let (reply, kind, subject, outcome) = match request {
            GitRequest::Credential {
                protocol,
                host,
                path,
                username,
            } => {
                let protocol = match protocol {
                    CredentialProtocol::Http => "http",
                    CredentialProtocol::Https => "https",
                };
                let response =
                    match credential_input(protocol, &host, path.as_deref(), username.as_deref()) {
                        Ok(input) => {
                            let command = self.policy.store.git_credential_fill(lease)?;
                            let (success, output) =
                                run_command(command, input.as_bytes(), u64::from(MAX_REPLY_BYTES))
                                    .await?;
                            if success {
                                crate::git_credential::parse_credential_output(&output)
                            } else {
                                absent_credential()
                            }
                        }
                        Err(_) => absent_credential(),
                    };
                let outcome = if response.password.is_some() {
                    "resolved"
                } else {
                    "refused"
                };
                let destination =
                    if host.parse::<axum::http::uri::Authority>().is_ok() && !host.contains('@') {
                        format!("{protocol}://{host}")
                    } else {
                        "invalid destination".into()
                    };
                (
                    GitReply::Credential(response),
                    "git_credential_lookup",
                    destination,
                    outcome,
                )
            }
            GitRequest::Sign(request) => {
                let denied = || GitSignResponse {
                    signature: None,
                    status: None,
                    refusal: Some("the protected Git profile cannot sign this request".into()),
                };
                let (subject, response) = match &profile.signing {
                    Some(signing) if !matches!(&request, GitSignRequest::Ssh { namespace, .. } if namespace != "git") =>
                    {
                        let mut response = crate::git_signer::sign_with(
                            signing,
                            &request,
                            |program| self.policy.store.git_signer_command(program),
                            Some(&directory.0),
                        )
                        .await;
                        if response.signature.is_none() {
                            response = denied();
                        }
                        (signing.key_identity(), response)
                    }
                    _ => ("no authorised signing key".into(), denied()),
                };
                let outcome = if response.signature.is_some() {
                    "signed"
                } else {
                    "refused"
                };
                (GitReply::Sign(response), "git_signing", subject, outcome)
            }
        };
        self.storage
            .create_audit_event(swage_storage::NewAuditEvent {
                id: Uuid::new_v4().to_string(),
                session_id: self.session,
                entity_kind: "git".into(),
                entity_id: subject.clone(),
                event_kind: kind.into(),
                summary: format!("{kind} for {subject}: {outcome}"),
                metadata: serde_json::json!({
                    "placement_id": lease, "turn_id": self.turn, "workspace_grant": self.grant,
                    "subject": subject, "outcome": outcome
                }),
            })
            .await
            .map_err(io::Error::other)?;
        Ok(reply)
    }
}

fn credential_input(
    protocol: &str,
    host: &str,
    path: Option<&str>,
    user: Option<&str>,
) -> io::Result<String> {
    if host.contains('@') || host.parse::<axum::http::uri::Authority>().is_err() {
        return Err(io::Error::other("invalid credential destination"));
    }
    let mut input = format!("protocol={protocol}\nhost={host}\n");
    for (key, value) in [("path", path), ("username", user)] {
        if let Some(value) = value {
            if value.contains(['\n', '\r', '\0']) {
                return Err(io::Error::other("invalid credential field"));
            }
            input.push_str(&format!("{key}={value}\n"));
        }
    }
    input.push('\n');
    Ok(input)
}

fn absent_credential() -> GitCredentialResponse {
    GitCredentialResponse {
        username: None,
        password: None,
    }
}

struct Broker(tokio::task::JoinHandle<()>);

impl Drop for Broker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_command(
    mut command: Command,
    input: &[u8],
    limit: u64,
) -> io::Result<(bool, Vec<u8>)> {
    command.kill_on_drop(true).process_group(0);
    let mut child = command.spawn()?;
    let mut group = crate::tool::shell::ShellProcessGroup::new(&child)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing Git stdin"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing Git stdout"))?
        .take(limit + 1);
    let mut output = Vec::new();
    tokio::try_join!(
        async move {
            stdin.write_all(input).await?;
            Ok::<_, io::Error>(())
        },
        async { stdout.read_to_end(&mut output).await },
    )?;
    if output.len() as u64 > limit {
        return Err(io::Error::other(
            "Git host operation exceeded its reply limit",
        ));
    }
    let status = child.wait().await?;
    group.disarm();
    Ok((status.success(), output))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    use super::*;
    use crate::operator_policy::{ChangeWorkspaceGrant, NewWorkspaceGrant, tests::fixture};
    use swage_storage::store::{AuditStore, TopicStore};

    #[tokio::test(flavor = "multi_thread")]
    async fn leased_credentials_are_resolved_and_revocation_removes_the_profile() {
        let (_installation, pairings, root, directory) = fixture();
        let installed_git = Path::new("/usr/bin/git").canonicalize().unwrap();
        fs::create_dir_all(directory.join("host-programs/git")).unwrap();
        std::os::unix::fs::symlink(installed_git, directory.join("host-programs/git/default"))
            .unwrap();
        for part in ["empty", "home", "placements", "workspaces"] {
            fs::create_dir_all(directory.join("git").join(part)).unwrap();
        }
        let git = directory.join("git");
        let fixture_secret = git.join("home/fixture-credentials");
        fs::write(
            &fixture_secret,
            "https://fixture-user:fixture-password@forge.example\n",
        )
        .unwrap();
        let config = format!(
            "[user]\n  name = Fixture Author\n  email = fixture@example.invalid\n\
             [includeIf \"gitdir:{}/.git\"]\n  path = fixture.conf\n",
            root.display(),
        );
        for (path, body) in [
            (git.join("config"), config),
            (
                git.join("fixture.conf"),
                format!(
                    "[credential]\n  helper = store --file '{}'\n",
                    fixture_secret.display(),
                ),
            ),
        ] {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .unwrap()
                .write_all(body.as_bytes())
                .unwrap();
        }
        let store = OperatorPolicyStore::from_supervisor(
            &pairings,
            &root,
            fs::File::open(&directory).unwrap(),
        )
        .unwrap();
        let profile = store.git_profile(&root).await.unwrap();
        assert_eq!(
            profile.worker.author_name.as_deref(),
            Some("Fixture Author")
        );
        assert!(profile.worker.signing.is_none());
        let policy = Arc::new(OperatorPolicy::open(store).unwrap());
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap().id;
        let attachment = Uuid::new_v4();
        policy
            .database
            .attach(NewWorkspaceGrant {
                id: attachment,
                topic,
                root: root.to_str().unwrap(),
                label: "fixture",
                trusted: true,
                permissions: &["read".into(), "write".into()],
                default: true,
                active_session: None,
            })
            .unwrap();
        let (grant, _, _) = policy
            .database
            .workspace_grant_for(topic, &root)
            .unwrap()
            .unwrap();
        let admission = GitAdmission {
            policy: policy.clone(),
            storage: storage.clone(),
            session: None,
            turn: None,
            topic,
            grant,
            root: root.clone(),
        };
        let lease = Uuid::new_v4();
        let socket = root.join("fixture.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // The real launcher separately checks that the tool account differs from the gateway.
        let uid = unsafe { libc::geteuid() };
        let service = admission.bridge(profile)(lease, uid, listener).unwrap();
        let mut connection = UnixStream::connect(&socket).await.unwrap();
        let body = frame(
            &GitRequest::Credential {
                protocol: CredentialProtocol::Https,
                host: "forge.example".into(),
                path: Some("team/repo".into()),
                username: None,
            },
            MAX_REQUEST_BYTES,
        )
        .unwrap();
        connection.write_all(&body).await.unwrap();
        let reply = read_frame::<GitReply>(&mut connection, MAX_REPLY_BYTES)
            .await
            .unwrap();
        let GitReply::Credential(reply) = reply else {
            panic!("expected credential reply");
        };
        assert_eq!(reply.username.as_deref(), Some("fixture-user"));
        assert_eq!(reply.password.as_deref(), Some("fixture-password"));
        let audit = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.event_kind == "git_credential_lookup")
            .unwrap();
        assert_eq!(audit.metadata["placement_id"], lease.to_string());
        assert_eq!(audit.metadata["outcome"], "resolved");
        assert!(!audit.metadata.to_string().contains("fixture-password"));
        let mut pending = UnixStream::connect(&socket).await.unwrap();
        policy
            .database
            .change_workspace(topic, attachment, ChangeWorkspaceGrant::Trust(false))
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(2), pending.read_u8())
            .await
            .unwrap();
        assert!(closed.is_err());
        let profile_directory = git.join("placements").join(lease.to_string());
        tokio::time::timeout(Duration::from_secs(2), async {
            while profile_directory.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        drop(service);
    }
}
