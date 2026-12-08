use super::*;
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

    let fixture =
        super::tests::fixture_for_agent(swage_storage::fixtures::FIXTURE_AGENT_ID, |_| async {})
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
    let http = |method, body: Value| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/api/plugins/reply-notes/settings/notes")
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
}
