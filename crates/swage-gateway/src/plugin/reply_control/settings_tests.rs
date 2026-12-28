use super::*;
use crate::config_change::ConfigChangeCaller;
use serde_json::json;
use swage_storage::store::{AuditStore, PluginStore, SessionStore};

#[tokio::test(flavor = "multi_thread")]
async fn plugin_settings_cross_operator_and_granted_agent_boundaries() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use swage_protocol::client::permission::PermissionPreset;
    use swage_tool::context::MockToolContext;
    const PLUGIN_SETTINGS: &str = swage_tool::configuration::PLUGIN_SETTINGS.kind();
    use tower::ServiceExt;

    let mut config = swage_config::ResolvedConfig::default();
    config.providers.default = "local".into();
    config
        .providers
        .entries
        .insert("local".into(), Default::default());
    config.models.default = "base".into();
    for key in ["base", "fast-route"] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: format!("{key}-upstream"),
                aliases: if key == "fast-route" {
                    vec!["fast".into()]
                } else {
                    vec![]
                },
                ..Default::default()
            },
        );
    }
    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        |_| async {},
    )
    .await;
    let state = &fixture.state;
    let session = fixture
        .storage
        .get_session(fixture.session_id)
        .await
        .unwrap()
        .unwrap();
    let scope = SessionScope::resolve(state, &session).await.unwrap();
    let build = |allow, preset| {
        let mut config = scope.config.clone();
        config.runtime.tools.permissions.allow = allow;
        config.permission_preset = preset;
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        // An unattended caller exercises the tool grant without a person
        // answering the unsandboxed session's call review.
        let mut agent_config = scope.agent_config.clone();
        agent_config.approval_prompts_enabled = false;
        let session = session.clone();
        async move {
            crate::turn::build_gateway_dispatcher(
                state,
                crate::turn::GatewayDispatcherRequest {
                    admission: None,
                    tool_surface: None,
                    browser: None,
                    config: &config,
                    agent_config: &agent_config,
                    session_metadata: session.metadata.as_ref(),
                    topic_id: None,
                    active_workspace_attachment_id: None,
                    ws_tx,
                    session_id: Some(session.id),
                    turn_id: None,
                    call_hook: None,
                    conversation_position: None,
                },
            )
            .await
            .unwrap()
        }
    };
    let context = MockToolContext::new(&session.agent_id, session.id.to_string());
    let denied = build(vec![], scope.config.permission_preset).await;
    assert!(!denied.dispatcher.offered_tools().contains(PLUGIN_SETTINGS));
    assert!(matches!(
        denied
            .dispatcher
            .dispatch(
                PLUGIN_SETTINGS,
                json!({"action": "list"}),
                &context,
                &session.agent_id
            )
            .await,
        Err(swage_core::ToolError::PermissionDenied { .. }),
    ));
    let granted = build(vec![PLUGIN_SETTINGS.into()], scope.config.permission_preset).await;
    let definition = granted
        .dispatcher
        .tool_definitions()
        .into_iter()
        .find(|definition| definition["name"] == PLUGIN_SETTINGS)
        .expect("the explicit grant offers the installed tool definition");
    assert_eq!(
        definition["parameters"]["properties"]["action"]["enum"],
        json!(["list", "read", "save"])
    );

    let dispatch = |params| {
        granted
            .dispatcher
            .dispatch(PLUGIN_SETTINGS, params, &context, &session.agent_id)
    };
    let router = crate::server::build_router(state.clone());
    let request = |method, suffix: &str, body: Value| {
        let router = router.clone();
        let uri = format!("/api/plugins/{suffix}");
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };
    let http = |method, body| request(method, "reply-notes/settings/notes", body);
    let read = json!({"action": "read", "plugin": "reply-notes", "section": "notes"});
    let save = |revision, destination: Value| {
        json!({
            "action": "save", "plugin": "reply-notes", "section": "notes",
            "revision": revision, "values": {"destination": destination}
        })
    };
    let listing = dispatch(json!({"action": "list"})).await.unwrap().result;
    assert_eq!(
        listing["plugins"][0],
        json!({
            "name": "reply-notes", "sections": [
                {"name": "notes", "label": "Reply notes", "fields": {"destination": "Notes file"}}
            ]
        })
    );
    let (status, defaults) = http("GET", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(defaults, dispatch(read.clone()).await.unwrap().result);
    assert_eq!(defaults["values"]["destination"], "reply-notes.md");

    let (status, operator) = http(
        "PUT",
        json!({
            "revision": defaults["revision"], "values": {"destination": "operator.md"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let for_agent = dispatch(read.clone()).await.unwrap().result;
    assert_eq!(operator, for_agent);
    let revision = for_agent["revision"].as_u64().unwrap();

    let read_only = build(vec![PLUGIN_SETTINGS.into()], PermissionPreset::ReadOnly).await;
    let dispatch_read_only = |params| {
        read_only
            .dispatcher
            .dispatch(PLUGIN_SETTINGS, params, &context, &session.agent_id)
    };
    assert_eq!(
        dispatch_read_only(json!({"action": "list"}))
            .await
            .unwrap()
            .result,
        listing
    );
    assert_eq!(
        dispatch_read_only(read.clone()).await.unwrap().result,
        operator
    );
    assert_eq!(
        dispatch_read_only(json!({
            "action": "list", "plugin": "", "section": "", "revision": 0, "values": {}
        }))
        .await
        .unwrap()
        .result,
        listing
    );
    assert_eq!(
        dispatch_read_only(json!({
            "action": "read", "plugin": "reply-notes", "section": "notes",
            "revision": 0, "values": {}
        }))
        .await
        .unwrap()
        .result,
        operator
    );
    assert!(matches!(
        dispatch_read_only(save(revision, json!("read-only.md"))).await,
        Err(swage_core::ToolError::PermissionDenied {
            reason: swage_core::PermissionDeniedReason::ReadOnlySession,
            ..
        })
    ));
    assert_eq!(
        dispatch_read_only(read.clone()).await.unwrap().result,
        operator
    );

    assert_eq!(
        http(
            "PUT",
            json!({
                "revision": revision + 1, "values": {"destination": "stale.md"}
            })
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let stale = dispatch(save(revision + 1, json!("stale.md")))
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("Reload"));
    assert_eq!(
        http(
            "PUT",
            json!({
                "revision": revision, "values": {"destination": 4}
            })
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let invalid = dispatch(save(revision, json!(4))).await.unwrap_err();
    assert!(invalid.to_string().contains("notes.destination"));

    let secret = "registered-plugin-settings-fixture-material";
    let secret_file = state.config_root.join("fixture-credential");
    std::fs::write(&secret_file, secret).unwrap();
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "settings-fixture".into(),
            material_kind: "text".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::FILE_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(secret_file.display().to_string()),
            details: Default::default(),
        })
        .await
        .unwrap();

    let (status, refused) = http(
        "PUT",
        json!({
            "revision": revision, "values": {"destination": format!("prefix-{secret}")}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.to_string().contains("secret store"));
    assert!(!refused.to_string().contains(secret));
    let refused = dispatch(save(revision, json!(secret)))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("secret store"));
    assert!(!refused.contains(secret));
    assert_eq!(dispatch(read.clone()).await.unwrap().result, operator);
    let stored = fixture.storage.list_plugin_settings().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].values, operator["values"]);

    let agent = dispatch(save(revision, json!("agent.md")))
        .await
        .unwrap()
        .result;
    assert_eq!(http("GET", Value::Null).await, (StatusCode::OK, agent));
    super::tests::remember_tool(&fixture, "file_write").await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        invoke(
            state,
            &RouteCaller::default(),
            super::tests::call_for(
                &fixture,
                fixture.reply_id,
                "save_note",
                revision.try_into().unwrap(),
                Some("From saved settings"),
            ),
        ),
    )
    .await
    .expect("the remembered write can finish")
    .unwrap();
    assert!(
        std::fs::read_to_string(fixture.workspace.join("agent.md"))
            .unwrap()
            .contains("From saved settings")
    );

    let events: Vec<_> = fixture
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.entity_kind == PLUGIN_SETTINGS && event.event_kind == "configuration_change"
        })
        .collect();
    assert_eq!(events.len(), 2);
    let operator_change = events
        .iter()
        .find(|event| event.session_id.is_none())
        .unwrap();
    let agent_change = events
        .iter()
        .find(|event| event.session_id == Some(session.id))
        .unwrap();
    assert_eq!(operator_change.metadata["source"], "operator_http");
    assert_eq!(agent_change.metadata["source"], PLUGIN_SETTINGS);
    assert_eq!(agent_change.entity_id, "reply-notes/notes");
    assert_eq!(
        agent_change.metadata["prior_state"],
        operator_change.metadata["new_state"]
    );
    assert_eq!(agent_change.metadata["new_state"]["revision"], revision);
    assert_eq!(
        agent_change.metadata["new_state"]["fields"]["destination"],
        json!({
            "label": "Notes file", "value": "agent.md"
        })
    );
    // A file-backed secret can rotate to a value already present in settings.
    // Both front doors must refuse to return the plaintext on the next read.
    std::fs::write(&secret_file, "agent.md").unwrap();
    let (status, refused) = http("GET", Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!refused.to_string().contains("agent.md"));
    let refused = dispatch(read).await.unwrap_err().to_string();
    assert!(refused.contains("secret store"));
    assert!(!refused.contains("agent.md"));
    assert_eq!(
        http(
            "PUT",
            json!({ "revision": revision, "values": { "destination": "public.md" } })
        )
        .await
        .0,
        StatusCode::OK
    );
    let events = fixture.storage.list_audit_events().await.unwrap();
    let replacement = events
        .iter()
        .find(|event| event.metadata["new_state"]["fields"]["destination"]["value"] == "public.md")
        .expect("replacement was recorded");
    assert!(!replacement.metadata.to_string().contains("agent.md"));

    let source = state.config_root.join("editor-source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("plugin.toml"),
        r#"
        name = "editor"
        version = "1"
        description = "Editing preferences."
        script = "plugin.js"
        [[provides.settings_sections]]
        name = "format"
        label = "Format"
        varies_by = "model"
        [provides.settings_sections.fields.markdown]
        label = "Markdown"
        default = false
        [[provides.settings_sections]]
        name = "writing"
        label = "Writing"
        varies_by = "model"
        [provides.settings_sections.fields.writer]
        label = "Writer model"
        default = ""
        selector = "completion_model"
        [provides.settings_sections.fields.note]
        label = "Note"
        default = ""
    "#,
    )
    .unwrap();
    std::fs::write(source.join("plugin.js"), "").unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();

    let addressed = "editor/settings/format?key=fast-route";
    let default = "editor/settings/format";
    let section = |revision, values: Value| json!({"revision": revision, "values": values});
    let markdown = |value| json!({"markdown": value});
    let scoped = |action: &str| {
        json!({
            "action": action, "plugin": "editor", "section": "format", "key": "fast-route"
        })
    };
    let change = |values: Value| {
        let mut args = scoped("save");
        args["values"] = values;
        args["revision"] = json!(1);
        args
    };
    let listing = dispatch(json!({"action":"list"})).await.unwrap().result;
    assert_eq!(listing["keys"]["model"], json!(["base", "fast-route"]));
    assert_eq!(listing["plugins"][0]["sections"][0]["varies_by"], "model");
    assert_eq!(
        listing["plugins"][0]["sections"][1]["selectors"]["writer"],
        "completion_model"
    );
    assert_eq!(
        listing["keys"]["completion_model"],
        json!(["base", "fast-route"])
    );
    assert_eq!(
        request("GET", addressed, Value::Null).await,
        (
            StatusCode::OK,
            json!({"revision": 1, "values": markdown(false), "overridden": false})
        )
    );
    assert_eq!(
        request("PUT", default, section(1, markdown(true))).await.0,
        StatusCode::OK
    );
    let count = fixture.storage.list_audit_events().await.unwrap().len();
    assert_eq!(
        request("PUT", default, section(1, markdown(true))).await.0,
        StatusCode::OK
    );
    assert_eq!(
        fixture.storage.list_audit_events().await.unwrap().len(),
        count
    );
    assert_eq!(
        dispatch(scoped("read")).await.unwrap().result["values"],
        markdown(true)
    );

    for (suffix, message) in [
        (
            "editor/settings/format?key=fast",
            "unknown model catalogue key",
        ),
        (
            "editor/settings/format?key=fast-route-upstream",
            "unknown model catalogue key",
        ),
        ("editor/settings/format?key=", "unknown model catalogue key"),
        ("reply-notes/settings/notes?key=fast-route", "shared values"),
    ] {
        for (method, body) in [("GET", Value::Null), ("PUT", section(1, markdown(false)))] {
            let (status, error) = request(method, suffix, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(error.to_string().contains(message), "{error}");
        }
    }
    for (revision, body, status) in [
        (2, markdown(false), StatusCode::CONFLICT),
        (1, json!({}), StatusCode::UNPROCESSABLE_ENTITY),
        (
            1,
            json!({"markdown": "false"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            1,
            json!({"markdown": false, "absent": false}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            request("PUT", addressed, section(revision, body)).await.0,
            status
        );
    }
    assert_eq!(
        request("PUT", default, section(1, Value::Null)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        request("PUT", addressed, json!({"revision": 1})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let mut wrong = change(markdown(false));
    wrong["key"] = json!("missing");
    assert!(
        dispatch(wrong)
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown model catalogue key")
    );
    assert_eq!(
        fixture.storage.list_plugin_settings().await.unwrap().len(),
        2
    );

    let overridden = dispatch(change(markdown(false))).await.unwrap().result;
    assert_eq!(
        overridden,
        json!({"revision": 1, "values": markdown(false), "overridden": true})
    );
    assert_eq!(
        request("GET", addressed, Value::Null).await,
        (StatusCode::OK, overridden.clone())
    );
    assert_eq!(
        request("GET", "editor/settings/format?key=base", Value::Null)
            .await
            .1["values"],
        markdown(true)
    );
    state.plugins.load().await.unwrap();
    assert_eq!(request("GET", addressed, Value::Null).await.1, overridden);

    let reset = dispatch(change(Value::Null)).await.unwrap().result;
    assert_eq!(
        reset,
        json!({"revision": 1, "values": markdown(true), "overridden": false})
    );
    let events = fixture
        .storage
        .list_audit_events_by_session(session.id)
        .await
        .unwrap();
    let reset = events
        .iter()
        .find(|event| event.metadata["action"] == "clear_plugin_settings_override")
        .unwrap();
    assert_eq!(reset.entity_id, "editor/format/model/fast-route");
    assert_eq!(reset.metadata["prior_state"]["values"], "override");
    assert_eq!(
        reset.metadata["new_state"]["target"],
        json!({"dimension": "model", "key": "fast-route"})
    );
    assert_eq!(
        reset.metadata["new_state"]["fields"]["markdown"]["value"],
        true
    );

    // Remove and re-add through the same configuration writer as Settings.
    use crate::settings::{SettingsEdit, SettingsEntity, change_settings};
    assert_eq!(
        request("PUT", addressed, section(1, markdown(false)))
            .await
            .0,
        StatusCode::OK
    );
    let retained = "editor/settings/format?key=base";
    assert_eq!(
        request("PUT", retained, section(1, markdown(false)))
            .await
            .0,
        StatusCode::OK
    );
    let edit = || SettingsEdit {
        action: "save_settings",
        summary: "Edit catalogue".into(),
    };
    let writing = "editor/settings/writing";
    let writer = |key: &str| section(1, json!({"writer": key, "note": ""}));
    for key in ["", "base", "fast-route"] {
        assert_eq!(request("PUT", writing, writer(key)).await.0, StatusCode::OK);
    }
    for key in ["fast", "fast-route-upstream", "unknown"] {
        assert_eq!(
            request("PUT", writing, writer(key)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    // Switching a model off and back on preserves its overrides.
    let set_offered = async |offered| {
        let stored = fixture.storage.list_plugin_settings().await.unwrap();
        change_settings(
            state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |request| {
                request.models.get_mut("fast-route").unwrap().offered = offered;
                Ok(edit())
            },
        )
        .await
        .unwrap();
        // As the gateway prunes at start-up, over whatever the catalogue holds.
        state
            .plugins
            .prune_model_settings(&state.active_config().models)
            .await
            .unwrap();
        assert_eq!(
            fixture.storage.list_plugin_settings().await.unwrap(),
            stored
        );
    };

    set_offered(false).await;
    assert_eq!(
        request("GET", writing, Value::Null).await.1,
        writer("fast-route")
    );

    // Both clients submit the whole section, including the unavailable choice.
    let edited = section(1, json!({"writer": "fast-route", "note": "short"}));
    assert_eq!(
        request("PUT", writing, edited.clone()).await,
        (StatusCode::OK, edited.clone())
    );
    state.plugins.load().await.unwrap();
    assert_eq!(request("GET", writing, Value::Null).await.1, edited);
    let restored = dispatch(json!({
        "action": "save", "plugin": "editor", "section": "writing",
        "revision": 1, "values": {"writer": "fast-route", "note": ""}
    }))
    .await
    .unwrap()
    .result;
    assert_eq!(restored, writer("fast-route"));

    // A stale form cannot put a switched-off model back after it was cleared.
    assert_eq!(request("PUT", writing, writer("")).await.0, StatusCode::OK);
    assert_eq!(
        request("PUT", writing, edited).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(request("GET", writing, Value::Null).await.1, writer(""));
    set_offered(true).await;
    assert_eq!(
        request("PUT", writing, writer("fast-route")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        request("GET", addressed, Value::Null).await.1,
        json!({"revision": 1, "values": markdown(false), "overridden": true})
    );
    let mut removed = None;
    change_settings(
        state,
        ConfigChangeCaller::OPERATOR_HTTP,
        SettingsEntity::Document,
        |request| {
            removed = request.models.remove("fast-route");
            Ok(edit())
        },
    )
    .await
    .unwrap();
    assert_eq!(
        request("GET", addressed, Value::Null).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        request("GET", retained, Value::Null).await.1,
        json!({
            "revision": 1, "values": markdown(false), "overridden": true
        })
    );
    assert_eq!(
        fixture.storage.list_plugin_settings().await.unwrap().len(),
        4
    );
    assert!(
        fixture
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .any(|event| {
                event.event_kind == "plugin_settings_override_discarded"
                    && event.entity_id == "editor/format/model/fast-route"
            })
    );
    change_settings(
        state,
        ConfigChangeCaller::OPERATOR_HTTP,
        SettingsEntity::Document,
        |request| {
            request.models.insert("fast-route".into(), removed.unwrap());
            Ok(edit())
        },
    )
    .await
    .unwrap();
    assert_eq!(
        request("GET", addressed, Value::Null).await.1,
        json!({
            "revision": 1, "values": markdown(true), "overridden": false
        })
    );

    // Two forms opened against the same inherited values. One chooses a
    // writer, then the other edits only the note.
    let key = "editor/settings/writing?key=fast-route";
    let original = request("GET", key, Value::Null).await.1;
    assert_eq!(original["overridden"], false);
    let first = request("PUT", key, writer("base")).await.1;
    let count = fixture.storage.list_audit_events().await.unwrap().len();
    assert_eq!(request("PUT", key, writer("base")).await.0, StatusCode::OK);
    assert_eq!(
        fixture.storage.list_audit_events().await.unwrap().len(),
        count
    );
    let mut second = section(1, json!({"note":"new note"}));
    second["baseline"] = original;
    let (status, merged) = request("PUT", key, second).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(merged["values"], json!({"writer":"base","note":"new note"}));
    let mut clear = section(1, Value::Null);
    clear["baseline"] = first.clone();
    assert_eq!(request("PUT", key, clear).await.0, StatusCode::CONFLICT);
    state.plugins.load().await.unwrap();
    assert_eq!(request("GET", key, Value::Null).await.1, merged);

    let agent_save = |baseline: &Value, values: Value| {
        json!({
            "action": "save", "plugin": "editor", "section": "writing", "key": "fast-route",
            "revision": baseline["revision"], "baseline": baseline, "values": values
        })
    };
    dispatch(agent_save(&first, Value::Null)).await.unwrap_err();
    assert_eq!(request("GET", key, Value::Null).await.1, merged);
    let edited = dispatch(agent_save(&first, json!({"writer": ""})))
        .await
        .unwrap()
        .result;
    assert_eq!(edited["values"], json!({"writer": "", "note": "new note"}));
    dispatch(agent_save(&edited, json!({"note": "agent.md"})))
        .await
        .expect_err("no secrets in settings");

    // A new field initially follows the shared default. Saving either
    // layer pins the new field even if every effective value stays put.
    let manifest = source.join("plugin.toml");
    let mut text = std::fs::read_to_string(&manifest).unwrap();
    text.push_str(
        r#"
        [provides.settings_sections.fields.width]
        label = "Width"
        default = 80
    "#,
    );
    std::fs::write(&manifest, &text).unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();
    for path in [writing, key] {
        let reading = request("GET", path, Value::Null).await.1;
        assert_eq!(reading["values"]["width"], 80);
        let count = fixture.storage.list_audit_events().await.unwrap().len();
        for _ in 0..2 {
            let mut pin = section(2, json!({}));
            pin["baseline"] = reading.clone();
            assert_eq!(
                request("PUT", path, pin).await,
                (StatusCode::OK, reading.clone())
            );
        }
        assert_eq!(
            fixture.storage.list_audit_events().await.unwrap().len(),
            count + 1
        );
    }
    std::fs::write(&manifest, text.replace("default = 80", "default = 100")).unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();
    state.plugins.load().await.unwrap();
    let mut shared = request("GET", writing, Value::Null).await.1;
    assert_eq!(shared["values"]["width"], 80);
    shared["values"]["width"] = json!(120);
    assert_eq!(request("PUT", writing, shared).await.0, StatusCode::OK);
    state.plugins.load().await.unwrap();
    assert_eq!(
        request("GET", key, Value::Null).await.1["values"]["width"],
        80
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn discarding_a_model_override_masks_a_secret_that_rotated_to_its_value() {
    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let state = &fixture.state;
    let material = "override-value-now-a-registered-secret";
    let event = || NewAuditEvent {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "plugin_settings".into(),
        entity_id: "notes/files/model/removed".into(),
        event_kind: "configuration_change".into(),
        summary: "Saved override".into(),
        metadata: json!({}),
    };
    fixture
        .storage
        .save_plugin_settings(
            "notes",
            "files",
            Some(("model", "removed")),
            1,
            Some(json!({"path": material})),
            event(),
        )
        .await
        .unwrap();
    let secret_file = state.config_root.join("rotating-credential");
    std::fs::write(&secret_file, "earlier-material").unwrap();
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "rotating".into(),
            material_kind: "text".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::FILE_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: None,
            external_reference: Some(secret_file.display().to_string()),
            details: Default::default(),
        })
        .await
        .unwrap();
    state.secret_manager.refresh_registered_values().await;
    // The file rotates after the store last read the registered values.
    std::fs::write(&secret_file, material).unwrap();

    state
        .plugins
        .prune_model_settings(&state.active_config().models)
        .await
        .unwrap();
    let discarded = fixture
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "plugin_settings_override_discarded")
        .expect("discard was recorded");
    assert!(!discarded.metadata.to_string().contains(material));
}

/// One request to the plugin routes, answered with its status and body.
async fn plugins_http(
    state: &AppState,
    method: &str,
    suffix: &str,
    body: Value,
) -> (axum::http::StatusCode, Value) {
    use tower::ServiceExt;
    let response = crate::server::build_router(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method(method)
                .uri(format!("/api/{suffix}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_named_to_be_stored_as_sent_is_stored_though_it_equals_the_reading() {
    use axum::http::StatusCode;
    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        |_| async {},
    )
    .await;
    let state = &fixture.state;
    let notes = "plugins/reply-notes/settings/notes";
    let reading = plugins_http(state, "GET", notes, Value::Null).await.1;
    assert_eq!(reading["values"]["destination"], "reply-notes.md");
    let save = |destination: &str| {
        json!({
            "revision": reading["revision"], "baseline": reading,
            "values": { "destination": destination },
        })
    };

    // A save whose answer its caller never got, so the caller still holds
    // its first reading when it puts the value back.
    let (status, _) = plugins_http(state, "PUT", notes, save("withdrawn.md")).await;
    assert_eq!(status, StatusCode::OK);
    let mut back = save("reply-notes.md");
    back["store_as_sent"] = json!(["destination"]);
    let (status, stored) = plugins_http(state, "PUT", notes, back).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["values"]["destination"], "reply-notes.md");
    assert_eq!(
        plugins_http(state, "GET", notes, Value::Null).await.1,
        stored
    );

    // A caller that sends back a field as it read it, and does not name
    // it, leaves what another editor has since stored there.
    let (status, _) = plugins_http(state, "PUT", notes, save("theirs.md")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, stored) = plugins_http(state, "PUT", notes, save("reply-notes.md")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stored["values"]["destination"], "theirs.md");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_record_names_each_value_a_save_fixed_in_place_though_it_did_not_change() {
    use axum::http::StatusCode;
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.default = "local".into();
    config
        .providers
        .entries
        .insert("local".into(), Default::default());
    config.models.default = "base".into();
    config.models.entries.insert(
        "base".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "base-upstream".into(),
            ..Default::default()
        },
    );
    let fixture = super::tests::fixture_with(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        |_| async {},
    )
    .await;
    let state = &fixture.state;
    let source = state.config_root.join("editor-source");
    std::fs::create_dir(&source).unwrap();
    let manifest = r#"
        name = "editor"
        version = "1"
        description = "Editing preferences."
        script = "plugin.js"
        [[provides.settings_sections]]
        name = "layout"
        label = "Layout"
        varies_by = "model"
        [provides.settings_sections.fields.note]
        label = "Margin note"
        default = ""
    "#;
    std::fs::write(source.join("plugin.toml"), manifest).unwrap();
    std::fs::write(source.join("plugin.js"), "").unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();

    // The section and one model's override are both saved before the
    // plugin's next version declares a field neither has a value for.
    let shared = "plugins/editor/settings/layout";
    let for_model = "plugins/editor/settings/layout?key=base";
    for (path, note) in [(shared, "shared"), (for_model, "for the model")] {
        let (status, _) = plugins_http(
            state,
            "PUT",
            path,
            json!({ "revision": 1, "values": { "note": note } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let upgraded = format!(
        "{manifest}
        [provides.settings_sections.fields.width]
        label = \"Line width\"
        default = 80
    "
    );
    std::fs::write(source.join("plugin.toml"), upgraded).unwrap();
    state.plugins.install(&source, &[], None).await.unwrap();

    // Each is saved again as it reads, with no field edited.
    for path in [shared, for_model] {
        let reading = plugins_http(state, "GET", path, Value::Null).await.1;
        assert_eq!(reading["values"]["width"], 80);
        let (status, saved) = plugins_http(
            state,
            "PUT",
            path,
            json!({ "revision": 2, "baseline": reading, "values": {} }),
        )
        .await;
        assert_eq!((status, &saved), (StatusCode::OK, &reading));
    }

    let (status, history) = plugins_http(state, "GET", "operator/history", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let saves: Vec<&Value> = history["configuration_changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|change| change["new_state"]["revision"] == 2)
        .collect();
    assert_eq!(saves.len(), 2);
    // What the record says became of one field in one of those saves.
    let said_of = |save: &Value, field: &str| -> Vec<Value> {
        save["changes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|change| {
                change["path"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|segment| segment == field)
            })
            .cloned()
            .collect()
    };
    let mut followed = Vec::new();
    for save in &saves {
        assert_eq!(
            save["prior_state"]["fields"]["width"]["value"],
            save["new_state"]["fields"]["width"]["value"]
        );
        let width = said_of(save, "width");
        assert_eq!(
            width.len(),
            1,
            "the record names the field the save fixed: {save}"
        );
        assert_ne!(width[0]["prior"], width[0]["new"]);
        assert!(width[0]["prior"].is_string() && width[0]["new"].is_string());
        followed.push(width[0]["prior"].clone());
        // The field saved before the upgrade was held already.
        assert_eq!(said_of(save, "note"), Vec::<Value>::new());
    }
    // The section followed the plugin's default; the model's override
    // followed the section's.
    assert_ne!(followed[0], followed[1]);

    // An agent reading the audit trail finds the field named in words.
    let events = fixture.storage.list_audit_events().await.unwrap();
    let recorded: Vec<_> = events
        .iter()
        .filter(|event| {
            event.event_kind == "configuration_change"
                && event.metadata["new_state"]["revision"] == 2
        })
        .collect();
    assert_eq!(recorded.len(), 2);
    for event in recorded {
        assert!(event.summary.contains("Line width"), "{}", event.summary);
        assert!(!event.summary.contains("Margin note"), "{}", event.summary);
    }
}
