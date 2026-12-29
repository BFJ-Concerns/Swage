//! Installed handlers using the same session's reply and turn dispatch paths.

use std::sync::Mutex;

use axum::{Json, Router, routing::post};
use serde_json::json;
use swage_config::ResolvedConfig;
use swage_protocol::client::permission::PermissionPreset;
use swage_storage::fixtures::FIXTURE_AGENT_ID;
use swage_storage::model::{NewTurn, TurnState};
use swage_storage::store::{AuditStore, SessionStore, ToolCallStore, TurnStore};
use swage_tool::context::MockToolContext;

use super::tests::{Fixture, Package, fixture_with_package};
use super::*;

async fn fixture(mut config: ResolvedConfig) -> Fixture {
    // These tests dispatch granted calls directly in the unsandboxed fixture.
    config.permission_preset = PermissionPreset::Unrestricted;
    config.runtime.tools.permissions.allow = ["check_route", "run_python", "python_execute"]
        .map(str::to_owned)
        .to_vec();
    config.runtime.tools.permissions.require_approval.clear();
    Box::pin(fixture_with_package(
        FIXTURE_AGENT_ID,
        config,
        Package {
            name: "invocation-check",
            manifest: r#"
                name = "invocation-check"
                version = "1"
                description = "Checks invocation."
                script = "plugin.js"
                grants = ["model", "tools"]
                [[provides.reply_controls]]
                name = "check_route"
                label = "Check route"
                [[provides.tools]]
                name = "check_route"
                description = "Check the completion route."
                parameters = { type = "object" }
                [[provides.tools]]
                name = "run_python"
                description = "Run a computation."
                parameters = { type = "object" }
            "#,
            script: r#"
                const complete = (content, model) =>
                    swage.complete({ messages: [{ role: "user", content }], model });
                const check = async (caller) => {
                    const implicit = await complete(caller + " implicit");
                    const explicit = await complete(caller + " explicit", "writer");
                    const refused = await complete(caller + " invalid", "shared-upstream")
                        .then(() => "sent", (error) => error.name);
                    return { message: implicit.content + " / " + explicit.content + " / " + refused };
                };
                swage.provide.replyControl("check_route", () => check("reply"));
                swage.provide.tool("check_route", () => check("tool"));
                swage.provide.tool("run_python", () =>
                    swage.callTool("python_execute", { code: 'print("computed")' }));
            "#,
            tools: Vec::new(),
        },
        |_| async {},
    ))
    .await
}

async fn endpoint(name: &'static str) -> (String, Arc<Mutex<Vec<Value>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| async move {
            let model = request["model"].clone();
            seen.lock().unwrap().push(request);
            Json(json!({
                "id": "completion",
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": name},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, requests)
}

async fn dispatch(fixture: &Fixture, tool: &str) -> (Uuid, Value) {
    let state = &fixture.state;
    let session = load_session(state, fixture.session_id).await.unwrap();
    let thread = ThreadStore::list_by_session(fixture.storage.as_ref(), session.id)
        .await
        .unwrap()
        .remove(0);
    let turn = fixture
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let scope = SessionScope::resolve(state, &session).await.unwrap();
    let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
    let build = crate::turn::build_gateway_dispatcher(
        state,
        crate::turn::GatewayDispatcherRequest {
            place: None,
            admission: None,
            tool_surface: None,
            browser: None,
            config: &scope.config,
            agent_config: &scope.agent_config,
            session_metadata: session.metadata.as_ref(),
            topic_id: Some(session.topic_id),
            active_workspace_attachment_id: None,
            ws_tx,
            session_id: Some(session.id),
            turn_id: Some(turn.id),
            call_hook: None,
            conversation_position: None,
            handed_on: None,
        },
    )
    .await
    .unwrap();
    let mut context = MockToolContext::new(&session.agent_id, session.id.to_string());
    context.working_directory = scope.agent_config.working_directory;
    context.allowed_paths = scope.agent_config.allowed_paths;
    context.call_id = Some("plugin-call".into());
    context.turn_id = Some(turn.id);
    assert!(build.dispatcher.offered_tools().contains(tool));
    let outcome = build
        .dispatcher
        .dispatch(tool, json!({}), &context, &session.agent_id)
        .await
        .unwrap();
    (turn.id, outcome.result)
}

async fn configured_routes() -> (Fixture, Arc<Mutex<Vec<Value>>>, Arc<Mutex<Vec<Value>>>) {
    let (install_url, install_seen) = endpoint("installation").await;
    let (session_url, session_seen) = endpoint("session").await;
    let mut config = ResolvedConfig::default();
    config.models.default = "install".into();
    for (key, url) in [("install", install_url), ("session", session_url)] {
        config.providers.entries.insert(
            key.into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some(url),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: key.into(),
                model_id: "shared-upstream".into(),
                aliases: (key == "install")
                    .then(|| "writer".into())
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
    }
    let fixture = fixture(config.clone()).await;
    let state = &fixture.state;
    state.replace_provider(
        crate::startup::create_state_provider(
            state,
            &config,
            &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
        )
        .await,
    );
    fixture
        .storage
        .set_session_selected_model(fixture.session_id, Some("session".into()))
        .await
        .unwrap();

    (fixture, install_seen, session_seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controls_invoker_shares_its_completions_and_checks_but_no_other_calls() {
    use swage_storage::{ModelCallFilter, TopicStore};
    let (fixture, _, _) = configured_routes().await;
    let state = &fixture.state;
    let topic = fixture.storage.general_scope().await.unwrap();
    let acting = fixture
        .storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let agent = crate::config_change::AgentCaller {
        tool: "conversation_turn",
        session_id: acting,
        agent_id: "gateway".into(),
        turn_id: None,
        access: None,
        reply_control: None,
    }
    .into();
    // Unrelated calls under the host's own turn.
    dispatch(&fixture, "check_route").await;
    state.model_checks.start();
    invoke(
        state,
        &agent,
        super::tests::call_for(&fixture, fixture.reply_id, "check_route", 1, None),
    )
    .await
    .unwrap();
    let offer = list_offered(state, fixture.session_id)
        .await
        .unwrap()
        .controls
        .remove(0);
    invoke_offered(
        state,
        &agent,
        fixture.session_id,
        fixture.reply_id,
        &offer.function,
        InvokeOfferedReplyControlRequest {
            binding: offer.binding,
            text: None,
        },
    )
    .await
    .unwrap();
    state.model_checks.drained().await;
    crate::completion_record::completion_records_written(std::time::Duration::from_secs(5)).await;
    let calls = |sessions| {
        fixture.storage.list_model_calls(ModelCallFilter {
            sessions,
            before: None,
            limit: 100,
        })
    };
    let shared = calls(Some(vec![acting])).await.unwrap().calls;
    let host = calls(Some(vec![fixture.session_id])).await.unwrap().calls;
    assert_eq!(host.len(), shared.len() + 2);
    assert!(
        shared
            .iter()
            .all(|c| c.session_id == Some(fixture.session_id) && c.call.turn_id.is_none())
    );
    assert_eq!(
        shared
            .iter()
            .filter(|c| c.call.purpose.as_deref() == Some("plugin"))
            .count(),
        4
    );
    assert!(
        shared
            .iter()
            .any(|c| c.call.purpose.as_deref() == Some("model_check"))
    );
    assert!(calls(None).await.unwrap().calls.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reply_controls_and_installed_tools_resolve_catalogue_models() {
    let (fixture, install_seen, session_seen) = configured_routes().await;
    let state = &fixture.state;
    let offer = list_offered(state, fixture.session_id)
        .await
        .unwrap()
        .controls
        .remove(0);
    let result = invoke_offered(
        state,
        &RouteCaller::default(),
        fixture.session_id,
        fixture.reply_id,
        &offer.function,
        InvokeOfferedReplyControlRequest {
            binding: offer.binding,
            text: None,
        },
    )
    .await
    .unwrap();
    let (turn_id, tool_result) = dispatch(&fixture, "check_route").await;
    assert_eq!(
        result.message,
        "session / installation / ModelSelectionError"
    );
    assert_eq!(tool_result["message"], result.message);

    let observed = |requests: Arc<Mutex<Vec<Value>>>| -> Vec<(Value, Value)> {
        requests
            .lock()
            .unwrap()
            .iter()
            .map(|body| {
                (
                    body["model"].clone(),
                    body["messages"][0]["content"].clone(),
                )
            })
            .collect()
    };
    assert_eq!(
        observed(install_seen),
        vec![
            (json!("shared-upstream"), json!("reply explicit")),
            (json!("shared-upstream"), json!("tool explicit")),
        ]
    );
    assert_eq!(
        observed(session_seen),
        vec![
            (json!("shared-upstream"), json!("reply implicit")),
            (json!("shared-upstream"), json!("tool implicit")),
        ]
    );
    let events = fixture
        .storage
        .list_audit_events_by_session(fixture.session_id)
        .await
        .unwrap();
    for kind in ["tool", "reply_control"] {
        let completions: Vec<_> = events
            .iter()
            .filter(|event| {
                event.event_kind == "plugin_completion" && event.metadata["function_kind"] == kind
            })
            .collect();
        assert_eq!(completions.len(), 3);
        let account = |suffix| {
            &completions
                .iter()
                .find(|event| {
                    event.metadata["request"]["messages"][0]["content"]
                        .as_str()
                        .unwrap()
                        .ends_with(suffix)
                })
                .unwrap()
                .metadata
        };
        for (suffix, key) in [("explicit", "install"), ("implicit", "session")] {
            assert_eq!(account(suffix)["model_key"], key);
            assert_eq!(account(suffix)["provider_id"], key);
            assert_eq!(account(suffix)["model"], "shared-upstream");
        }
        assert_eq!(account("invalid")["outcome"], "failed");
        assert_eq!(
            account("invalid")["error"]["message"],
            "model 'shared-upstream' is not in the catalogue"
        );
        if kind == "tool" {
            for event in completions {
                assert_eq!(event.metadata["turn_id"], turn_id.to_string());
                assert_eq!(event.metadata["parent_call_id"], "plugin-call");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_tool_can_call_granted_python_under_the_turn() {
    let fixture = fixture(ResolvedConfig::default()).await;
    let (turn, result) = dispatch(&fixture, "run_python").await;
    assert_eq!(result["output"], "computed\n");
    let calls = fixture.storage.list_tool_calls_by_turn(turn).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "python_execute");
    assert_eq!(calls[0].parent_call_id.as_deref(), Some("plugin-call"));
    assert_eq!(calls[0].status.as_deref(), Some("success"));
}

/// A reply control reads the model the conversation is served by — the
/// session's own choice where it made one — with what is known of how it
/// takes reasoning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_control_reads_the_conversation_s_model() {
    let mut config = ResolvedConfig::default();
    config.models.default = "install".into();
    for (key, protocol) in [
        ("install", swage_config::Protocol::Anthropic),
        ("session", swage_config::Protocol::OpenAi),
    ] {
        config.providers.entries.insert(
            key.into(),
            swage_config::ProviderEndpointConfig {
                protocol,
                ..Default::default()
            },
        );
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: key.into(),
                model_id: format!("{key}-model"),
                ..Default::default()
            },
        );
    }
    let fixture = fixture_with_package(
        FIXTURE_AGENT_ID,
        config,
        Package {
            name: "model-reader",
            manifest: r#"
                name = "model-reader"
                version = "1"
                description = "Reads the conversation's model."
                script = "plugin.js"
                [[provides.reply_controls]]
                name = "read_model"
                label = "Read model"
            "#,
            script: r#"
                swage.provide.replyControl("read_model", async () => {
                    const model = await swage.model();
                    return { message: `${model.model} ${model.accepts_supplied_reasoning.answer}` };
                });
            "#,
            tools: Vec::new(),
        },
        |_| async {},
    )
    .await;
    let state = &fixture.state;
    fixture
        .storage
        .set_session_selected_model(fixture.session_id, Some("session".into()))
        .await
        .unwrap();

    let offer = list_offered(state, fixture.session_id)
        .await
        .unwrap()
        .controls
        .remove(0);
    let result = invoke_offered(
        state,
        &RouteCaller::default(),
        fixture.session_id,
        fixture.reply_id,
        &offer.function,
        InvokeOfferedReplyControlRequest {
            binding: offer.binding,
            text: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(result.message, "session true");
}

/// A control on a conversation whose model has gone asks no other model in
/// its place: a completion naming no model is refused in words that say
/// what to do, and nothing reaches a provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completion_on_a_gone_model_is_refused_not_redirected() {
    let (install_url, install_seen) = endpoint("installation").await;
    let mut config = ResolvedConfig::default();
    config.models.default = "install".into();
    config.providers.entries.insert(
        "install".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            base_url: Some(install_url),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "install".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "install".into(),
            model_id: "shared-upstream".into(),
            aliases: vec!["writer".into()],
            ..Default::default()
        },
    );
    let fixture = fixture(config.clone()).await;
    let state = &fixture.state;
    state.replace_provider(
        crate::startup::create_state_provider(
            state,
            &config,
            &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
        )
        .await,
    );
    fixture
        .storage
        .set_session_selected_model(fixture.session_id, Some("gone".into()))
        .await
        .unwrap();

    let offer = list_offered(state, fixture.session_id)
        .await
        .unwrap()
        .controls
        .remove(0);
    let error = invoke_offered(
        state,
        &RouteCaller::default(),
        fixture.session_id,
        fixture.reply_id,
        &offer.function,
        InvokeOfferedReplyControlRequest {
            binding: offer.binding,
            text: None,
        },
    )
    .await
    .expect_err("the completion is refused");
    assert!(matches!(error, ReplyControlError::Refused(_)), "{error:?}");
    assert!(
        error.to_string().contains("then use the control again"),
        "{error}"
    );
    assert!(install_seen.lock().unwrap().is_empty());
}

/// A control whose call on the conversation's model fails because that
/// model has gone, or because every model is switched off, is refused with
/// the reason, a thing the person can mend, not failed as the control's
/// fault: whether it asks for a completion or reads the model, and whether
/// the conversation kept a model, lost its choice in an upgrade or made none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_control_failing_on_a_gone_model_is_refused_with_the_reason() {
    let mut offered = ResolvedConfig::default();
    offered.models.default = "install".into();
    offered.providers.entries.insert(
        "install".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            ..Default::default()
        },
    );
    offered.models.entries.insert(
        "install".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "install".into(),
            model_id: "install-model".into(),
            ..Default::default()
        },
    );
    let mut switched_off = offered.clone();
    let mut install = switched_off.models.entries.remove("install").unwrap();
    install.offered = false;
    switched_off
        .models
        .withheld
        .insert("install".into(), install);

    // (catalogue, kept model, unmatched choice, words the refusal carries)
    let cases = [
        (
            &offered,
            Some("gone"),
            None,
            "Send a message with another model",
        ),
        (&switched_off, Some("install"), None, "Switch one on"),
        (&switched_off, None, Some("legacy"), "Switch one on"),
        (&switched_off, None, None, "Switch one on"),
    ];
    for (config, kept, unmatched, expected) in cases {
        let fixture = fixture_with_package(
            FIXTURE_AGENT_ID,
            config.clone(),
            Package {
                name: "model-user",
                manifest: r#"
                    name = "model-user"
                    version = "1"
                    description = "Uses the conversation's model."
                    script = "plugin.js"
                    grants = ["model"]
                    [[provides.reply_controls]]
                    name = "ask"
                    label = "Ask"
                    [[provides.reply_controls]]
                    name = "read"
                    label = "Read model"
                "#,
                script: r#"
                    swage.provide.replyControl("ask", async () => {
                        const reply = await swage.complete({ messages: [{ role: "user", content: "check" }] });
                        return { message: reply.content };
                    });
                    swage.provide.replyControl("read", async () => {
                        const model = await swage.model();
                        return { message: model.model };
                    });
                "#,
                tools: Vec::new(),
            },
            |_| async {},
        )
        .await;
        let state = &fixture.state;
        if let Some(kept) = kept {
            fixture
                .storage
                .set_session_selected_model(fixture.session_id, Some(kept.into()))
                .await
                .unwrap();
        }
        if let Some(unmatched) = unmatched {
            let id = fixture.session_id.to_string();
            fixture
                .storage
                .with_conn(move |conn| {
                    conn.execute(
                        "UPDATE sessions SET unmatched_model_choice = ?1 WHERE id = ?2",
                        [unmatched.to_owned(), id],
                    )
                })
                .await
                .unwrap();
        }
        let offers = list_offered(state, fixture.session_id)
            .await
            .unwrap()
            .controls;
        assert_eq!(offers.len(), 2);
        for offer in offers {
            let function = offer.function.clone();
            let error = invoke_offered(
                state,
                &RouteCaller::default(),
                fixture.session_id,
                fixture.reply_id,
                &offer.function,
                InvokeOfferedReplyControlRequest {
                    binding: offer.binding,
                    text: None,
                },
            )
            .await
            .expect_err("the control is refused");
            let ReplyControlError::Refused(message) = &error else {
                panic!("{function} {kept:?} {unmatched:?}: {error:?}");
            };
            assert!(
                message.contains(expected) && message.contains("use the control again"),
                "{function} {kept:?} {unmatched:?}: {message}"
            );
        }
    }
}
