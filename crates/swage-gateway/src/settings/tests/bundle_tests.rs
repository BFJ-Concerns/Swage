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
            let second = bundle_draft(
                &state,
                &[("looking", &["file_read"]), ("reading", &["file_edit"])],
            );
            let message = refused(&state, second, list, "reading").await;
            assert!(message.contains(&file.display().to_string()), "{message}");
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

// ---- Rules in topics' files and in definitions ----

async fn define_agent(state: &AppState, id: &str, permissions: serde_json::Value) {
    let definition = serde_json::from_value(json!({
        "id": id, "topic_id": null, "display_name": "Joiner", "description": "",
        "instructions": "", "model_id": null, "tool_permissions": permissions, "skills": [],
        "output_schema": null, "output_max_retries": null, "light_work": false,
    }))
    .unwrap();
    crate::service::upsert_agent_definition(state, definition, "test", None)
        .await
        .unwrap();
}

async fn define_task(state: &AppState, id: &str, permissions: serde_json::Value) {
    let definition = serde_json::from_value(json!({
        "id": id, "instructions": "Do it.", "model_id": null,
        "tool_permissions": permissions, "output_schema": null, "output_max_retries": null,
    }))
    .unwrap();
    crate::service::upsert_task_definition(state, definition, "test", None)
        .await
        .unwrap();
}

/// What an agent in a scope may call, as its turn decides it.
async fn may_call(state: &AppState, scope: &ScopeLocation, agent: &str, tool: &str) -> bool {
    let general = state.topic_store.general_scope().await.unwrap().id;
    let config = crate::turn::load_agent_config(state, scope, agent, general, None)
        .await
        .unwrap();
    allowed(state, &config, tool)
}

fn allowed(state: &AppState, config: &swage_config::ResolvedConfig, tool: &str) -> bool {
    let rules = crate::turn::expanded_permissions(
        &config.runtime.tools.permissions,
        &state.active_config().runtime.tools.permissions,
        &state.tool_names(),
    );
    swage_tool::permission::check_permission(&rules, tool).is_ok()
}

fn denying(bundle: &str) -> serde_json::Value {
    json!({"allow": ["*"], "deny": [bundle], "bundles": {}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_definitions_deny_rule_withholds_a_bundle_from_settings() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    define_agent(&state, "joiner", denying("reading")).await;
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "file_read").await);
    assert!(may_call(&state, &ScopeLocation::General, "joiner", "file_edit").await);
    // The bundle is read as it stands, so a tool added to it is withheld too.
    let edit = bundle_draft(
        &state,
        &[
            ("reading", &["file_read", "shell"]),
            ("writing", &["file_edit"]),
        ],
    );
    assert!(may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
    save_settings(&state, edit).await.unwrap();
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tasks_deny_rule_withholds_a_bundle_whatever_the_agent_narrowed_first() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    define_task(
        &state,
        "look",
        json!({"allow": ["*"], "deny": ["reading"], "bundles": {}, "require_approval": []}),
    )
    .await;
    define_agent(
        &state,
        "joiner",
        json!({"allow": ["file_read", "file_edit", "shell"], "deny": ["shell"], "bundles": {}}),
    )
    .await;
    let task = crate::service::resolve_task_definition(state.storage.as_ref(), "look")
        .await
        .unwrap();
    let general = state.topic_store.general_scope().await.unwrap().id;
    for agent in ["gateway", "joiner"] {
        let config =
            crate::turn::load_agent_config(&state, &ScopeLocation::General, agent, general, None)
                .await
                .unwrap();
        let bound = crate::turn::apply_dispatch_task_bounds(
            &state,
            config.clone(),
            &["look".into()],
            "a worker",
        )
        .await
        .unwrap();
        let run = crate::turn::apply_task_definition(config, &task, &state.tool_names()).unwrap();
        for config in [bound, run] {
            assert!(!allowed(&state, &config, "file_read"), "{agent}");
            assert!(allowed(&state, &config, "file_edit"), "{agent}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_definitions_own_bundle_is_the_one_its_rules_name() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, TWO_BUNDLES);
    define_agent(
        &state,
        "joiner",
        json!({"allow": ["*"], "deny": ["reading"], "bundles": {"reading": ["shell"]}}),
    )
    .await;
    define_agent(
        &state,
        "keeper",
        json!({"allow": ["reading"], "deny": [], "bundles": {}}),
    )
    .await;
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
    assert!(may_call(&state, &ScopeLocation::General, "joiner", "file_read").await);
    // An allow list still reads no bundle but the definition's own.
    assert!(!may_call(&state, &ScopeLocation::General, "keeper", "file_read").await);
}

/// Renamed in one save, with every rule that names the bundle following it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_takes_every_rule_with_it() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        &format!(
            "[tools]
deny=['review']
{BUNDLE}"
        ),
    );
    let topic = home.path().join("topics/orchard");
    let agent = topic.join("agents/coder");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        topic.join("config.toml"),
        "# Kept by hand.
[tools]
deny = [
  \"review\", # not here
  \"file_edit\",
]
",
    )
    .unwrap();
    std::fs::write(
        agent.join("config.toml"),
        "[tools]
allow = ['review', 'file_read']
deny = []
",
    )
    .unwrap();
    define_agent(&state, "joiner", denying("review")).await;
    define_task(&state, "look", denying("review")).await;
    let orchard = ScopeLocation::topic("orchard");

    // Only the bundles are named, as an agent's change to Settings does.
    let change = json!({"tools": {"bundles": {"review": null, "checks": ["shell"]}}});
    let saved = apply_settings_change(
        &state,
        ConfigChangeCaller::OPERATOR_HTTP,
        ChangeMadeBy::Person,
        change.as_object().unwrap().clone(),
    )
    .await
    .unwrap();

    assert_eq!(saved.runtime.tools.permissions.deny, ["checks"]);
    for (scope, agent) in [(&ScopeLocation::General, "joiner"), (&orchard, "gateway")] {
        assert!(!may_call(&state, scope, agent, "shell").await, "{agent}");
    }
    let file = std::fs::read_to_string(topic.join("config.toml")).unwrap();
    assert!(
        file.contains("# Kept by hand.") && file.contains("# not here"),
        "{file}"
    );
    let lists = |path: &std::path::Path| {
        let read: toml::Value =
            toml::from_str(&std::fs::read_to_string(path.join("config.toml")).unwrap()).unwrap();
        serde_json::to_value(&read["tools"]).unwrap()
    };
    assert_eq!(lists(&topic)["deny"], json!(["checks", "file_edit"]));
    assert_eq!(lists(&agent)["allow"], json!(["checks", "file_read"]));
    let agents = state.storage.list_agent_definitions(None).await.unwrap();
    assert_eq!(agents[0].tool_permissions, Some(denying("checks")));
    let tasks = state.storage.list_task_definitions().await.unwrap();
    assert_eq!(tasks[0].tool_permissions, Some(denying("checks")));
    // The person is told where, by names they know.
    let told = saved.rules_renamed.join("\n");
    for place in [
        "topics/orchard/config.toml",
        "topics/orchard/agents/coder/config.toml",
        "Joiner",
        "look",
    ] {
        assert!(told.contains(place), "{told}");
    }
    // The old name is free, for a smaller bundle too.
    let edit = bundle_draft(
        &state,
        &[("checks", &["shell"]), ("review", &["file_read"])],
    );
    save_settings(&state, edit).await.unwrap();
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
    assert!(may_call(&state, &ScopeLocation::General, "joiner", "file_read").await);
}

/// What the page used to suggest, and what a stopped rename leaves behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_goes_through_where_a_rule_names_both() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    let file = topic.join("config.toml");
    std::fs::write(
        &file,
        "[tools]
deny = ['review', 'checks']
",
    )
    .unwrap();
    save_settings(&state, rename(&state, "review", Some("checks")))
        .await
        .unwrap();
    let orchard = ScopeLocation::topic("orchard");
    assert!(!may_call(&state, &orchard, "gateway", "shell").await);
    assert!(!std::fs::read_to_string(file).unwrap().contains("review"));
}

/// A refusal says what to write, and that works the first time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_removal_is_made_by_putting_the_tools_in_the_rule() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        "[tools.bundles]
review=['shell','file_edit']
",
    );
    define_agent(&state, "joiner", denying("review")).await;
    let message = refused(&state, rename(&state, "review", None), "Joiner", "review").await;
    assert!(message.contains("shell, file_edit"), "{message}");
    define_agent(
        &state,
        "joiner",
        json!({"allow": ["*"], "deny": ["shell", "file_edit"], "bundles": {}}),
    )
    .await;
    save_settings(&state, rename(&state, "review", None))
        .await
        .unwrap();
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_onto_a_definitions_own_bundle_asks_for_another_name() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let rules = json!({"allow": ["*"], "deny": ["review"], "bundles": {"checks": ["file_read"]}});
    define_agent(&state, "joiner", rules).await;
    let edit = rename(&state, "review", Some("checks"));
    let message = refused(&state, edit, "Joiner", "checks").await;
    assert!(message.contains("another name"), "{message}");
    save_settings(&state, rename(&state, "review", Some("inspection")))
        .await
        .unwrap();
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
}

/// Somebody who changes the rule first and the bundle afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deny_rule_already_given_the_new_name_withholds_the_bundle() {
    let orchard = ScopeLocation::topic("orchard");
    for place in ["topic", "topic's agent", "agent", "task", "installation"] {
        let home = SwageHomeGuard::new();
        let install = match place {
            "installation" => format!("[tools]\ndeny = ['checks']\n{BUNDLE}"),
            _ => BUNDLE.to_owned(),
        };
        let state = state_from_file(&home, &install);
        let topic = home.path().join("topics/orchard");
        let file = |dir: std::path::PathBuf| {
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("config.toml");
            std::fs::write(&file, "[tools]\ndeny = ['checks']\n").unwrap();
        };
        let told = match place {
            "topic" => {
                file(topic);
                "topics/orchard/config.toml"
            }
            "topic's agent" => {
                file(topic.join("agents/joiner"));
                "topics/orchard/agents/joiner/config.toml"
            }
            "agent" => {
                define_agent(&state, "joiner", denying("checks")).await;
                "Joiner"
            }
            "task" => {
                define_task(&state, "tidy", denying("checks")).await;
                "tidy"
            }
            _ => "Settings → Tools",
        };
        let saved = save_settings(&state, rename(&state, "review", Some("checks")))
            .await
            .unwrap();
        let places = &saved.rules_taking_hold;
        assert!(
            places.len() == 1 && places[0].contains(told),
            "{place}: {places:?}"
        );
        if place != "task" {
            assert!(
                !may_call(&state, &orchard, "joiner", "shell").await,
                "{place}"
            );
        }
    }
}

/// A rule that would allow more, or a rule that asks, is not the rename's to
/// bring to life. Every one in the way is named, with words that work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rules_already_given_the_new_name_are_mended_as_the_page_says() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    define_agent(
        &state,
        "joiner",
        json!({"allow": ["*"], "deny": [], "bundles": {}}),
    )
    .await;
    let file = |topic: &str| home.path().join(format!("topics/{topic}/config.toml"));
    let write = |topic: &str, rules: &str| {
        std::fs::create_dir_all(file(topic).parent().unwrap()).unwrap();
        std::fs::write(file(topic), format!("[tools]\n{rules}\n")).unwrap();
    };
    write("orchard", "allow = ['checks']");
    write("meadow", "require_approval = ['checks']");
    let edit = || rename(&state, "review", Some("checks"));
    let message = refused(&state, edit(), "write 'review' in its place", "checks").await;
    assert!(message.contains("in place of 'checks': shell"), "{message}");
    for topic in ["orchard", "meadow"] {
        let place = file(topic).display().to_string();
        assert!(message.contains(&place), "{message}");
    }
    write("orchard", "allow = ['review']");
    write("meadow", "require_approval = ['shell']");
    save_settings(&state, edit()).await.unwrap();
    let text = std::fs::read_to_string(file("orchard")).unwrap();
    assert!(
        text.contains("allow = ['checks']") || text.contains("allow = [\"checks\"]"),
        "{text}"
    );
    let orchard = ScopeLocation::topic("orchard");
    assert!(may_call(&state, &orchard, "joiner", "shell").await);
    assert!(!may_call(&state, &orchard, "joiner", "file_read").await);
}

/// An approval rule holding both names is mended once, not once for each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_rule_with_both_names_is_mended_in_one_go() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    let file = topic.join("config.toml");
    std::fs::write(&file, "[tools]\nrequire_approval = ['review', 'checks']\n").unwrap();
    let edit = || rename(&state, "review", Some("checks"));
    let message = refused(&state, edit(), "'checks' and 'review'", "shell").await;
    assert!(message.contains("in place of"), "{message}");
    std::fs::write(&file, "[tools]\nrequire_approval = ['shell']\n").unwrap();
    save_settings(&state, edit()).await.unwrap();
}

/// A topic's own bundle of the same name is what an inherited rule means
/// there. The page says what to add to that file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scope_with_its_own_bundle_is_told_what_to_add() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        &format!(
            "[tools]
deny=['review']
{BUNDLE}"
        ),
    );
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    let file = topic.join("config.toml");
    let own = "[tools.bundles]
review = ['file_read']
";
    std::fs::write(&file, own).unwrap();
    let edit = || rename(&state, "review", Some("checks"));
    let message = refused(&state, edit(), &file.display().to_string(), "review").await;
    let line = "checks = [\"file_read\"]";
    assert!(message.contains(line), "{message}");
    std::fs::write(
        &file,
        format!(
            "{own}{line}
"
        ),
    )
    .unwrap();
    save_settings(&state, edit()).await.unwrap();
    let orchard = ScopeLocation::topic("orchard");
    assert!(!may_call(&state, &orchard, "gateway", "file_read").await);
}

/// Two ordinary edits that leave the lists a rename would.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_that_read_as_a_rename_can_be_saved_one_at_a_time() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        "[tools.bundles]
reading=['file_read','shell']
writing=['file_read']
",
    );
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(
        topic.join("config.toml"),
        "[tools]
deny=['reading']",
    )
    .unwrap();
    let writing: (&str, &[&str]) = ("writing", &["file_read", "file_edit"]);
    let both = bundle_draft(&state, &[("reading", &["file_read"]), writing]);
    let message = refused(&state, both, "tools.deny", "reading").await;
    assert!(message.contains("one at a time"), "{message}");
    for bundles in [
        [("reading", &["file_read", "shell"] as &[&str]), writing],
        [("reading", &["file_read"]), writing],
    ] {
        let edit = bundle_draft(&state, &bundles);
        save_settings(&state, edit).await.unwrap();
    }
}

/// A caller that says which bundles it renames has the rest taken for the
/// ordinary edits they are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn membership_edits_are_no_rename_where_the_save_says_so() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        "[tools.bundles]\nreading=['file_read','shell']\nwriting=['file_read']\n",
    );
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(topic.join("config.toml"), "[tools]\ndeny=['reading']").unwrap();
    let mut edit = bundle_draft(
        &state,
        &[
            ("reading", &["file_read"]),
            ("writing", &["file_read", "file_edit"]),
        ],
    );
    edit.renamed_bundles = Some(Default::default());
    let saved = save_settings(&state, edit).await.unwrap();
    let bundles = saved.runtime.tools.permissions.bundles;
    assert_eq!(bundles["reading"], ["file_read"]);
    assert_eq!(bundles["writing"], ["file_read", "file_edit"]);
}

/// Two bundles that hold the same tools can take new names in one save,
/// each with its own rules, and can take on a tool as they do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bundles_alike_are_renamed_together_where_the_save_says_which_is_which() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(
        &home,
        "[tools.bundles]\nreading=['file_read']\nlooking=['file_read']\n",
    );
    for (topic, bundle) in [("orchard", "reading"), ("meadow", "looking")] {
        let dir = home.path().join("topics").join(topic);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            format!("[tools]\ndeny=['{bundle}']\n"),
        )
        .unwrap();
    }
    let draft = || {
        bundle_draft(
            &state,
            &[("a", &["file_read"]), ("b", &["file_read", "file_edit"])],
        )
    };
    let alike = bundle_draft(&state, &[("a", &["file_read"]), ("b", &["file_read"])]);
    let message = refused(&state, alike, "tools.deny", "reading").await;
    assert!(message.contains("'looking' and 'reading'"), "{message}");

    let mut wrong = draft();
    wrong.renamed_bundles = Some([("reading".into(), "elsewhere".into())].into());
    refused(&state, wrong, "reading", "elsewhere").await;

    let mut edit = draft();
    edit.renamed_bundles = Some(
        [
            ("reading".into(), "a".into()),
            ("looking".into(), "b".into()),
        ]
        .into(),
    );
    save_settings(&state, edit).await.unwrap();
    for (topic, edits) in [("orchard", true), ("meadow", false)] {
        let scope = ScopeLocation::topic(topic);
        let config =
            swage_config::load_resolved_config_from(home.path(), &scope, "default").unwrap();
        let rules = config.runtime.tools.permissions;
        let denied = |tool: &str| {
            rules
                .deny
                .iter()
                .any(|name| rules.bundles[name].iter().any(|held| held == tool))
        };
        assert!(denied("file_read"), "{topic}");
        assert_eq!(!denied("file_edit"), edits, "{topic}");
    }
}

/// A bundle can take the name of one removed in the same save. A rule that
/// holds either name could mean either bundle, so it stops the save.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_said_to_take_a_removed_ones_name_is_saved_where_no_rule_is_in_doubt() {
    for denied in [None, Some("reading"), Some("writing")] {
        let home = SwageHomeGuard::new();
        let state = state_from_file(
            &home,
            "[tools.bundles]\nreading=['file_read']\nwriting=['file_edit']\n",
        );
        if let Some(name) = denied {
            let topic = home.path().join("topics/orchard");
            std::fs::create_dir_all(&topic).unwrap();
            let rule = format!("[tools]\ndeny=['{name}']");
            std::fs::write(topic.join("config.toml"), rule).unwrap();
        }
        let mut edit = bundle_draft(&state, &[("writing", &["file_read"])]);
        edit.renamed_bundles = Some([("reading".into(), "writing".into())].into());
        if let Some(name) = denied {
            let message = refused(&state, edit, "tools.deny", name).await;
            assert!(message.contains("one at a time"), "{message}");
            continue;
        }
        let saved = save_settings(&state, edit).await.unwrap();
        let bundles = saved.runtime.tools.permissions.bundles;
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles["writing"], ["file_read"]);
    }
}

/// An allow rule waiting under the new name gives nothing yet, so a rename
/// that would make it give a tool is refused, new tools and all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_bundle_renamed_and_filled_does_not_wake_a_waiting_allow_rule() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, "[tools.bundles]\nreading=[]\n");
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(topic.join("config.toml"), "[tools]\nallow=['looking']").unwrap();
    let mut edit = bundle_draft(&state, &[("looking", &["file_read"])]);
    edit.renamed_bundles = Some([("reading".into(), "looking".into())].into());
    refused(&state, edit, "tools.allow", "looking").await;
}

/// Nothing is left half renamed where the settings cannot be written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_that_cannot_be_saved_leaves_every_rule_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    let topic = home.path().join("topics/orchard");
    let locked = home.path().join("topics/walled");
    for dir in [&topic, &locked] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            "[tools]
deny = ['review']
",
        )
        .unwrap();
    }
    define_agent(&state, "joiner", denying("review")).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let result = save_settings(&state, rename(&state, "review", Some("checks"))).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    result.expect_err("a rule could not follow");
    for dir in [&topic, &locked] {
        assert_eq!(
            std::fs::read_to_string(dir.join("config.toml")).unwrap(),
            "[tools]
deny = ['review']
"
        );
    }
    let agents = state.storage.list_agent_definitions(None).await.unwrap();
    assert_eq!(agents[0].tool_permissions, Some(denying("review")));
    let bundles = state.active_config().runtime.tools.permissions.bundles;
    assert!(bundles.contains_key("review") && !bundles.contains_key("checks"));
}

/// An approval rule is Security's, so a rename leaves it alone and says how
/// to keep being asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_an_approval_names_is_renamed_once_the_rule_names_its_tools() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, "[tools.bundles]\nreview=['shell','file_edit']\n");
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    let file = topic.join("config.toml");
    std::fs::write(&file, "[tools]\nrequire_approval = ['review']\n").unwrap();
    let edit = || rename(&state, "review", Some("checks"));
    let message = refused(&state, edit(), &file.display().to_string(), "review").await;
    assert!(message.contains("shell, file_edit"), "{message}");
    let named = "[tools]\nrequire_approval = ['shell', 'file_edit']\n";
    std::fs::write(&file, named).unwrap();
    save_settings(&state, edit()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), named);
}

/// The rules a topic keeps for itself are not the installation's to rename.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_definition_kept_to_a_topic_follows_the_bundle_it_means_there() {
    for own in [false, true] {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, BUNDLE);
        let topic = state
            .topic_store
            .create(swage_storage::NewTopic {
                name: "Orchard".into(),
                slug: "orchard".into(),
            })
            .await
            .unwrap();
        let dir = home.path().join("topics/orchard");
        std::fs::create_dir_all(&dir).unwrap();
        if own {
            let bundle = "[tools.bundles]\nreview = ['file_read']\n";
            std::fs::write(dir.join("config.toml"), bundle).unwrap();
        }
        let definition = serde_json::from_value(json!({
            "id": "joiner", "topic_id": topic.id, "display_name": "Joiner", "description": "",
            "instructions": "", "model_id": null, "tool_permissions": denying("review"),
            "skills": [], "output_schema": null, "output_max_retries": null, "light_work": false,
        }))
        .unwrap();
        crate::service::upsert_agent_definition(&state, definition, "test", None)
            .await
            .unwrap();
        save_settings(&state, rename(&state, "review", Some("checks")))
            .await
            .unwrap();
        let stored = state
            .storage
            .list_agent_definitions(Some(topic.id))
            .await
            .unwrap();
        let name = if own { "review" } else { "checks" };
        assert_eq!(stored[0].tool_permissions, Some(denying(name)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declared_swap_does_not_leave_a_topic_denying_the_replacement() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, "[tools.bundles]\na=['shell']\nb=['shell']\n");
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    std::fs::write(topic.join("config.toml"), "[tools]\ndeny=['a']").unwrap();
    // A swap, a chain, and a new group taking the old one's name.
    // The replacement has exactly the tools the topic used to deny.
    for destination in [Some("a"), Some("c"), None] {
        let mut bundles = vec![("a", &["shell"][..]), ("b", &["file_read"][..])];
        let mut moves = std::collections::BTreeMap::from([("a".to_owned(), "b".to_owned())]);
        if let Some(name) = destination {
            moves.insert("b".to_owned(), name.to_owned());
            if name == "c" {
                bundles.push(("c", &["shell"]));
            }
        }
        let mut edit = bundle_draft(&state, &bundles);
        edit.renamed_bundles = Some(moves);
        refused(&state, edit, "tools.deny", "a").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_topic_keeps_its_own_members_when_an_inherited_rule_moves() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, &format!("[tools]\ndeny=['review']\n{BUNDLE}"));
    let topic = home.path().join("topics/orchard");
    std::fs::create_dir_all(&topic).unwrap();
    let path = topic.join("config.toml");
    std::fs::write(&path, BUNDLE).unwrap();
    let edit_for_checks = || {
        let mut edit = bundle_draft(&state, &[("checks", &["file_read"])]);
        edit.renamed_bundles = Some([("review".into(), "checks".into())].into());
        edit
    };
    refused(&state, edit_for_checks(), "tools.deny", "review").await;
    std::fs::write(&path, format!("{BUNDLE}checks=['shell']\n")).unwrap();
    save_settings(&state, edit_for_checks()).await.unwrap();
    let scope = ScopeLocation::topic("orchard");
    for base in [
        state.active_config(),
        swage_config::load_resolved_config_from(home.path(), &ScopeLocation::General, "default")
            .unwrap(),
    ] {
        let scoped =
            swage_config::overlay_scope_configuration(base, home.path(), &scope, None).unwrap();
        assert!(
            scoped
                .runtime
                .tools
                .permissions
                .deny
                .contains(&"checks".to_owned())
        );
        assert_eq!(
            scoped.runtime.tools.permissions.bundles["checks"],
            ["shell"]
        );
        assert!(!allowed(&state, &scoped, "shell"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_a_disconnected_bundle_save() {
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, BUNDLE);
    define_agent(&state, "joiner", denying("review")).await;
    let (reached, resume) = config_write_pause::before_write(global_config_path(home.path()));
    let request = rename(&state, "review", Some("checks"));
    let save = tokio::spawn({
        let state = state.clone();
        async move { save_settings(&state, request).await }
    });
    // Let the checks finish. Disconnect at the config write, once the
    // agent's rule already names both bundles.
    reached.await.unwrap();
    let (writing, finish) = config_write_pause::before_write(global_config_path(home.path()));
    resume.send(()).unwrap();
    writing.await.unwrap();
    save.abort();
    let mut drain = Box::pin(state.drain_committed_changes());
    let waited = tokio::time::timeout(std::time::Duration::from_millis(50), &mut drain)
        .await
        .is_err();
    finish.send(()).unwrap();
    assert!(waited, "shutdown finished before the save");
    drain.await;
    assert!(
        state
            .active_config()
            .runtime
            .tools
            .permissions
            .bundles
            .contains_key("checks")
    );
    assert!(!may_call(&state, &ScopeLocation::General, "joiner", "shell").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_settings_rename_during_a_scope_read_finishes_only_after_a_write() {
    let denied = "[tools]\ndeny=['review']";
    let both = "[tools]\ndeny=['review','checks']";
    for (dir, parent) in [
        ("topics/orchard", None),
        ("general/agents/coder", None),
        ("topics/orchard/agents/coder", None),
        ("topics/orchard/agents/coder", Some(both)),
        ("topics/orchard/agents/coder", Some(denied)),
    ] {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, BUNDLE);
        let directory = home.path().join(dir);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::write(&path, denied).unwrap();
        let topic = home.path().join("topics/orchard/config.toml");
        if let Some(text) = parent {
            std::fs::write(&topic, text).unwrap();
        }
        let (reading, resume) = config_write_pause::before_write(path.clone());
        let context =
            swage_tool::context::MockToolContext::new("gateway", uuid::Uuid::new_v4().to_string());
        let change = json!({"tools": {"bundles": {"review": null, "checks": ["shell"]}}});
        let mut save = Box::pin(apply_settings_change(
            &state,
            ConfigChangeCaller::from_tool("settings", &context).unwrap(),
            ChangeMadeBy::Agent,
            change.as_object().unwrap().clone(),
        ));
        tokio::select! {
            result = &mut save => panic!("rename did not reach {dir}: {result:?}"),
            reached = reading => reached.unwrap(),
        }
        drop(save);
        let _ = resume.send(());
        state.drain_committed_changes().await;
        let rules = state.active_config().runtime.tools.permissions;
        if parent == Some(denied) {
            // The topic needed a write before the agent's rule was read.
            for file in [topic, path] {
                let text = std::fs::read_to_string(file).unwrap();
                assert!(
                    text.contains("checks") && !text.contains("review"),
                    "{text}"
                );
            }
            assert_eq!(rules.bundles["checks"], ["shell"]);
        } else {
            assert_eq!(std::fs::read_to_string(path).unwrap(), denied, "{dir}");
            if let Some(text) = parent {
                assert_eq!(std::fs::read_to_string(topic).unwrap(), text);
            }
            assert_eq!(
                std::fs::read_to_string(global_config_path(home.path())).unwrap(),
                BUNDLE
            );
            assert!(rules.bundles.contains_key("review"));
        }
    }
}
