use std::sync::Arc;

use super::*;
use swage_config::model::ExperimentLocationConfig;
use swage_storage::SqliteStorage;
use swage_storage::store::{AuditStore, SessionStore, TopicStore};

/// Two plugins that both offer to stand in for the same three controls,
/// installed and switched on for the whole installation.
async fn two_offering_plugins(
    root: &std::path::Path,
    storage: Arc<SqliteStorage>,
) -> PluginService {
    let plugins = PluginService::new(storage, root.join("plugins"));
    for name in ["first", "second"] {
        let path = root.join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("plugin.js"), "").unwrap();
        let manifest = format!(
            r#"
            name = "{name}"
            version = "1"
            description = "Heading fixture."
            script = "plugin.js"
            variant_of = ["web_actions.heading", "web_actions.caption", "web_actions.title"]
            [provides.web_actions]
            heading = "AGFzbQEAAAA="
            caption = "AGFzbQEAAAA="
            title = "AGFzbQEAAAA="
            "#
        );
        std::fs::write(path.join("plugin.toml"), manifest).unwrap();
        plugins.install(&path, &[], None).await.unwrap();
        plugins
            .set_enablement(name, None, true, None)
            .await
            .unwrap();
    }
    plugins
}

fn pinned(choices: &[(&str, &str)]) -> ExperimentationConfig {
    let mut config = ExperimentationConfig::default();
    for (action, variant) in choices {
        config.locations.insert(
            format!("web_actions.{action}"),
            ExperimentLocationConfig {
                forced_variant: Some((*variant).into()),
                ..Default::default()
            },
        );
    }
    config
}

/// What the record says of one control in one conversation, oldest first:
/// each event's kind with the variant it names and what it says served.
async fn record_of(
    storage: &SqliteStorage,
    session: uuid::Uuid,
    action: &str,
) -> Vec<(String, String, String)> {
    let mut events: Vec<_> = storage
        .list_audit_events_by_session(session)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.entity_id == format!("web_actions.{action}"))
        .collect();
    events.reverse();
    events
        .into_iter()
        .map(|event| {
            (
                event.event_kind.clone(),
                event.metadata["variant"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                event.metadata["served_by"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_switched_off_gives_its_control_back_until_it_is_on_again() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let plugins = two_offering_plugins(root.path(), storage.clone()).await;
    let config = pinned(&[("heading", "first"), ("caption", "built_in")]);
    let scope = || plugins.scoped_functions(Some(topic.id));
    let served = async |functions: &ScopedFunctions, settings: &ExperimentationConfig| {
        serde_json::to_value(
            select(&plugins, functions, settings, session.id)
                .await
                .unwrap(),
        )
        .unwrap()
    };

    // The plugin the settings name serves, and is named for what it serves.
    let original = scope();
    assert_eq!(
        served(&original, &config).await,
        serde_json::json!({
            "modules": { "heading": "AGFzbQEAAAA=" },
            "plugins": { "heading": "first" },
        })
    );
    // The conversation keeps its choice once the settings stop naming it,
    // and a choice the settings no longer name goes unnamed.
    let unconfigured = ExperimentationConfig::default();
    assert_eq!(
        served(&original, &unconfigured).await,
        serde_json::json!({ "modules": { "heading": "AGFzbQEAAAA=" }, "plugins": {} })
    );

    plugins
        .set_enablement("first", None, false, None)
        .await
        .unwrap();
    // Swage's own takes the control back: no module, and nothing greyed.
    // Another plugin that offers the control does not take it instead.
    let own = serde_json::json!({ "modules": {}, "plugins": {} });
    for functions in [&original, &scope()] {
        for settings in [&config, &unconfigured] {
            assert_eq!(served(functions, settings).await, own);
        }
    }
    let stood_in = [
        (
            "variant_selected".to_owned(),
            "first".to_owned(),
            String::new(),
        ),
        (
            "variant_not_served".to_owned(),
            "first".to_owned(),
            "Swage’s built-in control".to_owned(),
        ),
    ];
    // Said once, however often the conversation is opened meanwhile.
    assert_eq!(record_of(&storage, session.id, "heading").await, stood_in);

    // The choice was waiting on the plugin, so it serves again once it is on.
    plugins
        .set_enablement("first", None, true, None)
        .await
        .unwrap();
    assert_eq!(
        served(&scope(), &config).await["modules"],
        serde_json::json!({ "heading": "AGFzbQEAAAA=" })
    );
    let mut again = stood_in.to_vec();
    again.push((
        "variant_served_again".to_owned(),
        "first".to_owned(),
        String::new(),
    ));
    assert_eq!(record_of(&storage, session.id, "heading").await, again);
    assert_eq!(
        record_of(&storage, session.id, "caption").await,
        [(
            "variant_selected".to_owned(),
            "built_in".to_owned(),
            String::new()
        )]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_opened_while_the_named_plugin_is_off_takes_it_up_once_it_is_on() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let plugins = two_offering_plugins(root.path(), storage.clone()).await;
    plugins
        .set_enablement("first", None, false, None)
        .await
        .unwrap();
    // One plugin that is off, and one that was never installed.
    let config = pinned(&[("heading", "first"), ("title", "absent")]);
    let scope = || plugins.scoped_functions(Some(topic.id));

    let opened = select(&plugins, &scope(), &config, session.id)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(opened).unwrap(),
        serde_json::json!({ "modules": {}, "plugins": {} })
    );
    // Swage's own is on record as serving, and the conversation has made
    // no choice that would keep the plugin out later.
    for (action, plugin) in [("heading", "first"), ("title", "absent")] {
        assert_eq!(
            record_of(&storage, session.id, action).await,
            [(
                "variant_not_served".to_owned(),
                plugin.to_owned(),
                "Swage’s built-in control".to_owned()
            )]
        );
    }

    plugins
        .set_enablement("first", None, true, None)
        .await
        .unwrap();
    let reopened = select(&plugins, &scope(), &config, session.id)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(reopened).unwrap(),
        serde_json::json!({
            "modules": { "heading": "AGFzbQEAAAA=" },
            "plugins": { "heading": "first" },
        })
    );
}
