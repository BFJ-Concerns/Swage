//! A search that keeps to what it is given by itself, for a machine whose
//! kernel cannot hold a whole shell to it ([`crate::KernelRefusals`]).
//!
//! It is Swage's own ripgrep in a process of its own, told what it may open.
//! That holds only because nothing else runs: a caller starts it on a command
//! that is one search, and it starts no other program itself.

use std::path::Path;

use swage_core::SandboxError;

use crate::environment::{CommandPlacement, construct_environment};
use crate::{LookOnly, resolve_agent_binary};

/// What tells the process that it is to keep to a [`LookOnly`].
const SEARCH_WITHIN_ENV: &str = "SWAGE_SEARCH_WITHIN_JSON";

/// The name the binary runs its ripgrep under.
const SEARCH: &str = "rg";

/// The command that searches with the arguments `args` of ripgrep's, and
/// opens only what `look` does.
pub fn held_search(
    look: &LookOnly,
    args: &[String],
) -> Result<tokio::process::Command, SandboxError> {
    let failed = |error: serde_json::Error| SandboxError::SpawnFailed {
        message: format!("failed to write down what the search may open: {error}"),
    };
    let mut command = tokio::process::Command::new(resolve_agent_binary()?);
    command.arg0(SEARCH).args(args);
    construct_environment(&mut command, CommandPlacement::Sandboxed);
    command.env(
        SEARCH_WITHIN_ENV,
        serde_json::to_string(look).map_err(failed)?,
    );
    Ok(command)
}

/// What a search process was told to keep to.
#[derive(Clone)]
pub struct HeldSearch(LookOnly);

impl HeldSearch {
    /// The limits this process was started with, if [`held_search`] started
    /// it.
    pub fn of_this_process() -> Result<Option<Self>, String> {
        let Some(look) = std::env::var_os(SEARCH_WITHIN_ENV) else {
            return Ok(None);
        };
        serde_json::from_slice(look.as_encoded_bytes())
            .map(|look| Some(Self(look)))
            .map_err(|error| format!("what the search may open is not readable: {error}"))
    }

    /// Whether it may list the file or folder at `path`.
    pub fn lists(&self, path: &Path) -> bool {
        self.opens(self.0.places.iter().chain(&self.0.listed), path)
    }

    /// Whether it may read the file or folder at `path`.
    pub fn reads(&self, path: &Path) -> bool {
        self.opens(self.0.places.iter(), path)
    }

    /// Whether one of `places` opens `path`, wherever its links lead.
    fn opens<'a>(
        &self,
        mut places: impl Iterator<Item = &'a std::path::PathBuf>,
        path: &Path,
    ) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        places.any(|place| {
            path.starts_with(place)
                && !(self.0.closed)
                    .iter()
                    .any(|closed| path.starts_with(closed) && !place.starts_with(closed))
        })
    }
}
