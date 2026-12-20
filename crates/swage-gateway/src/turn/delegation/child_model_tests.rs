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
    let result = GatewayDelegationHandler::new(fixture.state.clone())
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
        entry: swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: format!("{key}-wire"),
            ..Default::default()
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
    assert_eq!(settled, (DelegatedModelSource::LightWork, None));
    assert_eq!(config.models.default, "small");

    // No Light work model: the conversation's model, at its effort.
    let mut config = catalogue_with(&["default"], "default", "");
    let settled =
        super::super::settle_child_model(&mut config, light, false, Some(conversation_on("big")));
    assert_eq!(
        settled,
        (
            DelegatedModelSource::Conversation,
            Some(swage_core::Effort::Medium)
        )
    );
    assert_eq!(config.models.default, "big");
    assert_eq!(config.models.entries["big"].model_id, "big-wire");

    // No Light work model and no conversation: the Default.
    let mut config = catalogue_with(&["default"], "default", "");
    let settled = super::super::settle_child_model(&mut config, light, false, None);
    assert_eq!(settled, (DelegatedModelSource::Default, None));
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
    assert_eq!(settled, (DelegatedModelSource::Named, None));
    assert_eq!(config.models.default, "default");
}
