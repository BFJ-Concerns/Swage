#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use reqwest::StatusCode;
use serde_json::{Value, json};

use swage_core::{StreamChunk, ToolError};
use swage_device::DeviceConnection;
use swage_gateway::fixtures::ChannelProvider;
use swage_gateway::{secret::CreateSecretRequest, server::build_router, state::AppState};
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
use swage_provider::LlmProvider;
use swage_storage::{
    SqliteStorage,
    store::{Storage, TopicStore},
};
use swage_tool::context::MockToolContext;
use swage_tool::tool::Tool;
use tokio_util::sync::CancellationToken;

use crate::support::{ProcessEnvGuard, start_live_server};

struct DeviceIdentityTool {
    marker: &'static str,
}

#[async_trait]
impl Tool for DeviceIdentityTool {
    fn name(&self) -> &str {
        "device_identity"
    }

    fn description(&self) -> &str {
        "Returns the device marker."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, ToolError> {
        Ok(json!({ "device": self.marker }))
    }
}

fn with_secret_env() -> ProcessEnvGuard {
    let mut guard = ProcessEnvGuard::new();
    guard.set_managed_secret_key(13);
    guard
}

async fn start_test_server(
    db_path: Option<&Path>,
    provider: impl LlmProvider + 'static,
    dispatcher: swage_gateway::tool::ToolDispatcher,
) -> (SocketAddr, AppState) {
    let storage = Arc::new(match db_path {
        Some(path) => SqliteStorage::open(path).unwrap(),
        None => SqliteStorage::in_memory().unwrap(),
    });
    let config = swage_config::ResolvedConfig::default();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        dispatcher,
        None,
    );
    let router: Router = build_router(state.clone());
    let (addr, _server) = start_live_server(router).await;
    (addr, state)
}

async fn create_secret_ref(state: &AppState, name: &str, value: &str) -> String {
    state
        .secret_manager
        .create_secret(CreateSecretRequest {
            name: name.to_string(),
            material_kind: "device_credential".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "gateway".into(),
            scope_id: None,
            metadata: None,
            value: Some(value.to_string()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap()
        .reference
}

async fn post_json(addr: SocketAddr, path: &str, body: Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

async fn get_json(addr: SocketAddr, path: &str) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .get(format!("http://{addr}{path}"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap();
    (status, body)
}

/// Capture an export and download it.
async fn capture_export(addr: SocketAddr) -> (StatusCode, Value) {
    let (status, summary) = post_json(addr, "/api/recovery/exports", json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{summary:?}");
    let id = summary["id"].as_str().expect("the export's id");
    get_json(addr, &format!("/api/recovery/exports/{id}")).await
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_exports_are_listed_and_downloadable() {
    let provider = ChannelProvider::new("onboarding-recovery-test", vec![]);
    let dispatcher = swage_gateway::tool::ToolDispatcher::allow_all(vec![]);
    let (addr, _state) = start_test_server(None, provider, dispatcher).await;

    let (empty_status, empty_body) = get_json(addr, "/api/recovery/exports").await;
    assert_eq!(empty_status, StatusCode::OK);
    assert_eq!(empty_body["exports"].as_array().unwrap().len(), 0);

    let (export_status, export_body) = capture_export(addr).await;
    assert_eq!(export_status, StatusCode::OK);

    let (list_status, list_body) = get_json(addr, "/api/recovery/exports").await;
    assert_eq!(list_status, StatusCode::OK);
    let exports = list_body["exports"].as_array().unwrap();
    assert_eq!(exports.len(), 1);
    assert_eq!(
        exports[0]["topics"],
        json!(export_body["topics"].as_array().unwrap().len())
    );
    assert!(exports[0]["size_bytes"].as_u64().unwrap() > 0);

    let export_id = exports[0]["id"].as_str().unwrap();
    let (download_status, download_body) =
        get_json(addr, &format!("/api/recovery/exports/{export_id}")).await;
    assert_eq!(download_status, StatusCode::OK);
    assert_eq!(download_body, export_body);
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_onboarding_pairs_device_and_delivers_first_message() {
    let _guard = with_secret_env();
    let workspace = tempfile::TempDir::new().unwrap();
    let (channel_tx, channel_rx) = tokio::sync::mpsc::channel(10);
    let provider = ChannelProvider::new("onboarding-recovery-test", vec![channel_rx]);
    let dispatcher =
        swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(DeviceIdentityTool {
            marker: "gateway-unused",
        }) as Arc<dyn Tool>]);
    let (addr, state) = start_test_server(None, provider, dispatcher).await;
    let shared_token_secret_ref = create_secret_ref(&state, "Pair token", "pair-secret").await;

    let (pair_status, pair_body) =
        post_json(addr, "/api/onboarding/devices/pairing-codes", json!({})).await;
    assert_eq!(pair_status, StatusCode::CREATED);

    let (redeem_status, redeem_body) = post_json(
        addr,
        "/api/onboarding/devices/redeem",
        json!({
            "pairing_code": pair_body["pairing_code"],
            "device_id": "paired-device-a",
            "label": "Paired Device A",
            "kind": "attached_device",
            "shared_token_secret_ref": shared_token_secret_ref,
            "workspace_root": workspace.path().to_string_lossy()
        }),
    )
    .await;
    assert_eq!(redeem_status, StatusCode::CREATED);
    assert_eq!(redeem_body["device_id"], "paired-device-a");

    let (link_status, link_body) = post_json(
        addr,
        "/api/onboarding/channels",
        json!({
            "integration": "dev_dm",
            "account": "workspace-a",
            "conversation": "alice"
        }),
    )
    .await;
    assert_eq!(link_status, StatusCode::CREATED);

    channel_tx
        .send(StreamChunk::Delta {
            content: "paired hello".into(),
        })
        .await
        .unwrap();
    channel_tx
        .send(StreamChunk::Done {
            finish_reason: None,
        })
        .await
        .unwrap();

    let (inbound_status, inbound_body) = post_json(
        addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "hello from linked channel"
        }),
    )
    .await;
    assert_eq!(inbound_status, StatusCode::ACCEPTED);
    assert_eq!(inbound_body["session_id"], link_body["session_id"]);
    assert_eq!(inbound_body["response"], "paired hello");

    let (devices_status, devices_body) = get_json(addr, "/api/devices").await;
    assert_eq!(devices_status, StatusCode::OK);
    assert!(
        devices_body["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|device| device["device_id"] == "paired-device-a"),
        "paired device should be present after redeeming a pairing code: {devices_body:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_bundle_exports_and_imports_operator_state_into_fresh_instance() {
    let _guard = with_secret_env();
    let device_workspace = tempfile::TempDir::new().unwrap();
    let origin_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    let origin_db = origin_dir.path().join("origin.db");
    let destination_db = destination_dir.path().join("destination.db");

    let origin_provider = ChannelProvider::new("onboarding-recovery-test", vec![]);
    let origin_dispatcher =
        swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(DeviceIdentityTool {
            marker: "gateway-unused",
        }) as Arc<dyn Tool>]);
    let (origin_addr, origin_state) =
        start_test_server(Some(&origin_db), origin_provider, origin_dispatcher).await;
    let recovery_secret_ref =
        create_secret_ref(&origin_state, "Recovery token", "recovery-secret").await;

    let (_, pair_body) = post_json(
        origin_addr,
        "/api/onboarding/devices/pairing-codes",
        json!({}),
    )
    .await;
    let (redeem_status, _) = post_json(
        origin_addr,
        "/api/onboarding/devices/redeem",
        json!({
            "pairing_code": pair_body["pairing_code"],
            "device_id": "recovery-device-a",
            "label": "Recovery Device A",
            "kind": "attached_device",
            "shared_token_secret_ref": recovery_secret_ref,
            "workspace_root": device_workspace.path().to_string_lossy()
        }),
    )
    .await;
    assert_eq!(redeem_status, StatusCode::CREATED);

    let (link_status, link_body) = post_json(
        origin_addr,
        "/api/onboarding/channels",
        json!({
            "integration": "dev_dm",
            "account": "workspace-a",
            "conversation": "alice",
            "home_target": { "kind": "local_storage" }
        }),
    )
    .await;
    assert_eq!(link_status, StatusCode::CREATED);
    let session_id = link_body["session_id"].as_str().unwrap();

    let (schedule_status, _) = post_json(
        origin_addr,
        "/api/schedules",
        json!({
            "message": "Nightly sweep",
            "spec": { "kind": "interval", "every": "every 10 minutes" },
            "session": { "policy": "continuation", "session_id": session_id },
            "routing": { "deliver_to_origin": false, "store_local_output": true }
        }),
    )
    .await;
    assert_eq!(schedule_status, StatusCode::CREATED);

    let (general_schedule_status, general_schedule) = post_json(
        origin_addr,
        "/api/schedules",
        json!({
            "message": "General morning check",
            "spec": { "kind": "interval", "every": "every 1 days" },
            "session": { "policy": "fresh", "agent_id": "gateway" },
            "script": { "command": "./check.sh", "then": "wake_agent", "timeout_secs": 20 }
        }),
    )
    .await;
    assert_eq!(
        general_schedule_status,
        StatusCode::CREATED,
        "{general_schedule}"
    );

    // The conversation asks before changes, and an agent held to what it was
    // given left the sweep.
    let asks = PermissionChoice {
        preset: PermissionPreset::TakesWhatItNeeds,
        ask_before_changes: true,
    };
    origin_state
        .storage
        .set_session_permission_preset(session_id.parse().unwrap(), asks)
        .await
        .unwrap();
    let limits = json!({ "preset": "workspace", "asks_before_changes": true });
    let sweep = origin_state
        .storage
        .list_schedules()
        .await
        .unwrap()
        .into_iter()
        .find(|schedule| schedule.message == "Nightly sweep")
        .unwrap();
    origin_state
        .storage
        .update_schedule(
            sweep.id,
            swage_storage::UpdateSchedule {
                limits_handed_on: Some(swage_storage::LimitsChange::Hold {
                    to: limits.clone(),
                    worked_out_from: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let (export_status, mut export_body) = capture_export(origin_addr).await;
    assert_eq!(export_status, StatusCode::OK);
    // Whoever edits a bundle can write any owner in it.
    export_body["secrets"][0]["owner_kind"] = json!("agent");
    let exported_general = export_body["schedules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|schedule| schedule["message"] == "General morning check")
        .expect("general schedule is exported");
    assert!(
        exported_general["session_policy"].get("topic_id").is_none(),
        "the general scope is absent from the exported policy: {exported_general}"
    );

    let destination_provider = ChannelProvider::new("onboarding-recovery-test", vec![]);
    let destination_dispatcher =
        swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(DeviceIdentityTool {
            marker: "gateway-unused",
        }) as Arc<dyn Tool>]);
    let (destination_addr, destination_state) = start_test_server(
        Some(&destination_db),
        destination_provider,
        destination_dispatcher,
    )
    .await;

    let (import_status, import_body) = post_json(
        destination_addr,
        "/api/recovery/import",
        json!({ "bundle": export_body }),
    )
    .await;
    assert_eq!(import_status, StatusCode::ACCEPTED, "{import_body:?}");
    let masked = destination_state
        .storage
        .registered_secret_values()
        .current();
    let imported: Vec<_> = export_body["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|secret| secret["status"] == "active")
        .filter_map(|secret| secret["managed_value"].as_str())
        .collect();
    assert!(!imported.is_empty());
    for value in imported {
        assert!(
            masked.iter().any(|held| held == value),
            "an imported secret is masked from the moment it is stored"
        );
    }

    let (_, secrets_body) = get_json(destination_addr, "/api/secrets").await;
    let owners: Vec<_> = secrets_body["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|secret| &secret["owner_kind"])
        .collect();
    assert!(
        owners.iter().any(|owner| **owner == "operator")
            && !owners.iter().any(|owner| **owner == "agent"),
        "no imported secret is taken for an agent's: {owners:?}"
    );

    let (_, links_body) = get_json(destination_addr, "/api/onboarding/channels").await;
    assert_eq!(links_body["links"][0]["integration"], "dev_dm");
    assert_eq!(links_body["links"][0]["account"], "workspace-a");

    let (_, devices_body) = get_json(destination_addr, "/api/devices").await;
    assert!(
        devices_body["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|device| device["device_id"] == "recovery-device-a"),
        "import should restore devices: {devices_body:?}"
    );

    let (_, schedules_body) = get_json(destination_addr, "/api/schedules").await;
    assert_eq!(schedules_body["schedules"][0]["message"], "Nightly sweep");
    assert_eq!(
        schedules_body["schedules"][0]["session"]["policy"],
        "continuation"
    );
    // Neither comes back freer than it was.
    let restored = destination_state.storage.list_schedules().await.unwrap();
    let limits_of = |message: &str| {
        restored
            .iter()
            .find(|schedule| schedule.message == message)
            .unwrap()
            .limits_handed_on
            .clone()
    };
    assert_eq!(limits_of("Nightly sweep"), Some(limits));
    assert_eq!(limits_of("General morning check"), None);
    let linked = links_body["links"][0]["session_id"].as_str().unwrap();
    let linked = destination_state
        .storage
        .get_session(linked.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(linked.permission_choice(), Some(asks));

    let restored_general = schedules_body["schedules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|schedule| schedule["message"] == "General morning check")
        .expect("general schedule is restored");
    assert!(
        restored_general["session"].get("topic_id").is_none(),
        "the restored schedule remains in the general scope: {restored_general}"
    );
    assert_eq!(restored_general["script"], general_schedule["script"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_bundle_restores_service_after_installation_move() {
    let _guard = with_secret_env();
    let device_workspace = tempfile::TempDir::new().unwrap();
    let origin_dir = tempfile::tempdir().unwrap();
    let destination_dir = tempfile::tempdir().unwrap();
    let origin_db = origin_dir.path().join("origin.db");
    let destination_db = destination_dir.path().join("destination.db");

    let origin_provider = ChannelProvider::new("onboarding-recovery-test", vec![]);
    let origin_dispatcher =
        swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(DeviceIdentityTool {
            marker: "gateway-unused",
        }) as Arc<dyn Tool>]);
    let (origin_addr, origin_state) =
        start_test_server(Some(&origin_db), origin_provider, origin_dispatcher).await;
    let moved_secret_ref = create_secret_ref(&origin_state, "Moved token", "moved-secret").await;

    let (_, pair_body) = post_json(
        origin_addr,
        "/api/onboarding/devices/pairing-codes",
        json!({}),
    )
    .await;
    let _ = post_json(
        origin_addr,
        "/api/onboarding/devices/redeem",
        json!({
            "pairing_code": pair_body["pairing_code"],
            "device_id": "moved-device-a",
            "label": "Moved Device A",
            "kind": "attached_device",
            "shared_token_secret_ref": moved_secret_ref,
            "workspace_root": device_workspace.path().to_string_lossy()
        }),
    )
    .await;
    let _ = post_json(
        origin_addr,
        "/api/onboarding/channels",
        json!({
            "integration": "dev_dm",
            "account": "workspace-a",
            "conversation": "alice"
        }),
    )
    .await;

    let (_, export_body) = capture_export(origin_addr).await;

    let (channel_tx, channel_rx) = tokio::sync::mpsc::channel(10);
    let destination_provider = ChannelProvider::new("onboarding-recovery-test", vec![channel_rx]);
    let destination_dispatcher =
        swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(DeviceIdentityTool {
            marker: "gateway-unused",
        }) as Arc<dyn Tool>]);
    let (destination_addr, destination_state) = start_test_server(
        Some(&destination_db),
        destination_provider,
        destination_dispatcher,
    )
    .await;

    let (import_status, import_body) = post_json(
        destination_addr,
        "/api/recovery/import",
        json!({ "bundle": export_body }),
    )
    .await;
    assert_eq!(import_status, StatusCode::ACCEPTED, "{import_body:?}");

    channel_tx
        .send(StreamChunk::Delta {
            content: "restored channel reply".into(),
        })
        .await
        .unwrap();
    channel_tx
        .send(StreamChunk::Done {
            finish_reason: None,
        })
        .await
        .unwrap();

    let (inbound_status, inbound_body) = post_json(
        destination_addr,
        "/api/channels/dev-dm/inbound",
        json!({
            "account": "workspace-a",
            "user_id": "alice",
            "text": "still there?"
        }),
    )
    .await;
    assert_eq!(inbound_status, StatusCode::ACCEPTED);
    assert_eq!(inbound_body["response"], "restored channel reply");

    // The moved device dials the restored gateway with the credential the
    // import carried across, and serves it.
    let device = Arc::new(DeviceConnection {
        gateway_url: format!("http://{destination_addr}"),
        device_id: "moved-device-a".into(),
        shared_token: "moved-secret".into(),
        label: None,
        dispatcher: Arc::new(swage_gateway::tool::ToolDispatcher::allow_all(vec![
            Arc::new(DeviceIdentityTool {
                marker: "moved-device",
            }) as Arc<dyn Tool>,
        ])),
        workspace_roots: vec![device_workspace.path().to_path_buf()],
        reconnect_delay: std::time::Duration::from_millis(100),
    });
    let device_shutdown = CancellationToken::new();
    let _device_task = tokio::spawn(Arc::clone(&device).run(device_shutdown.clone()));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (_, presence) = get_json(destination_addr, "/api/presence").await;
        let connected = presence["devices"].as_array().is_some_and(|devices| {
            devices.iter().any(|device| {
                device["device_id"] == "moved-device-a" && device["state"] == "connected"
            })
        });
        if connected {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "moved device never connected: {presence:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let resolved_device = swage_gateway::device::resolve_device(
        &destination_state,
        Some(&json!({ "device_id": "moved-device-a" })),
    )
    .await
    .expect("imported device should resolve after installation move");
    let mut ctx = MockToolContext::new("gateway", "recovery-session");
    ctx.working_directory = device_workspace.path().to_path_buf();
    let tool_result = swage_gateway::device::execute_on_remote_device(
        &destination_state,
        &resolved_device,
        "device_identity",
        &json!({}),
        &ctx,
    )
    .await
    .unwrap();
    assert_eq!(tool_result["device"], "moved-device");

    device_shutdown.cancel();
}
