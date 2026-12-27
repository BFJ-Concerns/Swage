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
    save_security_settings(&state, scope, reset).await.unwrap();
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

async fn check_later_inherited_approval(agent: bool, grant: &str) {
    let (state, storage, root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let topic = orchard(&storage).await;
    let location = topic.location();
    let dir = if agent {
        location.agent_dir(root.path(), AGENT)
    } else {
        location.data_dir(root.path())
    };
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "[tools.bundles]\nreview=['file_edit']").unwrap();
    let mut config = state.active_config();
    config.runtime.tools.permissions.require_approval.clear();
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
    let (state, storage, root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let topic = orchard(&storage).await;
    let mut config = state.active_config();
    config.runtime.tools.permissions.allow = vec!["file_read".into()];
    config.runtime.tools.permissions.require_approval.clear();
    *state.runtime_config.write().unwrap() = config;
    let dir = if agent {
        topic.location().agent_dir(root.path(), AGENT)
    } else {
        topic.location().data_dir(root.path())
    };
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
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
    let (state, storage, root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let topic = orchard(&storage).await;
    let dir = topic.location().data_dir(root.path());
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    state
        .runtime_config
        .write()
        .unwrap()
        .runtime
        .tools
        .permissions
        .require_approval
        .clear();
    let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
    // The second edit makes the tool reachable and removes its rule at once.
    std::fs::write(
        &path,
        "[tools]\ndeny=['file_edit']\nrequire_approval=['file_edit']",
    )
    .unwrap();
    turn().await.unwrap();
    std::fs::write(&path, "").unwrap();
    turn().await.unwrap();
    let summaries = security_summaries(&storage).await;
    assert!(
        summaries
            .last()
            .unwrap()
            .ends_with("no check relaxed or restored"),
        "{summaries:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_approval_rule_can_start_prompting_after_a_grant_edit() {
    let (state, storage, root) =
        fixture_with_tools(vec![Arc::new(crate::tool::file_edit::FileEditTool)]).await;
    let topic = orchard(&storage).await;
    let dir = topic.location().agent_dir(root.path(), AGENT);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    state
        .runtime_config
        .write()
        .unwrap()
        .runtime
        .tools
        .permissions
        .require_approval
        .clear();
    let turn = || record_relaxations_set_in_files(&state, Some(topic.id), AGENT);
    for tool in ["file_read", "file_edit"] {
        std::fs::write(
            &path,
            format!("[tools]\nallow=['{tool}']\nrequire_approval=['file_edit']"),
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
