//! The gateway starting itself again, when the person asks for it on the
//! page or an agent they allow does.
//!
//! The gateway stops as it does for any stop, then replaces its own process
//! with a fresh run of the same program, under the arguments and environment
//! it was itself started with. The process keeps its PID, so the restart is
//! the same act whoever started the gateway: a terminal, `swage gateway
//! start`, a service manager and a container each go on watching the process
//! they started. The hold on the data root passes to the fresh run, so no
//! other gateway can open the root in between.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::data_root_hold::DataRootHold;

/// How this process was started, for the gateway to be started so again.
#[derive(Debug, Clone)]
pub struct StartedAs {
    program: PathBuf,
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
}

impl StartedAs {
    /// Read how this process was started. Called before the gateway sets
    /// anything in its own environment, the key its stored secrets are
    /// sealed under among them, so that the fresh run reads each from where
    /// this one did.
    pub fn of_this_process() -> std::io::Result<Self> {
        Ok(Self {
            program: std::env::current_exe()?,
            arguments: std::env::args_os().skip(1).collect(),
            environment: std::env::vars_os().collect(),
        })
    }

    /// The program a restart runs: whatever is at its path by then, so an
    /// upgrade put in place while the gateway ran is what starts.
    pub fn program(&self) -> &Path {
        &self.program
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .env_clear()
            .envs(self.environment.iter().map(|(name, value)| (name, value)));
        command
    }

    /// Replace this process with a fresh run holding the data root by
    /// `hold`. Returns only where that failed, with the reason; the hold
    /// then ends here as at any stop.
    pub fn replace_process(&self, hold: DataRootHold) -> String {
        use std::os::unix::process::CommandExt as _;

        let mut command = self.command();
        hold.pass_to(&mut command);
        let error = command.exec();
        hold.not_passed();
        format!(
            "The gateway stopped and could not start again: {} did not run: {error}",
            self.program.display()
        )
    }
}

/// Why a gateway's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// It was asked to stop.
    Stopped,
    /// It was asked to restart, and has stopped for its process to run
    /// afresh.
    ToRestart,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fresh run is given what this one was started with and nothing
    /// this process has set for itself since.
    #[test]
    fn a_restart_runs_the_same_program_with_the_arguments_and_environment_it_had() {
        let started = StartedAs {
            program: "/opt/swage/swage".into(),
            arguments: ["--server-mode", "gateway", "start", "--port", "3000"]
                .map(OsString::from)
                .to_vec(),
            environment: vec![("SWAGE_HOME".into(), "/data/swage".into())],
        };
        let command = started.command();
        assert_eq!(command.get_program(), "/opt/swage/swage");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--server-mode", "gateway", "start", "--port", "3000"]
        );
        assert_eq!(
            command.get_envs().collect::<Vec<_>>(),
            [(
                std::ffi::OsStr::new("SWAGE_HOME"),
                Some(std::ffi::OsStr::new("/data/swage"))
            )]
        );
    }
}
