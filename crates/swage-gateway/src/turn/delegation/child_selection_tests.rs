use swage_core::{FinishReason, StreamChunk, ToolReplayPart};
use swage_provider::LlmProvider;
use swage_storage::store::{AuditStore, SessionStore, TaskDefinitionStore};

use super::test_support::{DelegationBoundsFixture, delegation_answer, delegation_bounds_state};
use super::*;

use crate::test_support::{SwageHomeGuard, spawn_rejecting_capture_endpoint};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegated_child_effort_uses_selected_provider() {
    let (url, bodies) = spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.models.default = "parent".into();
    for id in ["parent", "second"] {
        config.providers.entries.insert(
            id.into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some(if id == "second" {
                    format!("{url}/runtime")
                } else {
                    url.clone()
                }),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            id.into(),
            swage_config::ModelEndpointConfig {
                provider_id: id.into(),
                model_id: if id == "second" {
                    "gpt-5.6-terra"
                } else {
                    "gpt-5.6-sol"
                }
                .into(),
                default_effort: Some(swage_core::Effort::High),
                ..Default::default()
            },
        );
    }
    config.providers.default = "parent".into();
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        ..
    } = delegation_bounds_state(vec![], config.clone()).await;
    let agent_dir = swage_core::ScopeLocation::General.agent_dir(&state.config_root, "a");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("config.toml"),
        format!("[providers.entries.second]\nprotocol = \"openai\"\nbase_url = {url:?}\n"),
    )
    .unwrap();
    std::fs::write(
        state.config_root.join("config.toml"),
        toml::to_string(&swage_config::PartialConfig::from(config)).unwrap(),
    )
    .unwrap();
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "second-provider".into(),
            instructions: "Report the findings.".into(),
            model_id: Some("second".into()),
            tool_permissions: None,
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    // The endpoint deliberately rejects after capturing the actual child request.
    let result = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "a",
            "first",
            Some("second-provider"),
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            "first",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await;
    let child = storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .pop()
        .unwrap_or_else(|| panic!("child did not start: {:?}", result.err()));
    let expected = swage_core::resolve_effort(
        swage_core::Effort::High,
        &swage_provider::openai::OpenAiProvider::from_config(
            swage_provider::ProviderConfig::keyless("gpt-5.6-terra", "http://127.0.0.1"),
        )
        .effort_capability("gpt-5.6-terra")
        .unwrap(),
    );
    assert_eq!(
        child.delegated_selection.unwrap().effort,
        Some(expected),
        "retained effort must use the selected child provider adapter"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["reasoning_effort"], "high");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delegated_prompt_audit_failure_still_runs_child() {
    let _home = SwageHomeGuard::isolate();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        captured,
    } = delegation_bounds_state(vec![delegation_answer()], config).await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_task_prompt BEFORE INSERT ON audit_events
            WHEN NEW.entity_kind = 'experiment_location' AND NEW.entity_id = 'task.prompt'
            BEGIN SELECT RAISE(FAIL, 'injected task-prompt audit insert failure'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let result = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "a",
            "first",
            Some("retained"),
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            "first",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await;
    assert!(
        result.is_ok(),
        "task-prompt audit insert failure must not abort the child: {:?}",
        result.err()
    );
    {
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1, "the child actually runs");
        assert!(
            requests[0]
                .messages
                .iter()
                .any(|message| message.text_content().contains("Report the findings.")),
            "the child serves the definition default prompt"
        );
    }
    let child = storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        storage
            .list_audit_events_by_session(child.id)
            .await
            .unwrap()
            .iter()
            .all(|event| event.entity_id != "task.prompt")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_child_invalid_prompt_pin_returns_readable_tool_error() {
    let _home = SwageHomeGuard::isolate();
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.runtime.tools.permissions.allow = vec!["delegate".into()];
    config.runtime.tools.permissions.require_approval = vec![];
    config.experimentation.enabled = true;
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_TASK_PROMPT.into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("unregistered".into()),
        },
    );
    let rounds = vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "invalid-pin".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({"target_agent": "b", "task": "work", "task_definition": "retained", "completion_mode": "wait"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        delegation_answer(),
    ];
    let DelegationBoundsFixture {
        state,
        storage,
        topic,
        parent_turn,
        captured,
    } = delegation_bounds_state(rounds, config).await;
    GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "a",
            "start",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "first",
            None,
            "root",
            parent_turn,
            topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .unwrap();
    assert!(
        storage
            .list_sessions_by_agent_id("b")
            .await
            .unwrap()
            .is_empty(),
        "invalid forced prompt pin refuses a fresh child"
    );
    assert!(captured.lock().unwrap().iter().any(|request| request.messages.iter().any(|message|
        message.tool_replay().is_some_and(|parts| parts.iter().any(|part| matches!(part,
            ToolReplayPart::ToolResult {call_id, content, is_error: true, ..}
                if call_id == "invalid-pin" && content.contains("forced unknown variant") && content.contains("unregistered")))))),
        "delegating model receives the invalid prompt pin reason");
}
