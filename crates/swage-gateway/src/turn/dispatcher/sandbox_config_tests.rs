use swage_protocol::client::question::{QuestionPlace, RememberedFor};

use super::*;

use crate::turn::test_support::{answers_at, location_question};
use crate::turn::{WorkspacePermissionSummary, append_remembered_write_locations};

#[tokio::test]
async fn host_shell_advertises_and_uses_the_session_default() {
    use crate::tool::shell::{ShellEnvironment, ShellTool};
    let installed = swage_config::ToolConfig::default();
    let mut base = swage_tool::registry::ToolRegistry::new();
    base.register_builtin(Arc::new(ShellTool::new(
        &installed,
        ShellEnvironment::Constructed,
    )))
    .unwrap();
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.shell_timeout_secs = 1;
    let registry = scoped_builtin_registry(&base, &installed, &config, None);
    let shell = registry.get("shell").unwrap();
    assert!(
        shell.parameters()["properties"]["timeout_secs"]["description"]
            .as_str()
            .unwrap()
            .contains("1s locally")
    );
    let ctx = swage_tool::context::MockToolContext::new("agent", "session");
    let result = shell
        .execute(serde_json::json!({"command": "sleep 2"}), &ctx)
        .await
        .unwrap();
    assert_eq!(result["timed_out"], true);
    assert_eq!(result["timeout_secs"], 1);
}

#[test]
fn sandbox_config_carries_the_session_shell_timeout_without_extending_startup() {
    let agent = AgentConfig::new("agent").with_tool_root(
        std::env::current_dir().unwrap(),
        vec![],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    for seconds in [1, 75] {
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.shell_timeout_secs = seconds;
        let roots = PolicyRoots {
            home: std::env::temp_dir().join("swage-no-home"),
            data_root: std::env::temp_dir().join("swage-no-data-root"),
            environment: Default::default(),
        };
        let config = build_sandbox_config(&agent, None, &roots, &config).unwrap();
        assert_eq!(
            config
                .tool_runtime
                .as_ref()
                .map(|settings| settings.shell_timeout_secs),
            Some(seconds),
            "the sandbox child must receive the session's configured timeout"
        );
        assert_eq!(config.tool_call_timeout, std::time::Duration::from_secs(30));
    }
}

#[test]
fn sandbox_config_skips_missing_trusted_workspace_paths() {
    let temp_dir = tempfile::tempdir().unwrap();
    let working_directory = temp_dir.path().join("work");
    let existing_workspace = temp_dir.path().join("existing");
    let missing_workspace = temp_dir.path().join("missing");
    std::fs::create_dir_all(&working_directory).unwrap();
    std::fs::create_dir_all(&existing_workspace).unwrap();

    let agent_config = AgentConfig::new("agent")
        .with_workspace(&working_directory, vec![working_directory.clone()]);
    let policy = TrustedWorkspacePolicy {
        missing: Vec::new(),
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        changes_wait: false,
        permissions: WorkspacePermissionSummary {
            has_read: true,
            has_write: true,
        },
        active_workspace: Some(TrustedWorkspacePath {
            path: working_directory,
            is_trusted: true,
            can_read: true,
            can_write: true,
        }),
        attachments: vec![
            TrustedWorkspacePath {
                path: existing_workspace.clone(),
                is_trusted: true,
                can_read: true,
                can_write: false,
            },
            TrustedWorkspacePath {
                path: missing_workspace.clone(),
                is_trusted: true,
                can_read: true,
                can_write: true,
            },
        ],
    };

    let roots = PolicyRoots {
        home: temp_dir.path().join("home"),
        data_root: temp_dir.path().join("data-root"),
        environment: Default::default(),
    };
    let sandbox_config = build_sandbox_config(
        &agent_config,
        Some(&policy),
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    let existing_workspace = sandbox_path(&existing_workspace);

    assert!(sandbox_config.read_only_paths.contains(&existing_workspace));
    assert!(!sandbox_config.write_paths.contains(&existing_workspace));
    assert!(!sandbox_config.write_paths.contains(&missing_workspace));
    assert!(!sandbox_config.read_only_paths.contains(&missing_workspace));
}

#[test]
fn a_linked_worktree_writes_its_gitdir_and_the_repository_it_belongs_to() {
    let temp_dir = tempfile::tempdir().unwrap();
    let repo = temp_dir.path().join("repo");
    let worktree = temp_dir.path().join("repo-worktree");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("HOME", temp_dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    std::fs::create_dir(&repo).unwrap();
    git(&["init", "-q", "-b", "main"], &repo);
    git(
        &[
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "root",
        ],
        &repo,
    );
    git(
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
        &repo,
    );

    // A plain checkout keeps its metadata under itself: nothing to add.
    assert!(git_metadata_outside(&sandbox_path(&repo)).is_empty());

    // The worktree's .git is a pointer: its gitdir and the repository's own
    // .git are both outside the worktree and both needed to commit.
    let outside = git_metadata_outside(&sandbox_path(&worktree));
    let repo_git = sandbox_path(&repo.join(".git"));
    assert!(
        outside
            .iter()
            .any(|path| path.starts_with(repo_git.join("worktrees"))),
        "the gitdir must be listed: {outside:?}"
    );
    assert!(
        outside.contains(&repo_git),
        "the common dir must be listed: {outside:?}"
    );

    let agent_config = AgentConfig::new("worker").with_tool_root(
        &worktree,
        vec![worktree.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let roots = PolicyRoots {
        home: temp_dir.path().join("home"),
        data_root: temp_dir.path().join("data-root"),
        environment: Default::default(),
    };
    let sandbox_config = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(sandbox_config.working_directory_is_writable());
    assert!(sandbox_config.write_paths.contains(&repo_git));
}

/// A workspace's `.git` pointer is content the sandbox can write, so the git
/// metadata it names is never the operator's grant: a pointer into a masked
/// private path — `~/.ssh`, the data root — leaves that path masked and
/// ungranted, while the workspace itself stays writable.
#[test]
fn git_metadata_under_a_masked_path_is_left_masked() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    let data_root = home.join(".swage");
    std::fs::create_dir_all(data_root.join("store")).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: data_root.clone(),
        environment: Default::default(),
    };

    for pointed_at in [ssh.clone(), data_root.join("store")] {
        let workspace = temp_dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join(".git"),
            format!("gitdir: {}\n", pointed_at.display()),
        )
        .unwrap();
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &workspace,
            vec![workspace.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let policy = build_sandbox_config(
            &agent_config,
            None,
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();
        assert!(policy.working_directory_is_writable());
        assert!(
            !policy.write_paths.contains(&sandbox_path(&pointed_at)),
            "{} is not granted by a pointer: {:?}",
            pointed_at.display(),
            policy.write_paths
        );
        assert!(
            policy
                .masked_paths
                .iter()
                .any(|mask| pointed_at.starts_with(mask)),
            "{} stays masked: {:?}",
            pointed_at.display(),
            policy.masked_paths
        );
    }
}

/// A grant that names a masked private path reopens exactly what it names:
/// the policy carries both the mask and the grant for that path, and the
/// mount layer binds the grant after the mask (the sandbox crate's own
/// test), so a workspace at `~/.ssh` is readable and writable inside while
/// a grant above the mask — the home directory — leaves it masked.
#[test]
fn a_grant_equal_to_a_masked_path_is_carried_beside_its_mask() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    let data_root = home.join(".swage");
    std::fs::create_dir_all(&data_root).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: data_root.clone(),
        environment: Default::default(),
    };

    let at_ssh = AgentConfig::new("worker").with_tool_root(
        &ssh,
        vec![ssh.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &at_ssh,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(
        policy.masked_paths.contains(&sandbox_path(&ssh)),
        "{:?}",
        policy.masked_paths
    );
    assert!(
        policy.write_paths.contains(&sandbox_path(&ssh)),
        "{:?}",
        policy.write_paths
    );

    // A data root holds its placement file from the gateway's start.
    swage_config::ProviderCallPlacement::settle(&data_root).unwrap();
    let at_root = AgentConfig::new("worker").with_tool_root(
        &data_root,
        vec![data_root.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &at_root,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(policy.masked_paths.contains(&sandbox_path(&data_root)));
    assert!(policy.write_paths.contains(&sandbox_path(&data_root)));

    let above = AgentConfig::new("worker").with_tool_root(
        &home,
        vec![home.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &above,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(policy.masked_paths.contains(&sandbox_path(&ssh)));
    assert!(
        !policy.write_paths.contains(&sandbox_path(&ssh)),
        "a grant above the mask names the home, not the private path"
    );

    // The grant's own route: a trusted workspace at `~/.ssh` held read-only
    // reopens it read-only beside its mask, and writes nothing.
    let read_only_policy = TrustedWorkspacePolicy {
        missing: Vec::new(),
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        changes_wait: false,
        permissions: WorkspacePermissionSummary {
            has_read: true,
            has_write: false,
        },
        active_workspace: Some(TrustedWorkspacePath {
            path: ssh.clone(),
            is_trusted: true,
            can_read: true,
            can_write: false,
        }),
        attachments: Vec::new(),
    };
    let policy = build_sandbox_config(
        &at_ssh,
        Some(&read_only_policy),
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(policy.masked_paths.contains(&sandbox_path(&ssh)));
    assert!(
        policy.read_only_paths.contains(&sandbox_path(&ssh)),
        "{:?}",
        policy.read_only_paths
    );
    assert!(!policy.write_paths.contains(&sandbox_path(&ssh)));
    assert!(!policy.working_directory_is_writable());
}

/// A `.git` pointer the sandbox wrote at another repository's metadata
/// grants nothing, and neither does a worktree's `commondir` rewritten to
/// name another repository: the metadata must point back at the workspace.
#[test]
fn a_pointer_at_another_repositorys_metadata_grants_nothing() {
    let temp_dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("HOME", temp_dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "{args:?}");
    };
    let mut repos = Vec::new();
    for name in ["ours", "theirs"] {
        let repo = temp_dir.path().join(name);
        std::fs::create_dir(&repo).unwrap();
        git(&["init", "-q", "-b", "main"], &repo);
        git(
            &[
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "root",
            ],
            &repo,
        );
        let worktree = temp_dir.path().join(format!("{name}-worktree"));
        git(
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
            &repo,
        );
        repos.push((repo, worktree));
    }
    let (_, our_worktree) = &repos[0];
    let (their_repo, _) = &repos[1];
    let their_git = sandbox_path(&their_repo.join(".git"));
    let their_gitdir = their_git.join("worktrees").join("theirs-worktree");
    assert!(their_gitdir.join("gitdir").is_file());

    // Our worktree's pointer rewritten at their worktree's gitdir.
    let pointer = our_worktree.join(".git");
    let original = std::fs::read_to_string(&pointer).unwrap();
    std::fs::write(&pointer, format!("gitdir: {}\n", their_gitdir.display())).unwrap();
    assert!(
        git_metadata_outside(&sandbox_path(our_worktree)).is_empty(),
        "another repository's worktree metadata does not name this workspace"
    );

    // Our own gitdir, with its commondir rewritten at their repository.
    std::fs::write(&pointer, original).unwrap();
    let our_gitdir = sandbox_path(&repos[0].0.join(".git/worktrees/ours-worktree"));
    std::fs::write(
        our_gitdir.join("commondir"),
        format!("{}\n", their_git.display()),
    )
    .unwrap();
    let outside = git_metadata_outside(&sandbox_path(our_worktree));
    assert_eq!(outside, vec![our_gitdir], "their repository is not granted");
}

/// A `.git` pointer names git metadata or nothing: a directory with no
/// `HEAD` — the home, say — is not granted, and neither is a directory
/// above a masked path, however it is dressed.
#[test]
fn a_git_pointer_at_a_directory_that_is_not_git_metadata_grants_nothing() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    let data_root = home.join(".swage");
    std::fs::create_dir_all(&data_root).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: data_root.clone(),
        environment: Default::default(),
    };
    let workspace = temp_dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    // The home: no HEAD, and above the masks.
    std::fs::write(
        workspace.join(".git"),
        format!("gitdir: {}\n", home.display()),
    )
    .unwrap();
    assert!(git_metadata_outside(&sandbox_path(&workspace)).is_empty());
    let agent_config = AgentConfig::new("worker").with_tool_root(
        &workspace,
        vec![workspace.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(
        !policy.write_paths.contains(&sandbox_path(&home)),
        "{:?}",
        policy.write_paths
    );

    // A HEAD file dressing the home as metadata still leaves it above the
    // masks, so the policy grants nothing over them.
    std::fs::write(home.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let policy = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(
        !policy.write_paths.contains(&sandbox_path(&home)),
        "{:?}",
        policy.write_paths
    );
    assert!(
        policy
            .masked_paths
            .contains(&sandbox_path(&home.join(".ssh")))
    );
}

/// A worker placement never lands in a masked private path: the model
/// chose the directory within a person's grant, and the person's grant of
/// the home is not a grant of the keys under it.
#[test]
fn a_placement_within_a_masked_private_path_is_named_for_refusal() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(ssh.join("deeper")).unwrap();
    let data_root = home.join(".swage");
    std::fs::create_dir_all(&data_root).unwrap();
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: data_root.clone(),
        environment: Default::default(),
    };
    assert_eq!(
        private_path_covering(&ssh, &roots).as_deref(),
        Some(sandbox_path(&ssh).as_path())
    );
    assert_eq!(
        private_path_covering(&ssh.join("deeper"), &roots).as_deref(),
        Some(sandbox_path(&ssh).as_path())
    );
    assert_eq!(
        private_path_covering(&data_root, &roots).as_deref(),
        Some(sandbox_path(&data_root).as_path())
    );
    let scratch = data_root.join("scratch").join("general");
    std::fs::create_dir_all(&scratch).unwrap();
    assert_eq!(
        private_path_covering(&scratch, &roots),
        None,
        "a managed workspace beneath the data root reopens only itself"
    );
    assert_eq!(private_path_covering(&project, &roots), None);
    assert_eq!(
        private_path_covering(&home, &roots),
        None,
        "the home is above the masks, not within one"
    );
}

#[test]
fn the_policy_masks_private_home_paths_and_the_data_root_and_opens_the_shared_caches() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    for dir in [".ssh", ".cache", ".cargo"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
    }
    std::fs::write(home.join(".netrc"), "x").unwrap();
    let data_root = home.join(".swage");
    std::fs::create_dir_all(&data_root).unwrap();
    let workspace = home.join("project");
    std::fs::create_dir_all(&workspace).unwrap();

    let agent_config = AgentConfig::new("worker").with_tool_root(
        &workspace,
        vec![workspace.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: data_root.clone(),
        environment: Default::default(),
    };
    let sandbox_config = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();

    let masked = &sandbox_config.masked_paths;
    assert!(
        masked.contains(&sandbox_path(&home.join(".ssh"))),
        "{masked:?}"
    );
    assert!(
        masked.contains(&sandbox_path(&home.join(".netrc"))),
        "{masked:?}"
    );
    assert!(masked.contains(&sandbox_path(&data_root)), "{masked:?}");
    assert!(
        !masked.iter().any(|path| path.ends_with(".gnupg")),
        "a private path absent from this home needs no mask: {masked:?}"
    );
    let writes = &sandbox_config.write_paths;
    assert!(
        writes.contains(&sandbox_path(&home.join(".cache"))),
        "{writes:?}"
    );
    assert!(
        writes.contains(&sandbox_path(&home.join(".cargo/registry"))),
        "{writes:?}"
    );

    // A grant beneath the data root keeps the root masked: the grant is a
    // write path the mount layer reopens on its own, deeper, so the store,
    // secrets and other sessions beside it stay hidden.
    let inside = data_root.join("scratch").join("session-1");
    std::fs::create_dir_all(&inside).unwrap();
    let granted = AgentConfig::new("worker").with_tool_root(
        &inside,
        vec![inside.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let sandbox_config = build_sandbox_config(
        &granted,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    assert!(
        sandbox_config
            .masked_paths
            .contains(&sandbox_path(&data_root))
    );
    assert!(sandbox_config.write_paths.contains(&sandbox_path(&inside)));
}

/// A cache that does not exist yet is created where its tool is installed,
/// so a first fetch can fill it; one whose tool is absent is not created.
#[test]
fn absent_shared_caches_are_created_for_installed_tools_only() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let roots = PolicyRoots {
        home: home.clone(),
        data_root: home.join(".swage"),
        environment: Default::default(),
    };
    let caches = crate::turn::dispatcher::shared_caches(&roots, &[], |tool| tool == "npm");

    assert!(home.join(".npm").is_dir());
    assert!(
        home.join(".cache").is_dir(),
        "every tool's cache is created"
    );
    assert!(!home.join(".cargo").exists(), "no cargo, no ~/.cargo");
    assert!(!home.join("go").exists());
    assert_eq!(
        caches,
        vec![
            sandbox_path(&home.join(".cache")),
            sandbox_path(&home.join(".npm"))
        ]
    );
}

/// Where the operator keeps Cargo's home elsewhere (`CARGO_HOME`), that is
/// the cache the sandbox writes and the place its tokens are masked.
#[test]
fn cargo_home_elsewhere_is_the_cache_granted_and_its_tokens_are_masked() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let cargo_home = temp_dir.path().join("tools").join("cargo");
    std::fs::create_dir_all(&cargo_home).unwrap();
    std::fs::write(cargo_home.join("credentials.toml"), "token").unwrap();
    let workspace = home.join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: home.join(".swage"),
        environment: [("CARGO_HOME", cargo_home.clone())].into(),
    };
    let agent_config = AgentConfig::new("worker").with_tool_root(
        &workspace,
        vec![workspace.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();

    for cache in ["registry", "git"] {
        assert!(
            policy
                .write_paths
                .contains(&sandbox_path(&cargo_home.join(cache))),
            "{cache}: {:?}",
            policy.write_paths
        );
    }
    assert!(
        !policy.write_paths.contains(&sandbox_path(&cargo_home)),
        "Cargo's home beyond its caches stays read-only: {:?}",
        policy.write_paths
    );
    assert!(
        policy
            .masked_paths
            .contains(&sandbox_path(&cargo_home.join("credentials.toml"))),
        "{:?}",
        policy.masked_paths
    );
    assert!(
        !home.join(".cargo").exists(),
        "~/.cargo is not Cargo's home here"
    );
}

/// Registry tokens are masked, the one inside the writable cargo cache
/// included.
#[test]
fn registry_credentials_are_masked_even_inside_a_writable_cache() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    std::fs::create_dir_all(home.join(".cargo")).unwrap();
    std::fs::write(home.join(".cargo/credentials.toml"), "token").unwrap();
    std::fs::write(home.join(".npmrc"), "//registry/:_authToken=x").unwrap();
    let workspace = home.join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: home.join(".swage"),
        environment: Default::default(),
    };
    let agent_config = AgentConfig::new("worker").with_tool_root(
        &workspace,
        vec![workspace.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();

    for private in [".cargo/credentials.toml", ".npmrc"] {
        assert!(
            policy
                .masked_paths
                .contains(&sandbox_path(&home.join(private))),
            "{private}: {:?}",
            policy.masked_paths
        );
    }
}

/// Of `~/.ssh`, what ssh needs to reach a forge through the operator's
/// agent reopens read-only through the mask; the private keys stay hidden.
#[test]
fn the_ssh_files_that_hold_no_key_reopen_read_only_and_the_keys_stay_masked() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    for file in ["config", "known_hosts", "id_ed25519", "id_ed25519.pub"] {
        std::fs::write(ssh.join(file), "x").unwrap();
    }
    let workspace = home.join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = PolicyRoots {
        home: home.clone(),
        data_root: home.join(".swage"),
        environment: Default::default(),
    };
    let agent_config = AgentConfig::new("worker").with_tool_root(
        &workspace,
        vec![workspace.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let mut policy = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();

    assert!(policy.masked_paths.contains(&sandbox_path(&ssh)));
    let ssh = sandbox_path(&ssh);
    let reopened: Vec<_> = policy
        .read_only_paths
        .iter()
        .filter(|path| path.starts_with(&ssh))
        .collect();
    assert_eq!(
        reopened,
        vec![
            &ssh.join("config"),
            &ssh.join("id_ed25519.pub"),
            &ssh.join("known_hosts"),
        ]
    );
    assert!(!policy.write_paths.iter().any(|path| path.starts_with(&ssh)));
    assert!(SandboxedSsh::for_directory(&policy, &ssh).is_some());
    policy.read_only_paths.push(ssh.clone());
    assert!(SandboxedSsh::for_directory(&policy, &ssh).is_none());
    policy.read_only_paths.pop();
    policy.write_paths.push(ssh.clone());
    assert!(SandboxedSsh::for_directory(&policy, &ssh).is_none());
}

/// A shipped skill's files live beneath the masked data root; the policy
/// reopens all of them to read and run, and none to write.
#[test]
fn the_shipped_skills_are_readable_beneath_the_masked_data_root() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let data_root = home.join(".swage");
    let skill = crate::shipped_skill_projection::skill_dir(&data_root, "project-docs");
    std::fs::create_dir_all(&skill).unwrap();
    let workspace = home.join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let roots = PolicyRoots {
        home,
        data_root: sandbox_path(&data_root),
        environment: Default::default(),
    };
    let agent_config = AgentConfig::new("worker").with_tool_root(
        &workspace,
        vec![workspace.clone()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    let policy = build_sandbox_config(
        &agent_config,
        None,
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();

    let shipped = sandbox_path(&crate::shipped_skill_projection::root(&data_root));
    assert!(policy.masked_paths.contains(&sandbox_path(&data_root)));
    assert!(policy.read_only_paths.contains(&shipped));
    assert!(
        !policy
            .write_paths
            .iter()
            .any(|path| shipped.starts_with(path) || path.starts_with(&shipped))
    );
}

/// What stands around provider calls is placed only at the machine: under a
/// grant that reaches it, the data root's own included, a command sees the
/// placement read-only; without one it stays behind the data root's mask.
#[test]
fn the_placement_around_provider_calls_is_never_writable_in_the_sandbox() {
    let temp_dir = tempfile::tempdir().unwrap();
    let home = temp_dir.path().join("home");
    let data_root = home.join(".swage");
    std::fs::create_dir_all(&data_root).unwrap();
    let placement = swage_config::ProviderCallPlacement::path(&data_root);
    std::fs::write(&placement, "wrappers = []\n").unwrap();
    let project = home.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let roots = PolicyRoots {
        home,
        data_root: sandbox_path(&data_root),
        environment: Default::default(),
    };
    let policy_with_root = |root: &std::path::Path| {
        let agent_config = AgentConfig::new("worker").with_tool_root(
            root,
            vec![root.to_path_buf()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        build_sandbox_config(
            &agent_config,
            None,
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap()
    };
    let placement = sandbox_path(&placement);

    let granted = policy_with_root(&data_root);
    assert!(
        granted
            .write_paths
            .iter()
            .any(|path| placement.starts_with(path)),
        "the data root is granted: {:?}",
        granted.write_paths
    );
    assert!(granted.read_only_paths.contains(&placement));

    let elsewhere = policy_with_root(&project);
    assert!(elsewhere.masked_paths.contains(&sandbox_path(&data_root)));
    assert!(!elsewhere.read_only_paths.contains(&placement));

    // Where nothing can be held at the path — the file is missing, is a
    // link, or has a second name a command could write it through — a
    // command granted the data root is not started; one granted elsewhere
    // still is.
    let refused = |what: &str| {
        let agent_config = AgentConfig::new("worker").with_tool_root(
            &data_root,
            vec![data_root.clone()],
            crate::turn::ToolRootSource::ManagedScratch,
        );
        let error = build_sandbox_config(
            &agent_config,
            None,
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .expect_err(what);
        assert!(error.to_string().contains(what), "{error}");
        policy_with_root(&project);
    };
    let linked = project.join("placed.toml");
    std::fs::write(&linked, "wrappers = []\n").unwrap();
    std::fs::remove_file(&placement).unwrap();
    std::os::unix::fs::symlink(&linked, &placement).unwrap();
    refused("is a link");
    std::fs::remove_file(&placement).unwrap();
    refused("is missing");
    std::fs::hard_link(&linked, &placement).unwrap();
    refused("has another name");
}

/// The network a sandboxed command reaches follows the setting: the host's
/// by default, its own namespace when the person confines it or puts it
/// behind the recording proxy.
#[test]
fn the_sandbox_shares_the_host_network_unless_the_setting_confines_it() {
    let workspace = tempfile::tempdir().unwrap();
    let roots = PolicyRoots {
        home: workspace.path().join("home"),
        data_root: workspace.path().join("data-root"),
        environment: Default::default(),
    };
    // The grant reaches the data root, which holds its placement file from
    // the gateway's start.
    std::fs::create_dir_all(&roots.data_root).unwrap();
    swage_config::ProviderCallPlacement::settle(&roots.data_root).unwrap();
    let agent_config = AgentConfig::new("worker").with_tool_root(
        workspace.path(),
        vec![workspace.path().to_path_buf()],
        crate::turn::ToolRootSource::ManagedScratch,
    );
    for (network, shared) in [
        (swage_config::SandboxNetwork::Open, true),
        (swage_config::SandboxNetwork::None, false),
        (swage_config::SandboxNetwork::Proxy, false),
    ] {
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.network = network;
        let policy = build_sandbox_config(&agent_config, None, &roots, &config).unwrap();
        assert_eq!(policy.host_network, shared, "{network:?}");
    }
    assert_eq!(
        swage_config::ResolvedConfig::default().sandbox.network,
        swage_config::SandboxNetwork::Open
    );
}

#[test]
fn worker_placement_replaces_other_filesystem_authority() {
    let temp_dir = tempfile::tempdir().unwrap();
    let placement = temp_dir.path().join("placement");
    let sibling_workspace = temp_dir.path().join("sibling");
    let approved_location = temp_dir.path().join("approved");
    std::fs::create_dir_all(&placement).unwrap();
    std::fs::create_dir_all(&sibling_workspace).unwrap();
    std::fs::create_dir_all(&approved_location).unwrap();

    let agent_config =
        AgentConfig::new("worker").with_workspace(&placement, vec![placement.clone()]);
    let mut policy = TrustedWorkspacePolicy {
        missing: Vec::new(),
        read_only_limits: Vec::new(),
        remembered_locations: Vec::new(),
        changes_wait: false,
        permissions: WorkspacePermissionSummary {
            has_read: true,
            has_write: true,
        },
        active_workspace: None,
        attachments: vec![TrustedWorkspacePath {
            path: sibling_workspace.clone(),
            is_trusted: true,
            can_read: true,
            can_write: true,
        }],
    };
    let metadata = serde_json::json!({
        "worker_placement_cwd": placement,
        "worker_placement_can_write": false,
    });

    apply_worker_placement_permission(&mut policy, &agent_config, Some(&metadata));

    assert!(policy.attachments.is_empty());
    let roots = PolicyRoots {
        home: temp_dir.path().join("home"),
        data_root: temp_dir.path().join("data-root"),
        environment: Default::default(),
    };
    let sandbox_config = build_sandbox_config(
        &agent_config,
        Some(&policy),
        &roots,
        &swage_config::ResolvedConfig::default(),
    )
    .unwrap();
    let placement = sandbox_path(&placement);
    let sibling_workspace = sandbox_path(&sibling_workspace);
    assert!(sandbox_config.read_only_paths.contains(&placement));
    assert!(!sandbox_config.working_directory_is_writable());
    assert!(!sandbox_config.read_only_paths.contains(&sibling_workspace));
    assert!(!sandbox_config.write_paths.contains(&sibling_workspace));

    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        topic_id: None,
        ..Default::default()
    };
    let answers = answers_at(
        &place,
        location_question(&approved_location, LocationAccess::Write),
        RememberedFor::Everywhere,
    );
    let mut allowed_paths = vec![placement.clone()];
    append_remembered_write_locations(&mut allowed_paths, &answers, Some(&metadata));
    assert_eq!(allowed_paths, vec![placement]);
}

/// A worker's commands write where the attached folder nearest to a file lets
/// agents write: in a folder attached inside its directory, and not in one
/// made read-only since the worker was placed.
#[test]
fn a_placed_worker_keeps_the_access_of_the_folders_nearest_to_its_files() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let project = root.join("project");
    let reference = project.join("reference");
    let output = reference.join("output");
    let part = reference.join("part");
    std::fs::create_dir_all(&output).unwrap();
    std::fs::create_dir_all(&part).unwrap();
    let roots = PolicyRoots {
        home: root.join("home"),
        data_root: root.join("data-root"),
        environment: Default::default(),
    };
    let attached = |path: &Path| TrustedWorkspacePath {
        path: path.to_path_buf(),
        is_trusted: true,
        can_read: true,
        can_write: path != reference,
    };
    for (placement, writes, reads) in [
        (&project, vec![&project, &output], vec![&reference]),
        (&reference, vec![&output], vec![&reference]),
        (&part, vec![], vec![&part]),
    ] {
        let agent_config =
            AgentConfig::new("worker").with_workspace(placement, vec![placement.clone()]);
        // The folder inside the read-only one is the topic's working folder.
        let mut policy = TrustedWorkspacePolicy {
            active_workspace: Some(attached(&output)),
            attachments: vec![attached(&project), attached(&reference)],
            read_only_limits: vec![reference.clone()],
            ..Default::default()
        };
        apply_worker_placement_permission(
            &mut policy,
            &agent_config,
            Some(&serde_json::json!({
                "worker_placement_cwd": placement,
                "worker_placement_can_write": true,
            })),
        );
        let sandbox = build_sandbox_config(
            &agent_config,
            Some(&policy),
            &roots,
            &swage_config::ResolvedConfig::default(),
        )
        .unwrap();
        for folder in [&project, &reference, &output, &part] {
            assert_eq!(
                sandbox.write_paths.contains(folder),
                writes.contains(&folder),
                "{} writes {}",
                placement.display(),
                folder.display()
            );
        }
        for folder in reads {
            assert!(
                sandbox.read_only_paths.contains(folder),
                "{} reads {}",
                placement.display(),
                folder.display()
            );
        }
    }
}
