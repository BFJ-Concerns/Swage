//! The gateway starting itself again, when the person asks for it on the
//! page or an agent they allow does.
//!
//! The gateway stops as it does for any stop, then replaces its own process
//! with a fresh run of the same program, under the arguments and environment
//! it was itself started with. The process keeps its PID, so the restart is
//! the same act whoever started the gateway: a terminal, `swage gateway
//! start`, a service manager and a container each go on watching the process
//! they started. The hold on the data root passes to the fresh run, so no
//! other gateway can open the root in between. So does the port it served on,
//! which a gateway set to take any free port asks for again, since whoever has
//! a page open looks for it there.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::data_root_hold::DataRootHold;

/// The variable that names, to the fresh run, the port the last one served on.
const SERVED_PORT: &str = "SWAGE_RESTART_PORT";

/// How this process was started, for the gateway to be started so again.
#[derive(Debug, Clone)]
pub struct StartedAs {
    program: PathBuf,
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    /// The port the run before this one served on, where this is a restart.
    served_port: Option<u16>,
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
            environment: std::env::vars_os()
                .filter(|(name, _)| name != SERVED_PORT)
                .collect(),
            served_port: std::env::var(SERVED_PORT)
                .ok()
                .and_then(|port| port.parse().ok()),
        })
    }

    /// The program a restart runs: whatever is at its path by then, so an
    /// upgrade put in place while the gateway ran is what starts.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Listen on `address`. Where it leaves the port to the system, a restart
    /// takes the port the last run served on, and any other only if that one
    /// has gone to something else.
    pub(crate) async fn listen(
        &self,
        address: std::net::SocketAddr,
    ) -> std::io::Result<tokio::net::TcpListener> {
        if address.port() == 0
            && let Some(port) = self.served_port
            && let Ok(listener) =
                tokio::net::TcpListener::bind(std::net::SocketAddr::new(address.ip(), port)).await
        {
            return Ok(listener);
        }
        tokio::net::TcpListener::bind(address).await
    }

    fn command(&self, port: u16) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .env_clear()
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .env(SERVED_PORT, port.to_string());
        command
    }

    /// Replace this process, which served on `port`, with a fresh run holding
    /// the data root by `hold`. Returns only where that failed, with the reason; the hold
    /// then ends here as at any stop.
    pub fn replace_process(&self, port: u16, hold: DataRootHold) -> String {
        use std::os::unix::process::CommandExt as _;

        let mut command = self.command(port);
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
    /// afresh. It served on this port.
    ToRestart { port: u16 },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fresh run is given what this one was started with and the port it
    /// served on, and nothing this process has set for itself since.
    #[test]
    fn a_restart_runs_the_same_program_with_the_arguments_and_environment_it_had() {
        let started = StartedAs {
            program: "/opt/swage/swage".into(),
            arguments: ["--server-mode", "gateway", "start", "--port", "3000"]
                .map(OsString::from)
                .to_vec(),
            environment: vec![("SWAGE_HOME".into(), "/data/swage".into())],
            served_port: None,
        };
        let command = started.command(3000);
        assert_eq!(command.get_program(), "/opt/swage/swage");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--server-mode", "gateway", "start", "--port", "3000"]
        );
        assert_eq!(
            command.get_envs().collect::<Vec<_>>(),
            [("SWAGE_HOME", "/data/swage"), (SERVED_PORT, "3000")]
                .map(|(name, value)| (std::ffi::OsStr::new(name), Some(value.as_ref())))
        );
    }

    /// A port the person chose is always the one asked for, and a gateway
    /// that takes any starts though its last one has gone.
    #[tokio::test]
    async fn a_restart_listens_where_the_last_run_did_only_if_any_port_will_do() {
        let served = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = served.local_addr().unwrap().port();
        let started = StartedAs {
            program: "/opt/swage/swage".into(),
            arguments: Vec::new(),
            environment: Vec::new(),
            served_port: Some(port),
        };
        let any = "127.0.0.1:0".parse().unwrap();
        let elsewhere = started.listen(any).await.expect("another port serves");
        let chosen = elsewhere.local_addr().unwrap();
        assert_ne!(chosen.port(), port);
        drop((served, elsewhere));

        let again = started.listen(any).await.unwrap();
        assert_eq!(again.local_addr().unwrap().port(), port);
        let asked = started.listen(chosen).await.unwrap();
        assert_eq!(asked.local_addr().unwrap(), chosen);
    }
}
