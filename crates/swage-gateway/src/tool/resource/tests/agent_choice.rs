use super::{changes_by, context, resource_tool, sqlite_state};
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::permission::PermissionConfig;

fn agent_tools(allowed: &[&str]) -> swage_tool::dispatch::ToolDispatcher {
    use swage_tool::registry::ToolRegistry;
    let mut tools = ToolRegistry::new();
    for name in ["topic", "conversation", "settings"] {
        tools.register_builtin(resource_tool(name)).unwrap();
    }
    tools
        .register_builtin(std::sync::Arc::new(
            crate::tool::session_effort::SessionEffortTool,
        ))
        .unwrap();
    tools
        .register_builtin(std::sync::Arc::new(
            crate::tool::model_provider::ModelProviderTool,
        ))
        .unwrap();
    tools
        .register_builtin(std::sync::Arc::new(
            crate::tool::agent_definition::AgentDefinitionTool,
        ))
        .unwrap();
    swage_tool::dispatch::ToolDispatcher::new(
        std::sync::Arc::new(tools),
        PermissionConfig {
            allow: allowed.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
        Default::default(),
        Default::default(),
        Default::default(),
        false,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn topic_alone_can_choose_but_cannot_edit_through_agent_definition() {
    use swage_protocol::client::question::QuestionSubject;
    let (state, session, _home) = sqlite_state().await;
    let ctx = context(&state, session);
    let dispatch = agent_tools(&["topic"]);
    let offer = dispatch.tool_definitions();
    let properties = |name: &str| {
        &offer.iter().find(|entry| entry["name"] == name).unwrap()["parameters"]["properties"]
    };
    assert_eq!(
        properties("agent_definition")["action"]["enum"],
        json!(["list", "set_default", "clear_default"])
    );
    let mut fields: Vec<_> = properties("agent_definition")
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["action", "id", "scope", "topic"]);
    assert_eq!(
        properties("agent_definition")["scope"]["enum"],
        json!(["global", "topic"])
    );
    let operations = properties("topic")["operation"]["enum"].as_array().unwrap();
    assert!(operations.contains(&json!("create_topic")));
    for old in [
        "set_default_agent",
        "list_topic_agent_definitions",
        "list_general_agent_definitions",
    ] {
        assert!(!operations.contains(&json!(old)));
    }
    assert_eq!(
        dispatch
            .display_summary(
                "agent_definition",
                &json!({"action":"set_default", "id":"keeper"})
            )
            .as_deref(),
        Some("keeper")
    );
    let subject = |tool: &str, action: &str| QuestionSubject::ToolCall {
        tool: tool.into(),
        action: Some(action.into()),
    };
    let both = agent_tools(&["topic", "agent_definition"]);
    for action in ["set_default", "clear_default"] {
        let call = json!({"action":action,"id":"assistant"});
        assert_eq!(
            dispatch.approval_subject("agent_definition", &call),
            subject("topic", "set_default_agent")
        );
        assert_eq!(
            both.approval_subject("agent_definition", &call),
            subject("agent_definition", action)
        );
        assert_eq!(
            both.approval_subject(
                "agent_definition",
                &json!({"action":action,"topic":"Garden"})
            ),
            subject("topic", "set_default_agent")
        );
    }
    for action in ["create", "update", "delete"] {
        let result = dispatch
            .dispatch(
                "agent_definition",
                json!({"action":action,"id":"assistant"}),
                &ctx,
                "gateway",
            )
            .await;
        assert!(
            matches!(result, Err(ToolError::PermissionDenied { .. })),
            "{result:?}"
        );
    }
    let only_definitions = agent_tools(&["agent_definition"]);
    assert!(
        only_definitions.tool_definitions()[0]["parameters"]["properties"]
            .get("topic")
            .is_none()
    );
    assert!(matches!(
        only_definitions
            .dispatch(
                "agent_definition",
                json!({"action":"list","topic":"General"}),
                &ctx,
                "gateway"
            )
            .await,
        Err(ToolError::PermissionDenied { .. })
    ));
    let call = async |args: Value| {
        dispatch
            .dispatch("agent_definition", args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    call(json!({"action":"set_default","id":"assistant"})).await;
    assert_eq!(
        call(json!({"action":"list","scope":"global"})).await["default_agent"],
        "assistant"
    );
    assert!(
        call(json!({"action":"list"}))
            .await
            .get("default_agent")
            .is_none()
    );
    call(json!({"action":"clear_default"})).await;
    assert!(state.active_config().default_agent.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_definition_chooses_another_topics_agent_and_old_calls_see_the_same_choice() {
    let (state, session, _home) = sqlite_state().await;
    let ctx = context(&state, session);
    let dispatch = agent_tools(&["topic"]);
    let call = async |name: &str, args: Value| {
        dispatch
            .dispatch(name, args, &ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let garden = call(
        "topic",
        json!({"operation":"create_topic","body":{"name":"Garden"}}),
    )
    .await["id"]
        .clone();
    state
        .storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            id: "keeper".into(),
            display_name: "Plot keeper".into(),
            topic_id: Some(serde_json::from_value(garden.clone()).unwrap()),
            description: String::new(),
            instructions: "Look after plots.".into(),
            model_id: None,
            light_work: false,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let named = json!({"action":"list","topic":"Garden","scope":"topic"});
    let rows = call("agent_definition", named.clone()).await;
    assert!(
        rows["definitions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "keeper" && row["selectable"] == true)
    );
    for bad in [
        json!({"action":"set_default","topic":"missing","id":"assistant"}),
        json!({"action":"set_default","topic":"Garden","scope":"global","id":"assistant"}),
        json!({"action":"update","topic":"Garden","id":"keeper","display_name":"No"}),
        json!({"action":"set_default","id":"keeper"}),
    ] {
        assert!(
            dispatch
                .dispatch("agent_definition", bad, &ctx, "gateway")
                .await
                .is_err()
        );
    }
    assert!(state.active_config().default_agent.is_none());
    call(
        "agent_definition",
        json!({"action":"set_default","topic":"Garden","id":"keeper"}),
    )
    .await;
    let recorded = changes_by(&state, "agent_definition").await;
    assert_eq!(recorded[0].session_id, Some(session));
    let legacy = json!({"operation":"list_topic_agent_definitions","path":{"topic_id":garden}});
    assert_eq!(call("topic", legacy).await["default_agent"], "keeper");
    call(
        "topic",
        json!({"operation":"set_default_agent","body":{"topic_id":garden,"agent_id":null}}),
    )
    .await;
    assert!(
        call("agent_definition", named)
            .await
            .get("default_agent")
            .is_none()
    );
    call(
        "agent_definition",
        json!({"action":"set_default","topic":garden,"scope":"topic","id":"keeper"}),
    )
    .await;
    call(
        "agent_definition",
        json!({"action":"clear_default","topic":"Garden"}),
    )
    .await;
    assert!(
        call("agent_definition", json!({"action":"list","topic":garden}))
            .await
            .get("default_agent")
            .is_none()
    );
}

// Check references to callable names in the assembled offer. The prose
// describing a job can change without changing which tools it points to.
#[test]
fn recommendations_follow_the_grants_in_the_conversation() {
    let refers = |allowed: &[&str], from: &str, to: &str| {
        let offer = agent_tools(allowed).tool_definitions();
        let tool = offer.iter().find(|entry| entry["name"] == from).unwrap();
        tool["description"]
            .as_str()
            .unwrap()
            .contains(&format!("`{to}`"))
    };
    for (one, other) in [
        ("conversation", "session_effort"),
        ("settings", "model_provider"),
    ] {
        for (from, to) in [(one, other), (other, one)] {
            assert!(refers(&[from, to], from, to));
            assert!(!refers(&[from], from, to));
        }
    }
    assert!(!refers(
        &["topic", "model_provider"],
        "model_provider",
        "agent_definition"
    ));
    assert!(refers(
        &["agent_definition", "model_provider"],
        "model_provider",
        "agent_definition"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_to_a_named_topic_does_not_follow_its_name_to_a_different_topic() {
    use std::sync::Arc;
    let (state, session, _home) = sqlite_state().await;
    let admission = swage_tool::admission::Admission::default();
    let ctx = context(&state, session).with_call_admission(admission.clone());
    let topic = resource_tool("topic");
    let create = json!({"operation":"create_topic","body":{"name":"Garden"}});
    let original = topic.execute(create.clone(), &ctx).await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let strategy = crate::tool_executor::GatewayExecutionStrategy::new(
        None,
        tx,
        None,
        state.secret_manager.clone(),
        state.storage.clone(),
        Some(state.clone()),
    );
    let dispatcher = agent_tools(&["topic"]).with_execution_strategy(Arc::new(strategy));
    let call = json!({"action":"set_default","id":"assistant","topic":"Garden"});
    dispatcher
        .review_subject("agent_definition", &call, &ctx)
        .await
        .unwrap();
    let other = context(&state, session);
    topic.execute(json!({"operation":"update_topic","path":{"id":original["id"]},"body":{"name":"Allotment"}}),&other).await.unwrap();
    topic.execute(create, &other).await.unwrap();
    admission.allow(None);
    let result = dispatcher
        .dispatch_approved("agent_definition", call, &ctx, "gateway")
        .await;
    assert!(result.is_err());
    assert!(changes_by(&state, "agent_definition").await.is_empty());
}
