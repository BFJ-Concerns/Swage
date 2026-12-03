//! Repository Git runs under a tool lease assembled from the recorded grant.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::settings::SandboxNetwork;
use swage_protocol::sandbox::placement::{PlacementGrant, PlacementRequest, PlacementWorker};
use swage_protocol::sandbox::worker::WorkerSettings;
use swage_sandbox::launcher::PlacementClient;
use uuid::Uuid;

use super::ProvisionedWorktree;
use crate::operator_policy::OperatorPolicy;
use crate::turn::ResolvedWorkerDirectory;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorktreeBinding {
    pub(crate) owner: Uuid,
    pub(crate) seq: u64,
    pub(crate) topic: Uuid,
    pub(crate) grant: Uuid,
    pub(crate) root: PathBuf,
    pub(crate) repo: PathBuf,
    pub(crate) directory: PathBuf,
    pub(crate) base_commit: Option<String>,
}

impl WorktreeBinding {
    pub(crate) fn path(&self) -> PathBuf {
        self.directory.join("checkout")
    }
}

pub(super) struct LeasedGit {
    client: PlacementClient,
    pub(super) policy: Arc<OperatorPolicy>,
    provision: tokio::sync::Mutex<()>,
}

impl LeasedGit {
    pub(super) fn new(client: PlacementClient, policy: Arc<OperatorPolicy>) -> Self {
        Self {
            client,
            policy,
            provision: tokio::sync::Mutex::new(()),
        }
    }

    pub(super) async fn provision(
        &self,
        directory: PathBuf,
        owner: Uuid,
        seq: u64,
        topic: Uuid,
        repo: &ResolvedWorkerDirectory,
    ) -> Result<ProvisionedWorktree, String> {
        let grant = repo
            .workspace_grant
            .filter(|_| repo.can_write && repo.path.starts_with(&repo.authority_path))
            .ok_or_else(|| {
                "worktree provisioning requires a writable repository grant".to_owned()
            })?;
        let _guard = self.provision.lock().await;
        let binding = self
            .policy
            .database
            .bind_worktree(WorktreeBinding {
                owner,
                seq,
                topic,
                grant,
                root: repo.authority_path.clone(),
                repo: repo.path.clone(),
                directory,
                base_commit: None,
            })
            .map_err(|error| error.to_string())?;
        self.ensure_checkout(binding).await
    }

    pub(super) async fn restore(
        &self,
        owner: Uuid,
        seq: u64,
        repo: &Path,
        path: &Path,
        base_commit: Option<&str>,
    ) -> Result<ProvisionedWorktree, String> {
        let _guard = self.provision.lock().await;
        let binding = self.binding(owner, seq)?;
        if binding.repo != repo
            || binding.path() != path
            || binding.base_commit.as_deref() != base_commit
            || binding.base_commit.is_none()
        {
            return Err("recorded worktree differs from its protected binding".into());
        }
        self.ensure_checkout(binding).await
    }

    pub(super) fn binding(&self, owner: Uuid, seq: u64) -> Result<WorktreeBinding, String> {
        self.policy
            .database
            .worktree(owner, seq)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "no protected worktree binding for this owner".into())
    }

    async fn ensure_checkout(
        &self,
        mut binding: WorktreeBinding,
    ) -> Result<ProvisionedWorktree, String> {
        self.require(&binding)?;
        let directory = binding.directory.clone();
        tokio::task::spawn_blocking(move || {
            let root = std::fs::File::open("/")?;
            let relative = directory.strip_prefix("/").map_err(std::io::Error::other)?;
            crate::tool::workspace::create_relative_directories(&root, relative)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        let path = binding.path();
        if !path.join(".git").is_file() {
            let destination = path.to_str().ok_or("worktree path is not UTF-8")?;
            let base = binding.base_commit.as_deref().unwrap_or("HEAD");
            self.git(
                &binding,
                &binding.repo,
                &["worktree", "add", "--quiet", "--detach", destination, base],
            )
            .await?;
        }
        if binding.base_commit.is_none() {
            let commit = self.git(&binding, &path, &["rev-parse", "HEAD"]).await?;
            if !matches!(commit.len(), 40 | 64)
                || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err("Git did not return a worktree base commit".into());
            }
            binding.base_commit = Some(commit);
            self.policy
                .database
                .record_worktree_base(&binding)
                .map_err(|error| error.to_string())?;
        }
        Ok(ProvisionedWorktree {
            owner_id: binding.owner,
            seq: binding.seq,
            repo: binding.repo.clone(),
            path,
            base_commit: binding
                .base_commit
                .ok_or("missing protected worktree base")?,
        })
    }

    pub(super) async fn remove(&self, binding: &WorktreeBinding) -> Result<(), String> {
        let path = binding.path();
        self.git(
            binding,
            &binding.repo,
            &[
                "worktree",
                "remove",
                "--force",
                path.to_str().ok_or("worktree path is not UTF-8")?,
            ],
        )
        .await?;
        self.policy
            .database
            .forget_worktree(binding.owner, binding.seq)
            .map_err(|error| error.to_string())?;
        let _ = tokio::fs::remove_dir(&binding.directory).await;
        Ok(())
    }

    fn require(&self, binding: &WorktreeBinding) -> Result<(), String> {
        self.policy
            .database
            .with_writable_workspace_grant(binding.topic, binding.grant, &binding.root, || Ok(()))
            .map_err(|error| error.to_string())
    }

    async fn revoked(&self, binding: &WorktreeBinding) {
        while self.require(binding).is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(super) async fn git(
        &self,
        binding: &WorktreeBinding,
        cwd: &Path,
        args: &[&str],
    ) -> Result<String, String> {
        self.require(binding)?;
        let request = PlacementRequest {
            worker: PlacementWorker::Tool,
            working_directory: binding.repo.clone(),
            network: SandboxNetwork::None,
            git: None,
            settings: WorkerSettings {
                shell_timeout_secs: 60,
                max_output_bytes: 256 * 1024,
                tool_output_directory: None,
            },
            grants: vec![
                PlacementGrant {
                    path: binding.repo.clone(),
                    access: LocationAccess::Write,
                },
                PlacementGrant {
                    path: binding.directory.clone(),
                    access: LocationAccess::Write,
                },
            ],
        };
        // Only gateway-selected operations use this path. The repository
        // still controls its hooks and config, so Git starts inside the view.
        let args = std::iter::once(cwd.to_str().ok_or("Git directory is not UTF-8")?)
            .chain(args.iter().copied())
            .map(shell_word)
            .collect::<Vec<_>>()
            .join(" ");
        let ipc = swage_sandbox::SandboxConfig::builder()
            .working_directory("/work")
            .tool_call_timeout(Duration::from_secs(70))
            .build()
            .map_err(|error| error.to_string())?;
        tokio::select! {
            biased;
            () = self.revoked(binding) => Err("the worktree grant was revoked".into()),
            result = async {
                let mut worker = self.client.acquire_tool(&request, &ipc, None, None).await
                    .map_err(|error| error.to_string())?;
                let output = worker.execute("shell", serde_json::json!({
                    "command": format!("exec /usr/bin/git -C {args} 2>/dev/null"),
                })).await.map_err(|error| error.to_string())?;
                let _ = worker.shutdown().await;
                if output.error.is_some() || output.output["success"] != true
                    || output.output["truncated"] == true {
                    return Err("repository Git did not complete inside the worktree placement".into());
                }
                self.require(binding)?;
                Ok(output.output["output"].as_str().unwrap_or_default().trim().to_owned())
            } => result,
        }
    }
}

fn shell_word(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}
