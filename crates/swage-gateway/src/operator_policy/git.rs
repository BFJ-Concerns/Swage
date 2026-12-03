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
