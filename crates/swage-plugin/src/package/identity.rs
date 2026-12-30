//! The files an install will carry, including helpers a process may load.
//! Bind names, kinds, file permissions and contents, independent of traversal
//! order, timestamps and the directory the package is copied into.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::{MANIFEST_FILE, PluginPackage, check_stop};
use sha2::{Digest, Sha384};

impl PluginPackage {
    /// SHA-384 of the whole package. Include the manifest bytes that
    /// supplied the declarations and the isolate source that would run.
    pub fn digest(&self) -> io::Result<String> {
        self.digest_until(&|| false)
    }

    /// The same digest, with a cancellation point between chunks of each file.
    pub fn digest_until(&self, stopped: &dyn Fn() -> bool) -> io::Result<String> {
        let mut hash = Sha384::new();
        visit(self, Path::new(""), &mut hash, stopped)?;
        Ok(hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }
}

fn visit(
    package: &PluginPackage,
    relative: &Path,
    hash: &mut Sha384,
    stopped: &dyn Fn() -> bool,
) -> io::Result<()> {
    // Order by filename as before, without an uninterruptible sort at the end.
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(package.root.join(relative))? {
        check_stop(stopped)?;
        let entry = entry?;
        entries.insert(entry.file_name(), entry);
    }
    for (file_name, entry) in entries {
        check_stop(stopped)?;
        let path = relative.join(file_name);
        let name = path.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            hash.update(b"d");
            visit(package, &path, hash, stopped)?;
        } else if kind.is_file() {
            hash.update(b"f");
            hash.update(entry.metadata()?.permissions().mode().to_be_bytes());
            let mut contents = Sha384::new();
            if path == Path::new(MANIFEST_FILE) {
                hash_file(package.manifest_text.as_bytes(), &mut contents, stopped)?;
            } else if package.manifest.script.as_deref().map(Path::new) == Some(path.as_path())
                && let Some(script) = &package.script
            {
                hash_file(script.as_bytes(), &mut contents, stopped)?;
            } else {
                hash_file(fs::File::open(entry.path())?, &mut contents, stopped)?;
            }
            hash.update(contents.finalize());
        } else {
            return Err(io::Error::other(
                "A plugin package can contain only files and directories.",
            ));
        }
    }
    Ok(())
}

fn hash_file(mut file: impl Read, hash: &mut Sha384, stopped: &dyn Fn() -> bool) -> io::Result<()> {
    let mut buffer = [0; 16384];
    loop {
        check_stop(stopped)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        hash.update(&buffer[..count]);
    }
}
