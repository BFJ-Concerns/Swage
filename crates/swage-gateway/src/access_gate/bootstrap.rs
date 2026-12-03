//! Pairing-code issuance from the operator's protected Unix socket.

use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{Extension, Json, Router, extract::State, http::StatusCode, routing::post};
use swage_client::pairing::operator::OperatorPairings;
use swage_protocol::client::access::PairingCodeResponse;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;

use super::AccessGate;
use super::operator::{OperatorAuthority, OperatorPairing};

pub struct OperatorBootstrap {
    listener: UnixListener,
    path_guard: SocketPath,
    verifier: OperatorPairing,
}

struct SocketPath {
    path: PathBuf,
    _lock: fs::File,
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not remove the operator pairing socket");
        }
    }
}

impl OperatorBootstrap {
    /// Bind bootstrap and prepare the Internet-facing gate from the same
    /// installation credential. The caller must have isolated operator
    /// custody before either transport starts serving requests.
    pub fn bind(
        store: &OperatorPairings,
        data_root: &Path,
        gate: AccessGate,
    ) -> io::Result<(Self, AccessGate)> {
        let path = store.bootstrap_socket(data_root)?;
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path.with_extension("socket.lock"))?;
        let metadata = lock.metadata()?;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        let owner = unsafe { libc::geteuid() };
        if !metadata.is_file()
            || metadata.uid() != owner
            || metadata.mode() & 0o7777 != 0o600
            || metadata.nlink() != 1
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the operator socket lock requires a private file",
            ));
        }
        // SAFETY: the descriptor is valid and stays open while the socket is bound.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == owner => {
                fs::remove_file(&path)?;
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the operator socket path is occupied",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let credential = store
            .installation_credential(data_root)?
            .initialise(&super::random_hex(32))?;
        let listener = UnixListener::bind(&path)?;
        let path_guard = SocketPath { path, _lock: lock };
        fs::set_permissions(&path_guard.path, fs::Permissions::from_mode(0o600))?;
        Ok((
            Self {
                listener,
                path_guard,
                verifier: OperatorPairing::for_credential(&credential),
            },
            gate.with_operator_custody(store, &credential),
        ))
    }

    pub async fn serve(self, gate: Arc<AccessGate>, shutdown: CancellationToken) -> io::Result<()> {
        let Self {
            listener,
            path_guard,
            verifier,
        } = self;
        let server = Router::new()
            .route("/api/pair/codes", post(issue))
            .layer(Extension(verifier))
            .with_state(gate);
        let result = axum::serve(listener, server)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await;
        drop(path_guard);
        result
    }
}

async fn issue(
    operator: OperatorAuthority,
    State(gate): State<Arc<AccessGate>>,
) -> (StatusCode, Json<PairingCodeResponse>) {
    (
        StatusCode::CREATED,
        Json(gate.issue_pairing_code(&operator)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_cli_bootstraps_over_the_installations_private_socket() {
        let state = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let store = OperatorPairings::provision(state.path()).unwrap();
        let gate = || AccessGate::for_binding(data.path(), "127.0.0.1").unwrap();
        let (bootstrap, paired_gate) =
            OperatorBootstrap::bind(&store, data.path(), gate()).unwrap();
        assert!(OperatorBootstrap::bind(&store, data.path(), gate()).is_err());

        let paired_gate = Arc::new(paired_gate);
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(bootstrap.serve(Arc::clone(&paired_gate), shutdown.clone()));
        let issued = store.issue_local_code(data.path()).await.unwrap();
        assert!(
            paired_gate
                .redeem_pairing_code(&issued.pairing_code)
                .is_ok()
        );

        shutdown.cancel();
        handle.await.unwrap().unwrap();
        assert!(!store.bootstrap_socket(data.path()).unwrap().exists());
    }
}
