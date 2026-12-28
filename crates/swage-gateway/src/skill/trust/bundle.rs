//! Hash the entire bundle, including imported helpers and file modes.
//! At execution, write precisely the bytes hashed into a private directory.
//! Walking from open directories keeps a replaced link out of the copy.
//!
//! A question about a skill names the version it was asked about by this
//! digest, and what runs once it is allowed is checked against it, so the
//! digest protects the answer and is SHA-384.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256, Sha384};

/// The lowercase hex SHA-384 of the bundle at `directory`, a directory
/// beneath `root`; with `copy`, the bundle's bytes are also written there.
pub(super) fn digest(root: &Path, directory: &Path, copy: Option<&Path>) -> io::Result<String> {
    let mut hash = Sha384::new();
    walk(root, directory, copy, &mut |bytes| hash.update(bytes))?;
    Ok(hex(&hash.finalize()))
}

/// The bundle's SHA-256, as a release took it, and its SHA-384, both of
/// the same bytes read in one walk. Carrying a store a release made tells
/// by the first whether the bundle is still the one its remembered answers
/// were given for, and keeps the second in its place.
pub(super) fn release_and_current(root: &Path, directory: &Path) -> io::Result<(String, String)> {
    let mut release = Sha256::new();
    let mut current = Sha384::new();
    walk(root, directory, None, &mut |bytes| {
        release.update(bytes);
        current.update(bytes);
    })?;
    Ok((hex(&release.finalize()), hex(&current.finalize())))
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn walk(
    root: &Path,
    directory: &Path,
    copy: Option<&Path>,
    feed: &mut dyn FnMut(&[u8]),
) -> io::Result<()> {
    let mut dir = File::open(root)?;
    for component in directory
        .strip_prefix(root)
        .map_err(|_| invalid())?
        .components()
    {
        let Component::Normal(part) = component else {
            return Err(invalid());
        };
        dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(fd_path(&dir).join(part))?;
    }
    let mut bundle = Bundle {
        feed,
        // Larger trees retain ordinary tool review. A question cannot
        // cause an unbounded copy of the host's files.
        remaining: 64 * 1024 * 1024,
        entries: 4096,
    };
    bundle.visit(&dir, Path::new(""), copy, 0)
}

fn fd_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

/// What no bundle can be: a tree too large or too deep, a link, a file
/// with another name, or anything but a file or directory. A bundle that
/// is one is not one a skill's answer can cover, however often it is read.
#[derive(Debug)]
struct NotABundle;

impl std::fmt::Display for NotABundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cannot take a bounded snapshot of this skill")
    }
}

impl std::error::Error for NotABundle {}

fn invalid() -> io::Error {
    io::Error::other(NotABundle)
}

/// Whether `error` says the tree is no bundle, as against a read that
/// failed and may succeed when tried again.
pub(super) fn is_not_a_bundle(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<NotABundle>())
}

struct Bundle<'a> {
    feed: &'a mut dyn FnMut(&[u8]),
    remaining: u64,
    entries: usize,
}

impl Bundle<'_> {
    fn visit(
        &mut self,
        dir: &File,
        relative: &Path,
        copy: Option<&Path>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 32 {
            return Err(invalid());
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(fd_path(dir))? {
            self.entries = self.entries.checked_sub(1).ok_or_else(invalid)?;
            let entry = entry?;
            let kind = entry.file_type()?;
            if !kind.is_file() && !kind.is_dir() {
                return Err(invalid());
            }
            names.push(entry.file_name());
        }
        names.sort();
        for name in names {
            let path = relative.join(&name);
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(fd_path(dir).join(name))?;
            let metadata = file.metadata()?;
            let bytes = path.as_os_str().as_encoded_bytes();
            (self.feed)(&(bytes.len() as u64).to_le_bytes());
            (self.feed)(bytes);
            (self.feed)(&metadata.mode().to_le_bytes());
            if metadata.is_dir() {
                if let Some(target) = copy {
                    fs::create_dir(target.join(&path))?;
                }
                self.visit(&file, &path, copy, depth + 1)?;
            } else if metadata.is_file() && metadata.nlink() == 1 {
                self.remaining = self
                    .remaining
                    .checked_sub(metadata.len())
                    .ok_or_else(invalid)?;
                let mut contents = Vec::new();
                file.take(metadata.len() + 1).read_to_end(&mut contents)?;
                if contents.len() as u64 != metadata.len() {
                    return Err(invalid());
                }
                (self.feed)(&metadata.len().to_le_bytes());
                (self.feed)(&contents);
                if let Some(target) = copy {
                    let output = target.join(&path);
                    fs::write(&output, contents)?;
                    fs::set_permissions(output, Permissions::from_mode(metadata.mode() & 0o777))?;
                }
            } else {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
