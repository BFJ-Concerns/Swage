use super::*;

const BUNDLE: &str = "[tools.bundles]\nreview = ['shell']\n";

fn rename(state: &AppState, from: &str, to: Option<&str>) -> SaveSettingsRequest {
    let mut request = succession_settings_request(None);
    let mut tools = state.active_config().runtime.tools;
    let rules = &mut tools.permissions;
    let members = rules.bundles.remove(from).unwrap();
    if let Some(to) = to {
        rules.bundles.insert(to.into(), members);
        for name in rules.allow.iter_mut().chain(&mut rules.deny) {
            if name == from {
                *name = to.into();
            }
        }
    }
    request.runtime.tools = Some(tools_save(tools));
    request
}

async fn refused(state: &AppState, request: SaveSettingsRequest, rule: &str, name: &str) -> String {
    let path = global_config_path(&state.config_root);
    let file = std::fs::read(&path).unwrap();
    let before = state.active_config().runtime.tools.permissions;
    let error = save_settings(state, request)
        .await
        .expect_err("unsafe edit saved");
    assert!(
        error.message().contains(rule) && error.message().contains(name),
        "{error:?}"
    );
    assert_eq!(std::fs::read(path).unwrap(), file);
    assert_eq!(state.active_config().runtime.tools.permissions, before);
    error.message().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_denial_follows_no_install_rename() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let dir = home.path().join("topics/orchard");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "[tools]\ndeny = ['review']").unwrap();
    refused(
        &state,
        rename(&state, "review", Some("checks")),
        "deny",
        "review",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_grant_does_not_acquire_a_bundle() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let dir = ScopeLocation::General.agent_dir(home.path(), "coder");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "[tools]\nallow = ['checks']").unwrap();
    refused(
        &state,
        rename(&state, "review", Some("checks")),
        "allow",
        "checks",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrelated_rename_accepts_an_agent_supplied_model() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let dir = home.path().join("topics/orchard");
    let agent = dir.join("agents/coder");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(dir.join("config.toml"), "[models]\ndefault = 'own'").unwrap();
    std::fs::write(agent.join("config.toml"), "[providers.entries.local]\nprotocol='openai'\nbase_url='http://127.0.0.1:65535/v1'\n[models.entries.own]\nprovider_id='local'\nmodel_id='plain'").unwrap();
    swage_config::overlay_scope_configuration(
        state.active_config(),
        home.path(),
        &ScopeLocation::topic("orchard"),
        Some("coder"),
    )
    .unwrap();
    save_settings(&state, rename(&state, "review", Some("checks")))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_approval_keeps_its_bundle() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    std::fs::write(
        global_config_path(home.path()),
        format!("[tools]\nrequire_approval=['review']\n{BUNDLE}"),
    )
    .unwrap();
    for to in [None, Some("checks")] {
        let message = refused(
            &state,
            rename(&state, "review", to),
            "require_approval",
            "review",
        )
        .await;
        assert!(
            message.contains(&global_config_path(home.path()).display().to_string()),
            "{message}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_removal_or_rename_does_not_drop_a_new_member() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let original = state.active_config().runtime.tools;
    let mut tools = original.clone();
    tools
        .permissions
        .bundles
        .get_mut("review")
        .unwrap()
        .push("file_edit".into());
    let mut save = succession_settings_request(None);
    save.runtime.tools = Some(tools_save(tools));
    save_settings(&state, save).await.unwrap();
    for to in [None, Some("checks")] {
        let mut edit = rename(&state, "review", to);
        let mut stale = original.clone();
        let members = stale.permissions.bundles.remove("review").unwrap();
        if let Some(name) = to {
            stale.permissions.bundles.insert(name.into(), members);
        }
        edit.runtime.tools = Some(tools_save(stale));
        edit.runtime_baseline =
            Some(serde_json::from_value(json!({"tools":tools_update(original.clone())})).unwrap());
        refused(&state, edit, "review", "changed").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_python_still_has_a_name() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        "[tools]\nallow=['review']\n[tools.python_execute]\nenabled=false\n[tools.bundles]\nreview=['shell']",
    );
    let choices = choices::read(&state).await.unwrap();
    assert!(
        choices
            .unavailable_tool_names
            .unwrap_or_default()
            .contains(&"python_execute".into())
    );
    refused(
        &state,
        rename(&state, "review", Some("python_execute")),
        "allow",
        "python_execute",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_installed_after_reading_the_rules_keeps_its_denial() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        "[tools]\ndeny=['echo']\n[tools.bundles]\necho=['shell']",
    );
    let edit = rename(&state, "echo", Some("checks"));
    let source = home.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("plugin.toml"),
        r#"
name="echo"
version="1.0.0"
description="Echo"
script="plugin.js"
grants=["tools"]
[[provides.tools]]
name="echo"
description="Echo a value."
parameters={type="object"}
"#,
    )
    .unwrap();
    std::fs::write(
        source.join("plugin.js"),
        r#"swage.provide.tool("echo", p => p);"#,
    )
    .unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();
    assert!(state.tool_names().contains("echo"));
    refused(&state, edit, "deny", "echo").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_safe_rename_moves_grants_and_denials_and_survives_restart() {
    let home = SwageHomeGuard::new();
    for list in ["allow", "deny"] {
        let state = state_from_file(&home, &format!("[tools]\n{list}=['review']\n{BUNDLE}"));
        save_settings(&state, rename(&state, "review", Some("checks")))
            .await
            .unwrap();
        let rules = state.active_config().runtime.tools.permissions;
        assert_eq!(
            rules,
            swage_config::load_running_config_from(home.path())
                .unwrap()
                .runtime
                .tools
                .permissions
        );
        assert_eq!(rules.bundles["checks"], ["shell"]);
        assert_eq!(
            if list == "allow" {
                rules.allow
            } else {
                rules.deny
            },
            ["checks"]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inherited_grant_cannot_follow_a_rename_onto_a_local_definition() {
    for rule in ["allow", "deny"] {
        check_inherited_rule_location(rule, "topics/orchard").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_bundle_conflict_names_the_installation_rule() {
    for rule in ["deny", "allow"] {
        for dir in ["topics/orchard/agents/coder", "general/agents/coder"] {
            check_inherited_rule_location(rule, dir).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_bundle_conflict_names_the_nearest_override_per_list() {
    for rule in ["allow", "deny"] {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, BUNDLE);
        let topic = home.path().join("topics/orchard");
        let agent = topic.join("agents/coder");
        std::fs::create_dir_all(&agent).unwrap();
        let source = topic.join("config.toml");
        // Naming both bundles keeps the topic's list stable. Only the
        // agent defines a different bundle at the destination.
        std::fs::write(&source, format!("[tools]\n{rule}=['review','checks']")).unwrap();
        let other = if rule == "allow" { "deny" } else { "allow" };
        let conflict = agent.join("config.toml");
        std::fs::write(
            &conflict,
            format!("[tools]\n{other}=[]\n[tools.bundles]\nchecks=['file_edit']"),
        )
        .unwrap();
        check_rule_location(&state, rule, &source, &conflict).await;
    }
}

async fn check_inherited_rule_location(rule: &str, dir: &str) {
    let home = SwageHomeGuard::new();
    let install = global_config_path(home.path());
    let state = state_from_file(&home, &format!("[tools]\n{rule}=['review']\n{BUNDLE}"));
    let dir = home.path().join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let conflict = dir.join("config.toml");
    std::fs::write(&conflict, "[tools.bundles]\nchecks = ['file_edit']").unwrap();
    check_rule_location(&state, rule, &install, &conflict).await;
}

async fn check_rule_location(
    state: &AppState,
    rule: &str,
    source: &std::path::Path,
    conflict: &std::path::Path,
) {
    let message = refused(
        state,
        rename(state, "review", Some("checks")),
        rule,
        "checks",
    )
    .await;
    assert!(
        message.contains(&format!("tools.{rule} rule in {}", source.display())),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "Bundle 'checks' is defined in {}",
            conflict.display()
        )),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_rule_removed_from_the_file_is_identified_in_settings() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, &format!("[tools]\nallow=['review']\n{BUNDLE}"));
    let install = global_config_path(home.path());
    std::fs::write(&install, BUNDLE).unwrap();
    for to in [None, Some("checks")] {
        let message = refused(
            &state,
            rename(&state, "review", to),
            "allow",
            to.unwrap_or("review"),
        )
        .await;
        assert!(message.contains("Settings → Tools"), "{message}");
        assert!(
            !message.contains(&install.display().to_string()),
            "{message}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_approval_removed_from_the_file_points_to_security() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        &format!("[tools]\nrequire_approval=['review']\n{BUNDLE}"),
    );
    let install = global_config_path(home.path());
    std::fs::write(&install, BUNDLE).unwrap();
    let message = refused(
        &state,
        rename(&state, "review", Some("checks")),
        "require_approval",
        "review",
    )
    .await;
    assert!(message.contains("Settings → Security"), "{message}");
    assert!(
        !message.contains(&install.display().to_string()),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_for_the_destination_does_not_gain_members() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        &format!("[tools]\nrequire_approval=['checks']\n{BUNDLE}"),
    );
    refused(
        &state,
        rename(&state, "review", Some("checks")),
        "require_approval",
        "checks",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_member_is_not_lost_to_a_rename() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    std::fs::write(
        global_config_path(home.path()),
        "[tools.bundles]\nreview=['shell','file_edit']",
    )
    .unwrap();
    refused(
        &state,
        rename(&state, "review", Some("checks")),
        "review",
        "changed",
    )
    .await;
}

const TWO_BUNDLES: &str = "[tools.bundles]\nreading=['file_read']\nwriting=['file_edit']\n";

// The page keeps its original reading and the unsaved draft after a refusal.
fn bundle_draft(state: &AppState, bundles: &[(&str, &[&str])]) -> SaveSettingsRequest {
    let mut request = succession_settings_request(None);
    let mut tools = state.active_config().runtime.tools;
    request.runtime_baseline =
        Some(serde_json::from_value(json!({"tools":tools_update(tools.clone())})).unwrap());
    tools.permissions.bundles = bundles
        .iter()
        .map(|(name, members)| {
            (
                (*name).to_owned(),
                members.iter().map(|tool| (*tool).to_owned()).collect(),
            )
        })
        .collect();
    request.runtime.tools = Some(tools_save(tools));
    request
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_rename_cannot_reuse_a_name_a_scope_still_needs() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let topic = home.path().join("topics/orchard");
    for dir in [
        topic.clone(),
        topic.join("agents/coder"),
        ScopeLocation::General.agent_dir(home.path(), "coder"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        for list in ["deny", "allow", "require_approval"] {
            std::fs::write(&file, format!("[tools]\n{list}=['reading']")).unwrap();
            let first = bundle_draft(
                &state,
                &[("looking", &["file_read"]), ("writing", &["file_edit"])],
            );
            let message = refused(&state, first, list, "reading").await;
            assert!(message.contains(&file.display().to_string()), "{message}");
            let second = bundle_draft(
                &state,
                &[("looking", &["file_read"]), ("reading", &["file_edit"])],
            );
            refused(&state, second, list, "reading").await;
        }
        std::fs::remove_file(file).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recreating_a_renamed_bundle_cannot_empty_a_topic_denial() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(topic.join("config.toml"), "[tools]\ndeny=['reading']").unwrap();
    let edit = bundle_draft(
        &state,
        &[
            ("looking", &["file_read"]),
            ("reading", &[]),
            ("writing", &["file_edit"]),
        ],
    );
    refused(&state, edit, "deny", "reading").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swapping_names_cannot_redirect_a_pending_approval() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    std::fs::write(
        global_config_path(home.path()),
        format!("[tools]\nrequire_approval=['reading']\n{TWO_BUNDLES}"),
    )
    .unwrap();
    let edit = bundle_draft(
        &state,
        &[("reading", &["file_edit"]), ("writing", &["file_read"])],
    );
    refused(&state, edit, "require_approval", "reading").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reusing_a_name_does_not_hide_a_concurrent_membership_change() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let edit = bundle_draft(
        &state,
        &[("looking", &["file_read"]), ("reading", &["file_edit"])],
    );
    std::fs::write(
        global_config_path(home.path()),
        TWO_BUNDLES.replace("'file_read'", "'file_read', 'url_fetch'"),
    )
    .unwrap();
    refused(&state, edit, "reading", "changed").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_membership_edit_can_still_change_a_bundle_used_in_a_topic() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(topic.join("config.toml"), "[tools]\ndeny=['reading']").unwrap();
    let edit = bundle_draft(
        &state,
        &[("reading", &["url_fetch"]), ("writing", &["file_edit"])],
    );
    let saved = save_settings(&state, edit).await.unwrap();
    assert_eq!(
        saved.runtime.tools.permissions.bundles["reading"],
        ["url_fetch"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_the_old_bundle_does_not_let_the_destination_take_over_an_agent_rule() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let dir = ScopeLocation::General.agent_dir(home.path(), "coder");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), "[tools]\nallow=['looking']").unwrap();
    let edit = bundle_draft(
        &state,
        &[
            ("reading", &["file_read"]),
            ("writing", &["file_edit"]),
            ("looking", &["file_read"]),
        ],
    );
    refused(&state, edit, "allow", "looking").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_bundle_can_be_added_to_a_new_allow_rule_in_the_same_save() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let mut edit = bundle_draft(
        &state,
        &[
            ("reading", &["file_read"]),
            ("writing", &["file_edit"]),
            ("looking", &["url_fetch"]),
        ],
    );
    edit.runtime.tools.as_mut().unwrap().permissions.allow = vec!["looking".into()];
    let saved = save_settings(&state, edit).await.unwrap();
    assert_eq!(saved.runtime.tools.permissions.allow, ["looking"]);
    assert_eq!(
        saved.runtime.tools.permissions.bundles["looking"],
        ["url_fetch"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_definition_can_keep_the_rule_unchanged_through_two_renames() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(
        topic.join("config.toml"),
        "[tools]\ndeny=['reading']\n[tools.bundles]\nreading=['shell']",
    )
    .unwrap();
    let edit = bundle_draft(
        &state,
        &[("looking", &["file_read"]), ("reading", &["file_edit"])],
    );
    let saved = save_settings(&state, edit).await.unwrap();
    assert_eq!(
        saved.runtime.tools.permissions.bundles["reading"],
        ["file_edit"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_edits_to_two_membership_lists_still_save_together() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(
        topic.join("config.toml"),
        "[tools]\ndeny=['reading']\nallow=['writing']",
    )
    .unwrap();
    let edit = bundle_draft(
        &state,
        &[
            ("reading", &["url_fetch"]),
            ("writing", &["file_edit", "shell"]),
        ],
    );
    let saved = save_settings(&state, edit).await.unwrap();
    assert_eq!(
        saved.runtime.tools.permissions.bundles["reading"],
        ["url_fetch"]
    );
    assert_eq!(
        saved.runtime.tools.permissions.bundles["writing"],
        ["file_edit", "shell"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_membership_edits_can_save_with_a_bundle_added_or_removed() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, &format!("[tools]\ndeny=['review']\n{BUNDLE}"));
    for add in [true, false] {
        let edit = if add {
            bundle_draft(
                &state,
                &[
                    ("review", &["shell", "file_edit"]),
                    ("reading", &["file_read"]),
                ],
            )
        } else {
            bundle_draft(&state, &[("review", &["shell"])])
        };
        let saved = save_settings(&state, edit).await.unwrap();
        let bundles = saved.runtime.tools.permissions.bundles;
        assert_eq!(bundles.contains_key("reading"), add);
        assert_eq!(bundles["review"].contains(&"file_edit".to_owned()), add);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_membership_edit_cannot_restore_a_removed_or_renamed_bundle() {
    for destination in [None, Some("checking")] {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, BUNDLE);
        let stale = bundle_draft(&state, &[("review", &["shell", "file_read"])]);
        save_settings(&state, rename(&state, "review", destination))
            .await
            .unwrap();
        refused(&state, stale, "review", "removed").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_membership_edit_cannot_restore_a_bundle_removed_in_the_file() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let edit = bundle_draft(&state, &[("review", &["shell", "file_read"])]);
    std::fs::write(global_config_path(home.path()), "[tools.bundles]\n").unwrap();
    refused(&state, edit, "review", "removed").await;
}

const OVERLAPPING: &str =
    "[tools.bundles]\nreading=['file_read','shell']\nwriting=['file_read']\nthird=['url_fetch']\n";

fn smaller_replacements(state: &AppState) -> [SaveSettingsRequest; 2] {
    // Move writing to reading, either leaving third alone or renaming it
    // to writing in the same save.
    ["third", "writing"].map(|name| {
        bundle_draft(
            state,
            &[("reading", &["file_read"]), (name, &["url_fetch"])],
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_smaller_bundle_cannot_take_the_name_of_a_scoped_rule() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, OVERLAPPING);
    for dir in [
        "topics/orchard",
        "topics/orchard/agents/coder",
        "general",
        "general/agents/coder",
    ] {
        let directory = home.path().join(dir);
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("config.toml");
        for rule in ["deny", "allow", "require_approval"] {
            std::fs::write(&file, format!("[tools]\n{rule}=['reading']")).unwrap();
            // After a refused removal, rename writing to reading. It brings
            // no new tool to reading, but the rule would stop covering shell.
            let removal = bundle_draft(
                &state,
                &[("writing", &["file_read"]), ("third", &["url_fetch"])],
            );
            refused(&state, removal, rule, "reading").await;
            let location = format!("tools.{rule} rule in {}", file.display());
            for edit in smaller_replacements(&state) {
                refused(&state, edit, &location, "reading").await;
            }
        }
        std::fs::remove_file(file).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_smaller_bundle_cannot_take_the_name_of_an_installation_rule() {
    let home = SwageHomeGuard::new();
    let file = global_config_path(home.path());
    let path = file.display().to_string();
    for (rule, page) in [
        ("deny", "Settings → Tools"),
        ("allow", "Settings → Tools"),
        ("require_approval", "Settings → Security"),
    ] {
        let with_rule = format!("[tools]\n{rule}=['reading']\n{OVERLAPPING}");
        let both = with_rule.as_str();
        for (running, stored, source) in [
            (both, both, path.as_str()),
            (both, OVERLAPPING, page),
            (OVERLAPPING, both, path.as_str()),
        ] {
            let state = state_from_file(&home, running);
            std::fs::write(&file, stored).unwrap();
            let location = format!("tools.{rule} rule in {source}");
            for edit in smaller_replacements(&state) {
                refused(&state, edit, &location, "reading").await;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_a_bundle_with_a_subset_checks_for_concurrent_edits() {
    for running in [false, true] {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, OVERLAPPING);
        let stale = smaller_replacements(&state);
        if running {
            let change = bundle_draft(
                &state,
                &[
                    ("reading", &["file_read", "shell", "url_fetch"]),
                    ("writing", &["file_read"]),
                    ("third", &["url_fetch"]),
                ],
            );
            save_settings(&state, change).await.unwrap();
        } else {
            std::fs::write(
                global_config_path(home.path()),
                OVERLAPPING.replace("'shell'", "'shell','url_fetch'"),
            )
            .unwrap();
        }
        for edit in stale {
            refused(&state, edit, "reading", "changed").await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_change_cannot_hide_a_rename_by_reusing_its_source_name() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, OVERLAPPING);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    let file = topic.join("config.toml");
    std::fs::write(&file, "[tools]\ndeny=['reading']").unwrap();
    let before = state.active_config().runtime.tools.permissions;
    // Moving third to writing removes a name. Giving writing new tools
    // instead leaves every name present. Both replace reading with writing.
    for bundles in [
        json!({"reading":["file_read"], "writing":["url_fetch"], "third":null}),
        json!({"reading":["file_read"], "writing":["file_edit"]}),
    ] {
        let change = json!({"tools":{"bundles":bundles}});
        let error = apply_settings_change(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            ChangeMadeBy::Person,
            change.as_object().unwrap().clone(),
        )
        .await
        .expect_err("the topic would stop denying shell");
        let location = format!("tools.deny rule in {}", file.display());
        assert_eq!(error.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(error.message().contains(&location), "{error:?}");
        assert!(error.message().contains("reading"), "{error:?}");
        assert_eq!(state.active_config().runtime.tools.permissions, before);
        assert_eq!(
            std::fs::read_to_string(global_config_path(home.path())).unwrap(),
            OVERLAPPING
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_name_in_a_rename_chain_is_checked_even_when_no_bundle_gains_a_tool() {
    let home = SwageHomeGuard::new();
    let initial = "[tools.bundles]\na=['shell','file_read','url_fetch']\nb=['file_read','url_fetch']\nc=['file_read']\nd=[]\n";
    let state = state_from_file(&home, initial);
    let dir = ScopeLocation::General.agent_dir(home.path(), "coder");
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(
            dir.join("config.toml"),
            format!("[tools]\nallow=['{name}']"),
        )
        .unwrap();
        let edit = bundle_draft(
            &state,
            &[
                ("a", &["url_fetch", "file_read"]),
                ("b", &["file_read"]),
                ("c", &[]),
            ],
        );
        refused(&state, edit, "tools.allow", &format!("({name})")).await;
    }
}
