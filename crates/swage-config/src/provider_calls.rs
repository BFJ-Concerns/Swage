//! What the install stands around its calls to model providers:
//! `provider-calls.toml` in the data root.
//!
//! ```toml
//! [[wrappers]]
//! plugin = "sealed-calls"
//! wrapper = "sealed"
//! revision = 3
//! ```
//!
//! Each entry places one provider wrapper an installed plugin provides
//! around every request the gateway sends to every provider it has, one
//! added in Settings included. Where several are placed, a request passes
//! them in the order listed and its reply passes them in reverse, so the
//! last listed is nearest the endpoint.
//!
//! # Who places and removes a wrapper
//!
//! The person, in Settings or by editing this file, or an agent they allow
//! to change Settings, through the same save. The gateway reads the file
//! once as it starts, so a change takes effect at the next start however it
//! was made. No command and no file tool writes it: the sandbox holds it
//! read-only and the file tools refuse it, so a change made for an agent is
//! always one its approval covered and the audit trail holds.
//!
//! A save ([`ProviderCallPlacement::save`]) writes over the file's own
//! contents and never puts another file at its path. A running sandbox holds
//! the file by a mount over its entry, and a new entry at the path would be
//! outside that mount.
//!
//! An entry names the revision it places. The settings API can still
//! install a new revision of the plugin, or remove it, and neither takes
//! the wrapper off: an entry whose plugin is not installed, is serving
//! another revision, did not load, or declares no such wrapper is a
//! placement that cannot be met, and a provider call under one is stopped
//! with a reason that says which. Whether the plugin is enabled for the
//! install or a topic does not bear on it; that switch governs what a
//! plugin serves in a turn, and this file alone governs what stands around
//! providers.
//!
//! # A save while the file is edited by hand
//!
//! Writing in place means a save cannot swap its text in whole, so it looks
//! before and after it writes, and writes over nothing it has seen change
//! ([`SaveOutcome`] names each end):
//!
//! - It compares the file with what its caller read, and writes nothing
//!   where they differ.
//! - It takes the file's advisory lock (`flock`), waiting a moment for it,
//!   and writes nothing while another program holds it. Somebody who runs
//!   their editor under that lock (`flock` and the file's path before the
//!   editor's command) keeps every save out of the file they locked for as
//!   long as they hold it. The lock is on that file and not on the path, so
//!   it does not cover a new file their editor puts there.
//! - Holding the lock it looks once more, and writes nothing where the file
//!   has changed or the path has come to name another file.
//! - A single write covers any tail of the previous text with blank lines.
//!   No cut, retry or rollback can then damage an editor's later write.
//! - The save checks the path and contents after syncing. If the write
//!   could have taken effect but cannot be confirmed, the caller must
//!   reconcile against the file before trying again.
//!
//! One order is left that no look catches. Few editors take the lock, and
//! one that does not can begin to write the file in place in the instant
//! between the last look and the write, two system calls apart. An edit
//! that is whole in the file by then is written over, and the save reports
//! itself saved, which is true of the path and says nothing of the edit.
//! One still being written ends in the file with the tail of the save's
//! text after it, and the save says something else wrote the file. A file
//! that must be written in place offers no way to close that instant. An
//! edit made under the lock, or by an editor that puts a new file at the
//! path, is never lost to it.
//!
//! # What the file may be
//!
//! A regular file at that path, with no other name, and nothing else. A
//! link is refused rather than followed, and so are a directory, a named
//! pipe and every other kind of entry, each without reading it: the sandbox
//! holds the file read-only by mounting over its entry, which fixes a
//! regular file's entry and no other's. A file with a second name (a hard
//! link) is refused too, since a command could write it through that other
//! name. [`ProviderCallPlacement::load`] and
//! [`ProviderCallPlacement::holdable`] are the one place that rule is kept,
//! with [`ProviderCallPlacement::read_open_file`] for a caller holding the root's directory descriptor.
//!
//! An absent file places nothing; the gateway's start writes it, whole, as
//! one that places nothing, so that a running gateway has a file to hold.
//! A file that is present and cannot be read as this shape is an error,
//! never an empty placement: the gateway does not start on one, since it
//! could not say what its provider calls are meant to pass through.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigProblem, ConfigProblemKind};

/// The file's name in the data root.
pub const PROVIDER_CALLS_FILE: &str = "provider-calls.toml";

/// One wrapper placed around the install's provider calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacedWrapper {
    /// The installed plugin that provides the wrapper.
    pub plugin: String,
    /// The wrapper's name in that plugin's `[[provides.provider_wrappers]]`.
    pub wrapper: String,
    /// The plugin revision placed. No other revision stands in for it.
    pub revision: u32,
}

/// The wrappers placed around the install's provider calls, in the order a
/// request passes them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCallPlacement {
    #[serde(default)]
    pub wrappers: Vec<PlacedWrapper>,
}

/// How a save ended ([`ProviderCallPlacement::save_if_unchanged`]). Only
/// [`SaveOutcome::Saved`] says the placement is in the file at the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The path names the file that was written, and it holds the placement.
    Saved,
    /// Nothing was written. The file did not hold what the caller expected,
    /// or it changed, or another file took the path, before the write.
    Changed,
    /// Nothing was written. Another program held the file's lock for longer
    /// than the save waits.
    Locked,
    /// Another file took the path while the save wrote. That file was not
    /// touched. The file written may now be an editor’s backup.
    Replaced,
    /// Something else wrote the file while the save did, or straight after.
    /// The file was left holding what was found in it.
    Overwritten,
    /// The write may have taken effect. Check the file before another save.
    Unconfirmed(std::io::ErrorKind),
}

/// How long a save waits for a lock another program holds on the file.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

impl ProviderCallPlacement {
    pub fn path(root: &Path) -> PathBuf {
        root.join(PROVIDER_CALLS_FILE)
    }

    /// Read the placement kept under `root`. An absent file places nothing.
    /// Anything at the path but a regular file — a link, a directory, a
    /// named pipe — is refused without being followed or read, and so is a
    /// file that cannot be read as a placement or lists a wrapper twice: each
    /// is a problem the caller must not take for an empty placement.
    pub fn load(root: &Path) -> Result<Self, ConfigProblem> {
        Self::from_bytes(&Self::path(root), &Self::read_bytes(root)?)
    }

    /// Read once for editing. Keep even malformed bytes so a replacement can
    /// be checked against the exact file that produced the error. An absent
    /// file stands for the empty placement that a save would create.
    pub fn read_bytes(root: &Path) -> Result<Vec<u8>, ConfigProblem> {
        let path = Self::path(root);
        match open_regular_file(&path, Access::Read) {
            Ok(mut file) => Self::read_checked(&path, &mut file),
            Err(Unread::Absent) => Ok(EMPTY_PLACEMENT.as_bytes().to_vec()),
            Err(error) => Err(read_problem(&path, error)),
        }
    }

    /// Validate and read the file already opened beneath the held data root.
    /// The path identifies the file in diagnostics.
    pub fn read_open_file(path: &Path, file: &mut std::fs::File) -> Result<Self, ConfigProblem> {
        Self::from_bytes(path, &Self::read_checked(path, file)?)
    }

    fn read_checked(path: &Path, file: &mut std::fs::File) -> Result<Vec<u8>, ConfigProblem> {
        use std::io::Read as _;
        let failed = |error| read_problem(path, Unread::Failed(error));
        if let Some(kind) = unholdable(&file.metadata().map_err(failed)?) {
            return Err(read_problem(path, Unread::NotRegular(kind)));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(failed)?;
        Ok(bytes)
    }

    /// Interpret the same bytes that the editor will check before writing.
    pub fn from_bytes(path: &Path, bytes: &[u8]) -> Result<Self, ConfigProblem> {
        let text = std::str::from_utf8(bytes).map_err(|error| {
            placement_problem(
                path,
                format!("what stands around provider calls could not be read: {error}"),
            )
        })?;
        let problem = |message| placement_problem(path, message);
        let placement: Self = toml::from_str(text).map_err(|error| {
            problem(format!(
                "what stands around provider calls could not be read: {}",
                error.message()
            ))
        })?;
        placement.check_each_placed_once().map_err(problem)?;
        Ok(placement)
    }

    /// Refuse a placement that lists one wrapper twice, at one revision or
    /// at two.
    pub fn check_each_placed_once(&self) -> Result<(), String> {
        for (position, placed) in self.wrappers.iter().enumerate() {
            if self.wrappers[..position]
                .iter()
                .any(|earlier| earlier.plugin == placed.plugin && earlier.wrapper == placed.wrapper)
            {
                return Err(format!(
                    "the wrapper '{}' of plugin '{}' is placed twice",
                    placed.wrapper, placed.plugin
                ));
            }
        }
        Ok(())
    }

    /// Write this placement over the file kept under `root`, which goes on
    /// being the same file: see the module's account of who places a
    /// wrapper. Anything at the path but a regular file with one name is
    /// refused as [`Self::load`] refuses it. After a write attempt, the file
    /// is left alone even on failure.
    pub fn save(&self, root: &Path) -> Result<(), ConfigProblem> {
        let because = match self.write(root, None)? {
            SaveOutcome::Saved => return Ok(()),
            SaveOutcome::Unconfirmed(reason) => {
                return Err(placement_problem(
                    &Self::path(root),
                    format!(
                        "The write could not be confirmed ({reason}). Check the file before saving again or restarting Swage."
                    ),
                ));
            }
            SaveOutcome::Locked => "another program holds the file's lock",
            SaveOutcome::Changed | SaveOutcome::Replaced | SaveOutcome::Overwritten => {
                "something else changed the file meanwhile"
            }
        };
        Err(placement_problem(
            &Self::path(root),
            format!("what stands around provider calls was not saved: {because}"),
        ))
    }

    /// [`Self::save`], for a caller that read the file as `expected` and
    /// must not write over anything else. An edit made to the file since, by
    /// whatever made it, ends the save without a write. The module's account
    /// of a save while the file is edited by hand says what is caught and
    /// the one order that is not.
    pub fn save_if_unchanged(
        &self,
        root: &Path,
        expected: &[u8],
    ) -> Result<SaveOutcome, ConfigProblem> {
        self.write(root, Some(expected))
    }

    fn write(&self, root: &Path, expected: Option<&[u8]>) -> Result<SaveOutcome, ConfigProblem> {
        use save_steps::{SaveStep, reached};

        let path = Self::path(root);
        self.check_each_placed_once()
            .map_err(|message| placement_problem(&path, message))?;
        let mut text = self.to_file_text().into_bytes();
        let mut file = match open_regular_file(&path, Access::Write) {
            Err(Unread::Absent)
                if expected.is_some_and(|bytes| bytes != EMPTY_PLACEMENT.as_bytes()) =>
            {
                return Ok(SaveOutcome::Changed);
            }
            Err(Unread::Absent) => {
                Self::settle(root)?;
                open_regular_file(&path, Access::Write)
            }
            opened => opened,
        }
        .map_err(|error| read_problem(&path, error))?;
        let held = Self::read_checked(&path, &mut file)?;
        if expected.is_some_and(|expected| expected != held) {
            return Ok(SaveOutcome::Changed);
        }
        reached(&path, SaveStep::Compared);

        // Waiting for the lock is where another writer has time to act, so
        // the file is looked at again once it is held.
        if !lock(&path, &file)? {
            return Ok(SaveOutcome::Locked);
        }
        let unread = |error| read_problem(&path, Unread::Failed(error));
        text.resize(text.len().max(held.len()), b'\n');
        if !names(&path, &file).map_err(unread)? || contents(&mut file).map_err(unread)? != held {
            return Ok(SaveOutcome::Changed);
        }

        // Exactly one write. Retrying a short write, trimming trailing blank
        // lines or restoring the old text could damage a later hand edit.
        use std::io::{Seek as _, Write as _};
        file.rewind().map_err(unread)?;
        let mut write_once = || -> std::io::Result<SaveOutcome> {
            if file.write(&text)? != text.len() {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            reached(&path, SaveStep::Covered);
            save_steps::attempt(&path, SaveStep::Sync)?;
            file.sync_all()?;
            reached(&path, SaveStep::Written);
            save_steps::attempt(&path, SaveStep::ReadBack)?;
            let ours = contents(&mut file)? == text;
            Ok(if !names(&path, &file)? {
                SaveOutcome::Replaced
            } else if ours {
                SaveOutcome::Saved
            } else {
                SaveOutcome::Overwritten
            })
        };
        Ok(write_once().unwrap_or_else(|error| SaveOutcome::Unconfirmed(error.kind())))
    }

    fn to_file_text(&self) -> String {
        if self.wrappers.is_empty() {
            return EMPTY_PLACEMENT.to_owned();
        }
        let entries = toml::to_string(self).expect("a placement serialises");
        format!("{EMPTY_PLACEMENT}\n{entries}")
    }

    /// Whether the entry at the placement's path under `root` is one the
    /// sandbox can hold read-only: a regular file with no other name. Where
    /// it is not — absent, a link, a directory, a file with a second name —
    /// the reason, in words for the person at the machine.
    pub fn holdable(root: &Path) -> Result<(), String> {
        let path = Self::path(root);
        Self::check_holdable(&path, std::fs::symlink_metadata(&path))
    }

    /// Recheck the open placement before granting write access. A second
    /// name can appear after startup even if the path now names another file.
    pub fn check_held_file(path: &Path, file: &std::fs::File) -> Result<(), String> {
        Self::check_holdable(path, file.metadata())
    }

    fn check_holdable(
        path: &Path,
        metadata: std::io::Result<std::fs::Metadata>,
    ) -> Result<(), String> {
        let kind = match metadata {
            Ok(metadata) => match unholdable(&metadata) {
                None => return Ok(()),
                Some(kind) => kind,
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing",
            Err(error) => {
                return Err(format!("{} could not be read: {error}", path.display()));
            }
        };
        Err(format!(
            "{} is {kind}, where the file that places what stands around provider calls must be a regular file with no other name; restart Swage to have it written again, or put the file itself in its place",
            path.display()
        ))
    }

    /// Read the placement kept under `root` as [`Self::load`] does, first
    /// writing one that places nothing where there is no file. The file is
    /// written whole or not at all: its text goes to a file of its own
    /// beside it, which takes the path only if nothing has meanwhile, so a
    /// start that is killed part-way leaves either no placement or a valid
    /// empty placement. Where something has taken the path first, that is
    /// read under the same rule as any file.
    pub fn settle(root: &Path) -> Result<Self, ConfigProblem> {
        let path = Self::path(root);
        if std::fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            let written = tempfile::Builder::new()
                .prefix(".provider-calls.")
                .suffix(".partial")
                .tempfile_in(root)
                .and_then(|mut file| {
                    std::io::Write::write_all(&mut file, EMPTY_PLACEMENT.as_bytes())?;
                    file.as_file().sync_all()?;
                    Ok(file)
                })
                .and_then(|file| publish_empty_placement(file, &path));
            match written {
                Ok(_) => {}
                // Something took the path first: read it as any file is read.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(ConfigProblem {
                        file_path: path,
                        field_path: None,
                        kind: ConfigProblemKind::SemanticError {
                            message: format!(
                                "the file that places what stands around provider calls could not be written, and without it a command could place a wrapper: {error}"
                            ),
                        },
                    });
                }
            }
        }
        Self::load(root)
    }
}

/// The points of a save at which a test can act, to make an order of events
/// between the save and another writer of the file without depending on
/// timing. Outside a test build nothing can be set to run at them.
pub mod save_steps {
    use std::path::Path;

    /// A point a save passes.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum SaveStep {
        /// The file held what the caller expected. The save has yet to take
        /// the lock and look again, and nothing is written.
        Compared,
        /// The save has written the file and has yet to sync it.
        Covered,
        Sync,
        ReadBack,
        /// The file is written, and the save has not yet looked at the path.
        Written,
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    type Act = Box<dyn FnOnce() -> std::io::Result<()> + Send>;
    #[cfg(any(test, feature = "test-fixtures"))]
    static ACTS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<(std::path::PathBuf, SaveStep), Act>>,
    > = std::sync::LazyLock::new(Default::default);

    /// A test that panics inside its act poisons nothing another relies on.
    #[cfg(any(test, feature = "test-fixtures"))]
    fn acts() -> std::sync::MutexGuard<
        'static,
        std::collections::HashMap<(std::path::PathBuf, SaveStep), Act>,
    > {
        ACTS.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Run `act` once, as the next save under `root` reaches `step`.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn at(root: &Path, step: SaveStep, act: impl FnOnce() + Send + 'static) {
        on_attempt(root, step, move || {
            act();
            Ok(())
        });
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn on_attempt(
        root: &Path,
        step: SaveStep,
        act: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) {
        acts().insert(
            (super::ProviderCallPlacement::path(root), step),
            Box::new(act),
        );
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub(super) fn attempt(path: &Path, step: SaveStep) -> std::io::Result<()> {
        let act = acts().remove(&(path.to_path_buf(), step));
        act.map_or(Ok(()), |act| act())
    }

    #[cfg(not(any(test, feature = "test-fixtures")))]
    pub(super) fn attempt(_path: &Path, _step: SaveStep) -> std::io::Result<()> {
        Ok(())
    }

    pub(super) fn reached(path: &Path, step: SaveStep) {
        attempt(path, step).expect("test action must succeed");
    }
}

/// Everything the open file holds.
fn contents(file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::{Read as _, Seek as _};
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Take the open file's advisory lock, which lasts until the file is
/// closed. False where another program holds it for longer than
/// [`LOCK_WAIT`]. A filesystem that keeps no locks has none to take, and
/// the save goes on without.
fn lock(path: &Path, file: &std::fs::File) -> Result<bool, ConfigProblem> {
    let give_up = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= give_up {
                    return Ok(false);
                }
                std::thread::sleep(LOCK_RETRY);
            }
            Err(std::fs::TryLockError::Error(error)) if keeps_no_locks(&error) => return Ok(true),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(placement_problem(
                    path,
                    format!(
                        "what stands around provider calls could not be locked for writing: {error}"
                    ),
                ));
            }
        }
    }
}

fn keeps_no_locks(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let unsupported_here = matches!(
        error.raw_os_error(),
        Some(libc::ENOLCK | libc::ENOSYS | libc::EOPNOTSUPP)
    );
    #[cfg(not(unix))]
    let unsupported_here = false;
    unsupported_here || error.kind() == std::io::ErrorKind::Unsupported
}

/// Whether `path` names the open file still, and not another put there
/// since it was opened.
#[cfg(unix)]
fn names(path: &Path, file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let at_path = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let open = file.metadata()?;
    Ok(at_path.dev() == open.dev() && at_path.ino() == open.ino())
}

/// Where a file's identity cannot be read, only its contents say whether
/// the path holds what was written.
#[cfg(not(unix))]
fn names(_path: &Path, _file: &std::fs::File) -> std::io::Result<bool> {
    Ok(true)
}

#[cfg(target_os = "linux")]
fn publish_empty_placement(file: tempfile::NamedTempFile, path: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    let source = CString::new(file.path().as_os_str().as_bytes()).map_err(io::Error::other)?;
    let target = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both paths are NUL-terminated and valid for the call.
    let renamed = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if renamed == 0 {
        // The temporary name no longer exists and need not be unlinked.
        let _published = file.into_parts().1.keep();
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    ) {
        // An empty TOML document is a valid empty placement. Create it in
        // one step on filesystems that lack a no-clobber rename, so a crash
        // still cannot leave the placement with two names.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map(drop)
    } else {
        Err(error)
    }
}

#[cfg(not(target_os = "linux"))]
fn publish_empty_placement(file: tempfile::NamedTempFile, path: &Path) -> std::io::Result<()> {
    file.persist_noclobber(path)
        .map(drop)
        .map_err(|error| error.error)
}

/// The placement that places nothing, which also opens every file a save
/// writes: what the file is and how to change it.
const EMPTY_PLACEMENT: &str = "\
# What stands around every call Swage makes to a model provider: wrappers
# that plugins provide, each a [[wrappers]] entry naming its plugin, its
# wrapper and the plugin revision placed. Conversations that run in a
# maker's installed program, such as Codex, pass none. Change the list in
# Swage, under Settings, Providers, or edit this file. Either takes effect
# when Swage restarts.
";

/// What [`open_regular_file`] opens a file for.
#[derive(Clone, Copy, PartialEq)]
enum Access {
    Read,
    /// Reading and writing.
    Write,
}

/// Why [`open_regular_file`] opened nothing, or what it opened was not read.
enum Unread {
    Absent,
    /// Something other than a regular file is at the path, named for the
    /// person who is to replace it.
    NotRegular(&'static str),
    Failed(std::io::Error),
}

/// Open the entry without following a link in its last part or waiting
/// on a pipe or device. The reader validates the opened descriptor.
fn open_regular_file(path: &Path, access: Access) -> Result<std::fs::File, Unread> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(access == Access::Write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let kind_at = || match std::fs::symlink_metadata(path) {
        Ok(metadata) => Some(entry_kind(metadata.file_type())),
        Err(_) => None,
    };
    match options.open(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(Unread::Absent),
        Err(error) => Err(match kind_at() {
            Some(kind) if kind != REGULAR => Unread::NotRegular(kind),
            _ => Unread::Failed(error),
        }),
    }
}

fn read_problem(path: &Path, error: Unread) -> ConfigProblem {
    let message = match error {
        Unread::Absent => "the provider call placement is missing".to_owned(),
        Unread::NotRegular(kind) => format!(
            "what stands around provider calls is read only from a regular file at this path, and this is {kind}; put the file itself in its place"
        ),
        Unread::Failed(error) => {
            format!("what stands around provider calls could not be read: {error}")
        }
    };
    placement_problem(path, message)
}

fn placement_problem(path: &Path, message: String) -> ConfigProblem {
    ConfigProblem {
        file_path: path.to_path_buf(),
        field_path: None,
        kind: ConfigProblemKind::SemanticError { message },
    }
}

const REGULAR: &str = "a regular file";

/// What the entry `metadata` describes is, where it is not a regular file
/// with one name.
fn unholdable(metadata: &std::fs::Metadata) -> Option<&'static str> {
    if !metadata.is_file() {
        return Some(entry_kind(metadata.file_type()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.nlink() > 1 {
            return Some("a file that has another name as well");
        }
    }
    None
}

fn entry_kind(file_type: std::fs::FileType) -> &'static str {
    if file_type.is_file() {
        return REGULAR;
    }
    if file_type.is_symlink() {
        return "a link";
    }
    if file_type.is_dir() {
        return "a directory";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if file_type.is_fifo() {
            return "a named pipe";
        }
        if file_type.is_socket() {
            return "a socket";
        }
        if file_type.is_block_device() || file_type.is_char_device() {
            return "a device";
        }
    }
    "not a regular file"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: Option<&str>) -> Result<ProviderCallPlacement, ConfigProblem> {
        let root = tempfile::tempdir().expect("temporary root");
        if let Some(text) = text {
            std::fs::write(ProviderCallPlacement::path(root.path()), text).expect("write file");
        }
        ProviderCallPlacement::load(root.path())
    }

    use save_steps::SaveStep;

    const BY_HAND: &str =
        "# typed by hand\n[[wrappers]]\nplugin = \"by-hand\"\nwrapper = \"w\"\nrevision = 7\n";

    fn placing(plugins: &[&str]) -> ProviderCallPlacement {
        ProviderCallPlacement {
            wrappers: plugins
                .iter()
                .map(|plugin| PlacedWrapper {
                    plugin: (*plugin).to_owned(),
                    wrapper: "w".to_owned(),
                    revision: 1,
                })
                .collect(),
        }
    }

    /// As an editor that writes the file itself does.
    fn edit_in_place(path: &Path) -> impl FnOnce() + Send + 'static {
        let path = path.to_path_buf();
        move || std::fs::write(&path, BY_HAND).unwrap()
    }

    /// As most editors do: the text goes to a new file, which takes the path.
    fn replace_by_rename(path: &Path) -> impl FnOnce() + Send + 'static {
        let path = path.to_path_buf();
        move || {
            let new = path.with_extension("toml.editor");
            std::fs::write(&new, BY_HAND).unwrap();
            std::fs::rename(&new, &path).unwrap();
        }
    }

    /// A data root whose file places `plugins`, the bytes a caller reads of
    /// it, and the file held open as it is before anything replaces it.
    fn root_placing(plugins: &[&str]) -> (tempfile::TempDir, PathBuf, Vec<u8>, std::fs::File) {
        let root = tempfile::tempdir().unwrap();
        placing(plugins).save(root.path()).unwrap();
        let path = ProviderCallPlacement::path(root.path());
        let expected = ProviderCallPlacement::read_bytes(root.path()).unwrap();
        let first = std::fs::File::open(&path).unwrap();
        (root, path, expected, first)
    }

    #[test]
    fn a_hand_edit_after_validation_survives_the_write() {
        let root = tempfile::tempdir().unwrap();
        let path = ProviderCallPlacement::path(root.path());
        std::fs::write(&path, "wrappers = []").unwrap();
        let expected = ProviderCallPlacement::read_bytes(root.path()).unwrap();
        std::fs::write(&path, "wrappers = [").unwrap();
        assert_eq!(
            ProviderCallPlacement::default()
                .save_if_unchanged(root.path(), &expected)
                .unwrap(),
            SaveOutcome::Changed
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "wrappers = [");
    }

    /// A file put at the path after the caller read it, as an editor's save
    /// puts one, is not written over either.
    #[test]
    fn a_file_put_at_the_path_after_validation_survives_the_write() {
        let (root, path, expected, mut first) = root_placing(&["a"]);
        replace_by_rename(&path)();
        assert_eq!(
            placing(&["from-settings"])
                .save_if_unchanged(root.path(), &expected)
                .unwrap(),
            SaveOutcome::Changed
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), BY_HAND);
        assert_eq!(contents(&mut first).unwrap(), expected);
    }

    /// An edit made once the save has compared the file, by either kind of
    /// editor, is found before anything is written: the edit is what the
    /// path holds, and the save does not call itself saved.
    #[test]
    fn an_edit_between_the_comparison_and_the_write_is_not_written_over() {
        for by_rename in [false, true] {
            let (root, path, expected, mut first) = root_placing(&["a"]);
            if by_rename {
                save_steps::at(root.path(), SaveStep::Compared, replace_by_rename(&path));
            } else {
                save_steps::at(root.path(), SaveStep::Compared, edit_in_place(&path));
            }
            let outcome = placing(&["from-settings"])
                .save_if_unchanged(root.path(), &expected)
                .unwrap();
            assert_eq!(outcome, SaveOutcome::Changed, "by rename: {by_rename}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), BY_HAND);
            if by_rename {
                // Nor did the save write into the file the editor replaced.
                assert_eq!(contents(&mut first).unwrap(), expected);
            }
        }
    }

    /// An editor that writes the file while the save's text is in it and
    /// not yet synced keeps its text whole, whether longer or shorter than what
    /// the save was writing.
    #[test]
    fn an_edit_in_place_while_the_save_writes_is_left_whole() {
        let lists: [(&[&str], &[&str]); 2] = [(&["a", "b", "c"], &[]), (&[], &["a", "b", "c"])];
        for (before, saving) in lists {
            let (root, path, expected, _first) = root_placing(before);
            save_steps::at(root.path(), SaveStep::Covered, edit_in_place(&path));
            let outcome = placing(saving)
                .save_if_unchanged(root.path(), &expected)
                .unwrap();
            assert_eq!(outcome, SaveOutcome::Overwritten);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), BY_HAND);
        }
    }

    #[test]
    fn an_edit_before_finishing_the_save_keeps_its_end() {
        let (root, path, expected, _) = root_placing(&["a"]);
        let edit = format!("{BY_HAND}# {}\n", "a long comment".repeat(100));
        let copy = edit.clone();
        let target = path.clone();
        save_steps::at(root.path(), SaveStep::Written, move || {
            std::fs::write(target, copy).unwrap()
        });
        let outcome = placing(&[])
            .save_if_unchanged(root.path(), &expected)
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), edit.len());
        assert_eq!(std::fs::read_to_string(path).unwrap(), edit);
        assert_eq!(outcome, SaveOutcome::Overwritten);
    }

    #[test]
    fn recovery_from_a_failed_sync_leaves_a_hand_edit_alone() {
        let (root, path, expected, _) = root_placing(&["a"]);
        let edit = edit_in_place(&path);
        save_steps::on_attempt(root.path(), SaveStep::Sync, move || {
            edit();
            Err(std::io::Error::other("sync failed"))
        });
        assert!(placing(&[]).save(root.path()).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), BY_HAND);
        assert_ne!(expected, BY_HAND.as_bytes());
    }

    /// An edit that lands once the save has written is what the path holds,
    /// and the save says its own list is not there. An editor may also have
    /// saved changes at a backup path. Neither file may be touched again.
    #[test]
    fn an_edit_after_the_write_is_not_reported_as_the_saved_list() {
        for by_rename in [false, true] {
            let (root, path, expected, _first) = root_placing(&["a"]);
            let backup = root.path().join("backup");
            if by_rename {
                let target = path.clone();
                let moved = backup.clone();
                save_steps::at(root.path(), SaveStep::Written, move || {
                    std::fs::rename(&target, &moved).unwrap();
                    std::fs::write(&moved, "wrappers = []").unwrap();
                    std::fs::write(target, BY_HAND).unwrap();
                });
            } else {
                save_steps::at(root.path(), SaveStep::Written, edit_in_place(&path));
            }
            let outcome = placing(&["from-settings"])
                .save_if_unchanged(root.path(), &expected)
                .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), BY_HAND);
            if by_rename {
                assert_eq!(outcome, SaveOutcome::Replaced);
                assert_eq!(std::fs::read_to_string(backup).unwrap(), "wrappers = []");
            } else {
                assert_eq!(outcome, SaveOutcome::Overwritten);
            }
        }
    }

    /// A program that holds the file's lock while it edits keeps a save out
    /// for as long as it holds it, and the save goes through afterwards.
    #[test]
    fn a_save_writes_nothing_while_another_program_holds_the_lock() {
        let (root, path, expected, first) = root_placing(&["a"]);
        first.lock().unwrap();
        let saving = placing(&["from-settings"]);
        assert_eq!(
            saving.save_if_unchanged(root.path(), &expected).unwrap(),
            SaveOutcome::Locked
        );
        assert_eq!(std::fs::read(&path).unwrap(), expected);

        first.unlock().unwrap();
        assert_eq!(
            saving.save_if_unchanged(root.path(), &expected).unwrap(),
            SaveOutcome::Saved
        );
        assert_eq!(ProviderCallPlacement::load(root.path()).unwrap(), saving);
    }

    #[test]
    fn an_absent_file_places_nothing_and_a_listed_wrapper_is_placed_in_order() {
        assert_eq!(load(None).expect("loads"), ProviderCallPlacement::default());
        let placement = load(Some(
            r#"
            [[wrappers]]
            plugin = "attested-calls"
            wrapper = "attested"
            revision = 2

            [[wrappers]]
            plugin = "sealed-calls"
            wrapper = "sealed"
            revision = 3
            "#,
        ))
        .expect("loads");
        assert_eq!(
            placement
                .wrappers
                .iter()
                .map(|placed| (
                    placed.plugin.as_str(),
                    placed.wrapper.as_str(),
                    placed.revision
                ))
                .collect::<Vec<_>>(),
            [
                ("attested-calls", "attested", 2),
                ("sealed-calls", "sealed", 3)
            ]
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_as_a_placement_is_a_problem_not_an_empty_one() {
        for text in [
            "wrappers = 3",
            "[[wrappers]]\nplugin = \"sealed-calls\"\nwrapper = \"sealed\"\n",
            "[[wrappers]]\nplugin = \"sealed-calls\"\nwrapper = \"sealed\"\nrevision = 1\nenabled = false\n",
        ] {
            let problem = load(Some(text)).expect_err("refused");
            assert!(
                problem.to_string().contains(PROVIDER_CALLS_FILE),
                "{problem}"
            );
        }
        let twice = "[[wrappers]]\nplugin = \"a\"\nwrapper = \"w\"\nrevision = 1\n";
        let problem = load(Some(&format!("{twice}{twice}"))).expect_err("refused");
        assert!(problem.to_string().contains("placed twice"), "{problem}");
    }

    /// Only a regular file is read: a link is refused rather than followed,
    /// and a directory or a named pipe is refused without being read, so
    /// neither blocks the start.
    #[cfg(unix)]
    #[test]
    fn only_a_regular_file_is_read_as_the_placement() {
        let root = tempfile::tempdir().expect("temporary root");
        let path = ProviderCallPlacement::path(root.path());
        let elsewhere = root.path().join("placed.toml");
        std::fs::write(&elsewhere, "wrappers = []\n").expect("write file");

        std::os::unix::fs::symlink(&elsewhere, &path).expect("link");
        let problem = ProviderCallPlacement::load(root.path()).expect_err("a link");
        assert!(problem.to_string().contains("this is a link"), "{problem}");
        let problem = ProviderCallPlacement::settle(root.path()).expect_err("a link");
        assert!(problem.to_string().contains("this is a link"), "{problem}");
        std::fs::remove_file(&path).expect("unlink");

        std::fs::create_dir(&path).expect("directory");
        let problem = ProviderCallPlacement::load(root.path()).expect_err("a directory");
        assert!(
            problem.to_string().contains("this is a directory"),
            "{problem}"
        );
        std::fs::remove_dir(&path).expect("remove directory");

        std::fs::hard_link(&elsewhere, &path).expect("second name");
        let problem = ProviderCallPlacement::load(root.path()).expect_err("a second name");
        assert!(problem.to_string().contains("another name"), "{problem}");
        let refused = ProviderCallPlacement::holdable(root.path()).expect_err("a second name");
        assert!(refused.contains("another name"), "{refused}");
        std::fs::remove_file(&path).expect("remove second name");
        let refused = ProviderCallPlacement::holdable(root.path()).expect_err("missing");
        assert!(refused.contains("is missing"), "{refused}");

        let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("path");
        // SAFETY: `fifo` is a valid NUL-terminated path for the call's span.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let problem = ProviderCallPlacement::load(root.path()).expect_err("a named pipe");
        assert!(
            problem.to_string().contains("this is a named pipe"),
            "{problem}"
        );
    }

    /// An absent file is written whole as one that places nothing; a file
    /// already there is read as it stands and left as it was.
    #[test]
    fn settling_writes_an_absent_placement_whole_and_leaves_one_that_exists() {
        let root = tempfile::tempdir().expect("temporary root");
        let path = ProviderCallPlacement::path(root.path());
        assert_eq!(
            ProviderCallPlacement::settle(root.path()).expect("settled"),
            ProviderCallPlacement::default()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EMPTY_PLACEMENT);
        assert_eq!(ProviderCallPlacement::holdable(root.path()), Ok(()));
        // Nothing but the file itself is left beside it.
        let entries: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, [std::ffi::OsString::from(PROVIDER_CALLS_FILE)]);

        let placed = "[[wrappers]]\nplugin = \"a\"\nwrapper = \"w\"\nrevision = 1\n";
        std::fs::write(&path, placed).unwrap();
        assert_eq!(
            ProviderCallPlacement::settle(root.path())
                .expect("settled")
                .wrappers
                .len(),
            1
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), placed);
    }

    /// A save writes over the file's own contents: whoever holds the file
    /// open reads what was saved, and no text the file held before is left.
    #[cfg(unix)]
    #[test]
    fn a_save_changes_the_file_in_place_and_reads_back_in_order() {
        use std::os::unix::fs::MetadataExt as _;
        let root = tempfile::tempdir().expect("temporary root");
        let path = ProviderCallPlacement::path(root.path());
        ProviderCallPlacement::settle(root.path()).expect("settled");
        let inode = std::fs::metadata(&path).unwrap().ino();
        let mut held = std::fs::File::open(&path).unwrap();
        let placed = |plugin: &str| PlacedWrapper {
            plugin: plugin.to_owned(),
            wrapper: "w".to_owned(),
            revision: 2,
        };
        let both = ProviderCallPlacement {
            wrappers: vec![placed("b"), placed("a")],
        };

        both.save(root.path()).expect("saved");
        assert_eq!(
            ProviderCallPlacement::read_open_file(&path, &mut held).expect("held file reads"),
            both
        );
        ProviderCallPlacement::default()
            .save(root.path())
            .expect("saved");
        let empty = std::fs::read(&path).unwrap();
        assert_eq!(
            ProviderCallPlacement::load(root.path()).unwrap(),
            ProviderCallPlacement::default()
        );
        assert_eq!(
            std::str::from_utf8(&empty).unwrap().trim_end(),
            EMPTY_PLACEMENT.trim_end()
        );
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);

        let twice = ProviderCallPlacement {
            wrappers: vec![placed("a"), placed("a")],
        };
        let problem = twice.save(root.path()).expect_err("placed twice");
        assert!(problem.to_string().contains("placed twice"), "{problem}");
        assert_eq!(std::fs::read(&path).unwrap(), empty);
    }

    /// A save makes a missing file, and never writes through a link.
    #[cfg(unix)]
    #[test]
    fn a_save_writes_only_a_regular_file_with_one_name() {
        let root = tempfile::tempdir().expect("temporary root");
        let path = ProviderCallPlacement::path(root.path());
        let placement = ProviderCallPlacement {
            wrappers: vec![PlacedWrapper {
                plugin: "a".to_owned(),
                wrapper: "w".to_owned(),
                revision: 1,
            }],
        };
        placement.save(root.path()).expect("made and saved");
        assert_eq!(
            ProviderCallPlacement::load(root.path()).expect("loads"),
            placement
        );

        let elsewhere = root.path().join("placed.toml");
        std::fs::rename(&path, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let before = std::fs::read_to_string(&elsewhere).unwrap();
        let problem = ProviderCallPlacement::default()
            .save(root.path())
            .expect_err("a link");
        assert!(problem.to_string().contains("this is a link"), "{problem}");
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), before);
    }

    /// A root the file cannot be written in is a problem, and no file is
    /// left at the path.
    #[cfg(unix)]
    #[test]
    fn a_placement_that_cannot_be_written_leaves_nothing_at_the_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("temporary root");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let settled = ProviderCallPlacement::settle(root.path());
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        if running_as_superuser() {
            // Permissions do not bind the superuser; nothing to show here.
            return;
        }
        let problem = settled.expect_err("unwritable root");
        assert!(
            problem.to_string().contains("could not be written"),
            "{problem}"
        );
        assert!(!ProviderCallPlacement::path(root.path()).exists());
    }

    #[cfg(unix)]
    fn running_as_superuser() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
}
