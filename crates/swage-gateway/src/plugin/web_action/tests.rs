use std::sync::Arc;

use super::*;
use swage_config::model::ExperimentLocationConfig;
use swage_storage::SqliteStorage;
use swage_storage::store::{AuditStore, SessionStore, TopicStore};

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_selection_never_becomes_an_implicit_built_in() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let plugins = PluginService::new(storage.clone(), root.path().join("plugins"));
    for name in ["first", "second"] {
        let path = root.path().join(name);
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

    let mut config = ExperimentationConfig::default();
    for (action, variant) in [("heading", "first"), ("caption", "built_in")] {
        config.locations.insert(
            format!("web_actions.{action}"),
            ExperimentLocationConfig {
                forced_variant: Some(variant.into()),
                ..Default::default()
            },
        );
    }
    let scope = || plugins.scoped_functions(Some(topic.id));
    let original = scope();
    let unconfigured = ExperimentationConfig::default();
    for settings in [&config, &unconfigured] {
        let ready = select(&plugins, &original, settings, session.id)
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(ready).unwrap(),
            serde_json::json!({ "modules": { "heading": "AGFzbQEAAAA=" } })
        );
    }

    plugins
        .set_enablement("first", None, false, None)
        .await
        .unwrap();
    // A binding from the original scope now fails to resolve. A fresh
    // scope still offers another plugin, then no plugin at all.
    let remaining = scope();
    let unavailable = serde_json::json!({ "modules": { "heading": null } });
    for functions in [&original, &remaining] {
        let actions = select(&plugins, functions, &config, session.id)
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(actions).unwrap(), unavailable);
    }
    plugins
        .set_enablement("second", None, false, None)
        .await
        .unwrap();
    for settings in [&config, &unconfigured] {
        let actions = select(&plugins, &scope(), settings, session.id)
            .await
            .unwrap();
        assert_eq!(serde_json::to_value(actions).unwrap(), unavailable);
    }

    let records = storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    let mut choices: Vec<_> = records
        .iter()
        .filter(|event| event.event_kind == "variant_selected")
        .map(|event| {
            (
                event.entity_id.as_str(),
                event.metadata["variant"].as_str().unwrap(),
            )
        })
        .collect();
    choices.sort_unstable();
    assert_eq!(
        choices,
        [
            ("web_actions.caption", "built_in"),
            ("web_actions.heading", "first")
        ]
    );
}
