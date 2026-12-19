//! Test fixtures for the sandbox crate and its dependants.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Write `contents` to `path` as an executable a test can run at once.
///
/// The file is written by a short-lived shell, so this process never holds
/// it open for writing. A file written here directly would be: a test
/// running alongside that forks a child in that moment hands the child the
/// writable descriptor until the child execs, and running the file then
/// fails with `Text file busy`.
pub fn write_executable(path: &Path, contents: &str) {
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$0""#])
        .arg(path)
        .arg(contents)
        .status()
        .expect("run the shell that writes a test executable");
    assert!(
        status.success(),
        "writing the test executable {} failed: {status}",
        path.display()
    );
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make the test script executable");
}
