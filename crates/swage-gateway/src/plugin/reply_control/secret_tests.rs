use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use swage_storage::AuditStore;
use tower::ServiceExt;

use super::tests::{Package, call_for, fixture_with_package};

const PLUGIN: &str = "secret-probe";
const BINDINGS: &str = "/api/plugins/secret-probe/secret-bindings";
const MATERIAL: &str = "test-only held credential with \"quotes\"";

const MANIFEST: &str = r#"
    name = "secret-probe"
    version = "1"
    description = "Read a declared secret."
    script = "plugin.js"
    grants = ["tools"]

    [[secrets]]
    name = "catalogue"
    description = "Catalogue credential."

    [[provides.reply_controls]]
    name = "probe"
    label = "Check catalogue"
"#;

const SCRIPT: &str = r#"
    let cached;
    swage.provide.replyControl("probe", async () => {
        if (cached) return { message: "Cached credential" };
        try {
            await swage.readSecret("undeclared");
            return { message: "Unexpected declaration" };
        } catch {}
        try {
            cached = await swage.readSecret("catalogue");
        } catch (error) {
            return { message: error.name };
        }
        try {
            await swage.callTool("shell", { command: ":" });
            return { message: "Host call was allowed" };
        } catch (error) {
            return { message: error.message + " " + cached };
        }
    });
"#;

async fn http(router: &Router, method: &str, path: &str, json: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(json.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 64_000).await.unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(
        !text.contains("test-only held credential"),
        "secret leaked on {path}"
    );
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_grants_its_password_from_the_persons_store_until_the_person_replaces_it() {
    use crate::tool::{Tool, plugin_package::PluginPackageTool, resource::resource_tools};

    let root = tempfile::tempdir().unwrap();
    let file = format!("'{}'/\"$SWAGE_LOGIN_ID\"", root.path().display());
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.logins.save_command = format!("cat > {file}");
    config.runtime.logins.read_command = format!("cat {file}");
    config.runtime.logins.remove_command = format!("rm {file}");
    let fixture = Box::pin(fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        config,
        Package {
            name: PLUGIN,
            manifest: MANIFEST,
            script: SCRIPT,
            tools: Vec::new(),
        },
        |_| async {},
    ))
    .await;
    let base = swage_tool::context::MockToolContext::new("gateway", fixture.session_id.to_string());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let context = crate::tool_executor::GatewayToolContext::new(&base, tx, fixture.storage.clone())
        .with_app_state(Some(fixture.state.clone()));
    let stored = resource_tools()
        .into_iter()
        .find(|tool| tool.name() == "secret")
        .unwrap()
        .execute(
            json!({"operation": "create_secret", "body": {
                "name": "catalogue", "material_kind": "password", "owner_kind": "agent",
                "scope_kind": "plugin", "scope_id": PLUGIN,
                "backend_kind": "managed", "value": MATERIAL,
            }}),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(stored["backend_kind"], "command");
    let id = stored["id"].as_str().unwrap();
    assert_eq!(stored["in_own_store"], true);
    let grant = json!({
        "action": "grant_secret", "plugin": PLUGIN, "revision": 1,
        "secret_name": "catalogue", "secret_id": id,
    });
    PluginPackageTool
        .execute(grant.clone(), &context)
        .await
        .unwrap();
    let read = async || {
        Box::pin(super::invoke(
            &fixture.state,
            &crate::config_change::RouteCaller::PERSON,
            call_for(&fixture, fixture.reply_id, "probe", 1, None),
        ))
        .await
        .unwrap()
        .message
    };
    let answer = read().await;
    assert!(answer.ends_with("[REDACTED_SECRET]"), "{answer}");
    assert!(!answer.contains(MATERIAL));

    let router = crate::server::build_router(fixture.state.clone());
    let (status, _) = http(
        &router,
        "POST",
        &format!("/api/secrets/{id}/rotate"),
        json!({"value": "the persons password"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read().await, "HostCapabilityError");
    assert!(PluginPackageTool.execute(grant, &context).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_secret_grants_follow_the_serving_revision_and_are_audited() {
    let fixture = fixture_with_package(
        swage_storage::fixtures::FIXTURE_AGENT_ID,
        swage_config::ResolvedConfig::default(),
        Package {
            name: PLUGIN,
            manifest: MANIFEST,
            script: SCRIPT,
            tools: Vec::new(),
        },
        |_| async {},
    )
    .await;
    let router = crate::server::build_router(fixture.state.clone());

    let held_path = fixture.state.config_root.join("held-material");
    std::fs::write(&held_path, MATERIAL).unwrap();
    let (status, held) = http(
        &router,
        "POST",
        "/api/secrets",
        json!({
            "name": "Held key", "material_kind": "plugin_secret", "owner_kind": "operator",
            "scope_kind": "plugin", "scope_id": PLUGIN,
            "backend_kind": "file", "external_reference": held_path,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{held}");
    let held_id = &held["id"];
    let (status, other) = http(&router, "POST", "/api/secrets", json!({
        "name": "Another plugin's key", "material_kind": "plugin_secret", "owner_kind": "operator",
        "scope_kind": "plugin", "scope_id": "another-plugin",
        "backend_kind": "file", "external_reference": held_path,
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{other}");

    let list = || async {
        let (status, body) = http(&router, "GET", "/api/plugins", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["name"] == PLUGIN)
            .unwrap()
            .clone()
    };
    let invoke = || async {
        let session = fixture.session_id;
        let reply = fixture.reply_id;
        let (status, offers) = http(
            &router,
            "GET",
            &format!("/api/conversations/{session}/reply-controls"),
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{offers}");
        let offer = offers["controls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|offer| offer["control"]["label"] == "Check catalogue")
            .unwrap();
        let function: String =
            url::form_urlencoded::byte_serialize(offer["function"].as_str().unwrap().as_bytes())
                .collect();
        let (status, result) = http(
            &router,
            "POST",
            &format!("/api/conversations/{session}/messages/{reply}/reply-controls/{function}"),
            json!({ "binding": offer["binding"] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result["message"].as_str().unwrap().to_owned()
    };
    let grant = |revision, name, secret_id| {
        json!({
            "action": "grant", "revision": revision, "name": name, "secret_id": secret_id,
        })
    };
    let revoke =
        |revision| json!({ "action": "revoke", "revision": revision, "name": "catalogue" });

    assert_eq!(list().await["secrets"][0]["secret_id"], Value::Null);
    assert_eq!(invoke().await, "HostCapabilityError");
    for invalid in [
        grant(1, "missing", held_id),
        grant(1, "catalogue", &other["id"]),
    ] {
        assert_eq!(
            http(&router, "PUT", BINDINGS, invalid).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    // Fail the grant's audit write after the INSERT. The grant must roll back.
    fixture.storage.with_conn(|conn| conn.execute_batch(
        "CREATE TEMP TRIGGER refuse_grant BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'secret_granted' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
    )).await.unwrap();
    assert!(
        !http(&router, "PUT", BINDINGS, grant(1, "catalogue", held_id))
            .await
            .0
            .is_success()
    );
    assert_eq!(list().await["secrets"][0]["secret_id"], Value::Null);
    fixture
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_grant"))
        .await
        .unwrap();

    let (status, summary) = http(&router, "PUT", BINDINGS, grant(1, "catalogue", held_id)).await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(&summary["secrets"][0]["secret_id"], held_id);
    fixture.state.plugins.load().await.unwrap();
    assert_eq!(&list().await["secrets"][0]["secret_id"], held_id);

    // A resolved value still cannot leave the host without a delivery record.
    fixture.storage.with_conn(|conn| conn.execute_batch(
        "CREATE TEMP TRIGGER refuse_delivery BEFORE INSERT ON audit_events
         WHEN NEW.event_kind = 'secret_delivered' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
    )).await.unwrap();
    assert_eq!(invoke().await, "HostUnavailableError");
    fixture
        .storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER refuse_delivery"))
        .await
        .unwrap();

    assert_eq!(
        invoke().await,
        "This invocation has read a secret and cannot call host tools, models, turns or context operations. [REDACTED_SECRET]",
    );
    let (status, summary) = http(&router, "PUT", BINDINGS, revoke(1)).await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["secrets"][0]["secret_id"], Value::Null);
    assert_eq!(invoke().await, "HostCapabilityError");

    assert_eq!(
        http(&router, "PUT", BINDINGS, grant(1, "catalogue", held_id))
            .await
            .0,
        StatusCode::OK
    );
    let source = fixture.state.config_root.join(PLUGIN);
    let (status, revision) = http(
        &router,
        "POST",
        "/api/plugins",
        json!({ "source_path": source }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revision}");
    assert_eq!(revision["revision"], 2);
    assert_eq!(revision["secrets"][0]["secret_id"], Value::Null);
    for stale in [grant(1, "catalogue", held_id), revoke(1)] {
        assert_eq!(
            http(&router, "PUT", BINDINGS, stale).await.0,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(invoke().await, "HostCapabilityError");

    assert_eq!(
        http(&router, "PUT", BINDINGS, grant(2, "catalogue", held_id))
            .await
            .0,
        StatusCode::OK
    );
    let (status, _) = http(
        &router,
        "POST",
        &format!("/api/secrets/{}/revoke", held_id.as_str().unwrap()),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(invoke().await, "HostCapabilityError");

    let events = fixture.storage.list_audit_events().await.unwrap();
    let receipts: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "secret_delivered")
        .collect();
    assert_eq!(receipts.len(), 1);
    let receipt = receipts[0];
    assert_eq!(receipt.session_id, Some(fixture.session_id));
    assert_eq!(receipt.entity_id, PLUGIN);
    let action = events
        .iter()
        .find(|event| {
            event.event_kind == "plugin_reply_control_invoked"
                && event.metadata["invocation_id"] == receipt.metadata["invocation_id"]
        })
        .expect("the invoking action is recorded");
    assert_eq!(action.metadata["tool_calls"], json!([]));
    assert_eq!(receipt.metadata["declared_name"], "catalogue");
    assert_eq!(receipt.metadata["revision"], 1);
    assert_eq!(&receipt.metadata["secret_id"], held_id);
    assert!(receipt.metadata["call_id"].is_string());
    assert!(
        events
            .iter()
            .any(|event| event.event_kind == "plugin_reply_control_started"
                && event.metadata["invocation_id"] == receipt.metadata["invocation_id"])
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_kind == "secret_granted")
            .count(),
        3
    );
    let revocation = events
        .iter()
        .find(|event| event.event_kind == "secret_revoked")
        .unwrap();
    assert_eq!(&revocation.metadata["previous_secret_id"], held_id);
    assert_eq!(revocation.metadata["secret_id"], Value::Null);
    assert!(events.iter().all(|event| {
        !event
            .metadata
            .to_string()
            .contains("test-only held credential")
    }));
}
