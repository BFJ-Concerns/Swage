//! Gateway-owned lifecycle for runtime-provisioned worker git worktrees.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::{process::Command, sync::Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// The folder of the data root that holds one folder of worktrees for each
/// owner.
pub(crate) const WORKTREES_DIR: &str = "worker-worktrees";

#[derive(Debug, Clone)]
pub struct WorktreeConfig {
    pub root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedWorktree {
    pub owner_id: Uuid,
    pub seq: u64,
    pub repo: PathBuf,
    pub path: PathBuf,
    pub base_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCompletion {
    pub base_commit: String,
    pub tip_commit: String,
    pub changed: bool,
    pub removed: bool,
}

#[derive(Debug, Default)]
pub struct WorktreeRecoveryClaims {
    pub replayable_owner_ids: HashSet<Uuid>,
    pub retained_paths: HashSet<PathBuf>,
}

/// Names the placements a run's terminal account points a reader at. The
/// marker sits in the owner's directory beside the worker directories, never
/// inside one, so a worker's own git worktree stays clean.
const RETAINED_PLACEMENTS_MARKER: &str = ".retained-placements";

pub struct WorktreeHost {
    config: WorktreeConfig,
    inner: Mutex<HashMap<(Uuid, u64), ProvisionedWorktree>>,
    retained: Mutex<HashMap<PathBuf, HashSet<Uuid>>>,
}

/// One caller's contribution to a run's retained-placement marker.
///
/// Several generations can briefly claim the same run while a parked-state
/// transition races. Withdrawing one claim must therefore remove only that
/// claimant's interest, leaving the marker and in-memory retention in place
/// for whichever generation actually ended the run.
pub struct RetainedPlacementClaim {
    claimant_id: Uuid,
    paths: Vec<PathBuf>,
}

impl WorktreeHost {
    pub fn new(config: WorktreeConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(HashMap::new()),
            retained: Mutex::new(HashMap::new()),
        }
    }

    /// Keep the placements a run's terminal account names.
    ///
    /// A run that ended without returning offers its unfinished work through
    /// the directory each worker ran in, so that directory has to outlive
    /// both this gateway's shutdown and the next one's reclaim sweep. The
    /// claim is durable — a marker beside the worker directories — because
    /// the process that wrote the account is rarely the process a reader
    /// comes back to.
    pub async fn retain(&self, owner_id: Uuid, paths: &[String]) -> Option<RetainedPlacementClaim> {
        if paths.is_empty() {
            return None;
        }
        let paths = paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        let claimant_id = Uuid::new_v4();
        let mut retained = self.retained.lock().await;
        let mut claims = HashMap::<PathBuf, HashSet<PathBuf>>::new();
        for path in &paths {
            let owner_root = self.owner_root_for(owner_id, path);
            if path.starts_with(&owner_root) {
                claims.entry(owner_root).or_default().insert(path.clone());
            }
        }
        for (owner_root, claimed) in claims {
            if !owner_root.is_dir() {
                continue;
            }
            let marker = owner_root.join(RETAINED_PLACEMENTS_MARKER);
            for path in read_retained_placements(&marker).await {
                retained.entry(path).or_default().insert(Uuid::nil());
            }
            for path in claimed {
                retained.entry(path).or_default().insert(claimant_id);
            }
            write_retained_placements(
                &marker,
                retained.keys().filter(|path| path.starts_with(&owner_root)),
            )
            .await;
        }
        Some(RetainedPlacementClaim { claimant_id, paths })
    }

    /// Withdraw one proposed claim without disturbing a winning generation's
    /// claim for the same placements.
    pub async fn withdraw(&self, owner_id: Uuid, claim: RetainedPlacementClaim) {
        let mut retained = self.retained.lock().await;
        let mut owner_roots = HashSet::new();
        for path in claim.paths {
            let owner_root = self.owner_root_for(owner_id, &path);
            owner_roots.insert(owner_root);
            if let Some(claimants) = retained.get_mut(&path) {
                claimants.remove(&claim.claimant_id);
                if claimants.is_empty() {
                    retained.remove(&path);
                }
            }
        }
        for owner_root in owner_roots {
            let marker = owner_root.join(RETAINED_PLACEMENTS_MARKER);
            write_retained_placements(
                &marker,
                retained.keys().filter(|path| path.starts_with(&owner_root)),
            )
            .await;
        }
    }

    /// Withdraw every durable placement claim for an owner whose run returned.
    pub async fn release(&self, owner_id: Uuid) {
        let owner_root = self.config.root.join(owner_id.to_string());
        let marker = owner_root.join(RETAINED_PLACEMENTS_MARKER);
        let claimed = read_retained_placements(&marker).await;
        self.retained
            .lock()
            .await
            .retain(|path, _| !claimed.contains(path));
        match tokio::fs::remove_file(&marker).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                path = %marker.display(),
                %error,
                "could not release the run's retained placement claims"
            ),
        }
    }

    fn owner_root_for(&self, owner_id: Uuid, path: &Path) -> PathBuf {
        path.strip_prefix(&self.config.root)
            .ok()
            .and_then(|relative| relative.components().next())
            .map(|owner| self.config.root.join(owner.as_os_str()))
            .unwrap_or_else(|| self.config.root.join(owner_id.to_string()))
    }

    pub async fn provision(
        &self,
        owner_id: Uuid,
        seq: u64,
        repo: &Path,
    ) -> Result<ProvisionedWorktree, String> {
        self.provision_until(owner_id, seq, repo, &CancellationToken::new())
            .await
    }

    pub async fn provision_until(
        &self,
        owner_id: Uuid,
        seq: u64,
        repo: &Path,
        cancellation: &CancellationToken,
    ) -> Result<ProvisionedWorktree, String> {
        self.provision_placement(owner_id, seq, repo, false, cancellation)
            .await
    }

    /// Only an unfinished placement intent permits retrying an unmarked
    /// checkout. A worker cannot have started in it.
    pub(crate) async fn provision_placement(
        &self,
        owner_id: Uuid,
        seq: u64,
        repo: &Path,
        retry: bool,
        cancellation: &CancellationToken,
    ) -> Result<ProvisionedWorktree, String> {
        let path = self
            .config
            .root
            .join(owner_id.to_string())
            .join(format!("worker-{seq}"));
        self.provision_at(owner_id, seq, repo, path, None, retry, cancellation)
            .await
    }

    pub async fn restore(
        &self,
        owner_id: Uuid,
        seq: u64,
        repo: &Path,
        path: &Path,
        base_commit: Option<String>,
        cancellation: &CancellationToken,
    ) -> Result<ProvisionedWorktree, String> {
        self.provision_at(
            owner_id,
            seq,
            repo,
            path.to_path_buf(),
            base_commit,
            false,
            cancellation,
        )
        .await
    }

    async fn provision_at(
        &self,
        owner_id: Uuid,
        seq: u64,
        repo: &Path,
        path: PathBuf,
        restored_base_commit: Option<String>,
        retry: bool,
        cancellation: &CancellationToken,
    ) -> Result<ProvisionedWorktree, String> {
        if cancellation.is_cancelled() {
            return Err("WorkflowCancelledError".into());
        }
        let key = (owner_id, seq);
        if let Some(existing) = self.inner.lock().await.get(&key) {
            return Ok(existing.clone());
        }
        let repo = tokio::fs::canonicalize(repo).await.map_err(|error| {
            format!(
                "cannot resolve placement repository {}: {error}",
                repo.display()
            )
        })?;
        tokio::fs::create_dir_all(path.parent().expect("worktree path has a parent"))
            .await
            .map_err(|error| format!("cannot create worktree root: {error}"))?;
        let base_commit = checkout(&repo, &path, restored_base_commit, retry, cancellation).await?;
        let worktree = ProvisionedWorktree {
            owner_id,
            seq,
            repo,
            path,
            base_commit,
        };
        self.inner.lock().await.insert(key, worktree.clone());
        Ok(worktree)
    }

    pub async fn list_owner(&self, owner_id: Uuid) -> Vec<ProvisionedWorktree> {
        self.inner
            .lock()
            .await
            .values()
            .filter(|item| item.owner_id == owner_id)
            .cloned()
            .collect()
    }

    pub async fn finish(&self, owner_id: Uuid, seq: u64) -> Result<WorktreeCompletion, String> {
        let resource = self
            .inner
            .lock()
            .await
            .get(&(owner_id, seq))
            .cloned()
            .ok_or_else(|| format!("managed worktree {owner_id}/{seq} is not registered"))?;
        let status = git_stdout(
            &resource.path,
            ["status", "--porcelain=v1", "--untracked-files=all"],
        )
        .await?;
        let tip_commit = git_stdout(&resource.path, ["rev-parse", "HEAD"]).await?;
        let changed = !status.trim().is_empty() || tip_commit != resource.base_commit;
        if changed {
            self.inner.lock().await.remove(&(owner_id, seq));
            return Ok(WorktreeCompletion {
                base_commit: resource.base_commit,
                tip_commit,
                changed: true,
                removed: false,
            });
        }
        remove_worktree(&resource.repo, &resource.path).await?;
        self.inner.lock().await.remove(&(owner_id, seq));
        let _ = tokio::fs::remove_dir(self.config.root.join(owner_id.to_string())).await;
        Ok(WorktreeCompletion {
            base_commit: resource.base_commit,
            tip_commit,
            changed: false,
            removed: true,
        })
    }

    /// Reclaim worktrees left behind by a gateway that did not shut down.
    ///
    /// Replayable owners retain every checkout needed by the wake loop. Exact
    /// finalised paths retain changed worker results for later integration.
    pub async fn recover(&self, claims: &WorktreeRecoveryClaims) -> Result<usize, String> {
        self.recover_with_git(claims, Path::new("git")).await
    }

    async fn recover_with_git(
        &self,
        claims: &WorktreeRecoveryClaims,
        git: &Path,
    ) -> Result<usize, String> {
        let mut owners = match tokio::fs::read_dir(&self.config.root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => {
                tracing::warn!(path = %self.config.root.display(), %error, "cannot enumerate managed worktree root; leaving it untouched");
                return Ok(0);
            }
        };
        let mut recovered = 0;
        loop {
            let owner = match owners.next_entry().await {
                Ok(Some(owner)) => owner,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(path = %self.config.root.display(), %error, "cannot enumerate managed worktree root; leaving its remaining entries untouched");
                    break;
                }
            };
            let Ok(owner_type) = owner.file_type().await else {
                tracing::warn!(path = %owner.path().display(), "cannot inspect managed worktree owner; leaving it untouched");
                continue;
            };
            let Ok(owner_id) = Uuid::parse_str(&owner.file_name().to_string_lossy()) else {
                continue;
            };
            if !owner_type.is_dir() || claims.replayable_owner_ids.contains(&owner_id) {
                continue;
            }
            let owner_path = owner.path();
            // A placement a terminal account claimed outlives the gateway
            // that wrote the account: the claim is read back here so this
            // process both leaves it alone and honours it in its own cleanup.
            let retained =
                read_retained_placements(&owner_path.join(RETAINED_PLACEMENTS_MARKER)).await;
            self.retained.lock().await.extend(
                retained
                    .iter()
                    .cloned()
                    .map(|path| (path, HashSet::from([Uuid::nil()]))),
            );
            let mut retained_paths = claims.retained_paths.clone();
            retained_paths.extend(retained);
            let mut workers = match tokio::fs::read_dir(&owner_path).await {
                Ok(workers) => workers,
                Err(error) => {
                    tracing::warn!(path = %owner_path.display(), %error, "cannot inspect managed worktree owner; leaving it untouched");
                    continue;
                }
            };
            loop {
                let worker = match workers.next_entry().await {
                    Ok(Some(worker)) => worker,
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(path = %owner_path.display(), %error, "cannot enumerate managed worktree owner; leaving its remaining entries untouched");
                        break;
                    }
                };
                let worker_name = worker.file_name();
                let Some(sequence) = worker_name
                    .to_str()
                    .and_then(|name| name.strip_prefix("worker-"))
                else {
                    continue;
                };
                let Ok(worker_type) = worker.file_type().await else {
                    tracing::warn!(path = %worker.path().display(), "cannot inspect managed worktree candidate; leaving it untouched");
                    continue;
                };
                if sequence.parse::<u64>().is_err() || !worker_type.is_dir() {
                    continue;
                }
                let path = worker.path();
                if !path.join(".git").is_file() {
                    continue;
                }
                let canonical_path = match tokio::fs::canonicalize(&path).await {
                    Ok(path) => path,
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "cannot resolve managed worktree candidate; leaving it untouched");
                        continue;
                    }
                };
                if retained_paths.contains(&path) || retained_paths.contains(&canonical_path) {
                    continue;
                }
                let listed = match host_git(git)
                    .args([
                        "-C",
                        &path.to_string_lossy(),
                        "worktree",
                        "list",
                        "--porcelain",
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .await
                {
                    Ok(listed) => listed,
                    Err(error) => {
                        tracing::warn!(path = %path.display(), %error, "cannot inspect managed worktree candidate; leaving it untouched");
                        continue;
                    }
                };
                if !listed.status.success() {
                    tracing::warn!(path = %path.display(), error = %String::from_utf8_lossy(&listed.stderr).trim(), "cannot inspect managed worktree candidate; leaving it untouched");
                    continue;
                }
                let registered = String::from_utf8_lossy(&listed.stdout).lines().any(|line| {
                    line.strip_prefix("worktree ")
                        .is_some_and(|listed_path| Path::new(listed_path) == canonical_path)
                });
                if !registered {
                    continue;
                }
                if let Err(error) = remove_worktree(&path, &path).await {
                    tracing::warn!(path = %path.display(), %error, "worktree recovery failed; leaving candidate untouched");
                    continue;
                }
                recovered += 1;
            }
            let _ = tokio::fs::remove_dir(owner_path).await;
        }
        Ok(recovered)
    }

    /// Reclaim an owner's worktrees, except the placements a terminal account
    /// has claimed. A claimed placement keeps its entry in the map as well as
    /// its directory on disk: it is still a worktree this host provisioned,
    /// and the account names it for a reader who has not read it yet.
    pub async fn cleanup_owner(&self, owner_id: Uuid) {
        let retained = self.retained.lock().await.clone();
        let resources = {
            let mut inner = self.inner.lock().await;
            let keys = inner
                .iter()
                .filter(|((id, _), worktree)| {
                    *id == owner_id && !retained.contains_key(&worktree.path)
                })
                .map(|(key, _)| *key)
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| inner.remove(&key))
                .collect::<Vec<_>>()
        };
        for resource in resources {
            let _ = remove_worktree(&resource.repo, &resource.path).await;
        }
        let _ = tokio::fs::remove_dir(self.config.root.join(owner_id.to_string())).await;
    }

    /// A workflow interrupted by shutdown still reads as running until
    /// the next startup. Its journal can restore the checkout's base commit,
    /// but only the checkout itself has the worker's uncommitted edits.
    pub async fn shutdown(&self, storage: &dyn swage_storage::WorkflowStore) {
        let owner_ids = self
            .inner
            .lock()
            .await
            .values()
            .map(|item| item.owner_id)
            .collect::<std::collections::HashSet<_>>();
        for owner_id in owner_ids {
            match storage.get_workflow_run(owner_id).await {
                Ok(Some(run)) if !crate::tool::workflow_run_status::never_goes_on(&run) => {}
                Ok(_) => self.cleanup_owner(owner_id).await,
                Err(error) => {
                    tracing::warn!(%owner_id, %error, "could not check worktree ownership at shutdown; leaving it for startup recovery");
                }
            }
        }
    }
}

/// The placements claimed in one owner's marker, or none where no claim has
/// been written — an owner with nothing to keep reads the same as an owner
/// whose marker cannot be read, and both leave the ordinary sweep in charge.
async fn read_retained_placements(marker: &Path) -> HashSet<PathBuf> {
    match tokio::fs::read_to_string(marker).await {
        Ok(claimed) => claimed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
        Err(error) => {
            tracing::warn!(path = %marker.display(), %error, "cannot read retained placement claims");
            HashSet::new()
        }
    }
}

async fn write_retained_placements<'a>(marker: &Path, paths: impl Iterator<Item = &'a PathBuf>) {
    let mut lines = paths
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    lines.sort();
    let result = if lines.is_empty() {
        tokio::fs::remove_file(marker).await
    } else {
        tokio::fs::write(marker, lines.join("\n") + "\n").await
    };
    match result {
        Ok(()) => {}
        Err(error) if lines.is_empty() && error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            path = %marker.display(),
            %error,
            "could not update the run's retained placement claims on disk"
        ),
    }
}

/// The operator's git, run on the host on a session's worktrees, in the
/// constructed environment with the operator's session: the repository's
/// hooks it may run see none of the gateway's own variables.
fn host_git(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    swage_sandbox::construct_environment(&mut command, swage_sandbox::CommandPlacement::Host);
    command
}

async fn git_stdout<const N: usize>(repo: &Path, args: [&str; N]) -> Result<String, String> {
    let output = host_git("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("failed to inspect worktree {}: {error}", repo.display()))?;
    if !output.status.success() {
        return Err(format!(
            "git inspection failed in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn checkout(
    repo: &Path,
    path: &Path,
    restored_base_commit: Option<String>,
    retry: bool,
    cancellation: &CancellationToken,
) -> Result<String, String> {
    // Git registers the directory before it has populated it. Only a
    // checkout that has never been handed to a worker can carry this
    // marker. A dropped future or a crash leaves it for the next try.
    let adding = path.with_extension("adding");
    let interrupted = adding.try_exists().map_err(|error| error.to_string())?;
    // An unfinished placement intent also identifies a checkout from
    // before these markers existed. Only Git may remove that worktree,
    // and only if it belongs to the authorised repository.
    if !interrupted && path.join(".git").is_file() {
        if !retry {
            let tip = git_stdout(path, ["rev-parse", "HEAD"]).await?;
            return Ok(restored_base_commit.unwrap_or(tip));
        }
        remove_checkout(repo, path, true).await?;
    }
    let target = restored_base_commit.as_deref().unwrap_or("HEAD");
    if interrupted {
        // Git cannot remove an interrupted checkout whose .git file
        // is only partly written. The marker predates this directory.
        match tokio::fs::remove_dir_all(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot clear unfinished checkout: {error}")),
        }
    } else {
        if path.try_exists().map_err(|error| error.to_string())? {
            return Err(format!(
                "checkout path {} is already in use",
                path.display()
            ));
        }
        tokio::fs::File::create_new(&adding)
            .await
            .map_err(|error| format!("cannot mark checkout in progress: {error}"))?;
    }
    let added = add_worktree(repo, path, target, retry || interrupted, cancellation).await;
    let result = if cancellation.is_cancelled() {
        Err("WorkflowCancelledError".into())
    } else {
        added
    };
    if result.is_err()
        && path.join(".git").is_file()
        && let Err(error) = remove_checkout(repo, path, true).await
    {
        tracing::warn!(path = %path.display(), %error, "could not undo an unfinished checkout");
    }
    // Keep the marker if there is still a partial directory to clear.
    if result.is_ok() || !path.try_exists().map_err(|error| error.to_string())? {
        tokio::fs::remove_file(&adding)
            .await
            .map_err(|error| format!("cannot finish checkout: {error}"))?;
    }
    result
}

/// The leader stays unreaped while the checkout is in flight, so its
/// process group still names just Git and its hooks if the future is dropped.
struct Checkout(tokio::process::Child);

impl Checkout {
    fn stop(&mut self) {
        if let Some(group) = self.0.id().and_then(|id| libc::pid_t::try_from(id).ok()) {
            // Safety: Git leads its own group and still owns this id.
            if unsafe { libc::killpg(group, libc::SIGKILL) } != 0 {
                tracing::warn!(error = %std::io::Error::last_os_error(), "could not stop checkout group");
                if let Err(error) = self.0.start_kill() {
                    tracing::warn!(%error, "could not stop git");
                }
            }
        }
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Keep git and its checkout hooks in one group. Drain stderr before
/// reaping the leader so its process id still names this group at Stop.
async fn add_worktree(
    repo: &Path,
    path: &Path,
    target: &str,
    interrupted: bool,
    cancellation: &CancellationToken,
) -> Result<String, String> {
    use tokio::io::AsyncReadExt;

    if cancellation.is_cancelled() {
        return Err("WorkflowCancelledError".into());
    }
    let mut command = host_git("git");
    command
        .arg("-C")
        .arg(repo)
        .args(["worktree", "add", "--detach"]);
    if interrupted {
        // The missing worktree can still be registered and locked by Git.
        command.args(["--force", "--force"]);
    }
    let mut git = Checkout(
        command
            .arg(path)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("failed to start git worktree provisioning: {error}"))?,
    );
    let mut pipe = git.0.stderr.take().expect("git stderr is piped");
    let mut errors = Vec::new();
    let status = tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            git.stop();
            git.0.wait().await.map_err(|error| error.to_string())?;
            return Err("WorkflowCancelledError".into());
        }
        result = async {
            pipe.read_to_end(&mut errors).await?;
            git.0.wait().await
        } => result.map_err(|error| format!("failed to wait for git worktree provisioning: {error}"))?,
    };
    if !status.success() {
        return Err(format!(
            "git worktree provisioning failed: {}",
            String::from_utf8_lossy(&errors).trim()
        ));
    }
    git_stdout(path, ["rev-parse", "HEAD"]).await
}

async fn remove_worktree(repo: &Path, path: &Path) -> Result<(), String> {
    remove_checkout(repo, path, false).await
}

async fn remove_checkout(repo: &Path, path: &Path, interrupted: bool) -> Result<(), String> {
    let mut command = host_git("git");
    command
        .arg("-C")
        .arg(repo)
        .args(["worktree", "remove", "--force"]);
    if interrupted {
        // Git locks a checkout during add. Only the attempt we just
        // stopped can have left this new directory locked.
        command.arg("--force");
    }
    let removed = command
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| {
            format!(
                "failed to start worktree removal for {}: {error}",
                path.display()
            )
        })?;
    if removed.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git worktree removal failed: {}",
            String::from_utf8_lossy(&removed.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-commit git repository for worktrees to be cut from.
    async fn seed_repo(repo: &Path) {
        tokio::fs::create_dir(repo).await.unwrap();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.invalid"][..],
            &["config", "user.name", "Test"][..],
        ] {
            assert!(git(repo, args).await);
        }
        tokio::fs::write(repo.join("seed"), "seed").await.unwrap();
        assert!(git(repo, &["add", "seed"]).await);
        assert!(git(repo, &["commit", "-m", "seed"]).await);
    }

    #[tokio::test]
    async fn a_dropped_checkout_is_retried_before_a_worker_can_use_it() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        seed_repo(&repo).await;
        let hook = repo.join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        // Leave a checkout with a valid HEAD but no seed, just as Git can
        // between registering the worktree and finishing its files.
        std::fs::write(&hook, "#!/bin/sh\nrm seed\ntouch partial\nexec sleep 90\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = WorktreeConfig {
            root: temp.path().join("workers"),
        };
        let id = Uuid::new_v4();
        let path = config.root.join(id.to_string()).join("worker-0");
        {
            let host = WorktreeHost::new(config.clone());
            tokio::select! {
                result = host.provision(id, 0, &repo) => panic!("checkout ended early: {result:?}"),
                found = crate::test_support::observe_until(async || path.join("partial").exists().then_some(())) => found.expect("Git reached checkout"),
            }
        }
        std::fs::remove_file(hook).unwrap();
        let restarted = WorktreeHost::new(config);
        let ready = restarted.provision(id, 0, &repo).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(ready.path.join("seed")).unwrap(),
            "seed"
        );
        assert!(!ready.path.join("partial").exists());
    }

    #[tokio::test]
    async fn finalises_changed_and_unchanged_worktrees_differently() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        seed_repo(&repo).await;
    }

    async fn git(repo: &Path, args: &[&str]) -> bool {
        host_git("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .await
            .unwrap()
            .success()
    }

    #[tokio::test]
    async fn provisions_isolated_siblings_and_lists_then_removes_them() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        seed_repo(&repo).await;
        let config = WorktreeConfig {
            root: temp.path().join("worktrees"),
        };
        let host = WorktreeHost::new(config.clone());
        let owner_id = Uuid::new_v4();
        let first = host.provision(owner_id, 0, &repo).await.unwrap();
        let second = host.provision(owner_id, 1, &repo).await.unwrap();
        tokio::fs::write(first.path.join("first-only"), "one")
            .await
            .unwrap();
        tokio::fs::write(second.path.join("second-only"), "two")
            .await
            .unwrap();
        assert!(!second.path.join("first-only").exists());
        assert!(!first.path.join("second-only").exists());
        tokio::fs::remove_file(second.path.join("second-only"))
            .await
            .unwrap();
        assert_eq!(host.list_owner(owner_id).await.len(), 2);
        let resumed_host = WorktreeHost::new(config);
        let resumed = resumed_host.provision(owner_id, 0, &repo).await.unwrap();
        assert_eq!(resumed.path, first.path, "resume must reuse the owned path");
        let listed = host_git("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&listed.stdout)
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            3,
            "resume must not provision a duplicate beside the main tree and two workers"
        );
        let changed = host.finish(owner_id, 0).await.unwrap();
        let removed = host.finish(owner_id, 1).await.unwrap();
        assert_eq!(changed.base_commit, first.base_commit);
        assert_eq!(changed.tip_commit, first.base_commit);
        assert!(changed.changed && !changed.removed);
        assert!(!removed.changed && removed.removed);
        assert!(first.path.exists(), "changed worktree remains for merging");
        assert!(!second.path.exists(), "unchanged worktree is removed");
        resumed_host
            .shutdown(&crate::test_support::MockStorage::new())
            .await;
        host.cleanup_owner(owner_id).await;
        assert!(!first.path.exists() && !second.path.exists());
        assert!(
            !temp
                .path()
                .join("worktrees")
                .join(owner_id.to_string())
                .exists()
        );
    }

    #[tokio::test]
    async fn restart_recovers_registered_worktrees_for_retained_terminal_owners() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        seed_repo(&repo).await;
        let config = WorktreeConfig {
            root: temp.path().join("worktrees"),
        };
        let failed_owner = Uuid::new_v4();
        let cancelled_owner = Uuid::new_v4();
        let failed_path;
        let cancelled_path;
        {
            let host = WorktreeHost::new(config.clone());
            failed_path = host.provision(failed_owner, 0, &repo).await.unwrap().path;
            cancelled_path = host
                .provision(cancelled_owner, 0, &repo)
                .await
                .unwrap()
                .path;
            assert!(failed_path.exists() && cancelled_path.exists());
            // Dropping without shutdown models an unclean gateway exit.
        }
        let unrelated = config.root.join("not-a-managed-owner");
        tokio::fs::create_dir_all(&unrelated).await.unwrap();
        tokio::fs::write(unrelated.join("keep"), "keep")
            .await
            .unwrap();
        let uninspectable = config
            .root
            .join(Uuid::new_v4().to_string())
            .join("worker-0");
        tokio::fs::create_dir_all(&uninspectable).await.unwrap();
        tokio::fs::write(uninspectable.join(".git"), "gitdir: /missing")
            .await
            .unwrap();

        let recovered = WorktreeHost::new(config.clone())
            .recover(&WorktreeRecoveryClaims::default())
            .await
            .unwrap();

        assert_eq!(recovered, 2);
        assert!(!failed_path.exists() && !cancelled_path.exists());
        assert!(unrelated.join("keep").exists());
        assert!(
            uninspectable.exists(),
            "an uninspectable candidate must not block recovery or be removed"
        );
        let listed = host_git("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&listed.stdout)
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            1,
            "recovery must remove registrations as well as directories"
        );
    }

    #[tokio::test]
    async fn returned_owner_releases_a_claim_recovered_from_disk() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        seed_repo(&repo).await;
        let config = WorktreeConfig {
            root: temp.path().join("worktrees"),
        };
        let owner = Uuid::new_v4();
        let path;
        {
            let host = WorktreeHost::new(config.clone());
            path = host.provision(owner, 0, &repo).await.unwrap();
            host.retain(owner, &[path.path.to_string_lossy().into_owned()])
                .await;
        }

        let restarted = WorktreeHost::new(config.clone());
        restarted
            .recover(&WorktreeRecoveryClaims::default())
            .await
            .expect("recover retained placement");
        assert!(path.path.exists(), "the durable claim survives recovery");
        restarted
            .restore(
                owner,
                0,
                &repo,
                &path.path,
                Some(path.base_commit.clone()),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        restarted.release(owner).await;
        restarted.cleanup_owner(owner).await;
        assert!(
            !path.path.exists(),
            "a returned owner no longer retains its placement"
        );
        assert!(
            !config
                .root
                .join(owner.to_string())
                .join(RETAINED_PLACEMENTS_MARKER)
                .exists(),
            "releasing a returned owner removes the durable claim"
        );
    }

    #[tokio::test]
    async fn claimed_placements_outlive_shutdown_and_the_next_startup_sweep() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        seed_repo(&repo).await;
        let config = WorktreeConfig {
            root: temp.path().join("worktrees"),
        };
        let host = WorktreeHost::new(config.clone());
        let claimed_owner = Uuid::new_v4();
        let swept_owner = Uuid::new_v4();
        let claimed = host.provision(claimed_owner, 0, &repo).await.unwrap();
        let alongside = host.provision(claimed_owner, 1, &repo).await.unwrap();
        let swept = host.provision(swept_owner, 0, &repo).await.unwrap();

        let terminal_run = Uuid::new_v4();
        host.retain(terminal_run, &[claimed.path.to_string_lossy().into_owned()])
            .await;
        host.shutdown(&crate::test_support::MockStorage::new())
            .await;

        assert!(
            claimed.path.exists(),
            "shutdown must keep a placement a terminal account claimed"
        );
        assert!(
            !alongside.path.exists() && !swept.path.exists(),
            "shutdown must still reclaim every unclaimed placement"
        );

        let restarted = WorktreeHost::new(config);
        assert_eq!(
            restarted
                .recover(&WorktreeRecoveryClaims::default())
                .await
                .unwrap(),
            0,
            "the next startup's sweep must reclaim nothing that was claimed"
        );
        assert!(claimed.path.exists());
        restarted
            .restore(
                claimed_owner,
                0,
                &repo,
                &claimed.path,
                Some(claimed.base_commit.clone()),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        restarted.cleanup_owner(claimed_owner).await;
        assert!(
            claimed.path.exists(),
            "a claim read back from disk governs the restarted gateway's cleanup too"
        );
    }

    #[tokio::test]
    async fn recovery_leaves_unenumerable_root_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktrees");
        tokio::fs::write(&root, "not a directory").await.unwrap();
        let host = WorktreeHost::new(WorktreeConfig { root: root.clone() });

        assert_eq!(
            host.recover(&WorktreeRecoveryClaims::default())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            tokio::fs::read_to_string(root).await.unwrap(),
            "not a directory"
        );
    }

    #[tokio::test]
    async fn recovery_leaves_candidate_untouched_when_git_cannot_start() {
        let temp = tempfile::tempdir().unwrap();
        let candidate = temp
            .path()
            .join("worktrees")
            .join(Uuid::new_v4().to_string())
            .join("worker-0");
        tokio::fs::create_dir_all(&candidate).await.unwrap();
        tokio::fs::write(candidate.join(".git"), "gitdir: /missing")
            .await
            .unwrap();
        let host = WorktreeHost::new(WorktreeConfig {
            root: temp.path().join("worktrees"),
        });

        assert_eq!(
            host.recover_with_git(
                &WorktreeRecoveryClaims::default(),
                &temp.path().join("missing-git")
            )
            .await
            .unwrap(),
            0
        );
        assert!(
            candidate.exists(),
            "a candidate must remain untouched when Git inspection cannot start"
        );
    }

    #[tokio::test]
    async fn restore_recreates_a_missing_worktree_at_its_recorded_base() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        tokio::fs::create_dir(&repo).await.unwrap();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.invalid"][..],
            &["config", "user.name", "Test"][..],
        ] {
            assert!(
                host_git("git")
                    .arg("-C")
                    .arg(&repo)
                    .args(args)
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
        }
        tokio::fs::write(repo.join("seed"), "seed").await.unwrap();
        assert!(
            host_git("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "seed"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            host_git("git")
                .arg("-C")
                .arg(&repo)
                .args(["commit", "-m", "seed"])
                .status()
                .await
                .unwrap()
                .success()
        );

        let config = WorktreeConfig {
            root: temp.path().join("worktrees"),
        };
        let owner_id = Uuid::new_v4();
        let original = WorktreeHost::new(config.clone())
            .provision(owner_id, 0, &repo)
            .await
            .unwrap();
        assert!(
            host_git("git")
                .arg("-C")
                .arg(&repo)
                .args(["worktree", "remove", "--force"])
                .arg(&original.path)
                .status()
                .await
                .unwrap()
                .success()
        );
        tokio::fs::write(repo.join("later"), "later").await.unwrap();
        assert!(
            host_git("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "later"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            host_git("git")
                .arg("-C")
                .arg(&repo)
                .args(["commit", "-m", "later"])
                .status()
                .await
                .unwrap()
                .success()
        );
        let advanced_head = git_stdout(&repo, ["rev-parse", "HEAD"]).await.unwrap();
        assert_ne!(advanced_head, original.base_commit);

        let restored_host = WorktreeHost::new(config);
        let restored = restored_host
            .restore(
                owner_id,
                0,
                &repo,
                &original.path,
                Some(original.base_commit.clone()),
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(restored.base_commit, original.base_commit);
        assert_eq!(
            git_stdout(&restored.path, ["rev-parse", "HEAD"])
                .await
                .unwrap(),
            original.base_commit
        );
        restored_host.cleanup_owner(owner_id).await;
    }
}
