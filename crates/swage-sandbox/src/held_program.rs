//! A program that keeps to what it is given by itself, for a machine whose
//! kernel cannot hold a whole shell to it ([`crate::KernelRefusals`]).
//!
//! It is Swage's own binary under another name, in a process of its own, told
//! what it may open. That holds only because nothing else runs: the program
//! asks [`HeldProgram`] about each path it opens and starts no other.

use std::path::Path;

use swage_core::SandboxError;

use crate::environment::{CommandPlacement, construct_environment};
use crate::{LookOnly, resolve_agent_binary};

/// What tells the process that it is to keep to a [`LookOnly`].
const HELD_TO_ENV: &str = "SWAGE_HELD_TO_JSON";

/// The command that runs Swage's own `program` with `args`, which opens only
/// what `look` does.
pub fn held_program(
    look: &LookOnly,
    program: &str,
    args: &[String],
) -> Result<tokio::process::Command, SandboxError> {
    let failed = |error: serde_json::Error| SandboxError::SpawnFailed {
        message: format!("failed to write down what the command may open: {error}"),
    };
    let mut command = tokio::process::Command::new(resolve_agent_binary()?);
    command.arg0(program).args(args);
    construct_environment(&mut command, CommandPlacement::Sandboxed);
    command.env(HELD_TO_ENV, serde_json::to_string(look).map_err(failed)?);
    Ok(command)
}

/// What a process was told to keep to.
#[derive(Clone)]
pub struct HeldProgram(LookOnly);

impl HeldProgram {
    /// The limits this process was started with, if [`held_program`] started
    /// it.
    pub fn of_this_process() -> Result<Option<Self>, String> {
        let Some(look) = std::env::var_os(HELD_TO_ENV) else {
            return Ok(None);
        };
        serde_json::from_slice(look.as_encoded_bytes())
            .map(|look| Some(Self(look)))
            .map_err(|error| format!("what the command may open is not readable: {error}"))
    }

    /// Whether it may list the file or folder at `path`.
    ///
    /// Matches [`LookOnly::closed`] and Landlock: folders closed to reading
    /// inside a granted or listed place can still have their names listed.
    pub fn lists(&self, path: &Path) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        self.0.places.iter().chain(&self.0.listed).any(|place| {
            let place = place.canonicalize().unwrap_or_else(|_| place.clone());
            path.starts_with(&place)
        })
    }

    /// Whether it may read the file or folder at `path`.
    pub fn reads(&self, path: &Path) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        self.0.places.iter().any(|place| {
            let place = place.canonicalize().unwrap_or_else(|_| place.clone());
            path.starts_with(&place)
                && !(self.0.closed).iter().any(|closed| {
                    let closed = closed.canonicalize().unwrap_or_else(|_| closed.clone());
                    path.starts_with(&closed) && !place.starts_with(&closed)
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_closed_to_reading_can_still_be_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let project = root.join("project");
        let private = project.join("private");
        let output = root.join("tool-output");
        std::fs::create_dir_all(&private).expect("private dir");
        std::fs::create_dir_all(&output).expect("output dir");
        let open = project.join("open.txt");
        let secret = private.join("secret.txt");
        let saved = output.join("stdout.txt");
        std::fs::write(&open, "open").expect("open");
        std::fs::write(&secret, "secret").expect("secret");
        std::fs::write(&saved, "saved").expect("saved");

        let reading = HeldProgram(LookOnly {
            places: vec![project.clone()],
            listed: Vec::new(),
            closed: vec![private.clone()],
        });
        assert!(reading.reads(&open));
        assert!(!reading.reads(&private));
        assert!(!reading.reads(&secret));
        assert!(reading.lists(&project));
        assert!(reading.lists(&private));
        assert!(reading.lists(&secret));

        let listing = HeldProgram(LookOnly {
            places: vec![output.clone()],
            listed: vec![project.clone()],
            closed: vec![private.clone()],
        });
        assert!(listing.reads(&saved));
        assert!(!listing.reads(&open));
        assert!(!listing.reads(&secret));
        assert!(listing.lists(&project));
        assert!(listing.lists(&private));
        assert!(listing.lists(&secret));
    }
}
