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
    /// refused as [`Self::load`] refuses it. Where the write fails part-way,
    /// what the file held is written back.
    pub fn save(&self, root: &Path) -> Result<(), ConfigProblem> {
        self.write(root, None).map(|_| ())
    }

    /// Return false without writing if the open file has changed since the
    /// gateway checked it, including an edit made outside the gateway lock.
    pub fn save_if_unchanged(&self, root: &Path, expected: &[u8]) -> Result<bool, ConfigProblem> {
        self.write(root, Some(expected))
    }

    fn write(&self, root: &Path, expected: Option<&[u8]>) -> Result<bool, ConfigProblem> {
        use std::io::{Seek as _, Write as _};

        let path = Self::path(root);
        self.check_each_placed_once()
            .map_err(|message| placement_problem(&path, message))?;
        let text = self.to_file_text();
        let mut file = match open_regular_file(&path, Access::Write) {
            Err(Unread::Absent)
                if expected.is_some_and(|bytes| bytes != EMPTY_PLACEMENT.as_bytes()) =>
            {
                return Ok(false);
            }
            Err(Unread::Absent) => {
                Self::settle(root)?;
                open_regular_file(&path, Access::Write)
            }
            opened => opened,
        }
        .map_err(|error| read_problem(&path, error))?;
        let unwritten = |error: std::io::Error| {
            placement_problem(
                &path,
                format!("what stands around provider calls could not be written: {error}"),
            )
        };
        let held = Self::read_checked(&path, &mut file)?;
        if expected.is_some_and(|expected| expected != held) {
            return Ok(false);
        }
        let mut write_over = |contents: &[u8], length: usize| -> std::io::Result<()> {
            file.rewind()?;
            file.write_all(contents)?;
            file.sync_all()?;
            file.set_len(length as u64)?;
            file.sync_all()
        };
        // Blank lines cover what is left of a longer old text, which a stop
        // before the file is cut to its new length would otherwise leave
        // after the new.
        let mut contents = text.clone().into_bytes();
        contents.resize(contents.len().max(held.len()), b'\n');
        write_over(&contents, text.len()).map_err(|error| {
            match write_over(&held, held.len()) {
                Ok(()) => unwritten(error),
                Err(lost) => placement_problem(
                    &path,
                    format!(
                        "what stands around provider calls could not be written ({error}), nor what the file held put back ({lost}); check the file before Swage is restarted"
                    ),
                ),
            }
        })?;
        Ok(true)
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

    #[test]
    fn a_hand_edit_after_validation_survives_the_write() {
        let root = tempfile::tempdir().unwrap();
        let path = ProviderCallPlacement::path(root.path());
        std::fs::write(&path, "wrappers = []").unwrap();
        let expected = ProviderCallPlacement::read_bytes(root.path()).unwrap();
        std::fs::write(&path, "wrappers = [").unwrap();
        assert!(
            !ProviderCallPlacement::default()
                .save_if_unchanged(root.path(), &expected)
                .unwrap()
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "wrappers = [");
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
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EMPTY_PLACEMENT);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);

        let twice = ProviderCallPlacement {
            wrappers: vec![placed("a"), placed("a")],
        };
        let problem = twice.save(root.path()).expect_err("placed twice");
        assert!(problem.to_string().contains("placed twice"), "{problem}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EMPTY_PLACEMENT);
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
