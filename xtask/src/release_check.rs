//! Checks a release on the commit it will be tagged on, before any tag is
//! pushed, and an upgrade from an earlier release built from its own source.
//!
//! A checkout prepared for a release compiles from its working tree whether or
//! not the release's commit will hold every file it needs. So the check runs
//! in a checkout of the commit alone, as someone who fetches the release gets
//! it. That checkout and each earlier release's sit beside this one and are
//! removed afterwards: beside, and not below, because Cargo reads
//! configuration from every directory above a build, where this checkout's
//! would stand in for a file the commit lacks.

use std::{
    env, fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{Result, built_executable, command, run_command};

/// Releases whose tag does not build, each with the commit that is the
/// release's own with only what it left out put back.
const BUILT_FROM: &[(&str, &str)] = &[
    // The commit tagged v0.0.8 names release_steps/0.0.8.sql and lacks it.
    ("v0.0.8", "9fceb4f3cd78aa84c0f1a72addc6a82585a3b611"),
];

/// Where the configuration tests find each release's files.
const RELEASE_DATA_ROOTS: &str = "crates/swage-config/tests/release_data_roots";

/// The hosted check for a candidate runs on a branch under this prefix, which
/// `.github/workflows/ci.yml` names.
const HOSTED_BRANCH_PREFIX: &str = "release-candidate/";
const HOSTED_WORKFLOW: &str = "ci.yml";
const HOSTED_POLL: Duration = Duration::from_secs(20);
/// Above the workflow's own 90-minute limit, leaving time for a runner.
const HOSTED_LIMIT: Duration = Duration::from_secs(100 * 60);

/// `check-release [--hosted]`: build, upgrade and test the commit a release
/// made from this checkout would be, the soonest answered first.
pub fn check_release(args: impl Iterator<Item = String>) -> Result<()> {
    let mut hosted = false;
    for arg in args {
        match arg.as_str() {
            "--hosted" => hosted = true,
            _ => return Err(format!("unknown check-release option: {arg}").into()),
        }
    }
    let repository = repository_root()?;
    let commit = candidate_commit(&repository)?;
    let version = version_at(&repository, &commit)?;
    let tree = tree_of(&repository, &commit)?;
    println!("==> Checking {version} as commit {commit}, tree {tree}");
    let hosted = hosted
        .then(|| HostedCheck::start(&repository, &commit, &version))
        .transpose()?;

    let candidate = Checkout::of(&repository, &commit)?;
    // A debug build, whose artefacts the gate's tests use again: no source
    // here compiles differently under the release profile, which would take
    // a second whole build.
    run_command(
        "Building the release",
        candidate.command("just", ["build-dev-embedded"]),
    )?;
    let gateway = candidate.gateway()?;
    let previous = previous_release(&repository, &commit)?;
    check_upgrade_to(&repository, &previous, &gateway)?;
    run_command(
        "Running the full gate on the release",
        candidate.command("just", ["verify"]),
    )?;
    candidate.assert_unchanged()?;
    if let Some(hosted) = hosted {
        hosted.finish()?;
    }
    record_checked(&repository, &tree)?;
    println!("==> {version} builds, upgrades from {previous} and passes the gate, tree {tree}");
    Ok(())
}

/// `check-upgrade [release]`: the upgrade alone, from the latest release or
/// the one named, to a build of the working tree.
pub fn check_upgrade(mut args: impl Iterator<Item = String>) -> Result<()> {
    let repository = repository_root()?;
    let named = args.next().filter(|name| !name.is_empty());
    if args.next().is_some() {
        return Err("usage: just check-upgrade [release tag]".into());
    }
    let release = match named {
        Some(name) if name.starts_with('v') => name,
        Some(name) => format!("v{name}"),
        None => release_tags(&repository, "HEAD")?
            .into_iter()
            .next()
            .ok_or("no release tag is reachable from HEAD: fetch the tags")?,
    };
    let gateway = super::build_dev(&super::BuildDevOptions::default())?;
    check_upgrade_to(&repository, &release, &gateway)
}

/// `record-release-data-root <version>`: keep the files this tree's gateway
/// writes beside its store as those of release `version`.
pub fn record_data_root(mut args: impl Iterator<Item = String>) -> Result<()> {
    let version = args
        .next()
        .filter(|version| is_version(version))
        .ok_or("usage: just record-release-data-root <version>")?;
    let repository = repository_root()?;
    let directory = Path::new(RELEASE_DATA_ROOTS).join(&version);
    let gateway = super::build_dev(&super::BuildDevOptions::default())?;
    let mut record = command("python3", ["scripts/release-data-root.py", "record"]);
    record.arg(gateway).arg(&directory).current_dir(&repository);
    run_command("Recording the files beside the store", record)?;
    // So that a commit of every tracked change takes them.
    let mut add = git_command(&repository, &["add", "--intent-to-add", "--"]);
    add.arg(&directory);
    output_of(add)?;
    Ok(())
}

fn is_version(text: &str) -> bool {
    let mut parts = 0;
    text.split('.').all(|part| {
        parts += 1;
        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
    }) && parts == 3
}

fn check_upgrade_to(repository: &Path, release: &str, gateway: &Path) -> Result<()> {
    let source = BUILT_FROM
        .iter()
        .find(|(tag, _)| *tag == release)
        .map_or(release, |(_, commit)| commit);
    let previous = Checkout::of(repository, source)?;
    println!("==> Building {release} from {source}");
    run_command(
        "Fetching the earlier release's V8",
        previous.command("just", ["fetch-v8"]),
    )?;
    let old = previous.gateway()?;
    let mut drive = command("python3", ["scripts/release-data-root.py", "upgrade"]);
    drive.arg(old).arg(gateway).current_dir(repository);
    run_command(&format!("Upgrading a data root from {release}"), drive)
}

/// The commit a `git commit` made now would record: what is staged, and
/// nothing else. A checkout holding a change that is not staged is refused,
/// since the release would lack it and someone reading the files would think
/// it checked. A checkout with nothing staged is its own `HEAD`.
fn candidate_commit(repository: &Path) -> Result<String> {
    let unstaged = git(repository, &["diff", "--name-only"])?;
    if !unstaged.is_empty() {
        return Err(format!(
            "these changes are not staged, so a release committed now would lack them; stage them or put them back:\n{unstaged}"
        )
        .into());
    }
    let untracked = git(repository, &["ls-files", "--others", "--exclude-standard"])?;
    if !untracked.is_empty() {
        println!("==> Not in the release, being untracked:\n{untracked}");
    }
    let tree = git(repository, &["write-tree"])?;
    if tree == tree_of(repository, "HEAD")? {
        return git(repository, &["rev-parse", "HEAD"]);
    }
    let mut commit = git_command(
        repository,
        &[
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-m",
            "Release candidate",
        ],
    );
    for role in ["AUTHOR", "COMMITTER"] {
        commit
            .env(format!("GIT_{role}_NAME"), "Release check")
            .env(format!("GIT_{role}_EMAIL"), "release-check@localhost");
    }
    output_of(commit)
}

fn tree_of(repository: &Path, revision: &str) -> Result<String> {
    git(
        repository,
        &["rev-parse", "--verify", &format!("{revision}^{{tree}}")],
    )
}

/// `assert-release-checked <revision>`: fail unless the files `revision`
/// holds are, byte for byte, ones `check-release` passed in this clone. The
/// release's own commit does not exist while they are checked, and git names
/// a tree by its contents, so the tree is what the two have in common.
pub fn assert_release_checked(mut args: impl Iterator<Item = String>) -> Result<()> {
    let revision = args
        .next()
        .filter(|revision| !revision.is_empty())
        .ok_or("usage: just assert-release-checked <tag or commit>")?;
    assert_checked(&repository_root()?, &revision)
}

fn assert_checked(repository: &Path, revision: &str) -> Result<()> {
    let tree = tree_of(repository, revision)?;
    let record = checked_trees(repository)?;
    let checked = match fs::read_to_string(&record) {
        Ok(checked) => checked,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", record.display()).into()),
    };
    if checked.lines().any(|line| line == tree) {
        println!("==> {revision} holds the files `just check-release` passed, tree {tree}");
        return Ok(());
    }
    Err(format!(
        "{revision} holds files no `just check-release` in this clone has passed, tree {tree}"
    )
    .into())
}

fn record_checked(repository: &Path, tree: &str) -> Result<()> {
    let mut record = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(checked_trees(repository)?)?;
    writeln!(record, "{tree}")?;
    Ok(())
}

/// The trees `check-release` has passed, one to a line, in the directory
/// every worktree of this clone shares.
fn checked_trees(repository: &Path) -> Result<PathBuf> {
    let shared = git(
        repository,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(Path::new(&shared).join("swage-checked-releases"))
}

fn previous_release(repository: &Path, commit: &str) -> Result<String> {
    let own = git(repository, &["tag", "--points-at", commit])?;
    release_tags(repository, commit)?
        .into_iter()
        .find(|tag| !own.lines().any(|own| own == tag))
        .ok_or_else(|| "no earlier release tag is reachable: fetch the tags".into())
}

/// The release tags reachable from `commit`, the highest version first.
fn release_tags(repository: &Path, commit: &str) -> Result<Vec<String>> {
    let tags = git(
        repository,
        &["tag", "--merged", commit, "--sort=-version:refname"],
    )?;
    Ok(tags
        .lines()
        .filter(|tag| tag.strip_prefix('v').is_some_and(is_version))
        .map(ToOwned::to_owned)
        .collect())
}

/// The workspace's version in `commit`.
fn version_at(repository: &Path, commit: &str) -> Result<String> {
    let manifest = git(repository, &["show", &format!("{commit}:Cargo.toml")])?;
    let version = regex::Regex::new(r#"(?ms)^\[workspace\.package\]$.*?^version = "([^"]+)"$"#)?;
    version
        .captures(&manifest)
        .map(|found| found[1].to_owned())
        .ok_or_else(|| "Cargo.toml names no workspace version".into())
}

/// A checkout of one commit, with a target directory of its own, removed when
/// dropped.
struct Checkout {
    repository: PathBuf,
    directory: tempfile::TempDir,
}

impl Checkout {
    fn of(repository: &Path, commit: &str) -> Result<Self> {
        let beside = repository
            .parent()
            .ok_or("the checkout has no directory above it")?;
        let directory = tempfile::Builder::new()
            .prefix("swage-release-check-")
            .tempdir_in(beside)?;
        let checkout = Self {
            repository: repository.to_owned(),
            directory,
        };
        let mut add = git_command(repository, &["worktree", "add", "--quiet", "--detach"]);
        add.arg(checkout.directory.path()).arg(commit);
        output_of(add)?;
        Ok(checkout)
    }

    fn command<const N: usize>(&self, program: &str, args: [&str; N]) -> Command {
        let mut command = command(program, args);
        command
            .current_dir(self.directory.path())
            // Another checkout's artefacts, or its version of the recipes,
            // would answer for this commit.
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("SWAGE_HOME")
            // Set by the cargo running this; the commit names its own.
            .env_remove("RUSTUP_TOOLCHAIN");
        command
    }

    /// The gateway built from this commit's lockfile as it stands.
    fn gateway(&self) -> Result<PathBuf> {
        let mut build = self.command(
            "cargo",
            [
                "build",
                "--locked",
                "-p",
                super::APP_PACKAGE,
                "--bin",
                super::BINARY_NAME,
                "--message-format=json-render-diagnostics",
            ],
        );
        build.stderr(std::process::Stdio::inherit());
        println!(
            "==> Building the gateway in {}",
            self.directory.path().display()
        );
        let started = Instant::now();
        let output = build.output()?;
        super::record_stage_timing(
            "Building the gateway",
            started.elapsed(),
            output.status.success(),
        );
        if !output.status.success() {
            return Err(format!("the gateway did not build: {}", output.status).into());
        }
        built_executable(output.stdout.as_slice())
    }

    /// Fails where building and testing rewrote a file the commit holds, or
    /// left one it does not: a lockfile or a generated file out of date.
    fn assert_unchanged(&self) -> Result<()> {
        let changed = git(self.directory.path(), &["status", "--porcelain"])?;
        if changed.is_empty() {
            return Ok(());
        }
        Err(format!("the release's own checks changed its files:\n{changed}").into())
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let mut remove = git_command(&self.repository, &["worktree", "remove", "--force"]);
        remove.arg(self.directory.path());
        if let Err(error) = output_of(remove) {
            eprintln!(
                "could not remove {}: {error}",
                self.directory.path().display()
            );
        }
    }
}

/// The hosted check of a candidate, on a branch pushed for it and deleted
/// when this is dropped.
struct HostedCheck {
    repository: PathBuf,
    commit: String,
    branch: String,
}

impl HostedCheck {
    fn start(repository: &Path, commit: &str, version: &str) -> Result<Self> {
        let check = Self {
            repository: repository.to_owned(),
            commit: commit.to_owned(),
            branch: format!("refs/heads/{HOSTED_BRANCH_PREFIX}{version}"),
        };
        // Forced, since an interrupted check may have left its branch.
        git(
            repository,
            &[
                "push",
                "--quiet",
                "--force",
                "origin",
                &format!("{commit}:{}", check.branch),
            ],
        )?;
        println!("==> Pushed {} for the hosted check", check.branch);
        Ok(check)
    }

    fn finish(self) -> Result<()> {
        println!("==> Waiting for the hosted check of {}", self.commit);
        let started = Instant::now();
        loop {
            let mut list = command("gh", ["run", "list", "--workflow", HOSTED_WORKFLOW]);
            list.args(["--event", "push", "--commit", &self.commit])
                .args(["--json", "status,conclusion,url"])
                .current_dir(&self.repository);
            // One failed read of the forge is not the check's answer.
            match output_of(list).and_then(|runs| hosted_outcome(&runs)) {
                Ok(Some((true, url))) => {
                    println!("==> The hosted check passed: {url}");
                    return Ok(());
                }
                Ok(Some((false, url))) => {
                    return Err(format!("the hosted check did not pass: {url}").into());
                }
                Ok(None) => {}
                Err(error) => eprintln!("could not read the hosted check: {error}"),
            }
            if started.elapsed() > HOSTED_LIMIT {
                return Err("the hosted check gave no answer in time".into());
            }
            thread::sleep(HOSTED_POLL);
        }
    }
}

impl Drop for HostedCheck {
    fn drop(&mut self) {
        if let Err(error) = git(
            &self.repository,
            &["push", "--quiet", "origin", "--delete", &self.branch],
        ) {
            eprintln!("could not delete {}: {error}", self.branch);
        }
    }
}

/// Whether the newest run in `gh run list`'s answer passed, and its address;
/// `None` until it has finished.
fn hosted_outcome(runs: &str) -> Result<Option<(bool, String)>> {
    let runs: Value = serde_json::from_str(runs)?;
    let run = &runs[0];
    if run["status"] != "completed" {
        return Ok(None);
    }
    let url = run["url"].as_str().unwrap_or_default().to_owned();
    Ok(Some((run["conclusion"] == "success", url)))
}

fn repository_root() -> Result<PathBuf> {
    Ok(git(&env::current_dir()?, &["rev-parse", "--show-toplevel"])?.into())
}

fn git(directory: &Path, args: &[&str]) -> Result<String> {
    output_of(git_command(directory, args))
}

fn git_command(directory: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(directory).args(args);
    command
}

/// What `command` printed, trimmed; its own words where it failed.
fn output_of(mut command: Command) -> Result<String> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "{} failed: {}",
            command.get_program().display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let above = tempfile::tempdir().unwrap();
        let root = above.path().join("repository");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "--quiet"]).unwrap();
        git(&root, &["config", "user.name", "Test"]).unwrap();
        git(&root, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&root, &["config", "commit.gpgsign", "false"]).unwrap();
        write(&root, "registry", "0.0.1");
        commit_all(&root);
        (above, root)
    }

    fn write(root: &Path, file: &str, text: &str) {
        fs::write(root.join(file), text).unwrap();
    }

    fn commit_all(root: &Path) {
        git(root, &["add", "--all"]).unwrap();
        git(root, &["commit", "--quiet", "-m", "change"]).unwrap();
    }

    fn files(root: &Path, commit: &str) -> String {
        git(root, &["ls-tree", "-r", "--name-only", commit]).unwrap()
    }

    #[test]
    fn a_candidate_is_the_commit_git_would_make_of_what_is_staged() {
        let (_above, root) = repository();
        write(&root, "registry", "0.0.2");
        write(&root, "0.0.2.sql", "schema");
        git(&root, &["add", "registry"]).unwrap();

        let candidate = candidate_commit(&root).unwrap();
        assert_eq!(files(&root, &candidate), "registry");
        git(&root, &["commit", "--quiet", "-m", "release"]).unwrap();
        assert_eq!(
            tree_of(&root, &candidate).unwrap(),
            tree_of(&root, "HEAD").unwrap()
        );
    }

    #[test]
    fn a_change_the_commit_would_lack_is_refused() {
        let (_above, root) = repository();
        write(&root, "registry", "staged");
        git(&root, &["add", "registry"]).unwrap();
        write(&root, "registry", "written since");
        let refused = candidate_commit(&root).unwrap_err().to_string();
        assert!(refused.contains("registry"), "{refused}");

        // Git knows of the file and holds nothing of it.
        git(&root, &["add", "registry"]).unwrap();
        write(&root, "0.0.2.sql", "schema");
        git(&root, &["add", "--intent-to-add", "0.0.2.sql"]).unwrap();
        let refused = candidate_commit(&root).unwrap_err().to_string();
        assert!(refused.contains("0.0.2.sql"), "{refused}");

        git(&root, &["add", "0.0.2.sql"]).unwrap();
        let candidate = candidate_commit(&root).unwrap();
        assert_eq!(files(&root, &candidate), "0.0.2.sql\nregistry");

        git(&root, &["reset", "--quiet", "--hard"]).unwrap();
        fs::remove_file(root.join("registry")).unwrap();
        assert!(candidate_commit(&root).is_err());
    }

    #[test]
    fn a_tag_is_answered_for_only_where_its_files_were_checked() {
        let (_above, root) = repository();
        git(&root, &["config", "tag.gpgsign", "false"]).unwrap();
        write(&root, "registry", "0.0.2");
        git(&root, &["add", "registry"]).unwrap();
        let candidate = candidate_commit(&root).unwrap();
        record_checked(&root, &tree_of(&root, &candidate).unwrap()).unwrap();
        assert!(assert_checked(&root, "HEAD").is_err());

        git(&root, &["commit", "--quiet", "-m", "release: 0.0.2"]).unwrap();
        git(&root, &["tag", "-a", "v0.0.2", "-m", "release: 0.0.2"]).unwrap();
        assert_checked(&root, "v0.0.2").unwrap();
        let other = Checkout::of(&root, "v0.0.2").unwrap();
        assert_checked(other.directory.path(), "HEAD").unwrap();

        write(&root, "registry", "changed after the check");
        commit_all(&root);
        assert!(assert_checked(&root, "HEAD").is_err());
    }

    #[test]
    fn a_checkout_with_nothing_changed_is_checked_as_its_own_commit() {
        let (_above, root) = repository();
        assert_eq!(
            candidate_commit(&root).unwrap(),
            git(&root, &["rev-parse", "HEAD"]).unwrap()
        );
    }

    #[test]
    fn the_previous_release_is_the_highest_version_not_on_the_commit_itself() {
        let (_above, root) = repository();
        git(&root, &["tag", "v0.0.9"]).unwrap();
        write(&root, "registry", "0.0.10");
        commit_all(&root);
        git(&root, &["tag", "v0.0.10"]).unwrap();
        git(&root, &["tag", "v0.0.11-draft"]).unwrap();
        assert_eq!(previous_release(&root, "HEAD").unwrap(), "v0.0.9");
        write(&root, "registry", "0.0.11");
        commit_all(&root);
        assert_eq!(previous_release(&root, "HEAD").unwrap(), "v0.0.10");
    }

    #[test]
    fn a_checkout_holds_its_commit_alone_and_is_removed() {
        let (above, root) = repository();
        write(&root, "untracked", "left out");
        let checkout = Checkout::of(&root, "HEAD").unwrap();
        let path = checkout.directory.path().to_owned();
        assert_eq!(path.parent(), Some(above.path()));
        assert!(path.join("registry").is_file());
        assert!(!path.join("untracked").exists());
        checkout.assert_unchanged().unwrap();
        write(&path, "registry", "rewritten");
        let error = checkout.assert_unchanged().unwrap_err().to_string();
        assert!(error.contains("registry"), "{error}");
        drop(checkout);
        assert!(!path.exists());
        assert_eq!(
            git(&root, &["worktree", "list"]).unwrap().lines().count(),
            1
        );
    }

    #[test]
    fn a_hosted_check_is_pushed_as_a_branch_and_leaves_none() {
        let (above, root) = repository();
        let origin = above.path().join("origin.git");
        git(above.path(), &["init", "--quiet", "--bare", "origin.git"]).unwrap();
        git(
            &root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        )
        .unwrap();
        let commit = git(&root, &["rev-parse", "HEAD"]).unwrap();

        let check = HostedCheck::start(&root, &commit, "0.0.2").unwrap();
        let branches = git(&root, &["ls-remote", "origin"]).unwrap();
        assert_eq!(
            branches,
            format!("{commit}\trefs/heads/release-candidate/0.0.2")
        );
        drop(check);
        assert_eq!(git(&root, &["ls-remote", "origin"]).unwrap(), "");
    }

    #[test]
    fn a_hosted_run_answers_only_once_finished_and_passes_only_on_success() {
        let run = |status: &str, conclusion: &str| {
            hosted_outcome(&format!(
                r#"[{{"status":"{status}","conclusion":"{conclusion}","url":"u"}}]"#
            ))
            .unwrap()
        };
        assert_eq!(hosted_outcome("[]").unwrap(), None);
        assert_eq!(run("in_progress", ""), None);
        assert_eq!(run("completed", "success"), Some((true, "u".into())));
        assert_eq!(run("completed", "cancelled"), Some((false, "u".into())));
    }

    /// The branch a candidate is pushed to is one the workflow runs on.
    #[test]
    fn the_hosted_workflow_runs_on_a_candidates_branch() {
        let workflow = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.github/workflows")
            .join(HOSTED_WORKFLOW);
        let text = fs::read_to_string(workflow).unwrap();
        assert!(text.contains(&format!("\"{HOSTED_BRANCH_PREFIX}**\"")));
    }
}
