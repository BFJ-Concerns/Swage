use swage_core::StreamChunk;
use swage_provider::LlmProvider;
use swage_storage::store::SessionStore;
use tokio::sync::Mutex;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingProvider, MockProvider, make_storage_with_session, make_storage_with_session_metadata,
};
use crate::turn::{TurnInput, process_turn};

#[test]
fn a_worker_that_pinned_no_effort_does_not_take_a_later_default() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "worker".into();
    config.models.entries.insert(
        "worker".into(),
        swage_config::ModelEndpointConfig {
            default_effort: Some(swage_core::Effort::High),
            ..Default::default()
        },
    );
    let pinned = serde_json::json!({"effort": null});
    assert_eq!(
        requested_effort(None, None, None, &config).unwrap(),
        Some(swage_core::Effort::High)
    );
    assert_eq!(
        requested_effort(None, Some(&pinned), None, &config).unwrap(),
        None
    );
    assert_eq!(
        requested_effort(Some(swage_core::Effort::Low), Some(&pinned), None, &config).unwrap(),
        Some(swage_core::Effort::Low)
    );
}

async fn capture_provider_effort_for_session(
    metadata: Option<serde_json::Value>,
    config: swage_config::ResolvedConfig,
) -> Option<swage_core::Effort> {
    Box::pin(capture_provider_effort_for_model(
        metadata, None, None, config,
    ))
    .await
}

async fn capture_provider_effort_for_model(
    metadata: Option<serde_json::Value>,
    selected_model_id: Option<String>,
    requested_model: Option<String>,
    config: swage_config::ResolvedConfig,
) -> Option<swage_core::Effort> {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session_metadata(metadata).await;
    if selected_model_id.is_some() {
        storage
            .set_session_selected_model(session_id, selected_model_id)
            .await
            .expect("select session model");
    }
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    crate::turn::process_turn_with_existing_turn_and_focus_and_model(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        crate::turn::TurnAttendance::Attended,
        None,
        requested_model,
    )
    .await
    .expect("turn ok");

    captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider should receive the turn request")
        .effort
        .map(|resolved| resolved.requested)
}

#[tokio::test]
async fn process_turn_forwards_persisted_session_effort_to_provider() {
    assert_eq!(
        capture_provider_effort_for_session(
            Some(serde_json::json!({"effort": "high"})),
            swage_config::ResolvedConfig::default(),
        )
        .await,
        Some(swage_core::Effort::High)
    );
    assert_eq!(
        capture_provider_effort_for_session(None, swage_config::ResolvedConfig::default()).await,
        None
    );
}

#[tokio::test]
async fn process_turn_uses_effective_models_default_effort_without_session_metadata() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "model-a".to_string();
    config.models.entries.insert(
        "model-a".to_string(),
        swage_config::ModelEndpointConfig {
            default_effort: Some(swage_core::Effort::Medium),
            ..Default::default()
        },
    );

    assert_eq!(
        capture_provider_effort_for_session(None, config).await,
        Some(swage_core::Effort::Medium)
    );
}

#[tokio::test]
async fn process_turn_uses_selected_model_default_effort_without_session_metadata() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "model-a".to_string();
    config.models.entries.insert(
        "model-a".to_string(),
        swage_config::ModelEndpointConfig::default(),
    );
    config.models.entries.insert(
        "model-b".to_string(),
        swage_config::ModelEndpointConfig {
            default_effort: Some(swage_core::Effort::Medium),
            ..Default::default()
        },
    );

    assert_eq!(
        Box::pin(capture_provider_effort_for_model(
            None,
            Some("model-b".to_string()),
            None,
            config,
        ))
        .await,
        Some(swage_core::Effort::Medium)
    );
}

#[tokio::test]
async fn process_turn_uses_the_default_effort_of_a_requested_model() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "model-a".to_string();
    config.models.entries.insert(
        "model-a".to_string(),
        swage_config::ModelEndpointConfig {
            default_effort: Some(swage_core::Effort::Low),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "model-b".to_string(),
        swage_config::ModelEndpointConfig {
            aliases: vec!["friendly-b".to_string()],
            default_effort: Some(swage_core::Effort::Medium),
            ..Default::default()
        },
    );

    assert_eq!(
        Box::pin(capture_provider_effort_for_model(
            None,
            Some("model-a".to_string()),
            // A request reaches the turn by the key its name resolved to.
            Some("model-b".to_string()),
            config,
        ))
        .await,
        Some(swage_core::Effort::Medium)
    );
}

/// The effort exemplar's turn seam: the intent resolves once against the
/// effective model's declared capability, the provider receives the resolved
/// control, and the turn's audit snapshot records the outcome — a clamp
/// included.
#[tokio::test]
async fn process_turn_resolves_effort_against_the_declared_capability_and_records_it() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) =
        make_storage_with_session_metadata(Some(serde_json::json!({"effort": "max"}))).await;
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "local".into();
    config.models.entries.insert(
        "local".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "local-reasoner".into(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                instruction_layout: Default::default(),
                reasoning_replay: None,
                effort: Some(swage_core::EffortCapability::Levels {
                    levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                    can_disable: false,
                }),
                output_limit: None,
                accepts_supplied_reasoning: None,
                drops_earlier_reasoning: None,
                reads_images: None,
                effort_parameters: None,
                supports_tools: None,
                several_tool_calls: None,
                short_replies: None,
                effort_change_costs_cache: None,
            },
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let resolved = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider request")
        .effort
        .expect("effort reached the provider");
    assert_eq!(resolved.requested, swage_core::Effort::Max);
    assert_eq!(
        resolved.control,
        swage_core::EffortControl::Level {
            level: swage_core::Effort::High
        }
    );
    assert_eq!(resolved.clamped_to, Some(swage_core::Effort::High));

    let snapshot = storage
        .db
        .lock()
        .await
        .snapshots
        .values()
        .next()
        .map(|(report, _)| report.clone())
        .expect("context snapshot recorded");
    let report: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(report["provider_visible"]["effort"]["requested"], "max");
    assert_eq!(report["provider_visible"]["effort"]["clamped_to"], "high");
    assert_eq!(
        report["provider_visible"]["effort"]["note"],
        "max unsupported; clamped to high"
    );
}

/// With no catalogue declaration, the provider adapter's own account of the
/// documented control resolves the intent.
#[test]
fn effort_capability_falls_back_from_the_catalogue_to_the_adapter() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "claude".into();
    config.models.entries.insert(
        "claude".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "claude-opus-5".into(),
            ..Default::default()
        },
    );
    let anthropic = swage_provider::anthropic::AnthropicProvider::new("key", "claude-opus-5");
    let capability = effort_capability_for_model(&config, "claude", Some(&anthropic));
    assert!(matches!(
        capability,
        swage_core::EffortCapability::Levels {
            can_disable: true,
            ..
        }
    ));

    let declared = swage_core::EffortCapability::None;
    config
        .models
        .entries
        .get_mut("claude")
        .unwrap()
        .capabilities
        .effort = Some(declared.clone());
    assert_eq!(
        effort_capability_for_model(&config, "claude", Some(&anthropic)),
        declared,
        "the catalogue's own declaration wins over the adapter's"
    );

    let mock = MockProvider::new(vec![]);
    assert_eq!(
        effort_capability_for_model(&config, "unknown", Some(&mock)),
        swage_core::EffortCapability::None
    );
}

/// The output limit resolves beside the effort: the caller's own value
/// first, then the catalogue entry's declaration, then the adapter's account
/// of the documented limit.
#[test]
fn output_limit_falls_back_from_the_caller_to_the_catalogue_to_the_adapter() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "claude".into();
    config.models.entries.insert(
        "claude".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "claude-opus-5-5".into(),
            ..Default::default()
        },
    );
    let anthropic = swage_provider::anthropic::AnthropicProvider::new("key", "claude-opus-5-5");
    assert_eq!(
        output_limit_for_model(None, &config, "claude", &anthropic),
        Some(swage_core::ResolvedOutputLimit {
            tokens: 128_000,
            source: swage_core::OutputLimitSource::Adapter,
        })
    );

    config
        .models
        .entries
        .get_mut("claude")
        .unwrap()
        .capabilities
        .output_limit = Some(50_000);
    assert_eq!(
        output_limit_for_model(None, &config, "claude", &anthropic),
        Some(swage_core::ResolvedOutputLimit {
            tokens: 50_000,
            source: swage_core::OutputLimitSource::Catalogue,
        }),
        "the catalogue's own declaration wins over the adapter's"
    );
    assert_eq!(
        output_limit_for_model(Some(512), &config, "claude", &anthropic),
        Some(swage_core::ResolvedOutputLimit {
            tokens: 512,
            source: swage_core::OutputLimitSource::Caller,
        }),
        "a caller's own limit is sent as it is"
    );

    let mock = MockProvider::new(vec![]);
    assert_eq!(
        output_limit_for_model(None, &config, "unknown", &mock),
        None
    );
}

/// A limit the adapter accounts for is left to the adapter, which sends it
/// to a request naming none and learns a lower one the endpoint states; a
/// limit from any other source is the request's own.
#[test]
fn an_adapters_output_limit_is_left_to_the_adapter() {
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "claude".into();
    config.models.entries.insert(
        "claude".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "claude-opus-5-5".into(),
            ..Default::default()
        },
    );
    let anthropic = swage_provider::anthropic::AnthropicProvider::new("key", "claude-opus-5-5");
    let mut agent_config = swage_agent::AgentConfig::new("agent");
    let settled = settle_output_limit(&config, &anthropic, &mut agent_config);
    assert_eq!(
        settled.map(|limit| limit.source),
        Some(swage_core::OutputLimitSource::Adapter)
    );
    assert_eq!(agent_config.max_tokens, None);

    config
        .models
        .entries
        .get_mut("claude")
        .unwrap()
        .capabilities
        .output_limit = Some(50_000);
    let settled = settle_output_limit(&config, &anthropic, &mut agent_config);
    assert_eq!(
        settled.map(|limit| limit.source),
        Some(swage_core::OutputLimitSource::Catalogue)
    );
    assert_eq!(agent_config.max_tokens, Some(50_000));
}

/// An interactive turn with no preset limit carries the model's declared
/// output limit to the provider, and the turn's snapshot names its source.
#[tokio::test]
async fn process_turn_carries_the_declared_output_limit_and_records_its_source() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "local".into();
    config.models.entries.insert(
        "local".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "local-model".into(),
            capabilities: swage_config::ModelCapabilitiesConfig {
                output_limit: Some(50_000),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let request = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider request");
    assert_eq!(request.max_tokens, Some(50_000));

    let snapshot = storage
        .db
        .lock()
        .await
        .snapshots
        .values()
        .next()
        .map(|(report, _)| report.clone())
        .expect("context snapshot recorded");
    let report: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(report["provider_visible"]["output_limit"]["tokens"], 50_000);
    assert_eq!(
        report["provider_visible"]["output_limit"]["source"],
        "catalogue"
    );
}

#[tokio::test]
async fn the_turn_snapshot_records_the_output_limit_of_the_resend() {
    use swage_protocol::client::context::{ProviderAttemptOutcome, ProviderAttemptRecord};

    let (storage, _) = make_storage_with_session().await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        storage as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let mut report = crate::turn::TurnReport::new(serde_json::json!({
        "provider_visible": {"output_limit": {"tokens": 64_000, "source": "adapter"}}
    }));
    let turn_id = uuid::Uuid::new_v4();
    for (attempt, limit) in [(1, 64_000), (2, 16_000)] {
        super::super::provider_record::apply_provider_snapshot_event(
            &state,
            &mut report,
            swage_agent::AgentEvent::ProviderAttempt {
                turn_id,
                record: ProviderAttemptRecord {
                    id: attempt.to_string(),
                    round: 0,
                    attempt,
                    provider: "anthropic".into(),
                    provider_id: Some("anthropic".into()),
                    model_id: "claude-haiku-4-5".into(),
                    contributed_output: false,
                    contributed_reply: false,
                    reply_undecided: false,
                    route_id: "direct".into(),
                    destination: None,
                    request: Some(serde_json::json!({"body": {"max_tokens": limit}})),
                    started_at_ms: u64::from(attempt),
                    ended_at_ms: None,
                    outcome: ProviderAttemptOutcome::Outstanding,
                    usage: None,
                    error: None,
                },
            },
            super::super::provider_record::ProviderSnapshotCapturePath::Ordinary,
        )
        .await;
    }

    assert_eq!(
        report.value()["provider_visible"]["requests"][0]["request"]["body"]["max_tokens"],
        64_000
    );
    assert_eq!(
        report.value()["provider_visible"]["output_limit"]["tokens"],
        16_000
    );
    assert_eq!(
        report.value()["provider_visible"]["output_limit"]["source"],
        "adapter"
    );
}

/// What a turn on a model whose provider listing declares its capabilities
/// sends: the listing's default effort in the fields the listing names, the
/// listing's output limit with that source, and no tools where the listing
/// says the model takes none — which the snapshot records. With tools
/// allowed again by the model's own setting, the agent's tools are offered.
#[tokio::test]
async fn a_turn_follows_what_the_models_listing_declares() {
    use swage_protocol::client::settings::{
        EffortParameters, ListedCapabilities, ParameterPlacement, RequestParameter,
    };

    async fn run(
        capabilities: swage_config::ModelCapabilitiesConfig,
    ) -> (swage_core::CompletionRequest, serde_json::Value) {
        let chunks = vec![
            StreamChunk::Delta {
                content: "Hello".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ];
        let (provider, captured_request) = CapturingProvider::new(chunks);
        let (storage, session_id) = make_storage_with_session().await;
        let mut config = swage_config::ResolvedConfig::default();
        config.models.default = "local".into();
        config.models.entries.insert(
            "local".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "local-model".into(),
                capabilities,
                listed: ListedCapabilities {
                    output_limit: Some(32_768),
                    supports_tools: Some(false),
                    effort: Some(swage_core::EffortCapability::Levels {
                        levels: vec![swage_core::Effort::Low, swage_core::Effort::Medium],
                        can_disable: true,
                    }),
                    default_effort: Some(swage_core::Effort::Medium),
                    effort_parameters: Some(EffortParameters {
                        level: Some(RequestParameter {
                            key: "reasoning_strength".into(),
                            placement: ParameterPlacement::ChatTemplateKwargs,
                        }),
                        switch: None,
                        off_level: None,
                    }),
                    ..ListedCapabilities::default()
                },
                ..Default::default()
            },
        );
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(provider) as Arc<dyn LlmProvider>,
            crate::test_support::with_mock_provider_entries(config),
            crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
                crate::test_support::NamedTool::new("probe"),
            )
                as Arc<dyn crate::tool::Tool>]),
            None,
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            TurnInput::from("hi"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("turn ok");
        let request = captured_request
            .lock()
            .unwrap()
            .take()
            .expect("provider request");
        let snapshot = storage
            .db
            .lock()
            .await
            .snapshots
            .values()
            .next()
            .map(|(report, _)| report.clone())
            .expect("context snapshot recorded");
        (request, serde_json::from_str(&snapshot).unwrap())
    }

    let (request, report) = run(swage_config::ModelCapabilitiesConfig::default()).await;
    let effort = request.effort.expect("the listing's default effort");
    assert_eq!(effort.requested, swage_core::Effort::Medium);
    assert_eq!(
        effort.control,
        swage_core::EffortControl::Level {
            level: swage_core::Effort::Medium
        }
    );
    let listed_field = RequestParameter {
        key: "reasoning_strength".into(),
        placement: ParameterPlacement::ChatTemplateKwargs,
    };
    assert_eq!(
        effort.parameters.as_deref().and_then(|p| p.level.as_ref()),
        Some(&listed_field)
    );
    assert_eq!(
        report["provider_visible"]["effort"]["parameters"]["level"],
        serde_json::json!({"key": "reasoning_strength", "placement": "chat_template_kwargs"})
    );
    assert_eq!(request.max_tokens, Some(32_768));
    assert_eq!(
        report["provider_visible"]["output_limit"]["source"],
        "listing"
    );
    assert!(request.tool_definitions.is_empty());
    let withheld = &report["provider_visible"]["tools_withheld"];
    assert_eq!(withheld["answer"], false);
    assert_eq!(withheld["source"], "listing");
    // The turn inspector's typed report carries the answer too.
    let typed: swage_protocol::client::context::AssemblyReport =
        serde_json::from_value(report.clone()).unwrap();
    let typed = typed
        .provider_visible
        .and_then(|summary| summary.tools_withheld)
        .expect("the typed report names the withheld tools");
    assert!(!typed.answer);
    assert_eq!(
        typed.source,
        swage_protocol::client::settings::CapabilitySource::Listing
    );

    let (request, report) = run(swage_config::ModelCapabilitiesConfig {
        supports_tools: Some(true),
        ..Default::default()
    })
    .await;
    assert_eq!(request.tool_definitions.len(), 1);
    assert!(report["provider_visible"].get("tools_withheld").is_none());
}

/// A delegated child starts at its model's default effort as an ordinary
/// turn would: the listing's default where the model sets none, carried in
/// the fields the listing names.
#[test]
fn a_delegated_child_starts_at_its_models_listed_default_effort() {
    use swage_protocol::client::settings::{
        EffortParameters, ListedCapabilities, ParameterPlacement, RequestParameter,
    };

    let parameters = EffortParameters {
        level: Some(RequestParameter {
            key: "reasoning_strength".into(),
            placement: ParameterPlacement::ChatTemplateKwargs,
        }),
        switch: None,
        off_level: None,
    };
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "local".into();
    config.models.entries.insert(
        "local".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "local-model".into(),
            listed: ListedCapabilities {
                effort: Some(swage_core::EffortCapability::Levels {
                    levels: vec![swage_core::Effort::Low, swage_core::Effort::Medium],
                    can_disable: true,
                }),
                default_effort: Some(swage_core::Effort::Medium),
                effort_parameters: Some(parameters.clone()),
                ..ListedCapabilities::default()
            },
            ..Default::default()
        },
    );
    let config = crate::test_support::with_mock_provider_entries(config);

    let effort = crate::turn::default_delegated_effort(&config, &MockProvider::new(vec![]))
        .expect("the listing declares a default effort");

    assert_eq!(effort.requested, swage_core::Effort::Medium);
    assert_eq!(effort.parameters.as_deref(), Some(&parameters));
}
