//! Hash the entire bundle, including imported helpers and file modes.
//! At execution, write precisely the bytes hashed into a private directory.
//! Walking from open directories keeps a replaced link out of the copy.
//!
//! A remembered answer for a skill is kept against this digest and covers
//! the bundle only while the digest is the same, so the digest protects the
//! answer and is SHA-384.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha384};

/// The lowercase hex SHA-384 of the bundle at `directory`, a directory
/// beneath `root`; with `copy`, the bundle's bytes are also written there.
pub(super) fn digest(root: &Path, directory: &Path, copy: Option<&Path>) -> io::Result<String> {
    take::<Sha384>(root, directory, copy)
}

/// The bundle's digest under `D`. Carrying a store a release made takes the
/// release's digest with its own algorithm to tell whether the bundle is
/// still the one its remembered answers were given for.
pub(crate) fn take<D: Digest>(
    root: &Path,
    directory: &Path,
    copy: Option<&Path>,
) -> io::Result<String> {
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
        hash: D::new(),
        // Larger trees retain ordinary tool review. A question cannot
        // cause an unbounded copy of the host's files.
        remaining: 64 * 1024 * 1024,
        entries: 4096,
    };
    bundle.visit(&dir, Path::new(""), copy, 0)?;
    Ok(bundle
        .hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn fd_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn invalid() -> io::Error {
    io::Error::other("Cannot take a bounded snapshot of this skill")
}

struct Bundle<D> {
    hash: D,
    remaining: u64,
    entries: usize,
}

impl<D: Digest> Bundle<D> {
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
            self.hash.update((bytes.len() as u64).to_le_bytes());
            self.hash.update(bytes);
            self.hash.update(metadata.mode().to_le_bytes());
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
                self.hash.update(metadata.len().to_le_bytes());
                self.hash.update(&contents);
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
