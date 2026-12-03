//! Host programs run with the gateway's OS identity. Each role selects an
//! entry in the supervisor's protected installation catalogue. Its default
//! slot is provisioned from trusted launch settings. Named slots are indexed
//! by SHA-256 of the exact selector from the private installation layer.
//! Neither a selector nor the gateway's PATH is an executable search path.
//!
//! A slot is an absolute symlink installed by the supervisor. Its target is
//! the stable, versioned entry point in the verified runtime. The supervisor keeps the
//! target, ancestor names, interpreter, helper programs and library search
//! paths outside every tool's writable view (including aliases) for the
//! lifetime of the process. A read-only view of mutable backing files does
//! not meet this contract. This lets packaged wrappers and adjacent runtime
//! files use their installed names. Unprovisioned selections fail at launch.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use sha2::{Digest, Sha256};
use swage_protocol::client::security_settings::SettingsScope;

use super::OperatorPolicyStore;

/// The caller selects a gateway function. Only its private installation
/// setting can select a non-default executable for that function.
pub(crate) enum HostProgram {
    Chromium,
    #[cfg(target_os = "linux")]
    Git,
    #[cfg(target_os = "linux")]
    SshKeygen,
    #[cfg(target_os = "linux")]
    Gpg,
}

impl OperatorPolicyStore {
    pub(crate) fn host_command(&self, program: HostProgram) -> io::Result<tokio::process::Command> {
        let install = self
            .read_layer(&SettingsScope::Install)?
            .unwrap_or_default();
        let (role, selection) = match program {
            #[cfg(target_os = "linux")]
            HostProgram::Git => ("git", None),
            #[cfg(target_os = "linux")]
            HostProgram::SshKeygen => ("ssh-keygen", None),
            #[cfg(target_os = "linux")]
            HostProgram::Gpg => ("gpg", None),
            HostProgram::Chromium => (
                "chromium",
                install
                    .browser
                    .and_then(|browser| browser.binary_path.flatten()),
            ),
        };
        let slot = selection
            .as_deref()
            .map_or_else(|| "default".to_owned(), named_slot);
        let target = std::fs::read_link(
            self.pinned_directory()
                .join("host-programs")
                .join(role)
                .join(slot),
        )?;
        if !target.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "host program slot requires an absolute target",
            ));
        }
        let metadata = std::fs::symlink_metadata(&target)?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "host program slot requires an installed executable",
            ));
        }
        let mut command = tokio::process::Command::new(target);
        // Wrappers and helpers start in the installation runtime. Each
        // consumer supplies its own private home and role-specific inputs.
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/");
        Ok(command)
    }

    /// The driven browser's private home is distinct from the person's
    /// paired profile. The supervisor reserves this tree and its names too.
    pub(crate) fn driven_browser_home(&self) -> PathBuf {
        self.path.join("driven-browser")
    }
}

pub(crate) fn named_slot(name: &str) -> String {
    Sha256::digest(name.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
