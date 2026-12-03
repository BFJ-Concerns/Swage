//! App Server placement and the loopback listener it lends to each turn.

use std::fs::File;
use std::io;
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use super::WorkerIdMap;

pub struct CodexPlacement {
    runtime: tempfile::TempDir,
    pub(super) state: PathBuf,
    pub(super) ids: WorkerIdMap,
    app_server: Mutex<Option<(uuid::Uuid, File)>>,
}

impl CodexPlacement {
    /// Own the supervisor's verified copy for the whole gateway generation.
    pub fn new(runtime: tempfile::TempDir, state: PathBuf, ids: WorkerIdMap) -> Self {
        Self {
            runtime: runtime,
            state,
            ids,
            app_server: Mutex::new(None),
        }
    }

    pub(super) fn runtime(&self) -> &std::path::Path {
        self.runtime.path()
    }

    pub(super) fn register(
        self: &Arc<Self>,
        id: uuid::Uuid,
        namespace: File,
    ) -> io::Result<CodexRegistration> {
        let mut live = self.app_server.lock().expect("Codex placement catalogue");
        if live.is_some() {
            return Err(io::Error::other(
                "the installed App Server already has a placement",
            ));
        }
        *live = Some((id, namespace));
        Ok(CodexRegistration(Arc::clone(self)))
    }

    pub(super) fn relay(&self, id: uuid::Uuid) -> io::Result<TcpListener> {
        let namespace = self
            .app_server
            .lock()
            .expect("Codex placement catalogue")
            .as_ref()
            .filter(|(server, _)| *server == id)
            .ok_or_else(|| io::Error::other("the App Server placement has ended"))?
            .1
            .try_clone()?;
        // setns changes the calling thread's namespace. Leave the async
        // executor and its gateway-facing sockets in the host namespace.
        std::thread::Builder::new()
            .name("swage-codex-relay".into())
            .spawn(move || {
                // SAFETY: the owned descriptor pins the supervisor-created namespace.
                if unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            })?
            .join()
            .map_err(|_| io::Error::other("Codex relay setup thread panicked"))?
    }
}

pub(super) struct CodexRegistration(Arc<CodexPlacement>);

impl Drop for CodexRegistration {
    fn drop(&mut self) {
        self.0
            .app_server
            .lock()
            .expect("Codex placement catalogue")
            .take();
    }
}
