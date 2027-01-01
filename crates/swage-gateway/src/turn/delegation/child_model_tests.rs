//! Which model a delegated child runs on: its conversation's, unless a
//! model is named for the work or the work is light.

use swage_storage::DelegatedModelSource;
use swage_storage::store::{AgentDefinitionStore, SessionStore};

use super::test_support::{DelegationBoundsFixture, delegation_answer, delegation_bounds_state};
use super::*;

/// Three models on one provider, which the fixture's capturing provider
/// serves, so a child's request shows the model it was sent to.
fn two_model_config() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.models.default = "install-default".into();
    config.providers.entries.insert(
        "local".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            base_url: Some("http://127.0.0.1:9/v1".into()),
            ..Default::default()
        },
    );
    for (key, model_id) in [
        ("install-default", "gpt-5.6-sol"),
        ("conversation", "gpt-5.6-terra"),
        ("light", "gpt-5.6-luna"),
    ] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: model_id.into(),
                default_effort: Some(swage_core::Effort::High),
                ..Default::default()
            },
        );
    }
    config.providers.default = "local".into();
    config
}

async fn delegate_to_a(fixture: &DelegationBoundsFixture) -> swage_storage::model::Session {
    delegate_to_a_marked(fixture, false).await
}

async fn delegate_to_a_marked(
    fixture: &DelegationBoundsFixture,
    light_work: bool,
) -> swage_storage::model::Session {
    let result = GatewayDelegationHandler::unlimited_for_tests(fixture.state.clone())
        .handle_delegation(
            "a",
            "first",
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
            fixture.parent_turn,
            fixture.topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            light_work,
        )
        .await;
    fixture
        .storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .pop()
        .unwrap_or_else(|| panic!("child did not start: {:?}", result.err()))
}

/// The installation's configuration on disk, as a running gateway has it.
fn write_installation_config(
    fixture: &DelegationBoundsFixture,
    config: swage_config::ResolvedConfig,
) {
    std::fs::write(
        fixture.state.config_root.join("config.toml"),
        toml::to_string(&swage_config::PartialConfig::from(config)).unwrap(),
    )
    .unwrap();
}

async fn open_helper(
    fixture: &DelegationBoundsFixture,
    id: uuid::Uuid,
) -> swage_protocol::client::conversation::ConversationDetail {
    let response = crate::handlers::conversations::get_conversation(
        axum::extract::State(fixture.state.clone()),
        crate::error::Path(id),
    )
    .await
    .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn parent_session(fixture: &DelegationBoundsFixture) -> uuid::Uuid {
    fixture
        .storage
        .list_sessions_by_agent_id("root")
        .await
        .unwrap()
        .pop()
        .expect("parent session")
        .id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_with_no_model_of_its_own_runs_on_its_conversations_model_and_effort() {
    let config = two_model_config();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config.clone()).await;
    write_installation_config(&fixture, config);
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    fixture
        .storage
        .set_session_metadata_key(
            parent,
            crate::conversation_effort::EFFORT_METADATA_KEY,
            serde_json::json!("low"),
        )
        .await
        .unwrap();

    let child = delegate_to_a(&fixture).await;

    let selection = child.delegated_selection.expect("selection");
    assert_eq!(selection.model_key, "conversation");
    assert_eq!(
        selection.model_source,
        Some(DelegatedModelSource::Conversation)
    );
    assert_eq!(
        selection.effort.map(|effort| effort.requested),
        Some(swage_core::Effort::Low),
        "the child starts at the effort its conversation chose"
    );
    let captured = fixture.captured.lock().unwrap();
    assert_eq!(captured[0].model.as_deref(), Some("gpt-5.6-terra"));
    assert_eq!(
        captured[0].effort.as_ref().map(|effort| effort.requested),
        Some(swage_core::Effort::Low)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_named_in_the_childs_definition_wins_over_its_conversations() {
    let config = two_model_config();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config.clone()).await;
    write_installation_config(&fixture, config);
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    fixture
        .storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "a".into(),
            topic_id: Some(fixture.topic),
            display_name: "a".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: Some("install-default".into()),
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate"], "deny": [], "bundles": {}, "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();

    let child = delegate_to_a(&fixture).await;

    let selection = child.delegated_selection.expect("selection");
    assert_eq!(selection.model_key, "install-default");
    assert_eq!(selection.model_source, Some(DelegatedModelSource::Named));
    assert_eq!(
        selection.effort.map(|effort| effort.requested),
        Some(swage_core::Effort::High),
        "a named model starts at its own default effort"
    );
    assert_eq!(
        fixture.captured.lock().unwrap()[0].model.as_deref(),
        Some("gpt-5.6-sol")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_named_in_the_childs_own_configuration_wins_over_its_conversations() {
    let config = two_model_config();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config).await;
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    let agent_dir = swage_core::ScopeLocation::General.agent_dir(&fixture.state.config_root, "a");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("config.toml"),
        "[models]\ndefault = \"install-default\"\n",
    )
    .unwrap();

    let child = delegate_to_a(&fixture).await;

    let selection = child.delegated_selection.expect("selection");
    assert_eq!(selection.model_key, "install-default");
    assert_eq!(selection.model_source, Some(DelegatedModelSource::Named));
}

/// A conversation on one model, whose installation names a Light work
/// model.
async fn conversation_with_a_light_work_model() -> DelegationBoundsFixture {
    let mut config = two_model_config();
    config.models.light = "light".into();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config.clone()).await;
    write_installation_config(&fixture, config);
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    fixture
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_the_delegating_call_marks_light_runs_on_the_light_work_model() {
    let fixture = conversation_with_a_light_work_model().await;

    let child = delegate_to_a_marked(&fixture, true).await;

    let selection = child.delegated_selection.expect("selection");
    assert_eq!(selection.model_key, "light");
    assert_eq!(
        selection.model_source,
        Some(DelegatedModelSource::LightWork)
    );
    assert_eq!(
        fixture.captured.lock().unwrap()[0].model.as_deref(),
        Some("gpt-5.6-luna")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_whose_definition_marks_its_work_light_runs_on_the_light_work_model() {
    let fixture = conversation_with_a_light_work_model().await;
    fixture
        .storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: true,
            id: "a".into(),
            topic_id: Some(fixture.topic),
            display_name: "a".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate"], "deny": [], "bundles": {}, "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();

    let child = delegate_to_a(&fixture).await;

    let selection = child.delegated_selection.expect("selection");
    assert_eq!(selection.model_key, "light");
    assert_eq!(
        selection.model_source,
        Some(DelegatedModelSource::LightWork)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmarked_work_stays_on_the_conversations_model_beside_a_light_work_model() {
    let fixture = conversation_with_a_light_work_model().await;

    let child = delegate_to_a(&fixture).await;

    let selection = child.delegated_selection.expect("selection");
    assert_eq!(selection.model_key, "conversation");
}

fn catalogue_with(keys: &[&str], default: &str, light: &str) -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    for key in keys {
        config.models.entries.insert(
            (*key).into(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: format!("{key}-wire"),
                ..Default::default()
            },
        );
    }
    config.models.default = default.into();
    config.models.light = light.into();
    config
}

fn conversation_on(key: &str) -> crate::turn::delegated_model::ConversationModel {
    crate::turn::delegated_model::ConversationModel {
        key: key.into(),
        standing: crate::turn::delegated_model::ModelStanding::Offered {
            entry: swage_config::ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: format!("{key}-wire"),
                ..Default::default()
            },
            provider: Some(Box::new(swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some("http://127.0.0.1:7/conversation/v1".into()),
                ..Default::default()
            })),
            preset: None,
        },
        provider_scope: swage_storage::ModelProviderScope {
            topic_id: uuid::Uuid::nil(),
            agent_id: "root".into(),
        },
        effort: Some(swage_core::Effort::Medium),
    }
}

#[test]
fn light_work_runs_on_the_light_work_model_else_where_unmarked_work_would() {
    let light = super::super::ChildModelRequest {
        task_names_model: false,
        light: true,
    };

    let mut config = catalogue_with(&["default", "small"], "default", "small");
    let settled =
        super::super::settle_child_model(&mut config, light, false, Some(conversation_on("big")));
    assert_eq!(
        (settled.source, settled.effort),
        (DelegatedModelSource::LightWork, None)
    );
    assert_eq!(config.models.default, "small");

    // No Light work model: the conversation's model, at its effort.
    let mut config = catalogue_with(&["default"], "default", "");
    let settled =
        super::super::settle_child_model(&mut config, light, false, Some(conversation_on("big")));
    assert_eq!(
        (settled.source, settled.effort),
        (
            DelegatedModelSource::Conversation,
            Some(swage_core::Effort::Medium)
        )
    );
    assert_eq!(config.models.default, "big");
    assert_eq!(config.models.entries["big"].model_id, "big-wire");
    assert_eq!(
        config.providers.entries["local"].base_url.as_deref(),
        Some("http://127.0.0.1:7/conversation/v1"),
        "the child is served by the conversation's endpoint for its model"
    );
    assert_eq!(
        settled.provider_scope.map(|scope| scope.agent_id),
        Some("root".to_owned())
    );

    // No Light work model and no conversation: the Default.
    let mut config = catalogue_with(&["default"], "default", "");
    let settled = super::super::settle_child_model(&mut config, light, false, None);
    assert_eq!(
        (settled.source, settled.effort),
        (DelegatedModelSource::Default, None)
    );
    assert_eq!(config.models.default, "default");

    // A model named for the work wins over light.
    let mut config = catalogue_with(&["default", "small"], "default", "small");
    let settled = super::super::settle_child_model(
        &mut config,
        super::super::ChildModelRequest {
            task_names_model: true,
            light: true,
        },
        false,
        Some(conversation_on("big")),
    );
    assert_eq!(
        (settled.source, settled.effort),
        (DelegatedModelSource::Named, None)
    );
    assert_eq!(config.models.default, "default");
}

/// A conversation on a model its own agent configuration adds, served by a
/// provider the child's configuration lacks or names another endpoint
/// under, hands the child that model on that very endpoint, with the
/// generation preset the model names there and not the child's own preset
/// of that name, and the child hands it on to its own delegations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_on_its_conversations_own_model_is_served_by_the_conversations_endpoint() {
    let (url, bodies) =
        crate::test_support::spawn_rejecting_capture_endpoint("/v1/chat/completions").await;
    let config = two_model_config();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config.clone()).await;
    write_installation_config(&fixture, config);
    let layer = |agent: &str, text: String| {
        let dir = swage_core::ScopeLocation::General.agent_dir(&fixture.state.config_root, agent);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), text).unwrap();
    };
    layer(
        "root",
        format!(
            "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
             [generation.presets.tight]\nmax_tokens = 77\nstop_sequences = [\"HALT\"]\n\n\
             [models.entries.own-model]\nprovider_id = \"own\"\nmodel_id = \"own-wire\"\ngeneration_preset = \"tight\"\n"
        ),
    );
    layer(
        "a",
        "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = \"http://127.0.0.1:9/elsewhere/v1\"\n\n\
         [generation.presets.tight]\nmax_tokens = 5\n"
            .to_owned(),
    );
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("own-model".into()))
        .await
        .unwrap();

    let child = delegate_to_a(&fixture).await;

    let selection = child.delegated_selection.clone().expect("selection");
    assert_eq!(selection.model_key, "own-model");
    assert_eq!(
        selection.model_source,
        Some(DelegatedModelSource::Conversation)
    );
    assert_eq!(
        selection.provider_scope.map(|scope| scope.agent_id),
        Some("root".to_owned())
    );
    {
        let bodies = bodies.lock().unwrap();
        assert_eq!(
            bodies.len(),
            1,
            "the conversation's endpoint serves the child"
        );
        assert_eq!(bodies[0]["model"], "own-wire");
        assert_own_generation_settings(&bodies[0]);
    }
    run_named_child_twice_on_own_model(&fixture, &bodies).await;
    // The person switches the handed model off where it came from: the
    // named child is refused, reaching no endpoint, rather than run on it.
    layer(
        "root",
        format!(
            "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
             [generation.presets.tight]\nmax_tokens = 77\nstop_sequences = [\"HALT\"]\n\n\
             [models.entries.own-model]\nprovider_id = \"own\"\nmodel_id = \"own-wire\"\ngeneration_preset = \"tight\"\n\
             offered = false\n"
        ),
    );
    let Err(refused) = continue_named_child(&fixture).await else {
        panic!("a switched-off handed model is refused");
    };
    assert!(
        refused.to_string().contains("own-model"),
        "the refusal names the model: {refused}"
    );
    assert_eq!(
        bodies.lock().unwrap().len(),
        3,
        "no request after the switch-off"
    );
    let handed_on = crate::turn::conversation_model(&fixture.state, &child)
        .await
        .unwrap()
        .expect("the child's model");
    assert!(
        matches!(
            handed_on.standing,
            crate::turn::delegated_model::ModelStanding::SwitchedOff(_)
        ),
        "the child's own delegations are refused it too"
    );
    layer(
        "root",
        format!(
            "[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
             [generation.presets.tight]\nmax_tokens = 77\nstop_sequences = [\"HALT\"]\n\n\
             [models.entries.own-model]\nprovider_id = \"own\"\nmodel_id = \"own-wire\"\ngeneration_preset = \"tight\"\n"
        ),
    );
    let handed_on = crate::turn::conversation_model(&fixture.state, &child)
        .await
        .unwrap()
        .expect("the child's model");
    assert_eq!(handed_on.key, "own-model");
    assert_eq!(
        offered_base_url(handed_on.standing),
        Some(url),
        "the child's own delegations reach the conversation's endpoint"
    );
}

/// A named child on its conversation's model, delegated to twice: the
/// second time it continues on that model and endpoint rather than being
/// checked against its own configuration, which lacks them.
async fn run_named_child_twice_on_own_model(
    fixture: &DelegationBoundsFixture,
    bodies: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    for round in 1..=2 {
        let result = continue_named_child(fixture).await;
        if let Err(error) = &result {
            assert!(
                !error.to_string().contains("named child's model"),
                "round {round}: {error}"
            );
        }
        // One request from the unnamed child, then one for each round here.
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1 + round, "round {round}");
        assert!(bodies.iter().all(|body| body["model"] == "own-wire"));
        bodies.iter().for_each(assert_own_generation_settings);
    }
}

/// The request carries `root`'s `tight` preset, not `a`'s.
fn assert_own_generation_settings(body: &serde_json::Value) {
    let limit = body
        .get("max_completion_tokens")
        .or_else(|| body.get("max_tokens"));
    assert_eq!(limit, Some(&serde_json::json!(77)), "{body}");
    assert_eq!(body["stop"], serde_json::json!(["HALT"]), "{body}");
}

/// Delegate to the named child `held` of agent `a`.
async fn continue_named_child(
    fixture: &DelegationBoundsFixture,
) -> Result<swage_agent::DelegationOutcome, swage_agent::AgentError> {
    call_named_child(fixture, false).await
}

async fn call_named_child(
    fixture: &DelegationBoundsFixture,
    light: bool,
) -> Result<swage_agent::DelegationOutcome, swage_agent::AgentError> {
    GatewayDelegationHandler::unlimited_for_tests(fixture.state.clone())
        .handle_delegation(
            "a",
            "again",
            None,
            None,
            None,
            None,
            None,
            Some("held"),
            DispatchContextComposition::default(),
            "again",
            None,
            "root",
            fixture.parent_turn,
            fixture.topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            light,
        )
        .await
}

/// A child whose own configuration offers no model still runs on the one its
/// conversation hands it, the first time and when it is continued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_with_every_model_of_its_own_switched_off_runs_on_its_conversations() {
    let config = two_model_config();
    let fixture = delegation_bounds_state(
        vec![
            delegation_answer(),
            delegation_answer(),
            delegation_answer(),
        ],
        config.clone(),
    )
    .await;
    write_installation_config(&fixture, config);
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    let dir = swage_core::ScopeLocation::General.agent_dir(&fixture.state.config_root, "a");
    std::fs::create_dir_all(&dir).unwrap();
    let off = [
        ("install-default", "gpt-5.6-sol"),
        ("conversation", "gpt-5.6-terra"),
        ("light", "gpt-5.6-luna"),
    ]
    .map(|(key, id)| {
        format!(
            "[models.entries.{key}]\nprovider_id = \"local\"\nmodel_id = \"{id}\"\noffered = false\n"
        )
    })
    .concat();
    std::fs::write(
        dir.join("config.toml"),
        format!("[models]\ndefault = \"\"\n\n{off}"),
    )
    .unwrap();

    let child = delegate_to_a(&fixture).await;
    assert_eq!(
        child.delegated_selection.expect("selection").model_key,
        "conversation"
    );
    for round in ["opened", "continued"] {
        if let Err(error) = continue_named_child(&fixture).await {
            panic!("the named child is {round}: {error}");
        }
    }

    let detail = open_helper(&fixture, child.id).await;
    assert!(detail.selected_model_id.is_none());
    let inherited = detail.inherited_model.unwrap();
    assert_eq!(inherited.key, "conversation");
    assert!(inherited.unavailable_reason.is_none());
    assert_eq!(
        inherited.effort_choices.served_default,
        Some(swage_core::Effort::High)
    );

    let captured = fixture.captured.lock().unwrap();
    assert_eq!(captured.len(), 3);
    assert!(
        captured
            .iter()
            .all(|request| request.model.as_deref() == Some("gpt-5.6-terra"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_composer_checks_the_original_model_even_when_the_helper_offers_its_key() {
    let config = two_model_config();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config.clone()).await;
    write_installation_config(&fixture, config);
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    let child = delegate_to_a(&fixture).await;
    let dir = swage_core::ScopeLocation::General.agent_dir(&fixture.state.config_root, "root");
    std::fs::create_dir_all(&dir).unwrap();
    for (id, offered, reason) in [
        ("gpt-5.6-terra", false, Some("switched off in Settings")),
        (
            "gpt-5.6-sol",
            true,
            Some("now the name of a different model"),
        ),
        ("gpt-5.6-terra", true, None),
    ] {
        std::fs::write(dir.join("config.toml"), format!(
            "[models.entries.conversation]\nprovider_id = \"local\"\nmodel_id = {id:?}\noffered = {offered}\n"
        )).unwrap();
        let model = open_helper(&fixture, child.id)
            .await
            .inherited_model
            .unwrap();
        assert_eq!(model.unavailable_reason.as_deref(), reason);
    }
}

/// A conversation whose own model is switched off delegates nothing: the
/// child is refused by that model's name, never moved to the Default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_whose_model_is_switched_off_has_its_delegation_refused_by_name() {
    let config = two_model_config();
    let fixture = delegation_bounds_state(vec![delegation_answer()], config.clone()).await;
    write_installation_config(&fixture, config);
    let parent = parent_session(&fixture).await;
    fixture
        .storage
        .set_session_selected_model(parent, Some("conversation".into()))
        .await
        .unwrap();
    let dir = swage_core::ScopeLocation::General.agent_dir(&fixture.state.config_root, "root");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        "[models.entries.conversation]\nprovider_id = \"local\"\nmodel_id = \"gpt-5.6-terra\"\n\
         offered = false\n",
    )
    .unwrap();

    let refused = GatewayDelegationHandler::unlimited_for_tests(fixture.state.clone())
        .handle_delegation(
            "a",
            "first",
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
            fixture.parent_turn,
            fixture.topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await;

    let Err(refused) = refused else {
        panic!("the delegation is refused");
    };
    assert!(
        refused.to_string().contains("'conversation'"),
        "the refusal names the conversation's model: {refused}"
    );
    assert!(
        fixture.captured.lock().unwrap().is_empty(),
        "no model, the Default included, is asked"
    );
}

/// The base URL of the provider endpoint serving an offered model.
pub(crate) fn offered_base_url(
    standing: crate::turn::delegated_model::ModelStanding,
) -> Option<String> {
    match standing {
        crate::turn::delegated_model::ModelStanding::Offered { provider, .. } => {
            provider.and_then(|provider| provider.base_url)
        }
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_child_keeps_its_responses_api_when_addressed_both_ways() {
    address_both_ways("protocol = \"openai\"\napi = \"responses\"", "root").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_child_keeps_its_folder_when_addressed_both_ways() {
    address_both_ways("protocol = \"openai-responses\"", "a").await;
}

async fn address_both_ways(protocol: &str, owner: &str) {
    use axum::{Json, Router, routing::post};
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let app = Router::new().route("/v1/responses", post(move |Json(body): Json<serde_json::Value>| {
        captured.lock().unwrap().push(body);
        async {
            ([("content-type", "text/event-stream")], concat!(
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n"
            ))
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let mut config = two_model_config();
    let endpoint: swage_config::ProviderEndpointConfig =
        toml::from_str(&format!("{protocol}\nbase_url = {url:?}")).unwrap();
    config.models.listings.record_check(
        "own",
        &endpoint,
        "own-wire",
        None,
        swage_config::CheckedCapabilities {
            asked_over: Some(swage_config::OpenAiApi::Responses),
            supports_tools: Some(swage_config::Checked {
                answer: Some(false),
                failed: false,
                checked_at: chrono::Utc::now(),
            }),
            ..Default::default()
        },
        None,
    );
    let fixture = delegation_bounds_state(vec![], config.clone()).await;
    write_installation_config(&fixture, config);
    let scope = swage_core::ScopeLocation::General;
    let dir = scope.agent_dir(&fixture.state.config_root, owner);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[providers.entries.own]\n{protocol}\nbase_url = {url:?}\n\n\
         [models]\ndefault = \"own-model\"\n\n\
         [models.entries.own-model]\nprovider_id = \"own\"\nmodel_id = \"own-wire\"\n"
        ),
    )
    .unwrap();
    for round in 1..=2 {
        if let Err(error) = continue_named_child(&fixture).await {
            panic!("call {round}: {error}");
        }
        assert_eq!(requests.lock().unwrap().len(), round, "call {round}");
    }
    let child = fixture
        .storage
        .list_sessions_by_agent_id("a")
        .await
        .unwrap()
        .pop()
        .unwrap();
    let model = open_helper(&fixture, child.id)
        .await
        .inherited_model
        .unwrap();
    assert_eq!(model.key, "own-model");
    assert!(model.unavailable_reason.is_none());
    let folder = crate::turn::configuration::session_tool_output_directory(
        &fixture.state.config_root,
        &scope,
        child.id,
        child.metadata.as_ref(),
    );
    std::fs::write(folder.join("work.txt"), "kept").unwrap();
    crate::turn::entry_points::process_person_turn(
        &fixture.state,
        child.id,
        None,
        "continue".to_owned().into(),
    )
    .await
    .unwrap();
    // A first direct message must not turn the inherited key into a
    // selection from the helper's own, potentially different catalogue.
    crate::turn::entry_points::process_person_turn(
        &fixture.state,
        child.id,
        None,
        "continue again".to_owned().into(),
    )
    .await
    .unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(!folder.parent().unwrap().join(child.id.to_string()).exists());
    let (root, _) = crate::turn::configuration::resolve_turn_tool_root(
        &fixture.state.config_root,
        &Default::default(),
        &scope,
        &child,
        None,
    );
    assert_eq!(
        std::fs::read_to_string(root.path.join("work.txt")).unwrap(),
        "kept"
    );
    for (i, body) in requests.iter().enumerate() {
        assert_eq!(body["model"], "own-wire");
        assert!(
            body["tools"].as_array().is_none_or(Vec::is_empty),
            "tools on call {}: {body}",
            i + 1
        );
        assert!(
            body.to_string()
                .contains(&format!("Tool paths resolve at {},", folder.display())),
            "folder on call {}: {body}",
            i + 1
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_messages_follow_the_inherited_or_light_model_until_a_person_chooses() {
    for (light, expected) in [(false, "gpt-5.6-terra"), (true, "gpt-5.6-luna")] {
        let mut config = two_model_config();
        config.models.light = "light".into();
        let fixture = delegation_bounds_state(vec![delegation_answer(); 5], config.clone()).await;
        write_installation_config(&fixture, config);
        let parent = parent_session(&fixture).await;
        fixture
            .storage
            .set_session_selected_model(parent, Some("conversation".into()))
            .await
            .unwrap();
        if let Err(error) = call_named_child(&fixture, light).await {
            panic!("{error}");
        }
        if let Err(error) = continue_named_child(&fixture).await {
            panic!("{error}");
        }
        let child = fixture
            .storage
            .list_sessions_by_agent_id("a")
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(child.selected_model_id.is_none());
        let model = open_helper(&fixture, child.id)
            .await
            .inherited_model
            .unwrap();
        assert_eq!(model.key, if light { "light" } else { "conversation" });
        assert!(model.unavailable_reason.is_none());
        for choice in [None, Some("install-default".to_owned()), None] {
            crate::turn::entry_points::process_person_turn(
                &fixture.state,
                child.id,
                None,
                crate::turn::TurnInput::text("continue").with_model_choice(choice),
            )
            .await
            .unwrap();
        }
        let detail = open_helper(&fixture, child.id).await;
        assert!(detail.inherited_model.is_none());
        assert_eq!(detail.selected_model_id.as_deref(), Some("install-default"));
        let captured = fixture.captured.lock().unwrap();
        let models: Vec<_> = captured
            .iter()
            .map(|call| call.model.as_deref().unwrap())
            .collect();
        assert_eq!(
            models,
            [expected, expected, expected, "gpt-5.6-sol", "gpt-5.6-sol"]
        );
    }
}
