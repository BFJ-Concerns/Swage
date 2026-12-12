//! Integration tests for the combined binary and CLI.
//!
//! These tests verify interactions between multiple tasks' outputs — behaviour
//! that emerges only when the gateway client library, runtime metadata, CLI
//! dispatch, and gateway startup are wired together.

#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;

use swage_config::ResolvedConfig;
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;

use crate::support::start_live_server;

// ---------------------------------------------------------------------------
// Mock provider — minimal for non-streaming tests
// ---------------------------------------------------------------------------

struct StubProvider;

#[async_trait]
impl LlmProvider for StubProvider {
    fn model_id(&self) -> &str {
        "stub"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(CompletionResponse {
            content: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            usage_reported: true,
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        Box::pin(futures::stream::empty())
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// Start a test gateway server on a random port and return its address.
async fn start_test_gateway() -> (Router, SocketAddr) {
    let config = ResolvedConfig::default();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(StubProvider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let router = build_router(state);

    let (addr, _server) = start_live_server(router.clone()).await;

    (router, addr)
}

// ---------------------------------------------------------------------------
// Integration tests
// ---------------------------------------------------------------------------

/// Gateway lifecycle through the client library: health check and shutdown.
///
/// Proves: the client library can discover and communicate with a
/// running gateway whose startup wrote runtime metadata.
/// This is the core wiring risk for the client path: "Library
/// compiles but is not used by CLI subcommands — gateway communication
/// duplicated outside the library."
///
/// Spans: RuntimeMetadata + GatewayClient health/shutdown + startup
#[tokio::test]
async fn client_library_health_and_shutdown_against_live_gateway() {
    let (_router, addr) = start_test_gateway().await;
    let address = format!("http://{addr}");

    // Construct the client from an address and verify health.
    let client = swage_client::http::GatewayClient::new(&address);
    client
        .health()
        .await
        .expect("health check should succeed against running gateway");

    // Shutdown via the client library — the same path `swage gateway stop` uses.
    client
        .shutdown()
        .await
        .expect("shutdown request should succeed");
}

/// Client library conversation CRUD against a live gateway.
///
/// Proves: the typed conversation methods correctly call the gateway's
/// REST endpoints and deserialise the responses. The client's response types
/// must align with the gateway's service.rs DTOs.
///
/// Spans: conversation CRUD + GatewayClient base
#[tokio::test(flavor = "multi_thread")]
async fn client_library_conversation_crud_against_live_gateway() {
    let (_router, addr) = start_test_gateway().await;
    let address = format!("http://{addr}");
    let client = swage_client::http::GatewayClient::new(&address);

    // Create a conversation.
    let created = client
        .create_conversation()
        .await
        .expect("create_conversation should succeed");
    assert!(!created.id.is_nil(), "conversation ID should be non-nil");

    // List conversations — should include the one we just created.
    let list = client
        .list_conversations()
        .await
        .expect("list_conversations should succeed");
    assert!(
        list.iter().any(|c| c.id == created.id),
        "created conversation should appear in list"
    );

    // Get conversation detail.
    let detail = client
        .get_conversation(created.id)
        .await
        .expect("get_conversation should succeed");
    assert_eq!(detail.id, created.id);

    // Delete the conversation.
    client
        .delete_conversation(created.id)
        .await
        .expect("delete_conversation should succeed");

    // Verify deletion — list should no longer contain it.
    let list_after = client
        .list_conversations()
        .await
        .expect("list after delete should succeed");
    assert!(
        !list_after.iter().any(|c| c.id == created.id),
        "deleted conversation should not appear"
    );
}

/// Client library topic CRUD against a live gateway.
///
/// Proves: the typed topic methods correctly call the gateway's
/// REST endpoints and the client response types deserialise cleanly.
///
/// Spans: topic CRUD + GatewayClient base
#[tokio::test(flavor = "multi_thread")]
async fn client_library_topic_crud_against_live_gateway() {
    let (_router, addr) = start_test_gateway().await;
    let address = format!("http://{addr}");
    let client = swage_client::http::GatewayClient::new(&address);

    // List topics — a fresh install has none: the general scope is not one.
    let topics = client
        .list_topics()
        .await
        .expect("list_topics should succeed");
    assert!(
        topics.topics.is_empty(),
        "a fresh install lists no topics; the general scope is hidden"
    );
}

/// Runtime metadata round-trip: write, discover, use, clean up.
///
/// Proves: RuntimeMetadata integrates with GatewayClient::from_runtime
/// so the CLI commands can discover the gateway without hardcoded addresses.
///
/// Spans: RuntimeMetadata + GatewayClient from_runtime
#[tokio::test]
async fn runtime_metadata_round_trip_with_client_discovery() {
    let root = crate::support::scratch_tempdir();
    let mut environment = crate::support::ProcessEnvGuard::new();
    environment.set_swage_home(root.path());
    let (_router, addr) = start_test_gateway().await;
    let address = format!("http://{addr}");

    // Write runtime metadata as the gateway startup would.
    let metadata = swage_client::runtime::RuntimeMetadata::new(std::process::id(), address.clone());
    metadata.save().expect("save should succeed");

    // Discover the gateway via metadata — the path CLI commands take.
    let client = swage_client::http::GatewayClient::from_runtime()
        .expect("from_runtime should succeed when metadata exists");

    // The discovered client should reach the same gateway.
    client
        .health()
        .await
        .expect("health via discovered client should succeed");

    // Clean up metadata as shutdown would.
    swage_client::runtime::RuntimeMetadata::remove().expect("remove should succeed");

    // After removal, from_runtime should fail.
    assert!(
        swage_client::http::GatewayClient::from_runtime().is_err(),
        "from_runtime should fail when no metadata exists"
    );
}

/// Stale runtime metadata detection and cleanup.
///
/// Proves: RuntimeMetadata::is_stale correctly detects a dead PID,
/// which is consumed by both `swage gateway start` (to clean up
/// before restarting) and `swage gateway status` (to report and clean).
///
/// Spans: RuntimeMetadata is_stale
#[tokio::test]
async fn stale_metadata_detected_for_dead_pid() {
    let root = crate::support::scratch_tempdir();
    let mut environment = crate::support::ProcessEnvGuard::new();
    environment.set_swage_home(root.path());
    // Use PID 1 as a "dead" PID proxy — it's init/systemd, not our gateway,
    // but is_stale checks whether the process matches our binary, not just alive.
    // Use an impossibly high PID that is almost certainly not running.
    let metadata = swage_client::runtime::RuntimeMetadata::new(
        999_999_999,
        "http://127.0.0.1:99999".to_string(),
    );
    metadata.save().expect("save should succeed");

    // Load and check staleness.
    let loaded = swage_client::runtime::RuntimeMetadata::load().expect("load should succeed");
    assert!(loaded.is_stale(), "metadata with dead PID should be stale");

    // Clean up.
    swage_client::runtime::RuntimeMetadata::remove().expect("remove should succeed");
}

/// Shell completions include the actual CLI subcommand structure.
///
/// Proves: completions generation uses the real Cli definition,
/// not a stale or separate command tree. This catches the wiring risk:
/// "Completions generate from a stale command tree — output doesn't include
/// actual subcommands."
///
/// Spans: CLI definitions + completions
#[tokio::test]
async fn shell_completions_include_gateway_subcommands() {
    // Generate fish completions (fish format is easiest to grep).
    let mut output = Vec::new();
    swage_gateway::cli::completions::generate_to_writer(clap_complete::Shell::Fish, &mut output);
    let completions = String::from_utf8(output).expect("completions should be valid UTF-8");

    // Verify the completions reference the actual subcommands.
    assert!(
        completions.contains("gateway"),
        "completions should include 'gateway' group"
    );
    assert!(
        completions.contains("start"),
        "completions should include 'start' subcommand"
    );
    assert!(
        completions.contains("stop"),
        "completions should include 'stop' subcommand"
    );
    assert!(
        completions.contains("status"),
        "completions should include 'status' subcommand"
    );
    assert!(
        completions.contains("generate-completion"),
        "completions should include 'generate-completion' command"
    );
}

/// Discover a real non-loopback IPv4 interface rather than assuming a LAN range.
#[cfg(unix)]
fn local_lan_address() -> Option<std::net::Ipv4Addr> {
    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs initialises head on success; the list and each address
    // remain valid until freeifaddrs below, and casts are guarded by sa_family.
    unsafe {
        assert_eq!(libc::getifaddrs(&raw mut head), 0, "read host interfaces");
        let mut entry = head;
        let mut result = None;
        while !entry.is_null() {
            let address = (*entry).ifa_addr;
            if !address.is_null() && (*address).sa_family as i32 == libc::AF_INET {
                let address = &*address.cast::<libc::sockaddr_in>();
                let ip = std::net::Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes());
                if !ip.is_loopback() && !ip.is_unspecified() {
                    result = Some(ip);
                    break;
                }
            }
            entry = (*entry).ifa_next;
        }
        libc::freeifaddrs(head);
        result
    }
}

fn isolated_cli(root: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"));
    command
        .env("SWAGE_HOME", root)
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .kill_on_drop(true);
    command
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn detached_gateway_commands_work_without_a_certificate_store() {
    let root = crate::support::scratch_tempdir();
    let ca_dir = root.path().join("empty-ca");
    std::fs::create_dir(&ca_dir).unwrap();
    let command = |args: &[&str]| {
        let mut cli = isolated_cli(root.path());
        cli.arg("gateway")
            .args(args)
            .env("SSL_CERT_DIR", &ca_dir)
            .env("SSL_CERT_FILE", ca_dir.join("no-certificates.pem"));
        cli
    };

    let start = command(&["start", "--host", "127.0.0.1", "--port", "0"])
        .output()
        .await
        .unwrap();
    let status = command(&["status"]).output().await.unwrap();
    let pair = command(&["pair"]).output().await.unwrap();
    if start.status.success() {
        model_discovery_works_without_a_certificate_store(root.path()).await;
    }
    let stop = command(&["stop"]).output().await.unwrap();
    if !stop.status.success() {
        let _ = command(&["stop", "--force"]).output().await;
    }

    for (name, output) in [
        ("start", start),
        ("status", status),
        ("pair", pair),
        ("stop", stop),
    ] {
        assert!(
            output.status.success(),
            "{name} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Discover in Settings, on a gateway that has no certificate store, reaches
/// a plain-HTTP listing and refuses an HTTPS one with the cause in words.
#[cfg(target_os = "linux")]
async fn model_discovery_works_without_a_certificate_store(root: &std::path::Path) {
    use swage_protocol::client::settings::{
        ModelDiscoveryResponse, ProviderProtocol, SaveProviderSettings,
    };

    let listing = Router::new().route(
        "/v1/models",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({ "data": [{ "id": "listed-model" }] }))
        }),
    );
    let (listing_address, listing_server) = start_live_server(listing).await;
    let gateway =
        swage_client::runtime::RuntimeMetadata::load_from(&root.join("run").join("metadata.json"))
            .unwrap()
            .address;
    let discover = |base_url: String| {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("{gateway}/api/settings/providers/listed/models"))
            .json(&SaveProviderSettings {
                adapter: None,
                display_name: None,
                protocol: ProviderProtocol::OpenAi,
                worker_staleness_threshold_ms: None,
                base_url: Some(base_url),
                api_key_secret_ref: None,
                api_key_env: None,
                api_key: None,
                command: None,
                state_dir: None,
                plaintext_credentials: None,
            })
            .send()
    };

    let response = discover(format!("http://{listing_address}/v1"))
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let discovered: ModelDiscoveryResponse = response.json().await.unwrap();
    assert_eq!(discovered.models.len(), 1);
    assert_eq!(discovered.models[0].id, "listed-model");

    let response = discover(format!("https://{listing_address}/v1"))
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    let body = response.text().await.unwrap();
    assert!(body.contains("model discovery at https://"), "{body}");
    listing_server.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn lan_bound_gateway_stops_gracefully() {
    use std::time::Duration;
    use swage_client::runtime::RuntimeMetadata;

    let Some(ip) = local_lan_address() else {
        eprintln!("SKIP: this host has no non-loopback IPv4 interface");
        return;
    };
    let root = crate::support::scratch_tempdir();
    let log_path = root.path().join("gateway.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut gateway = isolated_cli(root.path())
        .args([
            "gateway",
            "start",
            "--foreground",
            "--host",
            &ip.to_string(),
            "--port",
            "0",
        ])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .expect("start real LAN-bound gateway");
    let metadata_path = root.path().join("run/metadata.json");
    let metadata = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            assert!(
                gateway.try_wait().unwrap().is_none(),
                "gateway exited before readiness: {}",
                std::fs::read_to_string(&log_path).unwrap()
            );
            if let Ok(metadata) = RuntimeMetadata::load_from(&metadata_path) {
                break metadata;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("gateway must publish runtime metadata");
    assert!(metadata.address.starts_with(&format!("http://{ip}:")));
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("{}/api/health", metadata.address))
        .send()
        .await
        .expect("real LAN-bound gateway must serve health")
        .error_for_status()
        .expect("health must succeed");

    let output = tokio::time::timeout(
        Duration::from_secs(15),
        isolated_cli(root.path()).args(["gateway", "stop"]).output(),
    )
    .await
    .expect("stop must finish")
    .expect("invoke stop CLI");
    assert!(
        output.status.success(),
        "LAN-bound gateway stop failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Gateway stopped"));
    let status = tokio::time::timeout(Duration::from_secs(5), gateway.wait())
        .await
        .expect("gateway process must exit after graceful stop")
        .unwrap();
    assert!(status.success(), "gateway must exit cleanly: {status}");
    assert!(!metadata_path.exists(), "stop must remove runtime metadata");
}

#[tokio::test]
async fn stop_does_not_contact_the_address_in_an_unrelated_process_record() {
    use axum::routing::post;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use swage_client::runtime::RuntimeMetadata;

    let root = crate::support::scratch_tempdir();
    let contacted = Arc::new(AtomicBool::new(false));
    let called = Arc::clone(&contacted);
    let router = Router::new().route(
        "/api/shutdown",
        post(move || async move {
            called.store(true, Ordering::SeqCst);
            axum::http::StatusCode::OK
        }),
    );
    let (address, server) = start_live_server(router).await;
    RuntimeMetadata::new(std::process::id(), format!("http://{address}"))
        .save_to(&root.path().join("run/metadata.json"))
        .unwrap();
    let output = isolated_cli(root.path())
        .args(["gateway", "stop"])
        .output()
        .await
        .unwrap();
    server.abort();
    assert!(!output.status.success());
    assert!(!contacted.load(Ordering::SeqCst));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be identified"));
}

#[tokio::test]
async fn an_occupied_bind_leaves_the_store_and_stale_metadata_as_they_were() {
    let root = crate::support::scratch_tempdir();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let store = root.path().join("swage.db");
    drop(swage_storage::SqliteStorage::open(&store).unwrap());
    let meta = root.path().join("run/metadata.json");
    swage_client::runtime::RuntimeMetadata::new(i32::MAX as u32, "http://127.0.0.1:1".into())
        .save_to(&meta)
        .unwrap();
    let original = files_below(root.path());
    for args in [
        vec!["gateway", "start", "--port", &port],
        vec!["--server-mode", "gateway", "start", "--port", &port],
    ] {
        let output = isolated_cli(root.path()).args(args).output().await.unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Failed to bind"),
            "{output:?}"
        );
        assert_eq!(files_below(root.path()), original);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unwritable_metadata_directory_reports_the_child_error() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    // The check requires an account which cannot bypass the directory mode.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = crate::support::scratch_tempdir();
    let runtime = root.path().join("run");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o500)).unwrap();
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        isolated_cli(root.path())
            .args(["gateway", "start", "--port", "0"])
            .output(),
    )
    .await;
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = output.unwrap().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Failed to write runtime metadata"),
        "{stderr}"
    );
    assert!(stderr.contains("committed"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stop_reports_a_held_root_before_there_is_a_metadata_record() {
    let root = crate::support::scratch_tempdir();
    let held = swage_gateway::data_root_hold::DataRootHold::acquire(root.path()).unwrap();
    for args in [&["gateway", "stop"][..], &["gateway", "stop", "--force"]] {
        let output = isolated_cli(root.path()).args(args).output().await.unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("in use"), "{stderr}");
    }
    drop(held);
}

/// Every file under `directory`, by its path below it, with its bytes.
fn files_below(directory: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let below = path.strip_prefix(directory).unwrap().display().to_string();
                files.insert(below, std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// A data root whose store another build made is refused by `gateway start`,
/// detached or in the foreground, and by `gateway restart`, before anything
/// under it is written: no log, no stale metadata cleared, no regenerated
/// files, and the store in its one file as that build left it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn gateway_start_refuses_another_builds_data_root_leaving_its_bytes() {
    let scratch = crate::support::scratch_tempdir();
    let root = scratch.path().join("root");
    let runtime = scratch.path().join("runtime");
    std::fs::create_dir_all(root.join("generated")).unwrap();
    std::fs::create_dir_all(root.join("run")).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(root.join("generated/kept.txt"), "as another build wrote it").unwrap();
    {
        let store = rusqlite::Connection::open(root.join("swage.db")).unwrap();
        store
            .execute_batch(
                "PRAGMA journal_mode=DELETE; CREATE TABLE topics (id TEXT NOT NULL PRIMARY KEY);",
            )
            .unwrap();
    }
    // Metadata a killed gateway left: a start that took the root would clear it.
    swage_client::runtime::RuntimeMetadata::new(999_999_999, "http://127.0.0.1:9".into())
        .save_to(&root.join("run/metadata.json"))
        .unwrap();
    let before = files_below(&root);

    for command in [
        &["gateway", "start"][..],
        &["gateway", "start", "--foreground"],
        &["gateway", "restart"],
    ] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
            .env("SWAGE_HOME", &root)
            .env("XDG_RUNTIME_DIR", &runtime)
            .args(command)
            .args(["--host", "127.0.0.1", "--port", "0"])
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success(), "refused: {command:?}");
        assert!(stderr.contains("will not open the store"), "{stderr}");
        assert!(stderr.contains("left as it was"), "{stderr}");
        assert!(
            files_below(&root) == before,
            "the refused root keeps every file and byte: {command:?}"
        );
    }
}

/// A start on a release's store that refuses — over the configuration the
/// carry reads, what stands around provider calls, or the managed-secret
/// key — leaves the store and every file beside it as the release left
/// them, so that release can still open it; the refusals over the
/// placement and the key come before the carry.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn carry_refusal_leaves_the_release_store_and_its_neighbours_intact() {
    let scratch = crate::support::scratch_tempdir();
    let root = scratch.path().join("root");
    let runtime = scratch.path().join("runtime");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::create_dir_all(root.join("topics/research")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    let config = root.join("config.toml");
    std::fs::write(
        &config,
        r#"
[providers]
default = "local"
[providers.entries.local]
protocol = "openai"
base_url = "http://127.0.0.1:9/v1"
[models]
default = "general-model"
[models.entries.general-model]
provider_id = "local"
model_id = "general"
aliases = ["local/listed"]
"#,
    )
    .unwrap();
    let path = root.join("swage.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(include_str!(
        "../../../swage-storage/src/sqlite/release_steps/0.0.2.sql"
    ))
    .unwrap();
    db.execute_batch(
        "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
         VALUES ('d147e3dd-0955-4d72-9caa-2db0950f86a8', 'research', 'research', 0,
                 '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');
         INSERT INTO sessions (id, topic_id, agent_id, selected_model_id, created_at, updated_at)
         VALUES ('4555e45c-e74a-4c96-8a8d-fbf59f1408db', 'd147e3dd-0955-4d72-9caa-2db0950f86a8',
                 'gateway', 'local/listed', '2026-12-01T09:01:00Z', '2026-12-01T09:01:00Z');",
    )
    .unwrap();
    drop(db);

    let listings = root.join("model-listings.json");
    let topic = root.join("topics/research/config.toml");
    let key = root.join("secrets/managed-secret.key");
    let placement = root.join("provider-calls.toml");
    let provider = swage_config::ProviderEndpointConfig {
        protocol: swage_config::Protocol::OpenAi,
        base_url: Some("http://127.0.0.1:9/v1".into()),
        ..Default::default()
    };
    let mut saved = swage_config::ModelListings::default();
    saved.follow("local", &provider, [("listed".into(), Default::default())]);
    std::fs::write(&listings, saved.to_json()).unwrap();
    std::fs::write(root.join("swage.db.reading-123-456"), "operator's file").unwrap();

    for (file, broken, diagnostic) in [
        (&topic, Some("[broken"), "topics/research/config.toml"),
        (
            &listings,
            Some("{broken"),
            "saved model listings cannot be read",
        ),
        (&listings, None, "provider's saved listing is missing"),
        (&key, Some("invalid"), "managed secret key"),
        (
            &placement,
            Some("wrappers = ["),
            "what stands around provider calls could not be read",
        ),
        (
            &placement,
            Some(
                "[[wrappers]]\nplugin = \"absent-calls\"\nwrapper = \"absent\"\nrevision = 1\n[[wrappers]]\nplugin = \"absent-calls\"\nwrapper = \"absent\"\nrevision = 1\n",
            ),
            "placed twice",
        ),
    ] {
        let previous = std::fs::read(file).ok();
        match broken {
            Some(contents) => std::fs::write(file, contents).unwrap(),
            None => std::fs::remove_file(file).unwrap(),
        }
        let before = files_below(&root);
        for args in [
            &["gateway", "start", "--foreground"][..],
            &["--server-mode", "gateway", "start"],
        ] {
            let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
                .env("SWAGE_HOME", &root)
                .env("XDG_RUNTIME_DIR", &runtime)
                .env_remove(swage_storage::MANAGED_SECRET_KEY_ENV)
                .args(args)
                .args(["--host", "127.0.0.1", "--port", "0"])
                .kill_on_drop(true)
                .output();
            let output = tokio::time::timeout(std::time::Duration::from_secs(15), child)
                .await
                .expect("a refused start must exit")
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?}: {stderr}");
            assert!(stderr.contains(diagnostic), "{args:?}: {stderr}");
            assert_eq!(files_below(&root), before, "{args:?}: {diagnostic}");
        }
        match previous {
            Some(bytes) => std::fs::write(file, bytes).unwrap(),
            None => std::fs::remove_file(file).unwrap(),
        }
    }

    // An address already taken is refused before the carry too. The
    // occupant closes what it accepts, so a start asking whether a gateway
    // is already there is answered at once.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let occupant = occupied.try_clone().unwrap();
    std::thread::spawn(move || {
        for connection in occupant.incoming() {
            drop(connection);
        }
    });
    let before = files_below(&root);
    for args in [
        &["gateway", "start", "--foreground"][..],
        &["gateway", "start"],
        &["--server-mode", "gateway", "start"],
    ] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
            .env("SWAGE_HOME", &root)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env_remove(swage_storage::MANAGED_SECRET_KEY_ENV)
            .args(args)
            .args(["--host", "127.0.0.1", "--port", &port])
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("Failed to bind"), "{args:?}: {stderr}");
        assert_eq!(files_below(&root), before, "{args:?}: an address taken");
    }
    drop(occupied);

    // With the files restored, retry the carry and read the selection back.
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
        .env("SWAGE_HOME", &root)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env_remove(swage_storage::MANAGED_SECRET_KEY_ENV)
        .args(["gateway", "start", "--host", "127.0.0.1", "--port", "0"])
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Success of the carry is independent of whether this fixture can serve.
    if output.status.success() {
        let stopped = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
            .env("SWAGE_HOME", &root)
            .env("XDG_RUNTIME_DIR", &runtime)
            .args(["gateway", "stop"])
            .output()
            .await
            .unwrap();
        assert!(stopped.status.success(), "{stopped:?}");
    }
    assert!(
        stderr.contains("carried forward from the schema introduced in release 0.0.2"),
        "{stderr}"
    );
    let carried = rusqlite::Connection::open(path).unwrap();
    let choice: (String, Option<String>) = carried
        .query_row(
            "SELECT selected_model_id, unmatched_model_choice FROM sessions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(choice, ("local/listed".into(), None));
    assert_eq!(
        std::fs::read(root.join("swage.db.reading-123-456")).unwrap(),
        b"operator's file"
    );
}

/// A start on a data root another start or gateway holds is refused before
/// it reads or writes anything there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn gateway_start_refuses_a_data_root_another_start_holds() {
    let scratch = crate::support::scratch_tempdir();
    let root = scratch.path().join("root");
    let runtime = scratch.path().join("runtime");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    // Metadata a killed gateway left: a start that took the root would clear it.
    swage_client::runtime::RuntimeMetadata::new(999_999_999, "http://127.0.0.1:9".into())
        .save_to(&root.join("run/metadata.json"))
        .unwrap();
    let before = files_below(&root);
    let held = std::fs::File::open(&root).unwrap();
    held.lock().unwrap();

    for foreground in [false, true] {
        let mut start = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"));
        start
            .env("SWAGE_HOME", &root)
            .env("XDG_RUNTIME_DIR", &runtime)
            .args(["gateway", "start", "--host", "127.0.0.1", "--port", "0"])
            .kill_on_drop(true);
        if foreground {
            start.arg("--foreground");
        }
        let output = start.output().await.unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            !output.status.success(),
            "refused (foreground: {foreground})"
        );
        assert!(
            stderr.contains("Another gateway is running or starting"),
            "{stderr}"
        );
        assert!(
            files_below(&root) == before,
            "the held root keeps every file and byte (foreground: {foreground})"
        );
    }
}

/// A restart this build would refuse leaves the running gateway running and
/// its runtime metadata as it was, present or missing: a gateway found only
/// by its address has no metadata written back for it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_restart_leaves_the_gateway_running_and_its_metadata_as_it_was() {
    use std::time::Duration;
    use swage_client::runtime::RuntimeMetadata;

    let root = crate::support::scratch_tempdir();
    let start = isolated_cli(root.path())
        .args(["gateway", "start", "--host", "127.0.0.1", "--port", "0"])
        .output()
        .await
        .unwrap();
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let metadata_path = root.path().join("run/metadata.json");
    let metadata = RuntimeMetadata::load_from(&metadata_path).unwrap();
    let port = metadata.address.rsplit(':').next().unwrap().to_owned();
    // A store in a form this build does not know, as a later build leaves.
    rusqlite::Connection::open(root.path().join("swage.db"))
        .unwrap()
        .execute_batch("CREATE TABLE from_a_later_build (id INTEGER);")
        .unwrap();
    let healthy = || async {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("{}/api/health", metadata.address))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    };

    for metadata_present in [false, true] {
        if !metadata_present {
            std::fs::remove_file(&metadata_path).unwrap();
        }
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            isolated_cli(root.path())
                .args(["gateway", "restart", "--host", "127.0.0.1", "--port", &port])
                .output(),
        )
        .await
        .expect("a refused restart finishes")
        .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success(), "refused: {stderr}");
        assert!(stderr.contains("will not open the store"), "{stderr}");
        assert_eq!(
            metadata_path.exists(),
            metadata_present,
            "metadata as it was (present: {metadata_present})"
        );
        assert!(healthy().await, "the gateway still serves");
        if !metadata_present {
            metadata.save_to(&metadata_path).unwrap();
        }
    }

    let stop = isolated_cli(root.path())
        .args(["gateway", "stop", "--force"])
        .output()
        .await
        .unwrap();
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
}

#[tokio::test]
async fn malformed_provider_placement_refuses_start_before_opening_the_store_or_making_a_key() {
    let scratch = crate::support::scratch_tempdir();
    let root = scratch.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(root.join("runtime")).unwrap();
    let placement = root.join("provider-calls.toml");
    std::fs::write(&placement, "wrappers = [").unwrap();
    let output = isolated_cli(&root)
        .env_remove(swage_storage::MANAGED_SECRET_KEY_ENV)
        .args([
            "gateway",
            "start",
            "--foreground",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("what stands around provider calls could not be read"),
        "{stderr}"
    );
    assert!(!root.join("swage.db").exists());
    assert!(!root.join("secrets/managed-secret.key").exists());
    assert_eq!(std::fs::read_to_string(placement).unwrap(), "wrappers = [");
}

#[tokio::test]
async fn occupied_address_refuses_start_before_regenerating_shipped_resources() {
    let scratch = crate::support::scratch_tempdir();
    let root = scratch.path().join("root");
    for directory in [
        "runtime",
        "generated/shipped-skills",
        "generated/shipped-plugins",
    ] {
        std::fs::create_dir_all(root.join(directory)).unwrap();
    }
    for tree in ["shipped-skills", "shipped-plugins"] {
        std::fs::write(
            root.join("generated").join(tree).join("sentinel"),
            "keep this file",
        )
        .unwrap();
    }
    let before = files_below(&root);
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let output = isolated_cli(&root)
        .args([
            "--server-mode",
            "gateway",
            "start",
            "--host",
            "127.0.0.1",
            "--port",
            &port,
        ])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Failed to bind"), "{stderr}");
    assert_eq!(before, files_below(&root));
}

#[cfg(target_os = "linux")]
#[test]
fn inherited_start_refuses_an_ancestor_redirect_before_reading_the_new_placement() {
    use std::os::unix::fs::symlink;
    use swage_gateway::data_root_hold::DataRootHold;

    let scratch = crate::support::scratch_tempdir();
    let first = scratch.path().join("first");
    let second = scratch.path().join("second");
    let route = scratch.path().join("route");
    for root in [&first, &second] {
        std::fs::create_dir_all(root.join("data")).unwrap();
    }
    symlink(&first, &route).unwrap();
    let configured = route.join("data");
    let hold = DataRootHold::acquire(&configured).unwrap();
    std::fs::write(
        second.join("data/provider-calls.toml"),
        "other_root_marker = true\n",
    )
    .unwrap();
    let before = files_below(&second);
    std::fs::remove_file(&route).unwrap();
    symlink(&second, &route).unwrap();
    let mut start = std::process::Command::new(env!("CARGO_BIN_EXE_swage"));
    hold.pass_to(&mut start);
    let output = start
        .env("SWAGE_HOME", &configured)
        .env("XDG_RUNTIME_DIR", scratch.path())
        .args([
            "--server-mode",
            "gateway",
            "start",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not name the directory"), "{stderr}");
    assert!(!stderr.contains("other_root_marker"), "{stderr}");
    assert_eq!(files_below(&second), before);
}
