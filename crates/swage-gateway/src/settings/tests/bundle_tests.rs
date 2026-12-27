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

async fn refused(state: &AppState, request: SaveSettingsRequest, rule: &str, name: &str) {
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
        refused(
            &state,
            rename(&state, "review", to),
            "require_approval",
            "review",
        )
        .await;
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
    let home = SwageHomeGuard::new();
    let state = state_from_file(&home, &format!("[tools]\nallow=['review']\n{BUNDLE}"));
    let dir = home.path().join("topics/orchard");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[tools.bundles]\nchecks = ['file_edit']",
    )
    .unwrap();
    refused(
        &state,
        rename(&state, "review", Some("checks")),
        "allow",
        "checks",
    )
    .await;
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
