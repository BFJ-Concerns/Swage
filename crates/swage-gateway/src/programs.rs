//! The commands Swage itself puts on the path of the programs its agents
//! run, each this same binary under another name, so that nothing more is
//! installed.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use swage_core::SandboxError;
use swage_core::program::find_program_on;

/// ripgrep, which every agent with a shell can count on.
pub(crate) const SEARCH: &str = "rg";

/// Whether the binary was started as `name`.
pub(crate) fn started_as(args: &[OsString], name: &str) -> bool {
    args.first()
        .and_then(|program| Path::new(program).file_name())
        .is_some_and(|program| program == name)
}

/// Run as the program this process was started as, where that is ripgrep or
/// one held to looking.
pub fn run_own() -> Option<ExitCode> {
    let args: Vec<_> = std::env::args_os().collect();
    match swage_sandbox::HeldProgram::of_this_process() {
        Ok(None) => started_as(&args, SEARCH).then(ripgrep::main),
        Ok(Some(held)) => Some(crate::tool::lone_command::run(held, &args)),
        Err(error) => {
            eprintln!("{error}");
            Some(ExitCode::from(2))
        }
    }
}

/// A folder that holds commands of Swage's and nothing else, removed when
/// this is dropped.
#[derive(Debug)]
pub struct ProgramLinks {
    folder: PathBuf,
}

impl ProgramLinks {
    /// Make `folder` and put this binary in it under each of `names`.
    pub(crate) fn place(folder: PathBuf, names: &[&str]) -> Result<Self, SandboxError> {
        use std::os::unix::fs::{DirBuilderExt, symlink};
        let failed = |error: std::io::Error| SandboxError::SpawnFailed {
            message: format!(
                "Swage's own commands could not be placed at {}: {error}",
                folder.display()
            ),
        };
        let binary = swage_sandbox::resolve_agent_binary()?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .map_err(failed)?;
        for name in names {
            if let Err(error) = symlink(&binary, folder.join(name)) {
                let _ = std::fs::remove_dir_all(&folder);
                return Err(failed(error));
            }
        }
        Ok(Self { folder })
    }

    /// ripgrep in a folder of its own, for commands that find no other there.
    pub(crate) fn search() -> Result<Self, SandboxError> {
        let folder = swage_sandbox::runtime_directory()?
            .join(format!("programs-{}", uuid::Uuid::new_v4().simple()));
        Self::place(folder, &[SEARCH])
    }

    pub(crate) fn folder(&self) -> &Path {
        &self.folder
    }

    /// `path` with these commands ahead of what it finds.
    pub(crate) fn ahead_of(&self, path: Option<&str>) -> String {
        let folder = self.folder.display();
        match path.filter(|path| !path.is_empty()) {
            Some(path) => format!("{folder}:{path}"),
            None => folder.to_string(),
        }
    }
}

impl Drop for ProgramLinks {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.folder) {
            tracing::debug!(%error, path = %self.folder.display(), "Swage's own commands were not removed");
        }
    }
}

/// Whether `path` finds a ripgrep of the machine's own, which is then the one
/// commands use: the person may have built theirs with more in it.
pub(crate) fn has_own_search(path: Option<&str>) -> bool {
    path.is_some_and(|path| find_program_on(path.as_ref(), SEARCH).is_some())
}
