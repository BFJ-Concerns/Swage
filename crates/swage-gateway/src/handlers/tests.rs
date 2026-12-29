// Test HTTP servers are scoped to individual tests; abort is the cleanup
// path after assertions have observed the gateway behaviour.

use std::sync::Arc;

use swage_storage::store::TopicStore;

use super::test_support::{
    make_router_with_provider_and_config, serve_test_router, wait_for_terminal_message_status,
};
use crate::test_support::{MockProvider, MockStorage};

#[tokio::test(flavor = "multi_thread")]
async fn gateway_client_async_rest_helpers_cover_live_gateway_routes() {
    use swage_client::http::GatewayClient;
    use swage_core::{FinishReason, StreamChunk, TokenUsage};
    use swage_storage::model::{NewApprovalRequest, NewTurn, TurnState};
    use swage_storage::store::{
        ApprovalStore, ContextSnapshotStore, SessionStore, ThreadStore, TurnStore,
    };

    let provider = Arc::new(MockProvider::new(vec![
        StreamChunk::Delta {
            content: "Hello from the async route".to_string(),
        },
        StreamChunk::Usage(TokenUsage::new(12, 5)),
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]));
    let storage = Arc::new(MockStorage::new());
    let endpoint = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["x-api-key"], "fixture-key");
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            axum::Json(serde_json::json!({
                "data": [
                    {"id": "discovered-model", "display_name": "Discovered model"},
                    {"id": "decoy", "display_name": "Decoy"}
                ],
                "has_more": false
            }))
        }),
    );
    let (endpoint_url, endpoint_server, _) = serve_test_router(endpoint, storage.clone()).await;
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "anthropic".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Anthropic,
            base_url: Some(endpoint_url.clone()),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "test-model".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "test-model-upstream".into(),
            ..Default::default()
        },
    );
    let (router, storage) = make_router_with_provider_and_config(provider, storage, config);
    let (base_url, server, storage) = serve_test_router(router, storage).await;

    let client = GatewayClient::new(&base_url);
    let http = reqwest::Client::new();
    let settings = http
        .get(format!("{base_url}/api/settings"))
        .send()
        .await
        .expect("fetch settings through live gateway")
        .error_for_status()
        .expect("settings response succeeds")
        .json::<swage_protocol::client::settings::SettingsResponse>()
        .await
        .expect("settings response matches protocol");
    assert!(!settings.can_restart);

    let discovery = http
        .post(format!(
            "{base_url}/api/settings/providers/anthropic/models?q=decoy&q=discovered"
        ))
        .json(&swage_protocol::client::settings::SaveProviderSettings {
            adapter: None,
            display_name: None,
            protocol: swage_protocol::client::settings::ProviderProtocol::Anthropic,
            worker_staleness_threshold_ms: None,
            base_url: Some(endpoint_url),
            api_key_secret_ref: None,
            api_key_env: None,
            api_key: Some("fixture-key".into()),
            command: None,
            state_dir: None,
            program_setup: None,
            plaintext_credentials: None,
            api: None,
        })
        .send()
        .await
        .expect("discover models through live gateway")
        .error_for_status()
        .expect("model discovery succeeds")
        .json::<swage_protocol::client::settings::ModelDiscoveryResponse>()
        .await
        .expect("model discovery response matches protocol");
    assert_eq!(discovery.provider_id, "anthropic");
    assert_eq!(discovery.models.len(), 1);
    assert_eq!(discovery.models[0].id, "discovered-model");
    assert_eq!(
        discovery.models[0].listed.name.as_deref(),
        Some("Discovered model")
    );
    endpoint_server.abort();

    let restart = http
        .get(format!("{base_url}/api/settings/restart-required"))
        .send()
        .await
        .expect("fetch restart status through live gateway")
        .error_for_status()
        .expect("restart status succeeds")
        .json::<swage_protocol::client::settings::RestartStatusResponse>()
        .await
        .expect("restart status response matches protocol");
    assert!(!restart.restart_required);
    let offered = http
        .get(format!("{base_url}/api/settings/choices"))
        .send()
        .await
        .expect("fetch what the installation offers through live gateway")
        .error_for_status()
        .expect("the choices are read")
        .json::<swage_protocol::client::settings_choices::SettingsChoicesResponse>()
        .await
        .expect("choices response matches protocol");
    assert_eq!(
        offered
            .catalogues
            .iter()
            .map(|entry| entry.catalogue)
            .collect::<Vec<_>>(),
        swage_protocol::client::settings_choices::SettingsCatalogue::ALL
    );
    assert!(offered.offers(
        swage_protocol::client::settings_choices::SettingsCatalogue::ContextAssembly,
        "default"
    ));
    let conversation = client
        .create_conversation()
        .await
        .expect("create conversation through live gateway");

    let turn_id = client
        .submit_turn(conversation.id, None, "hello", None)
        .await
        .expect("submit async turn")
        .turn_id;

    let poll = {
        // Generous deadline: under a full-workspace test run the async
        // turn competes with every other suite for CPU, and a one-second
        // budget starves reliably.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut completed = None;
        while std::time::Instant::now() < deadline {
            let current = client.poll_turn(turn_id).await.expect("poll turn");
            let state = current.state.as_str();
            if matches!(state, "completed" | "failed" | "interrupted") {
                completed = Some(current);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        completed.expect("turn should reach a terminal state")
    };
    assert_eq!(poll.turn_id, turn_id);
    assert_eq!(poll.state.as_str(), "completed");
    assert_eq!(
        poll.assistant_response.as_deref(),
        Some("Hello from the async route")
    );

    // The agent writes the terminal turn state before the gateway necessarily
    // finishes projecting its context snapshot.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while storage
            .get_snapshot(turn_id)
            .await
            .expect("read projected context snapshot")
            .is_none()
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("gateway projects the turn context");

    let context = http
        .get(format!("{base_url}/api/turns/{turn_id}/context"))
        .send()
        .await
        .expect("fetch turn context through live gateway")
        .error_for_status()
        .expect("turn context succeeds")
        .json::<swage_protocol::client::context::TurnContextResponse>()
        .await
        .expect("turn context response matches protocol");
    assert_eq!(context.turn_id, turn_id);
    assert!(!context.report.elements.is_empty());

    let turns = client
        .list_turns(conversation.id, Some("completed"), None)
        .await
        .expect("list turns through live gateway");
    let turn_rows = turns.turns;
    assert_eq!(
        turn_rows.len(),
        1,
        "async REST path should surface one turn record"
    );
    assert_eq!(turn_rows[0].turn_id, turn_id);
    assert!(
        context.execution_isolation.is_some(),
        "the turn's record says whether it ran sandboxed"
    );
    assert_eq!(
        context.execution_isolation,
        turn_rows[0].execution_isolation
    );

    let default_topic = storage.general_scope().await.expect("get default topic");
    let sent_message = client
        .send_agent_message_in_topic(
            default_topic.id,
            "agent-a",
            "gateway",
            "delegate",
            None,
            serde_json::json!({ "task": "summarise" }),
        )
        .await
        .expect("send agent message through live gateway");
    let message_id = sent_message.id;
    let message_status = wait_for_terminal_message_status(&client, message_id).await;
    assert!(
        matches!(message_status.status.as_str(), "delivered" | "failed"),
        "delegate execution should transition the message out of pending"
    );

    let session = storage
        .get_session(conversation.id)
        .await
        .expect("get session")
        .expect("session exists");
    let thread = storage
        .list_by_session(session.id)
        .await
        .expect("list session threads")
        .into_iter()
        .next()
        .expect("default thread exists");
    let approval_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::AwaitingApproval,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .expect("create approval turn");
    let approval = storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Turn(approval_turn.id),
            agent_id: "gateway".to_string(),
            subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                tool: "shell".to_string(),
                action: None,
            },
            offered: vec![swage_protocol::client::question::AnswerScope::Once],
            tool_name: Some("shell".to_string()),
            tool_arguments: Some(serde_json::json!({ "command": "ls" })),
            hook_name: None,
            prompt: "Allow shell?".to_string(),
            context: None,
            timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .expect("create approval");

    let approvals = client
        .list_approvals(Some("gateway"))
        .await
        .expect("list approvals through live gateway");
    let approval_rows = approvals["approvals"]
        .as_array()
        .expect("approval list array");
    assert!(
        approval_rows
            .iter()
            .any(|row| row["id"] == approval.id.to_string()),
        "approval list should include the seeded approval"
    );

    let error = client
        .decide_approval(
            approval.id,
            swage_protocol::client::approval::ApprovalDecisionValue::Approved,
            Some("looks safe"),
        )
        .await
        .expect_err("a recovered approval without a waiter cannot release its call");
    assert!(
        error
            .to_string()
            .contains("nothing is waiting for an answer"),
        "{error}"
    );

    let stored_approval = storage
        .get_approval(approval.id)
        .await
        .expect("get approval")
        .expect("approval exists");
    assert_eq!(
        stored_approval.state,
        swage_storage::model::ApprovalState::Expired
    );
    let recovered_turn = storage
        .get_turn(approval_turn.id)
        .await
        .expect("get approval turn")
        .expect("approval turn exists");
    assert_eq!(recovered_turn.state, TurnState::Interrupted);

    server.abort();
}
