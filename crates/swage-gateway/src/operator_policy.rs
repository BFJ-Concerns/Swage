//! Storage for decisions reserved to the operator.
//!
//! In the protected pairing directory each installation credential
//! `gateway-<key>` has a sibling directory `gateway-<key>.policy/`.
//!
//! * `install.toml`, `topic-<uuid>.toml` and the corresponding
//!   `*-agent-<digest>.toml` hold each scope's authored overrides. Topic
//!   identity survives a rename. Agent ids are hashed as UTF-8 so they can
//!   never introduce a path component.
//! * `authority.sqlite3` owns session presets, their session/topic/agent
//!   bindings, pending relaxation confirmations and the answers that allow
//!   later calls to proceed. Confirming, remembering and switching belong
//!   in one transaction. SQLite creates its WAL, SHM and rollback journal
//!   beside this database (`authority.sqlite3-wal`, `-shm`, `-journal`).
//!   Keep backups here and use in-memory SQLite temporary storage.
//!
//! An explicit grant of the data root still reaches `swage.db`, ordinary
//! configuration and memory. Audit events there describe policy changes.
//! Decisions use only the protected records, including the scope in which an
//! answer applies. Ordinary config layers, session rows, pending questions
//! and audit snapshots cannot supply or select a relaxation. Apply the same
//! rule to every setting that can weaken a check, including skip-permissions
//! and consent to degraded execution.
//!
//! # Supervisor handoff
//!
//! Before enabling pairing, the installation supervisor resolves the data
//! root and operator directory from trusted launch state. It provisions
//! the policy directory (operator-owned, 0700) and database (0600), pins
//! the directory, and verifies that its entire tree and its ancestor names
//! stay protected against replacement for the lifetime of the gateway. This
//! includes files created later by atomic rename or SQLite. Database files
//! and sidecars must be private, regular, singly linked files here. Raw exports
//! must exclude them even through hard links and bind mounts. A managed export of
//! an ancestor must reserve the subtree, its aliases and ancestor names.
//! Worker views and inherited descriptors must uphold those exclusions for
//! native calls, processes and relaxed placements alike.
//!
//! These checks extend the pairing store's exclusion of operator credentials,
//! profiles and control endpoints. The supervisor delivers a readable
//! directory descriptor to its authenticated gateway generation alongside the
//! reserved listener. Enable bootstrap only after the gateway has matched the
//! descriptor, opened the private database and installed the protected readers
//! for startup and turns. A failed handoff leaves pairing disabled.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use swage_client::pairing::operator::OperatorPairings;
use swage_protocol::client::security_settings::{SecurityOverrides, SettingsScope};

use crate::access_gate::operator::OperatorAuthority;

pub(crate) struct OperatorPolicyStore {
    directory: File,
    path: PathBuf,
}

/// The supervisor provisions this slot for the same canonical installation
/// that the pairing store uses for its bootstrap credential.
pub(crate) fn installation_directory(
    pairings: &OperatorPairings,
    data_root: &Path,
) -> io::Result<PathBuf> {
    let slot = pairings.installation_credential(data_root)?;
    Ok(slot.path().with_extension("policy"))
}

impl OperatorPolicyStore {
    /// Adopt the supervisor's verified directory in the operator's gateway.
    pub(crate) fn from_supervisor(
        pairings: &OperatorPairings,
        data_root: &Path,
        directory: File,
    ) -> io::Result<Self> {
        let path = installation_directory(pairings, data_root)?;
        let expected = std::fs::symlink_metadata(&path)?;
        let received = directory.metadata()?;
        // SAFETY: geteuid takes no arguments.
        let owner = unsafe { libc::geteuid() };
        if !expected.is_dir()
            || expected.dev() != received.dev()
            || expected.ino() != received.ino()
            || received.uid() != owner
            || received.mode() & 0o7777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "policy directory does not match the private installation slot",
            ));
        }
        Ok(Self { directory, path })
    }

    /// Open in the gateway's verified namespace. Keep this database and its
    /// journals separate from the grantable instance database.
    pub(crate) fn authority_database(&self) -> PathBuf {
        self.path.join("authority.sqlite3")
    }

    // Resolve file operations from the open directory in the gateway's Linux
    // namespace. Only SQLite needs the stable installed path for its sidecars.
    fn pinned_directory(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    /// Read just this layer. An absent file inherits. Any other error
    /// prevents the caller from resolving an effective policy.
    pub(crate) fn read(&self, scope: &SettingsScope) -> io::Result<Option<SecurityOverrides>> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.pinned_directory().join(policy_name(scope)))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Only a missing leaf inherits. Losing access to the directory
                // descriptor through procfs is a storage failure.
                std::fs::metadata(self.pinned_directory())?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != self.directory.metadata()?.uid()
            || metadata.mode() & 0o7777 != 0o600
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "scoped policy requires a private regular file",
            ));
        }
        let mut body = String::new();
        file.read_to_string(&mut body)?;
        toml::from_str(&body)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Publish the complete validated layer. For a settings patch the caller
    /// holds the configuration update lock across read, edit and save.
    pub(crate) fn save(
        &self,
        _operator: &OperatorAuthority,
        scope: &SettingsScope,
        policy: &SecurityOverrides,
    ) -> io::Result<()> {
        let body = toml::to_string_pretty(policy).map_err(io::Error::other)?;
        let directory = self.pinned_directory();
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(body.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(directory.join(policy_name(scope)))?;
        self.directory.sync_all()
    }
}

fn policy_name(scope: &SettingsScope) -> String {
    match scope {
        SettingsScope::Install => "install.toml".into(),
        SettingsScope::Topic { topic_id } => format!("topic-{topic_id}.toml"),
        SettingsScope::Agent { topic_id, agent_id } => {
            let parent = topic_id.map_or_else(|| "install".into(), |id| format!("topic-{id}"));
            let digest: String = Sha256::digest(agent_id.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{parent}-agent-{digest}.toml")
        }
    }
}
