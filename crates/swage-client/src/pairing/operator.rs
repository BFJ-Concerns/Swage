//! Custody of the credentials that prove a request came from the operator.
//!
//! The trusted launcher provisions `$XDG_STATE_HOME/swage/operator` (state
//! home defaults to `~/.local/state`) in the operator's security context.
//! The launcher protects the directory and its ancestors from replacement
//! by tools. At first start it creates a fresh 32-byte random credential,
//! encoded in lower-case hex. Concurrent starts publish one complete file
//! without clobbering the winner. Client pairing replaces one origin's file
//! atomically. Both use private 0600 files, including temporaries.
//! A missing or invalid credential confers no authority.
//!
//! Tool execution has no access to this directory, its handles, or the
//! operator's browser profiles and control sockets. Native file access must
//! enforce that exclusion on resolved objects, including recursive reads and
//! writes. Process tools need an OS boundary that survives changes to grants:
//! keep these resources outside their mount and process namespaces, including
//! grants of an ancestor. A command running freely on the host needs a
//! separate OS identity from the credential owner. Mode bits alone cannot
//! isolate two processes running as the same user.
//!
//! The gateway and its local CLI share the installation slot. Bootstrap
//! delivery uses a local Unix socket inside the protected directory. Discovery
//! metadata under the data root cannot select where a credential is sent.
//! Redemption gives native clients an origin-bound pairing. The CLI uses
//! the client slot below. Electron's main process uses a slot in its own
//! protected profile and adds proof only for requests initiated by the
//! gateway UI and sent to its exact origin, including the socket upgrade.
//! The launcher gives tool processes neither a paired transport nor a way
//! to drive the operator's clients through desktop IPC or browser debugging.
//!
//! The web UI keeps operator proof in origin-scoped IndexedDB in the person's
//! profile. Only trusted UI code may run at this origin. One-time redemption
//! delivers the proof in a cache-disabled response. An admission cookie
//! spans ports on the same host and must never contain the operator proof.
//! Credentials from the data root carry no operator authority.
//! HTTP uses a sensitive header. For browser WebSockets the UI exchanges
//! proof over HTTP for a short-lived, single-use upgrade ticket bound to
//! the origin and socket target. The upgrade consumes the ticket from an
//! offered WebSocket subprotocol without echoing it. Only the gateway may
//! serve the paired origin, including across restarts. The driven browser
//! has its own profile.
//! Credentials and tickets stay out of URLs, tool inputs and the record.

use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::ClientError;
use crate::http::GatewayClient;

/// Relative to the operator's state home. The tool launcher reserves this
/// whole directory, so atomic writes and local sockets share its protection.
pub const DIRECTORY: &str = "swage/operator";

/// A directory provisioned in the operator's security context.
pub struct OperatorPairings {
    directory: PathBuf,
}

impl OperatorPairings {
    /// Open existing state in the trusted launcher's filesystem namespace.
    pub fn open(state_home: &Path) -> io::Result<Self> {
        if !state_home.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "operator state home must be absolute",
            ));
        }
        let directory = state_home.join(DIRECTORY).canonicalize()?;
        let metadata = fs::metadata(&directory)?;
        if !metadata.is_dir() || !owned_with_mode(&metadata, 0o700) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "operator storage requires an owner-only directory",
            ));
        }
        Ok(Self { directory })
    }

    /// The resolved directory excluded from every tool placement and grant.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Select the bootstrap slot before starting a gateway on this data root.
    /// Root aliases select the same slot. A grantable installation tree
    /// and operator storage must be disjoint.
    pub fn installation_credential(&self, data_root: &Path) -> io::Result<CredentialFile> {
        let data_root = data_root.canonicalize()?;
        if self.directory.starts_with(&data_root) || data_root.starts_with(&self.directory) {
            return Err(io::Error::other("operator storage overlaps the data root"));
        }
        let key = storage_key(data_root.as_os_str().as_bytes());
        Ok(CredentialFile(
            self.directory.join(format!("gateway-{key}")),
        ))
    }

    /// Destination for an atomic native pairing write after code redemption.
    pub fn client_credential(&self, address: &str) -> io::Result<CredentialFile> {
        let origin = super::origin(address)?;
        Ok(self.client_file(&origin))
    }

    /// Bind a native transport to the origin for which the credential was
    /// issued. A missing pairing is an error for an operator operation.
    pub fn paired_client(&self, address: &str) -> Result<GatewayClient, ClientError> {
        let origin = super::origin(address).map_err(ClientError::OperatorPairing)?;
        let token = self
            .client_file(&origin)
            .read()
            .map_err(ClientError::OperatorPairing)?;
        GatewayClient::with_token(&origin, Some(&token))
    }

    fn client_file(&self, origin: &str) -> CredentialFile {
        CredentialFile(
            self.directory
                .join(format!("client-{}", storage_key(origin.as_bytes()))),
        )
    }
}

/// An installation or client credential in the protected directory.
pub struct CredentialFile(PathBuf);

impl CredentialFile {
    /// Destination for a private, atomic publication.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Read a complete private credential for presentation or verification.
    pub fn read(&self) -> io::Result<String> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.path())?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || !owned_with_mode(&metadata, 0o600) || metadata.nlink() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "operator credential requires a private file",
            ));
        }

        let mut token = String::new();
        file.take(65).read_to_string(&mut token)?;
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid operator credential",
            ));
        }
        Ok(token)
    }
}

fn owned_with_mode(metadata: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let owner = unsafe { libc::geteuid() };
    metadata.uid() == owner && metadata.mode() & 0o7777 == mode
}

fn storage_key(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
