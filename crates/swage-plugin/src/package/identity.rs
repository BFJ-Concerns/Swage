//! The files an install will carry, including helpers a process may load.
//! Bind names, kinds, file permissions and contents, independent of traversal
//! order, timestamps and the directory the package is copied into.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::{MANIFEST_FILE, PluginPackage};
use sha2::{Digest, Sha384};

impl PluginPackage {
    /// SHA-384 of the whole package. Include the manifest bytes that
    /// supplied the declarations and the isolate source that would run.
    pub fn digest(&self) -> io::Result<String> {
        let mut hash = Sha384::new();
        visit(self, Path::new(""), &mut hash)?;
        Ok(hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect())
    }
}

fn visit(package: &PluginPackage, relative: &Path, hash: &mut Sha384) -> io::Result<()> {
    let mut entries = fs::read_dir(package.root.join(relative))?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = relative.join(entry.file_name());
        let name = path.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            hash.update(b"d");
            visit(package, &path, hash)?;
        } else if kind.is_file() {
            hash.update(b"f");
            hash.update(entry.metadata()?.permissions().mode().to_be_bytes());
            let mut contents = Sha384::new();
            if path == Path::new(MANIFEST_FILE) {
                contents.update(package.manifest_text.as_bytes());
            } else if package.manifest.script.as_deref().map(Path::new) == Some(path.as_path())
                && let Some(script) = &package.script
            {
                contents.update(script.as_bytes());
            } else {
                hash_file(fs::File::open(entry.path())?, &mut contents)?;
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

fn hash_file(mut file: fs::File, hash: &mut Sha384) -> io::Result<()> {
    let mut buffer = [0; 16384];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        hash.update(&buffer[..count]);
    }
}
