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
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Orchard".into(),
            slug: "orchard".into(),
        },
    )
    .await
    .unwrap();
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
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Orchard".into(),
            slug: "orchard".into(),
        },
    )
    .await
    .unwrap();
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
