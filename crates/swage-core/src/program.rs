//! Which programs this machine can run.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Whether `path` is a file this process may run. One without permission to,
/// or on a disk mounted without programs, is not.
pub fn is_program(path: &Path) -> bool {
    let Ok(named) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `named` is a string that ends in a nul and outlives the call.
    path.is_file()
        && unsafe { libc::faccessat(libc::AT_FDCWD, named.as_ptr(), libc::X_OK, libc::AT_EACCESS) }
            == 0
}

/// The program that running `named` starts: the one at that path, or for a
/// name alone the first on `PATH` that can be run.
pub fn find_program(named: impl AsRef<Path>) -> Option<PathBuf> {
    let named = named.as_ref();
    if named.as_os_str().as_bytes().contains(&b'/') {
        return is_program(named).then(|| named.to_owned());
    }
    find_program_on(&std::env::var_os("PATH")?, named)
}

/// The first program called `name` in the folders of `path`, as `PATH` lists
/// them, that can be run.
pub fn find_program_on(path: &OsStr, name: impl AsRef<Path>) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|folder| folder.join(&name))
        .find(|program| is_program(program))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_program_that_may_not_be_run_does_not_hide_one_that_may() {
        let root = std::env::temp_dir().join(format!("programs-{}", uuid::Uuid::new_v4()));
        let folder = |name: &str| root.join(name);
        for name in ["a-folder", "kept-from-running", "runs"] {
            std::fs::create_dir_all(folder(name)).unwrap();
        }
        std::fs::create_dir(folder("a-folder").join("tool")).unwrap();
        for (name, mode) in [("kept-from-running", 0o644), ("runs", 0o755)] {
            let file = folder(name).join("tool");
            std::fs::write(&file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let found = |names: &[&str]| {
            let path = std::env::join_paths(names.iter().map(|name| folder(name))).unwrap();
            find_program_on(&path, "tool")
        };
        let runs = folder("runs").join("tool");
        assert_eq!(
            found(&["a-folder", "kept-from-running", "runs"]),
            Some(runs.clone())
        );
        assert_eq!(found(&["a-folder", "kept-from-running"]), None);
        assert_eq!(find_program(&runs), Some(runs));
        assert_eq!(find_program(folder("kept-from-running").join("tool")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
