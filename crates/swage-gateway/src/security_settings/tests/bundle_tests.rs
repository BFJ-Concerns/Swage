use super::*;

fn approval(name: &str) -> RequireApprovalEntry {
    RequireApprovalEntry::Simple(name.into())
}

fn ask(name: &str) -> SaveSecuritySettingsRequest {
    SaveSecuritySettingsRequest {
        require_approval: Some(Some(vec![approval(name)])),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_former_bundle_can_be_named_as_a_tool_on_startup() {
    let (state, _, _root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let mut config = state.active_config();
    let rules = &mut config.runtime.tools.permissions;
    rules.require_approval.clear();
    rules
        .bundles
        .insert("file_edit".into(), vec!["shell".into()]);
    *state.runtime_config.write().unwrap() = config.clone();
    record_install_settings_in_force(&state).await.unwrap();
    config.runtime.tools.permissions.bundles.remove("file_edit");
    config.runtime.tools.permissions.require_approval = vec![approval("file_edit")];
    *state.runtime_config.write().unwrap() = config;
    record_install_settings_in_force(&state).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_former_bundle_can_be_named_as_a_tool_in_security() {
    let (state, _, _root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let mut config = state.active_config();
    config
        .runtime
        .tools
        .permissions
        .bundles
        .insert("file_edit".into(), vec!["shell".into()]);
    *state.runtime_config.write().unwrap() = config.clone();
    record_install_settings_in_force(&state).await.unwrap();
    config.runtime.tools.permissions.bundles.remove("file_edit");
    *state.runtime_config.write().unwrap() = config;
    save_security_settings(&state, SettingsScope::Install, ask("file_edit"))
        .await
        .unwrap();
    record_install_settings_in_force(&state).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn security_refuses_a_rule_whose_bundle_is_missing_from_the_file() {
    let (state, _, root) = fixture().await;
    let mut config = state.active_config();
    config
        .runtime
        .tools
        .permissions
        .bundles
        .insert("review".into(), vec!["shell".into()]);
    *state.runtime_config.write().unwrap() = config;
    record_install_settings_in_force(&state).await.unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path, "# removed by hand").unwrap();
    let error = save_security_settings(&state, SettingsScope::Install, ask("review"))
        .await
        .expect_err("saved a broken rule");
    assert!(error.message().contains("review"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "# removed by hand");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_an_override_cannot_drop_the_inherited_rules_bundle() {
    let (state, storage, root) = fixture().await;
    let topic = orchard(&storage).await;
    let scope = SettingsScope::Topic { topic_id: topic.id };
    let mut config = state.active_config();
    config.runtime.tools.permissions.require_approval = vec![approval("review")];
    *state.runtime_config.write().unwrap() = config;
    let dir = topic.location().data_dir(root.path());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let rule = "[tools]\nrequire_approval=['review']\n";
    std::fs::write(&path, format!("{rule}[tools.bundles]\nreview=['shell']\n")).unwrap();
    record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
        .await
        .unwrap();
    std::fs::write(&path, rule).unwrap();
    let reset = SaveSecuritySettingsRequest {
        require_approval: Some(None),
        ..Default::default()
    };
    let error = save_security_settings(&state, scope, reset)
        .await
        .expect_err("the inherited rule would ask about nothing");
    assert!(error.message().contains("review"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), rule);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_a_prompt_is_recorded_even_when_a_member_is_another_bundle_name() {
    let (state, storage, _root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let mut config = state.active_config();
    let rules = &mut config.runtime.tools.permissions;
    rules
        .bundles
        .insert("review".into(), vec!["file_edit".into()]);
    rules.allow = vec!["file_edit".into()];
    rules.bundles.insert("outer".into(), vec!["review".into()]);
    rules.require_approval = vec![approval("review")];
    *state.runtime_config.write().unwrap() = config.clone();
    record_install_settings_in_force(&state).await.unwrap();
    config.runtime.tools.permissions.require_approval = vec![approval("outer")];
    *state.runtime_config.write().unwrap() = config;
    record_install_settings_in_force(&state).await.unwrap();
    let summaries = security_summaries(&storage).await;
    assert!(
        summaries
            .last()
            .unwrap()
            .contains("approval prompts relaxed"),
        "{summaries:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inherited_approval_keeps_a_local_definition_when_the_override_is_cleared() {
    let (state, storage, root) = fixture().await;
    let topic = orchard(&storage).await;
    let scope = SettingsScope::Topic { topic_id: topic.id };
    let mut config = state.active_config();
    config.runtime.tools.permissions.require_approval = vec![approval("review")];
    config
        .runtime
        .tools
        .permissions
        .bundles
        .insert("review".into(), vec!["file_edit".into()]);
    *state.runtime_config.write().unwrap() = config;
    let dir = topic.location().data_dir(root.path());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        "[tools]\nrequire_approval=['review']\n[tools.bundles]\nreview=['shell']",
    )
    .unwrap();
    record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
        .await
        .unwrap();
    let reset = SaveSecuritySettingsRequest {
        require_approval: Some(None),
        ..Default::default()
    };
    save_security_settings(&state, scope.clone(), reset)
        .await
        .unwrap();
    let inherited = read_security_settings(&state, scope).await.unwrap();
    assert!(inherited.overrides.require_approval.is_none());
    assert_eq!(inherited.effective.require_approval, [approval("review")]);
    let local = std::fs::read_to_string(&path)
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    assert_eq!(
        local["tools"]["bundles"]["review"][0].as_str(),
        Some("shell")
    );
    std::fs::write(&path, "").unwrap();
    let error = record_relaxations_set_in_files(&state, Some(topic.id), AGENT)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("review"));
}

async fn orchard(storage: &SqliteStorage) -> swage_storage::Topic {
    TopicStore::create(
        storage,
        NewTopic {
            name: "Orchard".into(),
            slug: "orchard".into(),
        },
    )
    .await
    .unwrap()
}

async fn file_edit_topic() -> (
    AppState,
    Arc<SqliteStorage>,
    tempfile::TempDir,
    swage_storage::Topic,
) {
    let (state, storage, root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let topic = orchard(&storage).await;
    (state, storage, root, topic)
}

fn scoped_file(topic: &swage_storage::Topic, root: &std::path::Path, agent: bool) -> PathBuf {
    let dir = if agent {
        topic.location().agent_dir(root, AGENT)
    } else {
        topic.location().data_dir(root)
    };
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("config.toml")
}

async fn check_later_inherited_approval(agent: bool, grant: &str) {
    let (state, storage, root, topic) = file_edit_topic().await;
    let path = scoped_file(&topic, root.path(), agent);
    std::fs::write(&path, "[tools.bundles]\nreview=['file_edit']").unwrap();
    let mut config = state.active_config();
    config.runtime.tools.permissions.allow = vec![grant.to_owned()];
    *state.runtime_config.write().unwrap() = config;
    let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
    turn().await.unwrap();

    let parent = if agent {
        SettingsScope::Topic { topic_id: topic.id }
    } else {
        SettingsScope::Install
    };
    save_security_settings(&state, parent.clone(), ask("review"))
        .await
        .unwrap();
    turn().await.unwrap();
    let recorded = security_summaries(&storage).await;
    turn().await.unwrap();
    assert_eq!(security_summaries(&storage).await, recorded);

    std::fs::write(&path, "").unwrap();
    let error = turn()
        .await
        .expect_err("the inherited rule lost its local bundle");
    assert!(error.to_string().contains("review"));
    if !agent {
        let error = save_security_settings(
            &state,
            SettingsScope::Topic { topic_id: topic.id },
            SaveSecuritySettingsRequest {
                sandbox_enabled: Some(Some(false)),
                ..Default::default()
            },
        )
        .await
        .expect_err("a save would keep the broken rule");
        assert!(error.message().contains("review"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }
    assert_eq!(security_summaries(&storage).await, recorded);

    // Once the inherited rule goes away, the former name is free.
    std::fs::write(&path, "[tools.bundles]\nreview=['file_edit']").unwrap();
    save_security_settings(&state, parent, ask("file_read"))
        .await
        .unwrap();
    turn().await.unwrap();
    std::fs::write(&path, "[tools]\nrequire_approval=['review']").unwrap();
    turn().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_install_rule_protects_a_topic_bundle() {
    check_later_inherited_approval(false, "*").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_topic_rule_protects_an_agent_bundle() {
    check_later_inherited_approval(true, "*").await;
    // The approval depends on the bundle even while its tool is withheld.
    check_later_inherited_approval(true, "file_read").await;
}

async fn check_scoped_prompt(agent: bool, save_reset: bool) {
    let (state, storage, root, topic) = file_edit_topic().await;
    let mut config = state.active_config();
    config.runtime.tools.permissions.allow = vec!["file_read".into()];
    *state.runtime_config.write().unwrap() = config;
    let path = scoped_file(&topic, root.path(), agent);
    let grants = "allow=['file_edit']\n[tools.bundles]\nreview=['file_edit']";
    std::fs::write(
        &path,
        format!("[tools]\nrequire_approval=['review']\n{grants}"),
    )
    .unwrap();
    let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
    turn().await.unwrap();
    if save_reset {
        save_security_settings(
            &state,
            SettingsScope::Topic { topic_id: topic.id },
            SaveSecuritySettingsRequest {
                require_approval: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    } else {
        std::fs::write(&path, format!("[tools]\n{grants}")).unwrap();
        turn().await.unwrap();
    }
    let summaries = security_summaries(&storage).await;
    assert!(
        summaries
            .last()
            .unwrap()
            .contains("approval prompts relaxed"),
        "{summaries:?}"
    );
    turn().await.unwrap();
    assert_eq!(security_summaries(&storage).await, summaries);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_a_topic_rule_records_a_prompt_for_a_locally_allowed_tool() {
    check_scoped_prompt(false, true).await;
    check_scoped_prompt(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_an_agent_rule_records_a_prompt_for_a_locally_allowed_tool() {
    check_scoped_prompt(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_tool_did_not_prompt_even_if_the_parent_allowed_it() {
    let (state, storage, root, topic) = file_edit_topic().await;
    let path = scoped_file(&topic, root.path(), false);
    let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
    // The second edit makes the tool reachable and removes its rule at once.
    std::fs::write(
        &path,
        "[tools]\ndeny=['file_edit']\nrequire_approval=['file_edit']",
    )
    .unwrap();
    turn().await.unwrap();
    let before = security_summaries(&storage).await;
    std::fs::write(&path, "").unwrap();
    turn().await.unwrap();
    let summaries = security_summaries(&storage).await;
    assert_reset_recorded(&before, &summaries, "topic Orchard");
}

fn assert_reset_recorded(before: &[String], after: &[String], scope: &str) {
    assert_eq!(
        after.strip_prefix(before),
        Some([format!(
            "security settings found in the configuration file for {scope}: no check relaxed or restored"
        )].as_slice())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifting_a_denial_restores_review_even_outside_the_starting_list() {
    let (state, storage, root, topic) = file_edit_topic().await;
    let path = scoped_file(&topic, root.path(), true);
    let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
    for denied in ["['file_edit']", "[]"] {
        std::fs::write(
            &path,
            format!("[tools]\nallow=['file_read']\ndeny={denied}\nrequire_approval=['file_edit']"),
        )
        .unwrap();
        turn().await.unwrap();
    }
    let summaries = security_summaries(&storage).await;
    assert!(
        summaries
            .last()
            .unwrap()
            .contains("approval prompts tightened"),
        "{summaries:?}"
    );
    std::fs::write(&path, "").unwrap();
    turn().await.unwrap();
    let summaries = security_summaries(&storage).await;
    assert!(
        summaries
            .last()
            .unwrap()
            .contains("approval prompts relaxed"),
        "{summaries:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_a_rule_by_hand_can_inherit_the_same_rule_and_definition() {
    for agent in [false, true] {
        let (state, storage, root) = fixture().await;
        let topic = orchard(&storage).await;
        let path = scoped_file(&topic, root.path(), agent);
        let rule = "[tools]\nrequire_approval=['review']";
        if agent {
            std::fs::write(
                scoped_file(&topic, root.path(), false),
                format!("{rule}\n[tools.bundles]\nreview=['file_edit']"),
            )
            .unwrap();
        } else {
            let mut config = state.active_config();
            let rules = &mut config.runtime.tools.permissions;
            rules.require_approval = vec![approval("review")];
            rules
                .bundles
                .insert("review".into(), vec!["file_edit".into()]);
            *state.runtime_config.write().unwrap() = config;
        }
        let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
        std::fs::write(&path, rule).unwrap();
        turn().await.unwrap();
        let before = security_summaries(&storage).await;
        std::fs::write(&path, "").unwrap();
        turn()
            .await
            .expect("the same bundle still supplies the inherited rule");
        let summaries = security_summaries(&storage).await;
        let scope = if agent {
            "agent gateway in topic Orchard"
        } else {
            "topic Orchard"
        };
        assert_reset_recorded(&before, &summaries, scope);
        turn().await.unwrap();
        assert_eq!(security_summaries(&storage).await, summaries);
    }
}
