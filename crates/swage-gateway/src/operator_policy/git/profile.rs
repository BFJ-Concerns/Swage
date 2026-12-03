//! Snapshots the protected operator settings for one placement.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use swage_protocol::sandbox::git::{WorkerGitConfig, WorkerSigningConfig};
use tokio::process::Command;
use uuid::Uuid;

use super::super::{
    OperatorPolicyStore,
    host_program::{HostProgram, named_slot},
};
use super::run_command;
use crate::git_signer::{OpenPgpKey, SigningConfig, SigningKey};

const MAX_PROFILE_BYTES: u64 = 64 * 1024;

/// The worker sees only the author identity and the public signing selector.
pub(crate) struct GitProfile {
    source: Vec<u8>,
    pub(crate) worker: WorkerGitConfig,
    pub(super) signing: Option<SigningConfig>,
}

impl OperatorPolicyStore {
    pub(crate) async fn git_profile(&self, workspace: &Path) -> io::Result<GitProfile> {
        let git = self.path.join("git");
        let selector = workspace
            .to_str()
            .ok_or_else(|| io::Error::other("invalid Git workspace path"))?;
        let specific = git
            .join("workspaces")
            .join(named_slot(selector))
            .with_extension("conf");
        let mut settings = Vec::new();
        let mut bytes_left = MAX_PROFILE_BYTES;
        for path in [git.join("system.conf"), git.join("config"), specific] {
            self.read_profile(&path, workspace, 0, &mut bytes_left, &mut settings)
                .await?;
        }
        let source = flatten_profile(&settings)?;
        let get = |name| {
            settings
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let flag = |name| -> io::Result<bool> {
            let Some(value) = get(name) else {
                return Ok(false);
            };
            match value.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => Ok(true),
                "false" | "no" | "off" | "0" | "" => Ok(false),
                _ => Err(io::Error::other("invalid Git signing default")),
            }
        };
        let sign_commits = flag("commit.gpgsign")?;
        let sign_tags = flag("tag.gpgsign")?;
        let key = get("user.signingkey");
        let signing = if key.is_some() || sign_commits || sign_tags {
            let format = get("gpg.format").unwrap_or("openpgp");
            let material = match (format, key) {
                ("ssh", Some(key)) => {
                    self.ssh_signing_config(key, sign_commits, sign_tags)
                        .material
                }
                ("openpgp", Some(key)) if !key.is_empty() && !key.contains(['\n', '\r', '\0']) => {
                    Ok(SigningKey::Openpgp(OpenPgpKey {
                        key: key.into(),
                        program: "gpg".into(),
                    }))
                }
                _ => Err("the protected Git profile has no usable signing key".into()),
            };
            if !matches!(format, "openpgp" | "ssh") {
                return Err(io::Error::other(
                    "unsupported Git signing format in the protected profile",
                ));
            }
            Some(SigningConfig {
                format: format.into(),
                material,
                commit_gpgsign: sign_commits,
                tag_gpgsign: sign_tags,
            })
        } else {
            None
        };
        let worker = WorkerGitConfig {
            author_name: get("user.name").map(str::to_owned),
            author_email: get("user.email").map(str::to_owned),
            signing: signing.as_ref().map(|signing| WorkerSigningConfig {
                format: signing.format.clone(),
                key: Some(match &signing.material {
                    Ok(SigningKey::Openpgp(key)) => key.key.clone(),
                    Ok(SigningKey::Ssh(key)) => format!("key::{}", key.public_key),
                    Err(_) if signing.format == "ssh" => "key::unavailable".into(),
                    Err(_) => "unavailable".into(),
                }),
                sign_commits,
                sign_tags,
            }),
        };
        Ok(GitProfile {
            source,
            worker,
            signing,
        })
    }

    fn read_profile<'a>(
        &'a self,
        path: &'a Path,
        workspace: &'a Path,
        depth: usize,
        bytes_left: &'a mut u64,
        entries: &'a mut Vec<(String, String)>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if depth > 8 {
                return Err(io::Error::other("operator Git include depth exceeded"));
            }
            let Some(source) = self.read_git_config(path)? else {
                return if depth == 0 {
                    Ok(())
                } else {
                    Err(io::Error::other("operator Git include is missing"))
                };
            };
            *bytes_left = bytes_left
                .checked_sub(source.len() as u64)
                .ok_or_else(|| io::Error::other("operator Git configuration is too large"))?;
            let git = self.path.join("git");
            let mut command = self.host_command(HostProgram::Git)?;
            command
                .current_dir(git.join("empty"))
                .args(["config", "--file", "-", "--no-includes", "--null", "--list"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let (success, output) = run_command(command, &source, MAX_PROFILE_BYTES).await?;
            if !success {
                return Err(io::Error::other("invalid operator Git profile"));
            }
            let output = std::str::from_utf8(&output).map_err(io::Error::other)?;
            let parent = path
                .parent()
                .ok_or_else(|| io::Error::other("invalid operator Git file path"))?;
            for entry in output.split_terminator('\0') {
                let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
                let include = if key == "include.path" {
                    true
                } else if let Some(condition) = key
                    .strip_prefix("includeif.")
                    .and_then(|key| key.strip_suffix(".path"))
                {
                    matches_gitdir(
                        condition,
                        &workspace.join(".git"),
                        parent,
                        &git.join("home"),
                    )?
                } else {
                    entries.push((key.to_owned(), value.to_owned()));
                    continue;
                };
                if include {
                    let target = if let Some(relative) = value.strip_prefix("~/") {
                        git.join("home").join(relative)
                    } else {
                        parent.join(value)
                    };
                    let resolved = target.canonicalize()?;
                    if !resolved.starts_with(&git) || resolved != target {
                        return Err(io::Error::other(
                            "operator Git include is outside protected storage",
                        ));
                    }
                    self.read_profile(&resolved, workspace, depth + 1, bytes_left, entries)
                        .await?;
                }
            }
            Ok(())
        })
    }

    fn read_git_config(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != self.directory.metadata()?.uid()
            || metadata.nlink() != 1
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::other(
                "the Git profile must be a private regular file",
            ));
        }
        let mut data = Vec::new();
        file.take(MAX_PROFILE_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_PROFILE_BYTES {
            return Err(io::Error::other("the Git profile exceeds its byte limit"));
        }
        Ok(Some(data))
    }

    fn ssh_signing_config(&self, key: &str, commits: bool, tags: bool) -> SigningConfig {
        let home = self.path.join("git/home");
        let path = home.join(key.strip_prefix("~/").unwrap_or(key));
        let safe_path = |entry: &Path| {
            entry.starts_with(&home) && entry.canonicalize().ok().as_deref() == Some(entry)
        };
        let public = path.with_file_name(format!(
            "{}.pub",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        let selection = if key.starts_with("key::") {
            Some(key)
        } else if safe_path(&path) && (!public.exists() || safe_path(&public)) {
            path.to_str()
        } else {
            None
        };
        let mut signing =
            SigningConfig::from_signing_key(selection.unwrap_or("key::unavailable"), commits, tags);
        if selection.is_none() {
            signing.material = Err("the SSH key must belong to the protected Git home".into());
        }
        signing
    }

    pub(super) fn publish_git_profile(
        &self,
        lease: Uuid,
        profile: &GitProfile,
    ) -> io::Result<ProfileDirectory> {
        let directory = self.path.join("git/placements").join(lease.to_string());
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let directory = ProfileDirectory(directory);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(directory.0.join("config"))?
            .write_all(&profile.source)?;
        Ok(directory)
    }

    pub(super) fn git_signer_command(&self, program: &str) -> io::Result<Command> {
        let role = match program {
            "ssh-keygen" => HostProgram::SshKeygen,
            "gpg" => HostProgram::Gpg,
            _ => return Err(io::Error::other("unknown protected Git signer")),
        };
        let mut command = self.host_command(role)?;
        let git = self.path.join("git");
        command
            .current_dir(git.join("empty"))
            .env("HOME", git.join("home"))
            .env("GNUPGHOME", git.join("home/.gnupg"));
        if program == "gpg" {
            command.args(["--no-autostart", "--no-tty"]);
        } else {
            let socket = git.join("home/ssh-agent.sock");
            if let Ok(metadata) = fs::symlink_metadata(&socket) {
                if !metadata.file_type().is_socket()
                    || metadata.uid() != self.directory.metadata()?.uid()
                {
                    return Err(io::Error::other(
                        "the protected SSH agent has an invalid socket",
                    ));
                }
                command.env("SSH_AUTH_SOCK", socket);
            }
        }
        Ok(command)
    }
}

fn matches_gitdir(condition: &str, gitdir: &Path, parent: &Path, home: &Path) -> io::Result<bool> {
    let (pattern, sensitive) = if let Some(pattern) = condition.strip_prefix("gitdir:") {
        (pattern, true)
    } else if let Some(pattern) = condition.strip_prefix("gitdir/i:") {
        (pattern, false)
    } else {
        return Err(io::Error::other(
            "protected Git config requires a directory-based include",
        ));
    };
    let mut pattern = if let Some(relative) = pattern.strip_prefix("~/") {
        home.join(relative).to_string_lossy().into_owned()
    } else if let Some(relative) = pattern.strip_prefix("./") {
        parent.join(relative).to_string_lossy().into_owned()
    } else if pattern.starts_with('/') {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    };
    if pattern.ends_with('/') {
        pattern.push_str("**");
    }
    let pattern = glob::Pattern::new(&pattern).map_err(io::Error::other)?;
    Ok(pattern.matches_path_with(
        gitdir,
        glob::MatchOptions {
            case_sensitive: sensitive,
            require_literal_separator: true,
            require_literal_leading_dot: false,
        },
    ))
}

fn flatten_profile(entries: &[(String, String)]) -> io::Result<Vec<u8>> {
    fn quoted(value: &str) -> String {
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
            .replace('\u{8}', "\\b")
    }
    let mut profile = String::new();
    for (name, value) in entries {
        let (section, rest) = name
            .split_once('.')
            .ok_or_else(|| io::Error::other("invalid Git setting"))?;
        if let Some((subsection, key)) = rest.rsplit_once('.') {
            if subsection.contains(['\n', '\r', '\0']) {
                return Err(io::Error::other("invalid Git configuration subsection"));
            }
            profile.push_str(&format!(
                "[{section} \"{}\"]\n  {key} = \"{}\"\n",
                quoted(subsection),
                quoted(value)
            ));
        } else {
            profile.push_str(&format!("[{section}]\n  {rest} = \"{}\"\n", quoted(value)));
        }
    }
    Ok(profile.into_bytes())
}

pub(super) struct ProfileDirectory(pub(super) PathBuf);

impl Drop for ProfileDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            tracing::warn!(%error, "could not clear the closed Git lease profile");
        }
    }
}
