//! The record a gateway process keeps of its launch, and where it is kept.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

const RECORD_FILE: &str = "record.json";
const OUTPUT_FILE: &str = "output.log";

/// The gateway's launch record and detached startup output. The directory
/// is outside the root and keyed by its device and inode so root aliases
/// share the same record.
///
/// It is under this process's runtime directory, which a gateway and the
/// commands of the account that runs it ordinarily share. A command acting
/// on a gateway it knows was started with another names that runtime
/// directory through [`directory_in`].
pub fn directory(root: &Path) -> io::Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    directory_in(
        runtime_dir.as_deref(),
        std::env::home_dir().as_deref(),
        root,
    )
}

/// [`directory`] for a process whose `XDG_RUNTIME_DIR` is `runtime_dir`.
/// With none, it is under the account's session directory in `/run/user`
/// where there is one, which is where a process that has the variable
/// finds it too, and otherwise under the home directory. Fails where
/// `root` is not there to be named.
pub fn directory_in(
    runtime_dir: Option<&Path>,
    home: Option<&Path>,
    root: &Path,
) -> io::Result<PathBuf> {
    let canonical_root = root.canonicalize()?;
    let identity = std::fs::metadata(&canonical_root)?;
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let account = unsafe { libc::getuid() };
    let session = PathBuf::from(format!("/run/user/{account}"));
    let fallback = home
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".local/state/swage-launches"));
    let explicit = runtime_dir.map(|path| path.join("swage-launches"));
    let session = session.is_dir().then(|| session.join("swage-launches"));
    for launches in explicit.into_iter().chain(session).chain(fallback) {
        let path = prospective_path(&launches).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot resolve {}: {error}", launches.display()),
            )
        })?;
        if !path.starts_with(&canonical_root) {
            return Ok(path.join(format!("{:x}-{:x}", identity.dev(), identity.ino())));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "no launch directory is outside the data root",
    ))
}

/// Resolve existing ancestors even when the launch directory does not exist.
fn prospective_path(path: &Path) -> io::Result<PathBuf> {
    for ancestor in path.ancestors() {
        let lookup = if ancestor.as_os_str().is_empty() {
            Path::new(".")
        } else {
            ancestor
        };
        match lookup.canonicalize() {
            Ok(canonical) => {
                let tail = path.strip_prefix(ancestor).expect("ancestor is a prefix");
                if tail
                    .components()
                    .any(|component| component == std::path::Component::ParentDir)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid relative runtime directory",
                    ));
                }
                return Ok(canonical.join(tail));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no runtime directory ancestor exists",
    ))
}

/// Where a detached gateway's output goes until its launch commits: a file
/// in the launch directory `directory`, which the command that starts the
/// gateway begins afresh. Past the commit the gateway's output belongs in
/// its log under the root.
pub fn output_file(directory: &Path) -> PathBuf {
    directory.join(OUTPUT_FILE)
}

/// Make the launch directory `directory` and the directory of launches it
/// is in, private to this account; or refuse either where another account
/// made it or can write to it, since what is kept there says which process
/// to stop.
pub(crate) fn make_private(directory: &Path) -> io::Result<()> {
    swage_config::discovery::create_private_dir_all(directory)?;
    check_private(directory)
}

fn check_private(directory: &Path) -> io::Result<()> {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let account = unsafe { libc::getuid() };
    for made in directory.ancestors().take(2) {
        let metadata = std::fs::symlink_metadata(made)?;
        if !metadata.is_dir() || metadata.uid() != account || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is not a directory this account alone can write",
                    made.display()
                ),
            ));
        }
    }
    Ok(())
}

/// One run of one process: its id with the time it started, which tells it
/// from a later process given the same id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// When the process started, in the kernel's clock ticks since boot.
    pub started: u64,
}

impl ProcessIdentity {
    /// This process.
    pub fn current() -> io::Result<Self> {
        Self::of(std::process::id())
    }

    /// The process now running under `pid`. One that has exited and not yet
    /// been reaped is not running.
    pub fn of(pid: u32) -> io::Result<Self> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        // The process name, in brackets, may hold spaces and brackets of
        // its own; the fields counted here follow its last bracket.
        let mut fields = stat
            .rsplit_once(')')
            .map(|(_, fields)| fields.split_ascii_whitespace())
            .into_iter()
            .flatten();
        let state = fields.next();
        // Field 22 of the whole line, the state being field 3.
        let started = fields.nth(18).and_then(|started| started.parse().ok());
        match (state, started) {
            (Some("Z" | "X"), _) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("process {pid} has exited"),
            )),
            (Some(_), Some(started)) => Ok(Self { pid, started }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("/proc/{pid}/stat does not read as a process's"),
            )),
        }
    }

    /// Whether this run of the process is still going.
    pub fn is_running(&self) -> bool {
        Self::of(self.pid).is_ok_and(|now| now == *self)
    }
}

/// What a gateway process says of its launch on a data root, kept from the
/// moment it holds the root until it has stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRecord {
    /// The gateway process: the one to ask, or to stop.
    pub process: ProcessIdentity,
    /// The data root as that process names it.
    pub root: PathBuf,
    pub began_at: DateTime<Utc>,
    /// The owning service's invocation, when systemd supplied one.
    #[serde(default)]
    pub invocation: Option<String>,
    /// What the launch is doing, or how it ended.
    pub phase: Phase,
    /// Which side of its commit the launch is on.
    pub boundary: Boundary,
}

/// What a launch is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum Phase {
    /// Checking the configuration, bind and other launch prerequisites.
    Checking,
    /// Reading where the store stands, which may require a private copy.
    ReadingStore,
    /// Rebuilding the store of release `from` in this build's form, beside
    /// it. As long as the store is large: no wait for the gateway to serve
    /// counts time spent here.
    Carrying { from: String },
    /// Past the commit: taking up the work the store holds, not yet serving.
    Admitting,
    /// Serving at `address`.
    Ready { address: String },
    /// An intentional stop ended startup.
    Stopped,
    /// Ended without serving, for `reason`, which is written for the person
    /// who started it. [`LaunchRecord::boundary`] says what became of the
    /// root.
    Failed { reason: String },
}

/// Which side of its commit a launch is on: whether what it has done to the
/// data root can still be given up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "side", rename_all = "snake_case")]
pub enum Boundary {
    /// The launch has changed nothing under the root. Ended here, however
    /// it is ended, it leaves the root as it was.
    Before,
    /// The commit was begun and its end is not recorded. A record left this
    /// way is of a process that was killed as it committed: the store is as
    /// it was or it is this build's, whole either way, and the next start
    /// reads which.
    Crossing,
    /// The store is this build's for good, carried forward from the release
    /// named where it was a release's. Ending the launch from here is
    /// stopping a gateway: it settles what it has taken up.
    After { carried_from: Option<String> },
}

/// A launch record as a command finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub record: LaunchRecord,
    /// Whether the process that wrote the record is still running. While it
    /// is, it holds the root. A record of a process that is gone is how it
    /// left things: one that ended in order says [`Phase::Failed`] or is
    /// removed, and any other phase is of a process that was killed.
    pub running: bool,
}

impl LaunchRecord {
    /// The record in the launch directory `directory`, where there is one.
    /// A gateway that has stopped in order leaves none. A record that does
    /// not read as one is another build's, and an error here: the root's
    /// hold still says whether a gateway is there.
    pub fn observe(directory: &Path) -> io::Result<Option<Observed>> {
        match check_private(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let body = match std::fs::read(directory.join(RECORD_FILE)) {
            Ok(body) => body,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let record: Self = serde_json::from_slice(&body)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let running = record.process.is_running();
        Ok(Some(Observed { record, running }))
    }

    /// Put this record in place of the one in `directory`, whole.
    pub(super) fn write(&self, directory: &Path) -> io::Result<()> {
        let body = serde_json::to_vec_pretty(self)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        swage_client::runtime::write_atomically(&directory.join(RECORD_FILE), &body)
    }

    /// Remove the record in `directory`, where there is one.
    pub(super) fn remove(directory: &Path) -> io::Result<()> {
        match std::fs::remove_file(directory.join(RECORD_FILE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_known_by_its_start_as_well_as_its_id() {
        let this = ProcessIdentity::current().unwrap();
        assert!(this.is_running());
        // Another process given this id would have started at another time.
        let reused = ProcessIdentity {
            started: this.started + 1,
            ..this
        };
        assert!(!reused.is_running());
    }

    #[test]
    fn a_process_that_has_exited_is_not_running() {
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let pid = child.id();
        // Exited and not yet reaped once its state reads so.
        while ProcessIdentity::of(pid).is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().unwrap();
        assert!(ProcessIdentity::of(pid).is_err());
    }

    #[test]
    fn records_fall_back_to_the_home_when_the_root_contains_the_session_directory() {
        let home = tempfile::tempdir().unwrap();
        let directory = directory_in(None, Some(home.path()), Path::new("/run")).unwrap();
        assert!(directory.starts_with(home.path().join(".local/state/swage-launches")));
    }

    #[test]
    fn one_root_has_one_launch_directory_whatever_path_names_it() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, home.path().join("link")).unwrap();
        let runtime = Path::new("/run/user/1000");

        let direct = directory_in(Some(runtime), None, &root).unwrap();
        assert!(direct.starts_with("/run/user/1000/swage-launches"));
        assert_eq!(
            directory_in(Some(runtime), None, &home.path().join("link")).unwrap(),
            direct
        );
        assert_ne!(
            directory_in(Some(runtime), None, home.path()).unwrap(),
            direct
        );
        assert!(directory_in(Some(runtime), None, &home.path().join("absent")).is_err());
    }
}
