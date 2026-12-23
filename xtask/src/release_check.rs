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

/// `check-release [--quick | --hosted] [commit]`: build, upgrade and test the
/// commit or tag named, or, with none, the commit that what is staged would
/// be. `--quick` leaves out the full gate. Only the full check of a commit
/// with its hosted one is a pass `assert-release-checked` takes.
pub fn check_release(args: impl Iterator<Item = String>) -> Result<()> {
    let options = CheckOptions::parse(args)?;
    let repository = repository_root()?;
    let commit = match &options.revision {
        Some(revision) => commit_of(&repository, revision)?,
        None => candidate_commit(&repository)?,
    };
    let version = version_at(&repository, &commit)?;
    println!("==> Checking {version} as commit {commit}");
    let hosted = options
        .hosted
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
    if options.quick {
        println!("==> {version} builds and upgrades from {previous}; the gate was not run");
        return Ok(());
    }
    run_command(
        "Running the full gate on the release",
        candidate.command("just", ["verify"]),
    )?;
    candidate.assert_unchanged()?;
    println!("==> {version} builds, upgrades from {previous} and passes the gate as {commit}");
    if let Some(hosted) = hosted {
        hosted.finish()?;
        record_checked(&repository, &commit)?;
        println!("==> {commit} is checked: its release tag can be pushed");
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq)]
struct CheckOptions {
    quick: bool,
    hosted: bool,
    revision: Option<String>,
}

impl CheckOptions {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = Self::default();
        for arg in args {
            match arg.as_str() {
                "--quick" => options.quick = true,
                "--hosted" => options.hosted = true,
                _ if arg.starts_with('-') || arg.is_empty() || options.revision.is_some() => {
                    return Err(format!("unexpected check-release argument: {arg:?}").into());
                }
                _ => options.revision = Some(arg),
            }
        }
        if options.quick && options.hosted {
            return Err("--quick leaves out the gate that --hosted runs".into());
        }
        Ok(options)
    }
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
    if tree == git(repository, &["rev-parse", "HEAD^{tree}"])? {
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

/// The commit `revision` names, through a tag that names one.
fn commit_of(repository: &Path, revision: &str) -> Result<String> {
    git(
        repository,
        &["rev-parse", "--verify", &format!("{revision}^{{commit}}")],
    )
}

/// `assert-release-checked <tag or commit>`: fail unless `check-release
/// --hosted` passed that very commit in this clone. Another commit holding
/// the same files is not it.
pub fn assert_release_checked(mut args: impl Iterator<Item = String>) -> Result<()> {
    let revision = args
        .next()
        .filter(|revision| !revision.is_empty())
        .ok_or("usage: just assert-release-checked <tag or commit>")?;
    assert_checked(&repository_root()?, &revision)
}

fn assert_checked(repository: &Path, revision: &str) -> Result<()> {
    let commit = commit_of(repository, revision)?;
    let record = checked_commits(repository)?;
    let checked = match fs::read_to_string(&record) {
        Ok(checked) => checked,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("{}: {error}", record.display()).into()),
    };
    if checked.lines().any(|line| line == commit) {
        println!("==> {commit} passed `just check-release --hosted`");
        return Ok(());
    }
    Err(format!(
        "commit {commit} has not passed the release check in this clone: run `just check-release --hosted {commit}`, then push its tag"
    )
    .into())
}

fn record_checked(repository: &Path, commit: &str) -> Result<()> {
    let mut record = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(checked_commits(repository)?)?;
    writeln!(record, "{commit}")?;
    Ok(())
}

/// The commits `check-release --hosted` has passed, one to a line, in the
/// directory every worktree of this clone shares.
fn checked_commits(repository: &Path) -> Result<PathBuf> {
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
            // Set over whatever a person's Cargo configuration names: in a
            // directory two checkouts share, the gateway built last would
            // answer for both.
            .env("CARGO_TARGET_DIR", self.directory.path().join("target"))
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
    /// The runs an earlier check of this commit left, which answer for that
    /// check and not for this one.
    earlier: Vec<u64>,
}

impl HostedCheck {
    fn start(repository: &Path, commit: &str, version: &str) -> Result<Self> {
        let branch = hosted_branch(version);
        let earlier = run_ids(&hosted_runs(repository, commit, &branch)?)?;
        Self::push(repository, commit, version, earlier)
    }

    fn push(repository: &Path, commit: &str, version: &str, earlier: Vec<u64>) -> Result<Self> {
        let check = Self {
            repository: repository.to_owned(),
            commit: commit.to_owned(),
            earlier,
            branch: hosted_branch(version),
        };
        // An interrupted check may have left its branch, and pushing the
        // commit it already holds would start no run.
        if !git(
            repository,
            &[
                "ls-remote",
                "origin",
                &format!("refs/heads/{}", check.branch),
            ],
        )?
        .is_empty()
        {
            push_only(repository, &format!(":refs/heads/{}", check.branch))?;
        }
        push_only(repository, &format!("{commit}:refs/heads/{}", check.branch))?;
        println!("==> Pushed {} for the hosted check", check.branch);
        Ok(check)
    }

    fn finish(self) -> Result<()> {
        println!("==> Waiting for the hosted check of {}", self.commit);
        let started = Instant::now();
        loop {
            // One failed read of the forge is not the check's answer.
            match hosted_runs(&self.repository, &self.commit, &self.branch)
                .and_then(|runs| hosted_outcome(&runs, &self.earlier))
            {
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
        if let Err(error) = push_only(&self.repository, &format!(":refs/heads/{}", self.branch)) {
            eprintln!("could not delete {}: {error}", self.branch);
        }
    }
}

/// Push `refspec` to origin and nothing beside it. Where `push.followTags` is
/// set, Git would send the release's tag along, before its check has run.
fn push_only(repository: &Path, refspec: &str) -> Result<String> {
    git(
        repository,
        &["push", "--quiet", "--no-follow-tags", "origin", refspec],
    )
}

fn hosted_branch(version: &str) -> String {
    format!("{HOSTED_BRANCH_PREFIX}{version}")
}

/// What the forge says of the workflow's runs on `commit` as `branch` held
/// it, newest first. The same commit on another branch has runs of its own.
fn hosted_runs(repository: &Path, commit: &str, branch: &str) -> Result<Vec<Value>> {
    let mut list = command("gh", ["run", "list", "--workflow", HOSTED_WORKFLOW]);
    list.args(["--event", "push", "--commit", commit, "--branch", branch])
        .args(["--json", "databaseId,status,conclusion,url"])
        .current_dir(repository);
    Ok(serde_json::from_str(&output_of(list)?)?)
}

fn run_ids(runs: &[Value]) -> Result<Vec<u64>> {
    runs.iter()
        .map(|run| {
            run["databaseId"]
                .as_u64()
                .ok_or_else(|| "a hosted run has no id".into())
        })
        .collect()
}

/// Whether the newest run that is not one of `earlier` passed, and its
/// address; `None` until there is one and it has finished.
fn hosted_outcome(runs: &[Value], earlier: &[u64]) -> Result<Option<(bool, String)>> {
    let ids = run_ids(runs)?;
    let Some((run, _)) = runs.iter().zip(ids).find(|(_, id)| !earlier.contains(id)) else {
        return Ok(None);
    };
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
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let above = tempfile::tempdir().unwrap();
        let root = above.path().join("repository");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "--quiet"]).unwrap();
        git(&root, &["config", "user.name", "Test"]).unwrap();
        git(&root, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&root, &["config", "commit.gpgsign", "false"]).unwrap();
        git(&root, &["config", "tag.gpgsign", "false"]).unwrap();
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
            git(&root, &["rev-parse", &format!("{candidate}^{{tree}}")]).unwrap(),
            git(&root, &["rev-parse", "HEAD^{tree}"]).unwrap()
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
    fn a_tag_is_answered_for_only_where_its_own_commit_was_checked() {
        let (_above, root) = repository();
        write(&root, "registry", "0.0.2");
        git(&root, &["add", "registry"]).unwrap();
        let candidate = candidate_commit(&root).unwrap();
        record_checked(&root, &candidate).unwrap();
        git(&root, &["commit", "--quiet", "-m", "release: 0.0.2"]).unwrap();
        git(&root, &["tag", "-a", "v0.0.2", "-m", "release: 0.0.2"]).unwrap();
        let refused = assert_checked(&root, "v0.0.2").unwrap_err().to_string();
        let release = commit_of(&root, "v0.0.2").unwrap();
        assert!(
            refused.contains(&release),
            "the candidate's files are the release's, its commit is not: {refused}"
        );

        record_checked(&root, &release).unwrap();
        assert_checked(&root, "v0.0.2").unwrap();
        let other = Checkout::of(&root, "v0.0.2").unwrap();
        assert_checked(other.directory.path(), "HEAD").unwrap();

        git(
            &root,
            &["commit", "--quiet", "--allow-empty", "-m", "on top"],
        )
        .unwrap();
        assert!(assert_checked(&root, "HEAD").is_err());
        git(&root, &["reset", "--quiet", "--hard", "v0.0.2"]).unwrap();
        git(&root, &["commit", "--quiet", "--amend", "-m", "reworded"]).unwrap();
        assert!(assert_checked(&root, "HEAD").is_err());
    }

    #[test]
    fn a_check_names_at_most_one_commit_and_is_quick_or_hosted() {
        let parse = |args: &[&str]| CheckOptions::parse(args.iter().map(|arg| (*arg).to_owned()));
        assert_eq!(parse(&[]).unwrap(), CheckOptions::default());
        assert_eq!(
            parse(&["--hosted", "v0.0.2"]).unwrap(),
            CheckOptions {
                hosted: true,
                revision: Some("v0.0.2".into()),
                ..CheckOptions::default()
            }
        );
        for refused in [
            &["--quick", "--hosted"][..],
            &["v0.0.1", "v0.0.2"],
            &["--host"],
            &[""],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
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
        let build = checkout.command("cargo", ["build"]);
        assert!(
            build
                .get_envs()
                .any(|(name, value)| name == "CARGO_TARGET_DIR"
                    && value == Some(path.join("target").as_os_str())),
            "a target directory a person configured is not used"
        );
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
        // The release's tag is there already, and Git is set to push such tags.
        git(&root, &["tag", "-a", "v0.0.2", "-m", "release: 0.0.2"]).unwrap();
        git(&root, &["config", "push.followTags", "true"]).unwrap();

        let branch = "refs/heads/release-candidate/0.0.2";
        let check = HostedCheck::push(&root, &commit, "0.0.2", Vec::new()).unwrap();
        let pushed = format!("{commit}\t{branch}");
        assert_eq!(git(&root, &["ls-remote", "origin"]).unwrap(), pushed);

        // As an interrupted check leaves it. The remote records each update it
        // is sent, which is what starts a run.
        std::mem::forget(check);
        let hook = origin.join("hooks/post-receive");
        fs::create_dir_all(origin.join("hooks")).unwrap();
        fs::write(&hook, "#!/bin/sh\ncat >> updates\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let check = HostedCheck::push(&root, &commit, "0.0.2", Vec::new()).unwrap();
        let updates = fs::read_to_string(origin.join("updates")).unwrap();
        assert!(
            updates.contains(&format!(" {commit} {branch}\n")),
            "{updates}"
        );
        assert_eq!(git(&root, &["ls-remote", "origin"]).unwrap(), pushed);

        drop(check);
        assert_eq!(git(&root, &["ls-remote", "origin"]).unwrap(), "");
    }

    #[test]
    fn a_hosted_run_answers_only_for_the_check_that_started_it() {
        let run = |id: u64, status: &str, conclusion: &str| {
            serde_json::json!({
                "databaseId": id, "status": status, "conclusion": conclusion, "url": "u"
            })
        };
        let outcome = |runs: &[Value]| hosted_outcome(runs, &[1]).unwrap();
        let failed_before = run(1, "completed", "failure");
        assert_eq!(outcome(&[]), None);
        assert_eq!(outcome(std::slice::from_ref(&failed_before)), None);
        assert_eq!(
            outcome(&[run(2, "in_progress", ""), failed_before.clone()]),
            None
        );
        assert_eq!(
            outcome(&[run(2, "completed", "success"), failed_before]),
            Some((true, "u".into()))
        );
        assert_eq!(
            outcome(&[run(2, "completed", "cancelled")]),
            Some((false, "u".into()))
        );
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
