//! A plugin package on disk: the manifest and the script or process command
//! it names, read from a directory and copied into an install root by name
//! and revision.

mod identity;

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::manifest::{MANIFEST_FILE, ManifestError, PluginManifest, validate_plugin_name};

#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    #[error("{0}")]
    Manifest(#[from] ManifestError),
    #[error("plugin package {path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("plugin package {path} is not a directory")]
    NotADirectory { path: PathBuf },
    #[error("plugin package {path} names script {script}, which is not a file in the package")]
    MissingScript { path: PathBuf, script: String },
    #[error(
        "plugin package {path} names process command {command}, which is not a file in the package"
    )]
    MissingCommand { path: PathBuf, command: String },
    #[error("plugin install directory {path} already exists")]
    AlreadyInstalled { path: PathBuf },
    #[error(
        "plugin package {path} holds a symbolic link at {link}, which an install never follows"
    )]
    SymbolicLink { path: PathBuf, link: PathBuf },
}

/// A package read from a directory: its manifest and, for an isolate
/// plugin, its script source. A process plugin's command is a file under
/// `root`, checked here and run from the installed copy.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginPackage {
    pub root: PathBuf,
    pub manifest: PluginManifest,
    // Keep the bytes we disclosed, even if the directory changes during inspection.
    manifest_text: String,
    pub script: Option<String>,
}

impl PluginPackage {
    /// The process command's path under this package's root, for a process
    /// plugin.
    pub fn command_path(&self) -> Option<PathBuf> {
        self.manifest
            .process
            .as_ref()
            .map(|process| self.root.join(&process.command))
    }
}

/// Read the package at `root`: the manifest at [`MANIFEST_FILE`], validated,
/// and the script or process command it names.
pub fn read_package(root: &Path) -> Result<PluginPackage, PackageError> {
    read_package_until(root, &|| false)
}

fn check_stop(stopped: &dyn Fn() -> bool) -> io::Result<()> {
    if stopped() {
        // Read helpers automatically retry ErrorKind::Interrupted.
        Err(io::Error::other("Package inspection cancelled."))
    } else {
        Ok(())
    }
}

/// Bound the work between stop checks, even for a single large file.
struct PackageReader<'a> {
    file: std::fs::File,
    stopped: &'a dyn Fn() -> bool,
}

impl Read for PackageReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        check_stop(self.stopped)?;
        let count = buffer.len().min(64 * 1024);
        self.file.read(&mut buffer[..count])
    }
}

fn read_text(path: &Path, stopped: &dyn Fn() -> bool) -> Result<String, PackageError> {
    let io = |error: io::Error| PackageError::Io {
        path: path.to_owned(),
        message: error.to_string(),
    };
    check_stop(stopped).map_err(io)?;
    if !path.metadata().map_err(io)?.is_file() {
        return Err(io(io::Error::other("Expected a regular file.")));
    }
    let mut text = String::new();
    PackageReader {
        file: std::fs::File::open(path).map_err(io)?,
        stopped,
    }
    .read_to_string(&mut text)
    .map_err(io)?;
    Ok(text)
}

/// As [`read_package`], stopping between reads when the caller has gone.
pub fn read_package_until(
    root: &Path,
    stopped: &dyn Fn() -> bool,
) -> Result<PluginPackage, PackageError> {
    if !root.is_dir() {
        return Err(PackageError::NotADirectory {
            path: root.to_path_buf(),
        });
    }
    let manifest_text = read_text(&root.join(MANIFEST_FILE), stopped)?;
    let manifest = PluginManifest::parse(&manifest_text)?;
    let script = match &manifest.script {
        Some(script) => {
            let script_path = root.join(script);
            if !script_path.is_file() {
                return Err(PackageError::MissingScript {
                    path: root.to_path_buf(),
                    script: script.clone(),
                });
            }
            Some(read_text(&script_path, stopped)?)
        }
        None => None,
    };
    if let Some(process) = &manifest.process
        && !root.join(&process.command).is_file()
    {
        return Err(PackageError::MissingCommand {
            path: root.to_path_buf(),
            command: process.command.clone(),
        });
    }
    Ok(PluginPackage {
        root: root.to_path_buf(),
        manifest,
        manifest_text,
        script,
    })
}

/// Where a plugin's revision lives under the install root.
pub fn install_dir(plugins_root: &Path, name: &str, revision: u32) -> PathBuf {
    plugins_root.join(name).join(revision.to_string())
}

/// Copy a package to a fresh directory and read it back from its new root.
/// Claim the directory before copying so concurrent attempts cannot share it.
pub fn install_package(
    package: &PluginPackage,
    target: &Path,
) -> Result<PluginPackage, PackageError> {
    install_package_until(package, target, &|| false)
}

/// As [`install_package`], discarding the partial copy on cancellation.
pub fn install_package_until(
    package: &PluginPackage,
    target: &Path,
    stopped: &dyn Fn() -> bool,
) -> Result<PluginPackage, PackageError> {
    validate_plugin_name(&package.manifest.name)?;
    let io = |error: std::io::Error| PackageError::Io {
        path: target.to_path_buf(),
        message: error.to_string(),
    };
    check_stop(stopped).map_err(io)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    match std::fs::create_dir(target) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(PackageError::AlreadyInstalled {
                path: target.to_path_buf(),
            });
        }
        Err(error) => return Err(io(error)),
    }
    let result = copy_tree(&package.root, &package.root, target, stopped)
        .and_then(|()| read_package_until(target, stopped));
    if let Err(error) = &result
        && let Err(cleanup) = std::fs::remove_dir_all(target)
        && cleanup.kind() != std::io::ErrorKind::NotFound
    {
        return Err(PackageError::Io {
            path: target.to_path_buf(),
            message: format!("{error}; the partial copy could not be removed: {cleanup}"),
        });
    }
    result
}

fn copy_tree(
    package_root: &Path,
    from: &Path,
    to: &Path,
    stopped: &dyn Fn() -> bool,
) -> Result<(), PackageError> {
    let io = |path: &Path, error: std::io::Error| PackageError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    };
    for entry in std::fs::read_dir(from).map_err(|error| io(from, error))? {
        check_stop(stopped).map_err(|error| io(from, error))?;
        let entry = entry.map_err(|error| io(from, error))?;
        let source = entry.path();
        let kind = entry.file_type().map_err(|error| io(&source, error))?;
        let destination = to.join(entry.file_name());
        if kind.is_symlink() {
            return Err(PackageError::SymbolicLink {
                path: package_root.to_path_buf(),
                link: source,
            });
        }
        if kind.is_dir() {
            std::fs::create_dir(&destination).map_err(|error| io(&destination, error))?;
            copy_tree(package_root, &source, &destination, stopped)?;
        } else if kind.is_file() {
            copy_file(&source, &destination, stopped).map_err(|error| io(&source, error))?;
        } else {
            return Err(io(&source, io::Error::other("Expected a regular file.")));
        }
    }
    Ok(())
}

fn copy_file(source: &Path, destination: &Path, stopped: &dyn Fn() -> bool) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::File::open(source)?;
    let permissions = file.metadata()?.permissions();
    let mut target = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(destination)?;
    io::copy(&mut PackageReader { file, stopped }, &mut target)?;
    target.set_permissions(permissions)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
        name = "echo"
        version = "1.0.0"
        description = "Echoes its input."
        script = "src/plugin.js"
        [[provides.tools]]
        name = "echo"
        description = "Echo the text back."
        parameters = { type = "object" }
    "#;

    fn write_package(root: &Path) {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(MANIFEST_FILE), MANIFEST).unwrap();
        std::fs::write(
            root.join("src/plugin.js"),
            "swage.provide.tool('echo', (p) => p);",
        )
        .unwrap();
        std::fs::write(root.join("README.md"), "# echo").unwrap();
    }

    #[test]
    fn a_package_is_its_manifest_and_script() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path());
        let package = read_package(dir.path()).expect("reads");
        assert_eq!(package.manifest.name, "echo");
        assert!(
            package
                .script
                .as_deref()
                .unwrap()
                .contains("swage.provide.tool")
        );
        assert_eq!(package.command_path(), None);
    }

    #[test]
    fn a_process_package_names_a_command_that_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path());
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            MANIFEST.replace(
                r#"script = "src/plugin.js""#,
                "[process]\ncommand = \"src/server\"\n",
            ),
        )
        .unwrap();
        let error = read_package(dir.path()).expect_err("refused");
        assert!(
            matches!(&error, PackageError::MissingCommand { command, .. } if command == "src/server"),
            "{error}"
        );
        std::fs::write(dir.path().join("src/server"), "#!/bin/sh\n").unwrap();
        let package = read_package(dir.path()).expect("reads");
        assert_eq!(package.script, None);
        assert_eq!(package.command_path(), Some(dir.path().join("src/server")));
    }

    #[test]
    fn a_missing_script_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        write_package(dir.path());
        std::fs::remove_file(dir.path().join("src/plugin.js")).unwrap();
        let error = read_package(dir.path()).expect_err("refused");
        assert!(
            matches!(&error, PackageError::MissingScript { script, .. } if script == "src/plugin.js"),
            "{error}"
        );
    }

    #[test]
    fn an_install_copies_the_whole_package_under_name_and_revision_once() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_package(source.path());
        let package = read_package(source.path()).unwrap();
        let installed =
            install_package(&package, &install_dir(root.path(), "echo", 1)).expect("installs");
        assert_eq!(installed.root, root.path().join("echo").join("1"));
        assert!(installed.root.join("README.md").is_file());
        assert_eq!(installed.script, package.script);
        let error =
            install_package(&package, &install_dir(root.path(), "echo", 1)).expect_err("immutable");
        assert!(
            matches!(error, PackageError::AlreadyInstalled { .. }),
            "{error}"
        );
        install_package(&package, &install_dir(root.path(), "echo", 2)).expect("a new revision");
    }

    #[test]
    fn stop_interrupts_a_single_large_file_during_read_copy_and_comparison() {
        use std::cell::Cell;

        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_package(source.path());
        let script = source.path().join("src/plugin.js");
        std::fs::write(&script, vec![b' '; 4 * 1024 * 1024]).unwrap();
        let package = read_package(source.path()).unwrap();

        // Enough work for the small manifest and directory entries, but
        // never enough for the whole script. No dependence on disk speed.
        let remaining = Cell::new(32_u32);
        let stopped = || {
            remaining.set(remaining.get().saturating_sub(1));
            remaining.get() == 0
        };
        assert!(read_package_until(source.path(), &stopped).is_err());
        remaining.set(32);
        assert!(package.digest_until(&stopped).is_err());

        let target = install_dir(root.path(), "echo", 1);
        let copying = || {
            std::fs::metadata(target.join("src/plugin.js"))
                .is_ok_and(|file| file.len() > 0 && file.len() < 4 * 1024 * 1024)
        };
        assert!(install_package_until(&package, &target, &copying).is_err());
        assert!(!target.exists());
        let installed = install_package(&package, &target).unwrap();
        assert_eq!(installed.digest().unwrap(), package.digest().unwrap());
    }

    #[test]
    fn a_copied_package_that_fails_read_back_is_removed() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_package(source.path());
        let package = read_package(source.path()).unwrap();
        std::fs::remove_file(source.path().join("src/plugin.js")).unwrap();

        let target = install_dir(root.path(), "echo", 1);
        let error = install_package(&package, &target).expect_err("refused");
        assert!(
            matches!(error, PackageError::MissingScript { .. }),
            "{error}"
        );
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_in_the_package_is_never_followed() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_package(source.path());
        std::os::unix::fs::symlink("/etc/hostname", source.path().join("hostname")).unwrap();
        let package = read_package(source.path()).unwrap();
        let error =
            install_package(&package, &install_dir(root.path(), "echo", 1)).expect_err("refused");
        assert!(
            matches!(error, PackageError::SymbolicLink { .. }),
            "{error}"
        );
        assert!(
            !install_dir(root.path(), &package.manifest.name, 1).exists(),
            "a refused copy must not keep the revision directory"
        );
    }
}
